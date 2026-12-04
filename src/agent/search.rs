use crate::agent::address::{HitAddresses, HitContext, HitPlaces, MessageAddresses};
use crate::agent::diagnostic::{
    AgentWarning, budget_beside_warnings, format_warning_records, warning_atoms, warning_chars,
};
use crate::agent::ordered_scan::{ScanStep, scan_in_order};
use crate::agent::perf::{SearchReads, time_retrieval};
use crate::agent::protocol::{
    CalledParts, budget_atom, cut_short, decimal_digits, flags_showing, full_atom,
    protocol_snippet, smallest_budget_fitting, title_for_conversation,
};
use crate::agent::refs::{
    AgentConversationKey, MessageRange, ResolvedConversation, Thread, ThreadRange,
};
use crate::agent::retrieval::{
    AgentHitRenderOptions, AgentHitSource, AgentRetrievalOptions, AgentSearchHit as RetrievalHit,
    AgentTranscriptSearchTarget, LineFacts, format_evidence_preview, preview_after_call,
    retrieve_agent_hits_for_target,
};
use crate::agent::time_span::{TimeSpan, output_offset, time_atoms, tz_atom};
use crate::agent::transcript::{AgentMessage, AgentTranscript, agent_part_text};
use crate::clock::Zone;
use crate::error::{AppError, Result};
use crate::history::Conversation;
use crate::search::hit_lines::{HitLines, ResultPlace};
use crate::search::mode::{SearchMode, SearchModeResolution, resolve_search_mode};
use crate::search::query::ParsedQuery;
use crate::search::{MatchedFields, RankedSession, SearchOrigin};
use crate::semantic::rank::RankedHits;
use crate::semantic::types::{ChunkHits, SemanticHit, SemanticScoreBreakdown};
use crate::time_filter::TimeFilter;
use chrono::{DateTime, FixedOffset};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const SHORTLIST_MIN: usize = 50;
const SHORTLIST_FACTOR: usize = 5;
const SHORTLIST_MAX: usize = 500;
const MODALITY_CANDIDATE_MIN: usize = 50;
const MODALITY_CANDIDATE_FACTOR: usize = 8;
const MODALITY_CANDIDATE_MAX: usize = 1_000;
const RRF_K: f64 = 60.0;
const AGENT_SEARCH_TITLE_CHARS: usize = 240;
const AGENT_SEARCH_HIT_CHARS: usize = 500;
/// The field of a `conversation` record naming the fields of a session
/// listed without hits that contain a term.
const MATCHED_FIELDS_ATOM: &str = "matched-in";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentSearchScope {
    Global,
    Local,
}

#[derive(Clone, Debug)]
pub struct AgentSearchRequest {
    pub query: String,
    pub top: usize,
    pub cli_mode: Option<SearchMode>,
    pub config_mode: Option<SearchMode>,
    pub tui_semantic_search: Option<bool>,
    pub flat: bool,
    pub hits_per_conversation: usize,
    pub retrieval_hits_per_conversation: Option<usize>,
    pub all_hits: bool,
    pub budget: Option<usize>,
    /// Matching sessions to pass over, in rank order, before the first one
    /// searched: `--offset`.
    pub session_offset: usize,
    /// Hits come only from the messages inside it.
    pub window: TimeFilter,
}

impl AgentSearchRequest {
    /// The mode the search runs in. A hybrid search with an offset runs
    /// lexical: only its lexical half pages, and its `continue search` record
    /// names a lexical search.
    pub fn mode(&self) -> SearchMode {
        match effective_agent_mode(
            &self.query,
            self.cli_mode,
            self.config_mode,
            self.tui_semantic_search,
        ) {
            SearchMode::Hybrid if self.session_offset > 0 => SearchMode::Lexical,
            mode => mode,
        }
    }

    /// Chunk hits for [`run_global_semantic_search`] and
    /// [`run_global_hybrid_search`]: every evidence chunk of as many
    /// top-ranked conversations as each keeps, `top` for semantic and the
    /// fusion depth for hybrid.
    pub fn semantic_chunk_hits(&self) -> ChunkHits {
        match self.mode() {
            SearchMode::Hybrid => ChunkHits::TopConversations(modality_candidate_depth(self)),
            _ => ChunkHits::TopConversations(self.top),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AgentWithinRequest {
    pub query: String,
    pub top: usize,
    pub cli_mode: Option<SearchMode>,
    pub config_mode: Option<SearchMode>,
    pub tui_semantic_search: Option<bool>,
    pub budget: Option<usize>,
    /// Hits come only from the messages inside it.
    pub window: TimeFilter,
    /// The messages searched: those at the address after the ref, the
    /// `--tail` of them or of the session; `None` searches the whole session.
    pub address: Option<WithinAddress>,
}

/// The address an `agent within` searches, such as `s3` or `m7..m40`, or a
/// `--tail` of it or of the session: hits come only from the messages
/// `agent read` of it shows with every flag.
#[derive(Clone, Debug)]
pub struct WithinAddress {
    /// `s3`: the address as the `conversation` record prints it after the
    /// ref; `None` for a `--tail` of the session.
    pub ref_suffix: Option<String>,
    /// The ordinals of the messages searched: those at the address after the
    /// ref, the `--tail` of them or of the session.
    pub messages: BTreeSet<usize>,
    /// The thread's last message, when the address's range ended past it
    /// and was shortened to it: `last=` in the header.
    pub last: Option<ThreadRange>,
    /// For a call's address, the parts of the calls' message it searches.
    pub called: Option<CalledParts>,
}

impl WithinAddress {
    /// `transcript` with its messages at the address alone, the calls'
    /// message with the parts the address names.
    fn transcript_at(&self, transcript: &AgentTranscript) -> AgentTranscript {
        AgentTranscript {
            path: transcript.path.clone(),
            messages: transcript
                .messages
                .iter()
                .filter(|message| self.messages.contains(&message.ordinal))
                .map(|message| match &self.called {
                    Some(called) if called.ordinal == message.ordinal => AgentMessage {
                        parts: called.parts_of(message).cloned().collect(),
                        ..message.clone()
                    },
                    _ => message.clone(),
                })
                .collect(),
            malformed_lines: transcript.malformed_lines.clone(),
            summary: transcript.summary.clone(),
            custom_title: transcript.custom_title.clone(),
            preview: transcript.preview.clone(),
        }
    }

    /// True when the search reads `text`, a text of message `ordinal` of
    /// `transcript`: a text of the calls' message is one of the parts the
    /// address names, ignoring whitespace.
    pub fn searches_text(&self, transcript: &AgentTranscript, ordinal: usize, text: &str) -> bool {
        let Some(called) = self
            .called
            .as_ref()
            .filter(|called| called.ordinal == ordinal)
        else {
            return true;
        };
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = words(text);
        transcript
            .messages
            .iter()
            .filter(|message| message.ordinal == ordinal)
            .flat_map(|message| called.parts_of(message))
            .filter_map(agent_part_text)
            .any(|part| words(&part) == text)
    }

    /// `hit`'s passage narrowed to its first and last message at the
    /// address; `None` when none of its messages is, or when a message
    /// between those two is not at the address.
    fn narrowed(&self, mut hit: SemanticHit) -> Option<SemanticHit> {
        let range = hit.message_range;
        let start = *self.messages.range(range.start..=range.end).next()?;
        let end = *self.messages.range(range.start..=range.end).next_back()?;
        (self.messages.range(start..=end).count() == end - start + 1).then(|| {
            hit.message_range = MessageRange { start, end };
            hit
        })
    }
}

impl AgentWithinRequest {
    /// Chunk hits for [`run_within_search`]: every evidence chunk of its one
    /// conversation.
    pub fn semantic_chunk_hits(&self) -> ChunkHits {
        ChunkHits::TopConversations(1)
    }
}

#[derive(Clone)]
pub struct AgentConversationInput<'a> {
    pub conversation: &'a Conversation,
    pub resolved: ResolvedConversation,
    pub original_index: usize,
}

/// How far a search got through the sessions whose cached text matched its
/// query, in rank order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SessionCoverage {
    pub matched: usize,
    /// Matching sessions passed over before the first one searched.
    pub offset: usize,
    /// Matching sessions taken after the offset, in rank order, including
    /// those counted in `failed`.
    pub searched: usize,
    /// Sessions taken but not searched: a transcript that failed to read, or
    /// a row without a key.
    pub failed: usize,
}

impl SessionCoverage {
    /// The offset of the first matching session left unsearched, when one is.
    pub fn next_offset(&self) -> Option<usize> {
        let next = self.offset + self.searched;
        (next < self.matched).then_some(next)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentSearchOutput {
    pub protocol: AgentProtocolKind,
    pub target: Option<AgentConversationMetadata>,
    pub query: String,
    pub mode: SearchMode,
    pub hits: Vec<AgentOutputHit>,
    /// Grouped, every listed session; flat, the sessions listed without
    /// hits.
    pub groups: Vec<AgentConversationGroup>,
    pub flat: bool,
    pub budget: Option<usize>,
    /// `None` for a search that opens no sessions by rank: within one
    /// conversation, or semantic.
    pub coverage: Option<SessionCoverage>,
}

impl AgentSearchOutput {
    /// Every hit, the flat list's and each group's.
    pub fn every_hit(&self) -> impl Iterator<Item = &AgentOutputHit> {
        self.hits
            .iter()
            .chain(self.groups.iter().flat_map(|group| group.hits.iter()))
    }

    fn every_hit_mut(&mut self) -> impl Iterator<Item = &mut AgentOutputHit> {
        self.hits.iter_mut().chain(
            self.groups
                .iter_mut()
                .flat_map(|group| group.hits.iter_mut()),
        )
    }

    /// The tool results the printed hits' lines are in, by conversation
    /// reference: the results whose calls [`Self::show_answered_calls`]
    /// shows.
    pub fn answered_results(&self) -> BTreeMap<String, Vec<ResultPlace>> {
        let mut results: BTreeMap<String, BTreeSet<ResultPlace>> = BTreeMap::new();
        for hit in self.every_hit() {
            if let Some(result) = hit.line.and_then(|line| line.result) {
                results
                    .entry(hit.conversation_ref.clone())
                    .or_default()
                    .insert(result);
            }
        }
        results
            .into_iter()
            .map(|(reference, results)| (reference, results.into_iter().collect()))
            .collect()
    }

    /// Puts the first line of the call each printed hit in a tool result
    /// answers before the hit's line: `calls`, by conversation reference,
    /// then by result. A hit whose call `calls` doesn't contain keeps its
    /// line alone.
    pub fn show_answered_calls(&mut self, calls: &HashMap<String, BTreeMap<ResultPlace, String>>) {
        for hit in self.every_hit_mut() {
            if let Some(result) = hit.line.and_then(|line| line.result)
                && let Some(call) = calls
                    .get(&hit.conversation_ref)
                    .and_then(|calls| calls.get(&result))
            {
                hit.preview = preview_after_call(&hit.preview, call);
            }
        }
    }
}

pub struct LexicalSearchRun {
    pub output: AgentSearchOutput,
    /// The sessions whose transcript failed to load, in rank order.
    pub failed_reads: Vec<(AgentConversationKey, AppError)>,
    /// The sessions no longer in the session cache when their transcript was
    /// read, in rank order. They count as failed.
    pub no_longer_cached: Vec<AgentConversationKey>,
    /// The generation of the cached copy each searched session's hit
    /// messages were read from, by conversation reference: its hits number
    /// that copy's messages. A transcript read whole is missing.
    pub copies_read: HashMap<String, i64>,
    /// The conversation references of the listed sessions, with hits or
    /// without, in rank order.
    pub session_order: Vec<String>,
    /// The groups of the sessions listed without hits, in rank order, each
    /// scored as it ranks.
    pub groups_without_hits: Vec<AgentConversationGroup>,
    /// The hits a hybrid search fuses: a flat output's hits before the
    /// sessions listed without hits take places among them. `None` for a
    /// grouped run; a hybrid search's lexical half is flat.
    pub fusion_hits: Option<Vec<AgentOutputHit>>,
}

/// A listed session, and its score in the session ranking.
struct RankedConversation {
    conversation_ref: String,
    score: f64,
}

/// A ranked session's transcript as a search reads it.
pub struct SearchedTranscript {
    /// Every message, or the messages holding the query's terms alone.
    pub transcript: AgentTranscript,
    /// The places of the messages of `transcript`.
    pub places: HitPlaces,
    /// The generation of the cached copy the messages were read from;
    /// `None` for a transcript read whole.
    pub copy_generation: Option<i64>,
    /// The lines of the messages, found in the copy's search texts; `None`
    /// for a transcript read whole.
    pub lines: Option<HitLines>,
}

impl From<AgentTranscript> for SearchedTranscript {
    /// Every message of `transcript`.
    fn from(transcript: AgentTranscript) -> Self {
        Self {
            places: places_in_whole(&transcript),
            transcript,
            copy_generation: None,
            lines: None,
        }
    }
}

impl SearchedTranscript {
    pub fn with_places(&self) -> TranscriptPlaces<'_> {
        TranscriptPlaces {
            transcript: &self.transcript,
            places: &self.places,
            lines: self.lines.as_ref(),
        }
    }
}

/// A session's messages a search read, their places and their lines.
#[derive(Clone, Copy)]
pub struct TranscriptPlaces<'a> {
    pub transcript: &'a AgentTranscript,
    pub places: &'a HitPlaces,
    pub lines: Option<&'a HitLines>,
}

/// The places of every message of `transcript`, a session read whole.
pub fn places_in_whole(transcript: &AgentTranscript) -> HitPlaces {
    MessageAddresses::of_transcript(transcript)
        .hit_places(transcript.messages.iter().map(|message| message.ordinal))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentConversationMetadata {
    pub project_id: String,
    pub conversation_uuid: String,
    pub conversation_ref: String,
    /// The session's first time: the header's `tz=` names its offset when
    /// the output doesn't show a hit's time.
    pub first_time: Option<TimeSpan>,
    /// [`WithinAddress::last`] of the address searched.
    pub last: Option<ThreadRange>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentConversationGroup {
    pub conversation_ref: String,
    pub project_id: String,
    pub conversation_uuid: String,
    pub session: String,
    pub title: String,
    pub score: f64,
    pub total_hits: usize,
    pub hits: Vec<AgentOutputHit>,
    /// `None` for a session listed with hits.
    pub field_match: Option<FieldMatch>,
}

/// A session listed without hits: the fields of its row containing a term,
/// and the recipe reading its first messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldMatch {
    pub fields: MatchedFields,
    /// The session's first message inside the window, as a hit on it, and
    /// the last message of its run inside the window: the recipe reads it
    /// and the context after it, up to that message.
    pub first_message: HitAddresses,
    pub render_options: AgentHitRenderOptions,
    /// In a flat output, the session's records print before the hit at this
    /// index of the output's hits, or after every hit when it equals their
    /// count. `None` in a grouped output.
    pub flat_place: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentProtocolKind {
    Search,
    Within,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentOutputHit {
    pub conversation_ref: String,
    pub project_id: String,
    pub conversation_uuid: String,
    pub session: String,
    pub anchors: Vec<String>,
    pub title: String,
    pub score: f64,
    pub evidence_score: f64,
    pub semantic_score_breakdown: Option<SemanticScoreBreakdown>,
    pub source: AgentHitKind,
    pub evidence_source: AgentHitSource,
    pub render_options: AgentHitRenderOptions,
    pub preview: String,
    pub hit_range: MessageRange,
    /// The times on the parts of the messages in `hit_range`. A semantic
    /// hit gets them with its anchors, once its transcript is read.
    pub times: Option<TimeSpan>,
    /// The hit's `hit=` and its thread's length. A semantic hit gets them
    /// with its anchors; `None` when its read failed.
    pub addresses: Option<HitAddresses>,
    /// The line the preview shows: `origin=` and `terms=`. `None` for a
    /// semantic hit and a hit without lines.
    pub line: Option<LineFacts>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentHitKind {
    Exact,
    Lexical,
    Semantic,
    Hybrid,
}

#[derive(Clone, Debug)]
struct RankedHit {
    hit: AgentOutputHit,
    lexical_rank: Option<usize>,
    semantic_rank: Option<usize>,
    exact: bool,
}

pub fn attach_transcript_metadata(
    output: &mut AgentSearchOutput,
    resolved: &ResolvedConversation,
    searched: TranscriptPlaces<'_>,
) {
    let reference = resolved.reference.canonical();
    for hit in output
        .every_hit_mut()
        .filter(|hit| hit.conversation_ref == reference)
    {
        hit.project_id = resolved.key.project_id();
        hit.conversation_uuid = resolved.reference.uuid();
        hit.session = resolved.key.session_filename.clone();
        attach_hit_metadata(hit, searched, resolved);
    }
    for group in output
        .groups
        .iter_mut()
        .filter(|group| group.conversation_ref == reference)
    {
        group.project_id = resolved.key.project_id();
        group.conversation_uuid = resolved.reference.uuid();
        group.session = resolved.key.session_filename.clone();
    }
}

/// Gives each semantic-only hit of `resolved`'s session in `output` the
/// anchors, times and addresses of its hit messages in `searched`. Every
/// other hit keeps those its lexical retrieval found.
pub fn attach_semantic_hit_metadata(
    output: &mut AgentSearchOutput,
    resolved: &ResolvedConversation,
    searched: TranscriptPlaces<'_>,
) {
    let reference = resolved.reference.canonical();
    for hit in output
        .every_hit_mut()
        .filter(|hit| hit.conversation_ref == reference && hit.source == AgentHitKind::Semantic)
    {
        attach_hit_metadata(hit, searched, resolved);
    }
}

fn attach_hit_metadata(
    hit: &mut AgentOutputHit,
    searched: TranscriptPlaces<'_>,
    resolved: &ResolvedConversation,
) {
    let metadata = HitMetadata::of(searched, resolved, hit.hit_range);
    hit.anchors = metadata.anchors;
    hit.times = metadata.times;
    hit.addresses = metadata.addresses;
    hit.render_options.merge(metadata.flags);
}

pub fn effective_agent_mode(
    query: &str,
    cli_mode: Option<SearchMode>,
    config_mode: Option<SearchMode>,
    tui_semantic_search: Option<bool>,
) -> SearchMode {
    let parsed = ParsedQuery::parse(query);
    if parsed.is_quoted_only() {
        SearchMode::Exact
    } else {
        resolve_search_mode(SearchModeResolution {
            cli_mode,
            config_mode,
            tui_semantic_search,
        })
    }
}

#[cfg(test)]
pub fn format_agent_output(output: &AgentSearchOutput) -> String {
    format_agent_output_with_warnings(
        output,
        HitContext::default(),
        &[],
        crate::agent::test_support::written_at(),
    )
}

/// The records of `output` and `warnings`, their times in `written_at`'s
/// zone, each hit's `read` recipe covering `context`. The `tz=` of an
/// output that does not show a time names the offset of `agent within`'s
/// session's first time, else of `written_at`.
pub fn format_agent_output_with_warnings(
    output: &AgentSearchOutput,
    context: HitContext,
    warnings: &[AgentWarning],
    written_at: DateTime<Zone>,
) -> String {
    let zone = written_at.timezone();
    let protocol = match output.protocol {
        AgentProtocolKind::Search => "agent-search",
        AgentProtocolKind::Within => "agent-within",
    };
    let hits = output_hits(output);
    let (warning_count, warning_records) = format_warning_records(warnings);
    let warning_suffix = warning_atoms(warning_count, &warning_records);
    let session_time = || output.target.as_ref().and_then(|target| target.first_time);
    let offset = output_offset(
        hits.iter().find_map(|hit| hit.times).or_else(session_time),
        written_at,
    );
    let tz = tz_atom(offset);
    let last = output
        .target
        .as_ref()
        .and_then(|target| target.last)
        .map(|last| format!(" last={last}"))
        .unwrap_or_default();
    let grouped = output.protocol == AgentProtocolKind::Search && !output.flat;
    let groups = if grouped {
        format!(" groups={}", output.groups.len())
    } else {
        String::new()
    };
    let hit_count = hits.len();
    let header = |cut: &str, full: Option<usize>| {
        format!(
            "protocol {protocol} mode={} cut={cut} chars={}{} policy=per-hit{groups} hits={hit_count}{last}{tz}{warning_suffix}",
            mode_atom(output.mode),
            budget_atom(output.budget),
            full_atom(cut, full),
        )
    };
    let mut rendered = header("none", None) + "\n";
    rendered.push_str(&format!(
        "query text={} hits={}\n",
        crate::agent::protocol::escape_atom(&output.query),
        hit_count
    ));
    if let Some(target) = &output.target {
        rendered.push_str(&format!(
            "conversation project={} uuid={} ref={}\n",
            crate::agent::protocol::escape_atom(&target.project_id),
            crate::agent::protocol::escape_atom(&target.conversation_uuid),
            crate::agent::protocol::escape_atom(&target.conversation_ref)
        ));
    }
    if let Some(coverage) = output.coverage {
        push_coverage_lines(&mut rendered, coverage, output.mode);
    }
    if grouped {
        rendered.push_str(&format!("groups count={}\n", output.groups.len()));
        for (index, group) in output.groups.iter().enumerate() {
            let matched = group
                .field_match
                .map(matched_fields_atom)
                .unwrap_or_default();
            rendered.push_str(&format!(
                "conversation rank={} project={} uuid={} ref={} score={:.6}{} hits={} total={}{matched} : {}\n",
                index + 1,
                crate::agent::protocol::escape_atom(&group.project_id),
                crate::agent::protocol::escape_atom(&group.conversation_uuid),
                crate::agent::protocol::escape_atom(&group.conversation_ref),
                group.score,
                score_breakdown_atoms(group.hits.first().and_then(|hit| hit.semantic_score_breakdown)),
                group.hits.len(),
                group.total_hits,
                protocol_snippet(&group.title, AGENT_SEARCH_TITLE_CHARS)
            ));
            for hit in &group.hits {
                push_hit_lines(&mut rendered, hit, context, offset, zone);
            }
            if let Some(field_match) = group.field_match {
                push_session_without_hits_recipe(&mut rendered, group, field_match, context);
            }
        }
        return bound_agent_output(output, rendered, header, &warning_records);
    }

    let mut without_hits = output
        .groups
        .iter()
        .filter_map(|group| {
            let field_match = group.field_match?;
            let place = field_match
                .flat_place
                .expect("a flat output places each session listed without hits");
            Some((place, group, field_match))
        })
        .peekable();
    let mut titled_sessions = std::collections::HashSet::new();
    for (index, hit) in hits.into_iter().enumerate() {
        while let Some((_, group, field_match)) =
            without_hits.next_if(|(place, _, _)| *place <= index)
        {
            push_session_without_hits_lines(&mut rendered, group, field_match, context);
        }
        if titled_sessions.insert(hit.conversation_ref.as_str()) {
            push_title_line(
                &mut rendered,
                TitledSession {
                    project_id: &hit.project_id,
                    conversation_uuid: &hit.conversation_uuid,
                    conversation_ref: &hit.conversation_ref,
                    title: &hit.title,
                },
                "",
            );
        }
        push_hit_lines(&mut rendered, hit, context, offset, zone);
    }
    for (_, group, field_match) in without_hits {
        push_session_without_hits_lines(&mut rendered, group, field_match, context);
    }
    bound_agent_output(output, rendered, header, &warning_records)
}

/// A session a flat output's `title` record names.
struct TitledSession<'a> {
    project_id: &'a str,
    conversation_uuid: &'a str,
    conversation_ref: &'a str,
    title: &'a str,
}

/// The `title` record of `session`, `atoms` before its title.
fn push_title_line(rendered: &mut String, session: TitledSession<'_>, atoms: &str) {
    rendered.push_str(&format!(
        "title project={} uuid={} ref={}{atoms} : {}\n",
        crate::agent::protocol::escape_atom(session.project_id),
        crate::agent::protocol::escape_atom(session.conversation_uuid),
        crate::agent::protocol::escape_atom(session.conversation_ref),
        protocol_snippet(session.title, AGENT_SEARCH_TITLE_CHARS)
    ));
}

/// The `title` record of `group`, a session a flat output lists without
/// hits, naming its fields containing a term, and its recipe.
fn push_session_without_hits_lines(
    rendered: &mut String,
    group: &AgentConversationGroup,
    field_match: FieldMatch,
    context: HitContext,
) {
    push_title_line(
        rendered,
        TitledSession {
            project_id: &group.project_id,
            conversation_uuid: &group.conversation_uuid,
            conversation_ref: &group.conversation_ref,
            title: &group.title,
        },
        &matched_fields_atom(field_match),
    );
    push_session_without_hits_recipe(rendered, group, field_match, context);
}

/// ` matched-in=` naming the fields of `field_match` containing a term.
fn matched_fields_atom(field_match: FieldMatch) -> String {
    format!(
        " {MATCHED_FIELDS_ATOM}={}",
        field_match.fields.names().join(",")
    )
}

/// The `read` recipe of `group`, a session listed without hits, reading
/// its first message inside the window and the context after it, up to
/// the last message of that run inside the window.
fn push_session_without_hits_recipe(
    rendered: &mut String,
    group: &AgentConversationGroup,
    field_match: FieldMatch,
    context: HitContext,
) {
    let context_after = HitContext {
        before: 0,
        after: context.after,
    };
    rendered.push_str(&format!(
        "read ref={}:{}{}\n",
        crate::agent::protocol::escape_atom(&group.conversation_ref),
        field_match.first_message.recipe_range(context_after),
        field_match.render_options.recipe_atoms()
    ));
}

/// `rendered`, then `warning_records`, whole. When the budget left beside
/// them cannot hold every record of `rendered`, its last records are
/// omitted, the header `header` writes for a `cut=` and a `full=` counts
/// their lines and names the budget printing every record, and a `continue`
/// record names the remedy.
fn bound_agent_output(
    output: &AgentSearchOutput,
    rendered: String,
    header: impl Fn(&str, Option<usize>) -> String,
    warning_records: &[String],
) -> String {
    let with_warnings = |records: String| records + &warning_records.concat();
    let (Some(header_budget), Some(budget)) = (
        output.budget,
        budget_beside_warnings(output.budget, warning_records),
    ) else {
        return with_warnings(rendered);
    };
    let rendered_chars = rendered.chars().count();
    if rendered_chars <= budget {
        return with_warnings(rendered);
    }

    let full = smallest_budget_fitting(
        rendered_chars - decimal_digits(header_budget) + warning_chars(warning_records),
    );
    let lines = rendered.lines().collect::<Vec<_>>();
    let truncated_header = |over_budget_lines: usize| {
        header("tail", Some(full)) + &format!(" over-budget-lines={over_budget_lines}\n")
    };
    let mut records = Vec::new();
    let mut index = 1;
    while index < lines.len() {
        // A hit and its recipe are one record, as are a session listed
        // without hits and its recipe.
        let with_recipe = (lines[index].starts_with("hit ")
            || lines[index].starts_with("conversation "))
            && lines
                .get(index + 1)
                .is_some_and(|next| next.starts_with("read "));
        let end = if with_recipe { index + 2 } else { index + 1 };
        records.push(lines[index..end].join("\n") + "\n");
        index = end;
    }
    let recovery = if let Some(target) = &output.target {
        format!(
            "continue within ref={} action=narrow-query-or-increase-budget\n",
            crate::agent::protocol::escape_atom(&target.conversation_ref)
        )
    } else {
        "continue search action=narrow-scope-or-increase-budget\n".to_string()
    };
    while !records.is_empty() {
        let over_budget_lines = lines.len().saturating_sub(
            1 + records
                .iter()
                .map(|record| record.lines().count())
                .sum::<usize>(),
        );
        let candidate = truncated_header(over_budget_lines) + &records.concat() + &recovery;
        if candidate.chars().count() <= budget {
            return with_warnings(candidate);
        }
        records.pop();
        while records
            .last()
            .is_some_and(|record| record.starts_with("title "))
        {
            records.pop();
        }
    }
    let candidate = truncated_header(lines.len().saturating_sub(1)) + &recovery;
    if candidate.chars().count() <= budget {
        with_warnings(candidate)
    } else {
        cut_short(&candidate, budget)
    }
}

/// The `sessions` record, and a `continue search` record naming the offset
/// that searches the matching sessions left unsearched. Hybrid's offset pages
/// through its lexical matches, so its next page is a lexical search.
fn push_coverage_lines(rendered: &mut String, coverage: SessionCoverage, mode: SearchMode) {
    rendered.push_str(&format!(
        "sessions matched={} offset={} searched={} failed={}\n",
        coverage.matched, coverage.offset, coverage.searched, coverage.failed
    ));
    if let Some(next_offset) = coverage.next_offset() {
        let next_mode = match mode {
            SearchMode::Hybrid => SearchMode::Lexical,
            mode => mode,
        };
        rendered.push_str(&format!(
            "continue search offset={next_offset} mode={} action=rerun-with-offset\n",
            mode_atom(next_mode)
        ));
    }
}

fn output_hits(output: &AgentSearchOutput) -> Vec<&AgentOutputHit> {
    if output.protocol == AgentProtocolKind::Search && !output.flat && !output.groups.is_empty() {
        output
            .groups
            .iter()
            .flat_map(|group| group.hits.iter())
            .collect()
    } else {
        output.hits.iter().collect()
    }
}

fn score_breakdown_atoms(breakdown: Option<SemanticScoreBreakdown>) -> String {
    breakdown.map_or_else(String::new, |score| {
        format!(
            " similarity={:.6} word-match={:.6}",
            score.semantic, score.word_match
        )
    })
}

/// The `origin=` of a hit's line, and `terms=` when the line contains fewer
/// than every term.
fn line_atoms(line: LineFacts) -> String {
    let terms = if line.terms < line.term_count {
        format!(" terms={}/{}", line.terms, line.term_count)
    } else {
        String::new()
    };
    format!(" origin={}{terms}", line.origin.name())
}

/// The `hit` record and its `read` recipe covering `context`, its times in
/// `zone`, below a header whose `tz=` names `header_offset`. A hit without
/// addresses prints neither `hit=` nor the recipe: its session failed to
/// read.
fn push_hit_lines(
    rendered: &mut String,
    hit: &AgentOutputHit,
    context: HitContext,
    header_offset: FixedOffset,
    zone: Zone,
) {
    let reference = crate::agent::protocol::escape_atom(&hit.conversation_ref);
    let hit_atom = hit
        .addresses
        .map(|addresses| format!(" hit={}", addresses.hit))
        .unwrap_or_default();
    rendered.push_str(&format!(
        "hit project={} uuid={} ref={reference} anchors={} source={}{} score={:.6}{}{hit_atom}{} | {}\n",
        crate::agent::protocol::escape_atom(&hit.project_id),
        crate::agent::protocol::escape_atom(&hit.conversation_uuid),
        hit.anchors.join(","),
        output_source_atom(hit),
        hit.line.map(line_atoms).unwrap_or_default(),
        hit.score,
        score_breakdown_atoms(hit.semantic_score_breakdown),
        time_atoms(hit.times, header_offset, zone),
        protocol_snippet(&hit.preview, AGENT_SEARCH_HIT_CHARS)
    ));
    if let Some(addresses) = hit.addresses {
        rendered.push_str(&format!(
            "read ref={reference}:{}{hit_atom}{}\n",
            addresses.recipe_range(context),
            hit.render_options.recipe_atoms()
        ));
    }
}

/// The messages of `transcript` an `agent within` of `request` searches: at
/// its address, inside its window.
pub fn within_messages(request: &AgentWithinRequest, transcript: &AgentTranscript) -> Vec<usize> {
    transcript
        .messages
        .iter()
        .filter(|message| {
            request
                .address
                .as_ref()
                .is_none_or(|address| address.messages.contains(&message.ordinal))
                && request
                    .window
                    .contains_message(TimeSpan::of_message(message))
        })
        .map(|message| message.ordinal)
        .collect()
}

/// `agent within`'s hits of `request` in `transcript`, each lexical hit's
/// line from `lines`, the lines of [`within_messages`].
pub fn run_within_search_with_lines(
    request: &AgentWithinRequest,
    conversation: &Conversation,
    resolved: &ResolvedConversation,
    transcript: &AgentTranscript,
    lines: Option<&HitLines>,
    semantic_hits: &[SemanticHit],
) -> AgentSearchOutput {
    let mode = effective_agent_mode(
        &request.query,
        request.cli_mode,
        request.config_mode,
        request.tui_semantic_search,
    );
    let input = [AgentConversationInput {
        conversation,
        resolved: resolved.clone(),
        original_index: 0,
    }];
    let places = places_in_whole(transcript);
    let at_address = request
        .address
        .as_ref()
        .map(|address| address.transcript_at(transcript));
    let searched = TranscriptPlaces {
        transcript: at_address.as_ref().unwrap_or(transcript),
        places: &places,
        lines,
    };
    let semantic_hits: Cow<'_, [SemanticHit]> = match &request.address {
        Some(address) => semantic_hits
            .iter()
            .cloned()
            .filter_map(|hit| address.narrowed(hit))
            .collect(),
        None => Cow::Borrowed(semantic_hits),
    };
    let hits = match mode {
        SearchMode::Lexical | SearchMode::Exact => retrieval_hits(
            &request.query,
            request.top,
            conversation,
            resolved,
            searched,
            mode,
            request.window,
        ),
        SearchMode::Semantic => {
            semantic_output_hits(&semantic_hits, request.top, &input, request.window)
        }
        SearchMode::Hybrid => {
            let candidate_depth = modality_candidate_depth_for_hits(request.top);
            hybrid_hits(
                retrieval_hits(
                    &request.query,
                    candidate_depth,
                    conversation,
                    resolved,
                    searched,
                    SearchMode::Lexical,
                    request.window,
                ),
                semantic_output_hits(&semantic_hits, candidate_depth, &input, request.window),
                request.top,
            )
        }
    };

    let mut output = AgentSearchOutput {
        protocol: AgentProtocolKind::Within,
        target: None,
        query: request.query.clone(),
        mode,
        hits,
        groups: Vec::new(),
        flat: true,
        budget: request.budget,
        coverage: None,
    };
    // A call's address searches part of the calls' message; a hit there
    // names the whole message's anchor and times.
    attach_transcript_metadata(
        &mut output,
        resolved,
        TranscriptPlaces {
            transcript,
            ..searched
        },
    );
    let reference = resolved.reference.canonical();
    output.target = Some(AgentConversationMetadata {
        project_id: resolved.key.project_id(),
        conversation_uuid: resolved.reference.uuid(),
        conversation_ref: match request
            .address
            .as_ref()
            .and_then(|address| address.ref_suffix.as_deref())
        {
            Some(ref_suffix) => format!("{reference}:{ref_suffix}"),
            None => reference,
        },
        first_time: TimeSpan::of_messages(&transcript.messages),
        last: request.address.as_ref().and_then(|address| address.last),
    });
    output
}

/// A global search's reads of one ranked session, each given the session's
/// index in the conversations and its key.
pub struct SessionReader<Read, Bytes> {
    /// The session's hit messages, or its whole transcript; `None` when its
    /// session is no longer in the session cache.
    pub read: Read,
    /// About how many bytes `read` reads, for the read-ahead limit; `None`
    /// when unknown.
    pub bytes: Bytes,
}

/// [`run_global_lexical_search_reporting`] of `ranked_indices`, best first,
/// each scored 1 below the one before it, without a term in its title,
/// summary or project, reading each transcript whole.
#[cfg(test)]
pub fn run_global_lexical_search(
    request: &AgentSearchRequest,
    conversations: &[Conversation],
    keys: &[AgentConversationKey],
    ranked_indices: &[usize],
    load_transcript: impl Fn(&AgentConversationKey) -> Result<AgentTranscript> + Sync,
) -> Result<AgentSearchOutput> {
    let ranked = ranked_indices
        .iter()
        .zip((1..=ranked_indices.len()).rev())
        .map(|(&index, score)| RankedSession {
            index,
            score: score as f64,
            matched_fields: MatchedFields::default(),
        })
        .collect::<Vec<_>>();
    run_global_lexical_search_reporting(
        request,
        conversations,
        keys,
        &ranked,
        SessionReader {
            read: |_, key: &AgentConversationKey| {
                load_transcript(key).map(|transcript| Some(transcript.into()))
            },
            bytes: |_, key: &AgentConversationKey| key.transcript_bytes,
        },
        None,
    )
    .map(|run| run.output)
}

/// Searches the transcripts of the `ranked` sessions, from `request`'s
/// offset, in rank order until `request` has enough hits or the page of
/// sessions ends. Without a window, a session without hits is listed when
/// its title, summary or project contains a term, with a recipe reading its
/// first messages. With a window, a session without hits inside it does not
/// take a place on the page: the next-ranked session is searched in its
/// place. Grouped, the listed sessions keep their rank order and their
/// ranking score. `reads`, when collecting, records the time spent matching
/// the searched transcripts.
///
/// Transcripts are read and searched on several threads, each as soon as it
/// is read, but their hits are taken in rank order, so the stop rule and the
/// hits match a search of one session at a time.
pub fn run_global_lexical_search_reporting(
    request: &AgentSearchRequest,
    conversations: &[Conversation],
    keys: &[AgentConversationKey],
    ranked: &[RankedSession],
    reader: SessionReader<
        impl Fn(usize, &AgentConversationKey) -> Result<Option<SearchedTranscript>> + Sync,
        impl Fn(usize, &AgentConversationKey) -> Option<u64> + Sync,
    >,
    reads: Option<&SearchReads>,
) -> Result<LexicalSearchRun> {
    let SessionReader {
        read: read_session,
        bytes: read_bytes,
    } = reader;
    let mode = request.mode();
    let retrieval_mode = match mode {
        SearchMode::Exact => SearchMode::Exact,
        _ => SearchMode::Lexical,
    };
    let resolved_by_path = crate::agent::refs::resolved_conversations_for_keys(keys)
        .into_iter()
        .map(|resolved| (resolved.key.path.clone(), resolved))
        .collect::<HashMap<_, _>>();
    let places = shortlist_limit(request.top);
    let candidates = if request.window.is_active() {
        usize::MAX
    } else {
        places
    };
    let page = ranked
        .iter()
        .skip(request.session_offset)
        .take(candidates)
        .map(|&session| {
            let conversation = conversations.get(session.index)?;
            Some((
                session,
                conversation,
                resolved_by_path.get(&conversation.path)?,
            ))
        })
        .collect::<Vec<_>>();
    let hits_per_session = retrieval_hits_per_session(request);

    let mut hits = Vec::new();
    let mut listed = Vec::new();
    let mut groups_without_hits = Vec::new();
    let mut failed_reads = Vec::new();
    let mut no_longer_cached = Vec::new();
    let mut copies_read = HashMap::new();
    let mut retrieval_time = std::time::Duration::ZERO;
    let mut failed = 0;
    let mut places_taken = 0;
    let searched = scan_in_order(
        &page,
        sessions_still_wanted(request, 0, 0),
        |session| {
            session.map_or(Some(0), |(ranked, _, resolved)| {
                read_bytes(ranked.index, &resolved.key)
            })
        },
        |session| session.map(|(ranked, _, resolved)| read_session(ranked.index, &resolved.key)),
        |session, read| {
            let (Some((ranked, conversation, resolved)), Some(read)) = (*session, read) else {
                return SessionSearch::Unsearchable;
            };
            let searched = match read {
                Ok(Some(searched)) => searched,
                Ok(None) => return SessionSearch::NoLongerCached { resolved },
                Err(error) => return SessionSearch::Failed { resolved, error },
            };
            let (hits, retrieval_time) = time_retrieval(reads, || {
                retrieval_hits(
                    &request.query,
                    hits_per_session,
                    conversation,
                    resolved,
                    searched.with_places(),
                    retrieval_mode,
                    request.window,
                )
            });
            let group_without_hits = if hits.is_empty() {
                group_without_hits(
                    ranked,
                    conversation,
                    resolved,
                    &searched.places,
                    &request.window,
                )
                .map(Box::new)
            } else {
                None
            };
            SessionSearch::Searched {
                resolved,
                ranking_score: ranked.score,
                hits,
                group_without_hits,
                retrieval_time,
                copy_generation: searched.copy_generation,
            }
        },
        |session| {
            if session.takes_a_place(request.window) {
                places_taken += 1;
            }
            match session {
                SessionSearch::Unsearchable => failed += 1,
                SessionSearch::Failed { resolved, error } => {
                    failed += 1;
                    failed_reads.push((resolved.key.clone(), error));
                }
                SessionSearch::NoLongerCached { resolved } => {
                    failed += 1;
                    no_longer_cached.push(resolved.key.clone());
                }
                SessionSearch::Searched {
                    resolved,
                    ranking_score,
                    hits: session_hits,
                    group_without_hits,
                    retrieval_time: session_retrieval_time,
                    copy_generation,
                } => {
                    retrieval_time += session_retrieval_time;
                    if let Some(generation) = copy_generation {
                        copies_read.insert(resolved.reference.canonical(), generation);
                    }
                    if !session_hits.is_empty() || group_without_hits.is_some() {
                        listed.push(RankedConversation {
                            conversation_ref: resolved.reference.canonical(),
                            score: ranking_score,
                        });
                    }
                    hits.extend(session_hits);
                    groups_without_hits.extend(group_without_hits.map(|group| *group));
                }
            }
            if places_taken >= places {
                return ScanStep::Stop;
            }
            match sessions_still_wanted(request, hits.len(), listed.len()) {
                0 => ScanStep::Stop,
                more_wanted => ScanStep::Continue { more_wanted },
            }
        },
    );

    if let Some(reads) = reads {
        reads.add_retrieval_time(retrieval_time);
    }
    sort_output_hits(&mut hits);
    let FinalHits {
        hits,
        groups,
        flat_best_hits: fusion_hits,
    } = finalize_global_hits(
        hits,
        groups_without_hits.clone(),
        request,
        GroupOrder::Ranking(&listed),
        HitOrder::LineFirst,
    );

    Ok(LexicalSearchRun {
        output: AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: request.query.clone(),
            mode,
            hits,
            groups,
            flat: request.flat,
            budget: request.budget,
            coverage: Some(SessionCoverage {
                matched: ranked.len(),
                offset: request.session_offset,
                searched,
                failed,
            }),
        },
        failed_reads,
        no_longer_cached,
        copies_read,
        session_order: listed
            .into_iter()
            .map(|session| session.conversation_ref)
            .collect(),
        groups_without_hits,
        fusion_hits,
    })
}

/// The group listing `ranked`, a session without hits, when its title,
/// summary or project contains a term: at its ranking score, with a recipe
/// reading its first messages inside `window`: the session's own, else a
/// sub-agent's. `places` contains the session's own messages and the thread
/// of its first message inside `window`. `None` when none of the fields
/// contains a term or none of the placed messages is inside `window`.
fn group_without_hits(
    ranked: RankedSession,
    conversation: &Conversation,
    resolved: &ResolvedConversation,
    places: &HitPlaces,
    window: &TimeFilter,
) -> Option<AgentConversationGroup> {
    if ranked.matched_fields.is_empty() {
        return None;
    }
    let first_messages = places.first_message_addresses(|ordinal| {
        window.contains_message(conversation.message_times.span(ordinal))
    })?;
    Some(AgentConversationGroup {
        conversation_ref: resolved.reference.canonical(),
        project_id: resolved.key.project_id(),
        conversation_uuid: resolved.reference.uuid(),
        session: resolved.key.session_filename.clone(),
        title: title_for_conversation(conversation),
        score: ranked.score,
        total_hits: 0,
        hits: Vec::new(),
        field_match: Some(FieldMatch {
            fields: ranked.matched_fields,
            first_message: first_messages,
            render_options: AgentHitRenderOptions {
                subagents: first_messages.hit.thread != Thread::Parent,
                ..AgentHitRenderOptions::default()
            },
            flat_place: None,
        }),
    })
}

/// The fewest further sessions that could complete a search, given the hits
/// and the sessions listed so far, with hits or without: each session is
/// assumed to give as many hits as it may. 0 once the search has enough. A
/// session that gives fewer lets more start.
fn sessions_still_wanted(
    request: &AgentSearchRequest,
    hits: usize,
    listed_sessions: usize,
) -> usize {
    let for_hits = match request.retrieval_hits_per_conversation {
        Some(hits_per_session) => request
            .top
            .saturating_sub(hits)
            .div_ceil(hits_per_session.max(1)),
        None => usize::MAX,
    };
    let for_conversations = if request.flat {
        usize::MAX
    } else {
        request.top.saturating_sub(listed_sessions)
    };
    for_hits.min(for_conversations)
}

/// One ranked session's search, as a search thread hands it back.
enum SessionSearch<'a> {
    /// The ranked index names no conversation, or one without a key. Counted
    /// as failed.
    Unsearchable,
    Failed {
        resolved: &'a ResolvedConversation,
        error: AppError,
    },
    /// The session was no longer in the session cache when its transcript
    /// was read. Counted as failed.
    NoLongerCached { resolved: &'a ResolvedConversation },
    Searched {
        resolved: &'a ResolvedConversation,
        /// The session's score in the session ranking.
        ranking_score: f64,
        hits: Vec<AgentOutputHit>,
        /// The group listing the session without hits, as
        /// [`group_without_hits`] builds it.
        group_without_hits: Option<Box<AgentConversationGroup>>,
        retrieval_time: std::time::Duration,
        /// As [`SearchedTranscript::copy_generation`].
        copy_generation: Option<i64>,
    },
}

impl SessionSearch<'_> {
    /// False for a session searched without hits inside `window`, when it has
    /// bounds, and not listed for its title, summary or project; the
    /// next-ranked session is searched in its place.
    fn takes_a_place(&self, window: TimeFilter) -> bool {
        match self {
            Self::Searched {
                hits,
                group_without_hits,
                ..
            } => !window.is_active() || !hits.is_empty() || group_without_hits.is_some(),
            Self::Unsearchable | Self::Failed { .. } | Self::NoLongerCached { .. } => true,
        }
    }
}

pub fn run_global_semantic_search(
    request: &AgentSearchRequest,
    inputs: &[AgentConversationInput<'_>],
    semantic: &RankedHits,
) -> AgentSearchOutput {
    let mode = request.mode();
    let semantic_order = semantic_conversation_order(&semantic.conversations, inputs);
    let mut hits = semantic_output_hit_candidates(&semantic.chunks, inputs, request.window);
    sort_output_hits(&mut hits);
    deduplicate_hits_by_identity(&mut hits);
    apply_semantic_conversation_order(&mut hits, &semantic_order);
    let FinalHits { hits, groups, .. } = finalize_global_hits(
        hits,
        Vec::new(),
        request,
        GroupOrder::FirstHitScore,
        HitOrder::Score,
    );
    AgentSearchOutput {
        protocol: AgentProtocolKind::Search,
        target: None,
        query: request.query.clone(),
        mode,
        hits,
        groups,
        flat: request.flat,
        budget: request.budget,
        coverage: None,
    }
}

/// Fuses `lexical_hits`, whose listed sessions rank in `lexical_order`, with
/// the semantic hits of `inputs`. A session of `lexical_groups_without_hits`
/// takes the lexical rank of the next session with a lexical hit; without a
/// semantic hit, it is listed without hits. The output reports
/// `lexical_coverage`, the lexical half's.
pub fn run_global_hybrid_search(
    request: &AgentSearchRequest,
    lexical_hits: Vec<AgentOutputHit>,
    lexical_coverage: Option<SessionCoverage>,
    lexical_order: &[String],
    lexical_groups_without_hits: &[AgentConversationGroup],
    semantic: &RankedHits,
    inputs: &[AgentConversationInput<'_>],
) -> AgentSearchOutput {
    let candidate_depth = modality_candidate_depth(request);
    let semantic_order = semantic_conversation_order(&semantic.conversations, inputs);
    let semantic_conversations = semantic_order
        .iter()
        .take(candidate_depth)
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    let mut semantic_hits =
        semantic_output_hit_candidates(&semantic.chunks, inputs, request.window);
    semantic_hits.retain(|hit| semantic_conversations.contains(&hit.conversation_ref));
    sort_output_hits(&mut semantic_hits);
    deduplicate_hits_by_identity(&mut semantic_hits);
    let ranks_without_hits =
        lexical_ranks_without_hits(lexical_groups_without_hits, lexical_order, &lexical_hits);
    let hits = hybrid_hits_with_orders(
        lexical_hits,
        lexical_order,
        &ranks_without_hits,
        semantic_hits,
        &semantic_order,
    );
    let fused_sessions = hits
        .iter()
        .map(|hit| hit.conversation_ref.as_str())
        .collect::<std::collections::HashSet<_>>();
    let groups_without_fused_hits = lexical_groups_without_hits
        .iter()
        .filter(|group| !fused_sessions.contains(group.conversation_ref.as_str()))
        .map(|group| AgentConversationGroup {
            score: rrf_score(
                ranks_without_hits.get(&group.conversation_ref).copied(),
                None,
            ),
            ..group.clone()
        })
        .collect();
    let FinalHits { hits, groups, .. } = finalize_global_hits(
        hits,
        groups_without_fused_hits,
        request,
        GroupOrder::FirstHitScore,
        HitOrder::Score,
    );
    AgentSearchOutput {
        protocol: AgentProtocolKind::Search,
        target: None,
        query: request.query.clone(),
        mode: SearchMode::Hybrid,
        hits,
        groups,
        flat: request.flat,
        budget: request.budget,
        coverage: lexical_coverage,
    }
}

/// The indices of `conversations` a search in `scope` covers: every one, or
/// for a local search, those each agent's own rule places in `workspace`.
pub fn scoped_conversation_inputs(
    conversations: &[Conversation],
    scope: AgentSearchScope,
    workspace: Option<&crate::history::Workspace>,
) -> Result<Vec<usize>> {
    if scope != AgentSearchScope::Local {
        return Ok((0..conversations.len()).collect());
    }
    let Some(workspace) = workspace else {
        return Err(AppError::ConfigError(
            "a local agent command requires a current project".to_string(),
        ));
    };
    Ok(conversations
        .iter()
        .enumerate()
        .filter(|(_, conversation)| workspace.contains(conversation))
        .map(|(index, _)| index)
        .collect())
}

pub fn shortlist_limit(top: usize) -> usize {
    top.saturating_mul(SHORTLIST_FACTOR)
        .clamp(SHORTLIST_MIN, SHORTLIST_MAX)
}

/// The lexical half of a hybrid search: flat and deep, so fusion has enough
/// candidates to rank.
pub fn hybrid_lexical_request(request: &AgentSearchRequest) -> AgentSearchRequest {
    AgentSearchRequest {
        top: modality_candidate_depth(request),
        cli_mode: Some(SearchMode::Lexical),
        flat: true,
        retrieval_hits_per_conversation: Some(
            request.hits_per_conversation.saturating_mul(4).max(1),
        ),
        ..request.clone()
    }
}

pub fn modality_candidate_depth(request: &AgentSearchRequest) -> usize {
    let requested_hits = if request.flat {
        request.top
    } else {
        request
            .top
            .saturating_mul(request.hits_per_conversation.max(1))
    };
    modality_candidate_depth_for_hits(requested_hits)
}

fn modality_candidate_depth_for_hits(requested_hits: usize) -> usize {
    requested_hits
        .saturating_mul(MODALITY_CANDIDATE_FACTOR)
        .clamp(MODALITY_CANDIDATE_MIN, MODALITY_CANDIDATE_MAX)
}

/// The most hits a lexical search of `request` retrieves from one session.
pub fn retrieval_hits_per_session(request: &AgentSearchRequest) -> usize {
    request
        .retrieval_hits_per_conversation
        .unwrap_or_else(|| lexical_per_conversation_candidate_depth(request))
}

fn lexical_per_conversation_candidate_depth(request: &AgentSearchRequest) -> usize {
    if request.flat {
        request.top
    } else {
        request.hits_per_conversation.saturating_mul(4)
    }
    .max(1)
}

fn retrieval_hits(
    query: &str,
    limit: usize,
    conversation: &Conversation,
    resolved: &ResolvedConversation,
    searched: TranscriptPlaces<'_>,
    mode: SearchMode,
    window: TimeFilter,
) -> Vec<AgentOutputHit> {
    let search_query = if mode == SearchMode::Exact {
        exact_phrase_query(query)
    } else {
        query.to_string()
    };
    retrieve_agent_hits_for_target(
        AgentTranscriptSearchTarget {
            lines: searched.lines,
            ..AgentTranscriptSearchTarget::whole(
                searched.transcript,
                Some(&resolved.reference.canonical()),
                Some(conversation.timestamp),
            )
        },
        &search_query,
        AgentRetrievalOptions {
            limit,
            window,
            ..AgentRetrievalOptions::default()
        },
    )
    .into_iter()
    .map(|hit| retrieval_output_hit(hit, conversation, resolved, searched, mode))
    .collect()
}

fn retrieval_output_hit(
    hit: RetrievalHit,
    conversation: &Conversation,
    resolved: &ResolvedConversation,
    searched: TranscriptPlaces<'_>,
    mode: SearchMode,
) -> AgentOutputHit {
    let metadata = HitMetadata::of(searched, resolved, hit.hit_range);
    let mut render_options = hit.render_options;
    render_options.merge(metadata.flags);
    AgentOutputHit {
        conversation_ref: resolved.reference.canonical(),
        project_id: resolved.key.project_id(),
        conversation_uuid: resolved.reference.uuid(),
        session: resolved.key.session_filename.clone(),
        anchors: metadata.anchors,
        title: title_for_conversation(conversation),
        score: hit.score,
        evidence_score: hit.score,
        semantic_score_breakdown: None,
        source: if mode == SearchMode::Exact {
            AgentHitKind::Exact
        } else {
            AgentHitKind::Lexical
        },
        evidence_source: hit.source,
        render_options,
        preview: hit.preview,
        hit_range: hit.hit_range,
        times: metadata.times,
        addresses: metadata.addresses,
        line: hit.line,
    }
}

/// The anchors, times and addresses a hit shows for the messages in its
/// range, and the flags its `read` recipe needs to show them.
struct HitMetadata {
    anchors: Vec<String>,
    times: Option<TimeSpan>,
    flags: AgentHitRenderOptions,
    addresses: Option<HitAddresses>,
}

impl HitMetadata {
    fn of(
        searched: TranscriptPlaces<'_>,
        resolved: &ResolvedConversation,
        hit: MessageRange,
    ) -> Self {
        let TranscriptPlaces {
            transcript, places, ..
        } = searched;
        let messages: Vec<&AgentMessage> = transcript
            .messages
            .iter()
            .filter(|message| hit.start <= message.ordinal && message.ordinal <= hit.end)
            .collect();
        let mut flags = AgentHitRenderOptions::default();
        for message in &messages {
            flags.merge(flags_showing(message));
        }
        Self {
            anchors: messages
                .iter()
                .map(|message| transcript.message_anchor(resolved, message))
                .collect(),
            times: TimeSpan::of_messages(messages),
            flags,
            addresses: places.hit_addresses(hit),
        }
    }
}

fn semantic_output_hits(
    hits: &[SemanticHit],
    limit: usize,
    inputs: &[AgentConversationInput<'_>],
    window: TimeFilter,
) -> Vec<AgentOutputHit> {
    let mut output = semantic_output_hit_candidates(hits, inputs, window);
    sort_output_hits(&mut output);
    deduplicate_hits_by_identity(&mut output);
    output.truncate(limit);
    output
}

/// A hit for each of `hits` with a message inside `window`, its range
/// narrowed to its first and last such message. A passage can hold messages
/// on both sides of a bound.
fn semantic_output_hit_candidates(
    hits: &[SemanticHit],
    inputs: &[AgentConversationInput<'_>],
    window: TimeFilter,
) -> Vec<AgentOutputHit> {
    hits.iter()
        .filter_map(|hit| {
            let input = inputs
                .iter()
                .find(|input| input.original_index == hit.conversation_index)?;
            let hit_range = input
                .conversation
                .message_times
                .narrowed_to(hit.message_range, &window)?;
            Some(AgentOutputHit {
                conversation_ref: input.resolved.reference.canonical(),
                project_id: input.resolved.key.project_id(),
                conversation_uuid: input.resolved.reference.uuid(),
                session: input.resolved.key.session_filename.clone(),
                anchors: Vec::new(),
                title: title_for_conversation(input.conversation),
                score: semantic_score(hit.score_breakdown),
                evidence_score: semantic_score(hit.score_breakdown),
                semantic_score_breakdown: Some(hit.score_breakdown),
                source: AgentHitKind::Semantic,
                evidence_source: AgentHitSource::Dialogue,
                render_options: AgentHitRenderOptions::default(),
                preview: format_evidence_preview(&hit.snippet),
                hit_range,
                times: None,
                addresses: None,
                line: None,
            })
        })
        .collect()
}

fn semantic_conversation_order(
    hits: &[SemanticHit],
    inputs: &[AgentConversationInput<'_>],
) -> Vec<String> {
    let input_refs = inputs
        .iter()
        .map(|input| (input.original_index, input.resolved.reference.canonical()))
        .collect::<HashMap<_, _>>();
    let mut seen = std::collections::HashSet::new();
    hits.iter()
        .filter_map(|hit| input_refs.get(&hit.conversation_index))
        .filter(|reference| seen.insert((*reference).clone()))
        .cloned()
        .collect()
}

fn apply_semantic_conversation_order(hits: &mut [AgentOutputHit], order: &[String]) {
    let ranks = order
        .iter()
        .enumerate()
        .map(|(index, reference)| (reference.as_str(), index + 1))
        .collect::<HashMap<_, _>>();
    for hit in hits {
        if let Some(rank) = ranks.get(hit.conversation_ref.as_str()) {
            hit.score = rrf_score(None, Some(*rank));
        }
    }
}

/// The order of a grouped search's conversations.
#[derive(Clone, Copy)]
enum GroupOrder<'a> {
    /// By score, highest first: a conversation with hits by its first hit's,
    /// one without hits by the score its group carries.
    FirstHitScore,
    /// The session ranking's order, each conversation scored as it ranks.
    Ranking(&'a [RankedConversation]),
}

/// The hits and groups a request prints.
struct FinalHits {
    hits: Vec<AgentOutputHit>,
    /// Grouped, every listed session; flat, the sessions listed without
    /// hits.
    groups: Vec<AgentConversationGroup>,
    /// A flat output's hits before the sessions listed without hits took
    /// places among them; `None` grouped.
    flat_best_hits: Option<Vec<AgentOutputHit>>,
}

/// The hits of `hits` a request prints, and the groups it prints: grouped,
/// the groups of `hits` and `groups_without_hits` in `order`; flat, those of
/// `groups_without_hits` [`list_flat`] places.
fn finalize_global_hits(
    hits: Vec<AgentOutputHit>,
    groups_without_hits: Vec<AgentConversationGroup>,
    request: &AgentSearchRequest,
    order: GroupOrder<'_>,
    hit_order: HitOrder,
) -> FinalHits {
    if request.flat {
        let ranks = session_ranks(&hits, &groups_without_hits, order);
        let best = best_hits(hits, request.top, hit_order, &ranks);
        let (hits, groups) = list_flat(best.clone(), groups_without_hits, &ranks, request.top);
        return FinalHits {
            hits,
            groups,
            flat_best_hits: Some(best),
        };
    }

    let groups = build_conversation_groups(
        hits,
        groups_without_hits,
        GroupLimits {
            top: request.top,
            hits_per_conversation: request.hits_per_conversation,
            all_hits: request.all_hits,
            hit_order,
        },
        order,
    );
    let output_hits = flatten_groups(&groups, request.top);
    FinalHits {
        hits: output_hits,
        groups,
        flat_best_hits: None,
    }
}

/// The rank of each session of `hits` and `groups_without_hits` in `order`,
/// by conversation reference, 0 first.
fn session_ranks(
    hits: &[AgentOutputHit],
    groups_without_hits: &[AgentConversationGroup],
    order: GroupOrder<'_>,
) -> HashMap<String, usize> {
    let refs = match order {
        GroupOrder::Ranking(ranked) => ranked
            .iter()
            .map(|session| session.conversation_ref.clone())
            .collect::<Vec<_>>(),
        GroupOrder::FirstHitScore => build_conversation_groups(
            hits.to_vec(),
            groups_without_hits.to_vec(),
            GroupLimits {
                top: usize::MAX,
                hits_per_conversation: 1,
                all_hits: false,
                hit_order: HitOrder::Score,
            },
            order,
        )
        .into_iter()
        .map(|group| group.conversation_ref)
        .collect(),
    };
    refs.into_iter()
        .enumerate()
        .map(|(rank, reference)| (reference, rank))
        .collect()
}

/// The `top` best of `hits` under `order`, a duplicate merged into the hit it
/// repeats, two sessions' tied hits in the order of their `ranks`: a flat
/// output's hits.
fn best_hits(
    mut hits: Vec<AgentOutputHit>,
    top: usize,
    order: HitOrder,
    ranks: &HashMap<String, usize>,
) -> Vec<AgentOutputHit> {
    sort_output_hits_breaking_session_ties(&mut hits, order, |a, b| {
        ranks[&a.conversation_ref].cmp(&ranks[&b.conversation_ref])
    });
    deduplicate_hits_by_identity(&mut hits);
    hits.truncate(top);
    hits
}

/// A flat output's hits and sessions listed without hits, `top` of them
/// together, from `hits`, best first, and `groups_without_hits`, the
/// sessions in the order of their `ranks`. A session listed without hits
/// takes the place before the first hit of a session ranked below it, or
/// the last place when none has a hit, and counts as one of the `top`
/// places.
fn list_flat(
    mut hits: Vec<AgentOutputHit>,
    mut groups_without_hits: Vec<AgentConversationGroup>,
    ranks: &HashMap<String, usize>,
    top: usize,
) -> (Vec<AgentOutputHit>, Vec<AgentConversationGroup>) {
    groups_without_hits.sort_by_key(|group| ranks[&group.conversation_ref]);
    let hit_ranks = hits
        .iter()
        .map(|hit| ranks[&hit.conversation_ref])
        .collect::<Vec<_>>();
    let hit_count = hits.len();
    // Places don't decrease in rank order; the loop below lists each session
    // when `kept_hits` reaches its place.
    let mut placed = groups_without_hits
        .into_iter()
        .map(|group| {
            let rank = ranks[&group.conversation_ref];
            let place = hit_ranks
                .iter()
                .position(|&hit_rank| hit_rank > rank)
                .unwrap_or(hit_count);
            (place, group)
        })
        .peekable();
    let mut listed = Vec::new();
    let mut kept_hits = 0;
    while listed.len() + kept_hits < top {
        if let Some((place, mut group)) = placed.next_if(|(place, _)| *place == kept_hits) {
            if let Some(field_match) = &mut group.field_match {
                field_match.flat_place = Some(place);
            }
            listed.push(group);
        } else if kept_hits < hit_count {
            kept_hits += 1;
        } else {
            break;
        }
    }
    hits.truncate(kept_hits);
    debug_assert!(
        listed
            .iter()
            .map(|group| group
                .field_match
                .and_then(|field_match| field_match.flat_place))
            .try_fold(0, |previous, place| place
                .filter(|&place| previous <= place && place <= kept_hits))
            .is_some(),
        "every session listed without hits has a place, the places don't decrease, \
         and none is past the hits"
    );
    (hits, listed)
}

fn deduplicate_hits_by_identity(hits: &mut Vec<AgentOutputHit>) {
    let mut unique = Vec::<AgentOutputHit>::with_capacity(hits.len());
    for hit in hits.drain(..) {
        if let Some(existing) = unique
            .iter_mut()
            .find(|existing| same_evidence_identity(existing, &hit))
        {
            merge_duplicate_hit(existing, &hit);
        } else {
            unique.push(hit);
        }
    }
    *hits = unique;
}

/// The hits a grouped search keeps, and their order in each group.
#[derive(Clone, Copy)]
struct GroupLimits {
    top: usize,
    hits_per_conversation: usize,
    all_hits: bool,
    hit_order: HitOrder,
}

fn build_conversation_groups(
    hits: Vec<AgentOutputHit>,
    groups_without_hits: Vec<AgentConversationGroup>,
    limits: GroupLimits,
    order: GroupOrder<'_>,
) -> Vec<AgentConversationGroup> {
    let mut by_ref = Vec::<AgentConversationGroup>::new();
    for hit in hits {
        if let Some(group) = by_ref
            .iter_mut()
            .find(|group| group.conversation_ref == hit.conversation_ref)
        {
            group.total_hits += 1;
            push_group_hit(group, hit, limits);
        } else {
            let mut group = AgentConversationGroup {
                conversation_ref: hit.conversation_ref.clone(),
                project_id: hit.project_id.clone(),
                conversation_uuid: hit.conversation_uuid.clone(),
                session: hit.session.clone(),
                title: hit.title.clone(),
                score: hit.score,
                total_hits: 1,
                hits: Vec::new(),
                field_match: None,
            };
            push_group_hit(&mut group, hit, limits);
            by_ref.push(group);
        }
    }
    for group in &mut by_ref {
        sort_group_hits(&mut group.hits, limits.hit_order);
        group.hits.truncate(limits.hits_per_conversation);
        group.score = group
            .hits
            .first()
            .map(|hit| hit.score)
            .unwrap_or(group.score);
    }
    by_ref.retain(|group| !group.hits.is_empty());
    by_ref.extend(groups_without_hits);
    let mut ordered = match order {
        GroupOrder::FirstHitScore => {
            // Sessions without hits at one score keep their rank order, and
            // precede the sessions with hits at that score: hybrid search
            // scores one at the lexical rank of the next session with a hit.
            by_ref.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| match (&a.field_match, &b.field_match) {
                        (Some(_), Some(_)) => Ordering::Equal,
                        (Some(_), None) => Ordering::Less,
                        (None, Some(_)) => Ordering::Greater,
                        (None, None) => a.conversation_ref.cmp(&b.conversation_ref),
                    })
            });
            by_ref
        }
        GroupOrder::Ranking(ranked) => {
            let mut groups = by_ref
                .into_iter()
                .map(|group| (group.conversation_ref.clone(), group))
                .collect::<HashMap<_, _>>();
            ranked
                .iter()
                .filter_map(|session| {
                    let mut group = groups.remove(&session.conversation_ref)?;
                    group.score = session.score;
                    Some(group)
                })
                .collect()
        }
    };
    ordered.truncate(limits.top);
    ordered
}

fn push_group_hit(group: &mut AgentConversationGroup, hit: AgentOutputHit, limits: GroupLimits) {
    if !limits.all_hits
        && let Some(existing) = group
            .hits
            .iter_mut()
            .find(|existing| same_evidence_identity(existing, &hit))
    {
        merge_duplicate_hit(existing, &hit);
        return;
    }
    group.hits.push(hit);
    sort_group_hits(&mut group.hits, limits.hit_order);
    group.hits.truncate(limits.hits_per_conversation);
}

fn same_evidence_identity(existing: &AgentOutputHit, candidate: &AgentOutputHit) -> bool {
    existing.conversation_ref == candidate.conversation_ref
        && existing.hit_range == candidate.hit_range
        && existing.evidence_source == candidate.evidence_source
}

/// Keep the whole breakdown of the contributing chunk the semantic ranker
/// scores highest.
fn merge_score_breakdown(
    existing: &mut Option<SemanticScoreBreakdown>,
    candidate: Option<SemanticScoreBreakdown>,
) {
    let Some(candidate) = candidate else {
        return;
    };
    if existing.is_none_or(|current| {
        candidate
            .hybrid
            .total_cmp(&current.hybrid)
            .then_with(|| candidate.semantic.total_cmp(&current.semantic))
            .then_with(|| candidate.word_match.total_cmp(&current.word_match))
            .is_gt()
    }) {
        *existing = Some(candidate);
    }
}

fn merge_duplicate_hit(existing: &mut AgentOutputHit, candidate: &AgentOutputHit) {
    existing.render_options.merge(candidate.render_options);
    existing.addresses = existing.addresses.or(candidate.addresses);
    existing.score = existing.score.max(candidate.score);
    existing.evidence_score = existing.evidence_score.max(candidate.evidence_score);
    merge_score_breakdown(
        &mut existing.semantic_score_breakdown,
        candidate.semantic_score_breakdown,
    );
}

/// The order of a session's hits in a grouped search, and of every hit in a
/// flat search.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HitOrder {
    /// By line ([`LineFacts::order_of`]), then by score: a lexical or exact
    /// search's hits. Across sessions, by score bucket ([`score_bucket`]),
    /// then by the line's origin.
    LineFirst,
    /// By score: a semantic or hybrid search's hits. Across sessions, by
    /// score, then by the session's rank, then by the line's origin: each
    /// session's hits print together.
    Score,
}

fn sort_group_hits(hits: &mut [AgentOutputHit], order: HitOrder) {
    let line_order = |hit: &AgentOutputHit| match order {
        HitOrder::LineFirst => LineFacts::order_of(hit.line),
        HitOrder::Score => LineFacts::order_of(None),
    };
    hits.sort_by(|a, b| {
        line_order(a)
            .cmp(&line_order(b))
            .then_with(|| score_bucket(b.score).cmp(&score_bucket(a.score)))
            .then_with(|| {
                evidence_source_rank(a.evidence_source)
                    .cmp(&evidence_source_rank(b.evidence_source))
            })
            .then_with(|| {
                b.evidence_score
                    .partial_cmp(&a.evidence_score)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal))
            .then_with(|| a.hit_range.start.cmp(&b.hit_range.start))
            .then_with(|| source_rank(a.source).cmp(&source_rank(b.source)))
    });
}

fn score_bucket(score: f64) -> i64 {
    (score * 10.0).floor() as i64
}

fn evidence_source_rank(source: AgentHitSource) -> u8 {
    match source {
        AgentHitSource::Dialogue => 0,
        AgentHitSource::Tool => 1,
        AgentHitSource::Thinking => 2,
    }
}

fn flatten_groups(groups: &[AgentConversationGroup], limit: usize) -> Vec<AgentOutputHit> {
    let mut hits = groups
        .iter()
        .flat_map(|group| group.hits.iter().cloned())
        .collect::<Vec<_>>();
    sort_output_hits(&mut hits);
    hits.truncate(limit);
    hits
}

fn hybrid_hits(
    lexical_hits: Vec<AgentOutputHit>,
    semantic_hits: Vec<AgentOutputHit>,
    limit: usize,
) -> Vec<AgentOutputHit> {
    let order_of = |hits: &[AgentOutputHit]| {
        hits.iter()
            .map(|hit| hit.conversation_ref.clone())
            .collect::<Vec<_>>()
    };
    let lexical_order = order_of(&lexical_hits);
    let semantic_order = order_of(&semantic_hits);
    let mut hits = hybrid_hits_with_orders(
        lexical_hits,
        &lexical_order,
        &HashMap::new(),
        semantic_hits,
        &semantic_order,
    );
    hits.truncate(limit);
    hits
}

/// `lexical_hits` and `semantic_hits` fused by their conversations' places
/// in `lexical_order` and `semantic_order`. A conversation's lexical rank is
/// its place among those of `lexical_order` with hits in `lexical_hits`, or
/// for one listed without lexical hits, its rank in
/// `lexical_ranks_without_hits`.
fn hybrid_hits_with_orders(
    lexical_hits: Vec<AgentOutputHit>,
    lexical_order: &[String],
    lexical_ranks_without_hits: &HashMap<String, usize>,
    semantic_hits: Vec<AgentOutputHit>,
    semantic_order: &[String],
) -> Vec<AgentOutputHit> {
    let mut conversation_ranks = std::collections::HashMap::<String, ConversationRanks>::new();
    let with_lexical_hits = lexical_hits
        .iter()
        .map(|hit| hit.conversation_ref.as_str())
        .collect::<std::collections::HashSet<_>>();
    let mut seen = std::collections::HashSet::new();
    for reference in lexical_order
        .iter()
        .filter(|reference| with_lexical_hits.contains(reference.as_str()))
    {
        if seen.insert(reference.clone()) {
            let rank = seen.len();
            conversation_ranks
                .entry(reference.clone())
                .or_default()
                .lexical = Some(rank);
        }
    }
    for (reference, &rank) in lexical_ranks_without_hits {
        conversation_ranks
            .entry(reference.clone())
            .or_default()
            .lexical = Some(rank);
    }
    seen.clear();
    for reference in semantic_order {
        if seen.insert(reference.clone()) {
            let rank = seen.len();
            conversation_ranks
                .entry(reference.clone())
                .or_default()
                .semantic = Some(rank);
        }
    }

    let mut ranked = Vec::<RankedHit>::new();
    for (rank, hit) in lexical_hits.into_iter().enumerate() {
        ranked.push(RankedHit {
            exact: hit.source == AgentHitKind::Exact,
            hit,
            lexical_rank: Some(rank + 1),
            semantic_rank: None,
        });
    }
    for (rank, hit) in semantic_hits.into_iter().enumerate() {
        if let Some(existing) = ranked.iter_mut().find(|existing| {
            existing.hit.conversation_ref == hit.conversation_ref
                && existing.hit.hit_range == hit.hit_range
        }) {
            existing.semantic_rank = Some(rank + 1);
            existing.hit.source = AgentHitKind::Hybrid;
            merge_score_breakdown(
                &mut existing.hit.semantic_score_breakdown,
                hit.semantic_score_breakdown,
            );
            existing.hit.render_options.merge(hit.render_options);
        } else {
            ranked.push(RankedHit {
                hit,
                lexical_rank: None,
                semantic_rank: Some(rank + 1),
                exact: false,
            });
        }
    }
    for ranked_hit in &mut ranked {
        let ranks = conversation_ranks
            .get(&ranked_hit.hit.conversation_ref)
            .copied()
            .unwrap_or_default();
        ranked_hit.hit.score = rrf_score(ranks.lexical, ranks.semantic);
    }
    ranked.sort_by(|a, b| {
        b.hit
            .score
            .partial_cmp(&a.hit.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| source_priority(a).cmp(&source_priority(b)))
            .then_with(|| {
                b.hit
                    .evidence_score
                    .partial_cmp(&a.hit.evidence_score)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| a.hit.conversation_ref.cmp(&b.hit.conversation_ref))
            .then_with(|| a.hit.hit_range.start.cmp(&b.hit.hit_range.start))
    });
    ranked.into_iter().map(|ranked| ranked.hit).collect()
}

/// The lexical rank of each session of `groups_without_hits`, sessions of
/// `lexical_order` listed without hits, by conversation reference: the rank
/// of the next session with a hit in `lexical_hits`. The sessions with hits
/// keep their lexical ranks.
fn lexical_ranks_without_hits(
    groups_without_hits: &[AgentConversationGroup],
    lexical_order: &[String],
    lexical_hits: &[AgentOutputHit],
) -> HashMap<String, usize> {
    let with_hits = lexical_hits
        .iter()
        .map(|hit| hit.conversation_ref.as_str())
        .collect::<std::collections::HashSet<_>>();
    groups_without_hits
        .iter()
        .map(|group| {
            let ranked_before = lexical_order
                .iter()
                .take_while(|reference| **reference != group.conversation_ref)
                .filter(|reference| with_hits.contains(reference.as_str()))
                .count();
            (group.conversation_ref.clone(), ranked_before + 1)
        })
        .collect()
}

#[derive(Clone, Copy, Default)]
struct ConversationRanks {
    lexical: Option<usize>,
    semantic: Option<usize>,
}

fn source_priority(hit: &RankedHit) -> u8 {
    if hit.exact {
        0
    } else if hit.lexical_rank.is_some() {
        1
    } else {
        2
    }
}

fn rrf_score(lexical_rank: Option<usize>, semantic_rank: Option<usize>) -> f64 {
    lexical_rank.map_or(0.0, |rank| 1.0 / (RRF_K + rank as f64))
        + semantic_rank.map_or(0.0, |rank| 1.0 / (RRF_K + rank as f64))
}

fn semantic_score(score: SemanticScoreBreakdown) -> f64 {
    score.hybrid as f64
}

/// The rank a hit's line's origin gives it among hits of one score bucket
/// ([`HitOrder::LineFirst`]), or among one session's hits of one score
/// ([`HitOrder::Score`]). A hit without a line, such as a semantic passage of
/// prompts and replies, ranks as `said`, and among such hits dialogue
/// precedes tools, then thinking.
fn origin_rank(hit: &AgentOutputHit) -> (usize, u8) {
    match hit.line {
        Some(line) => (line.origin.index(), 0),
        None => (
            SearchOrigin::Said.index(),
            evidence_source_rank(hit.evidence_source),
        ),
    }
}

fn sort_output_hits(hits: &mut [AgentOutputHit]) {
    sort_output_hits_breaking_session_ties(hits, HitOrder::LineFirst, |a, b| {
        a.conversation_ref.cmp(&b.conversation_ref)
    });
}

/// `hits` in output order under `order`. `session_order` orders the hits of
/// two sessions: after their score under [`HitOrder::Score`], otherwise when
/// they tie on every other key.
fn sort_output_hits_breaking_session_ties(
    hits: &mut [AgentOutputHit],
    order: HitOrder,
    session_order: impl Fn(&AgentOutputHit, &AgentOutputHit) -> Ordering,
) {
    let by_score = |a: &AgentOutputHit, b: &AgentOutputHit| {
        b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal)
    };
    let by_origin_and_tie_breaks = |a: &AgentOutputHit, b: &AgentOutputHit| {
        origin_rank(a)
            .cmp(&origin_rank(b))
            .then_with(|| by_score(a, b))
            .then_with(|| {
                b.evidence_score
                    .partial_cmp(&a.evidence_score)
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| source_rank(a.source).cmp(&source_rank(b.source)))
            .then_with(|| session_order(a, b))
            .then_with(|| a.hit_range.start.cmp(&b.hit_range.start))
    };
    hits.sort_by(|a, b| match order {
        HitOrder::LineFirst => score_bucket(b.score)
            .cmp(&score_bucket(a.score))
            .then_with(|| by_origin_and_tie_breaks(a, b)),
        HitOrder::Score => by_score(a, b)
            .then_with(|| session_order(a, b))
            .then_with(|| by_origin_and_tie_breaks(a, b)),
    });
}

fn source_rank(source: AgentHitKind) -> u8 {
    match source {
        AgentHitKind::Exact => 0,
        AgentHitKind::Lexical => 1,
        AgentHitKind::Hybrid => 2,
        AgentHitKind::Semantic => 3,
    }
}

/// The phrase exact mode matches: the whole query as one quoted phrase,
/// unless it is already quoted.
pub fn exact_phrase_query(query: &str) -> String {
    if ParsedQuery::parse(query).is_quoted_only() {
        query.to_string()
    } else {
        format!("\"{}\"", query.replace('"', ""))
    }
}

fn mode_atom(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Lexical => "lexical",
        SearchMode::Semantic => "semantic",
        SearchMode::Exact => "exact",
        SearchMode::Hybrid => "hybrid",
    }
}

fn output_source_atom(hit: &AgentOutputHit) -> &'static str {
    match hit.evidence_source {
        AgentHitSource::Dialogue => hit_source_atom(hit.source),
        AgentHitSource::Tool => "tool",
        AgentHitSource::Thinking => "thinking",
    }
}

fn hit_source_atom(source: AgentHitKind) -> &'static str {
    match source {
        AgentHitKind::Exact => "exact",
        AgentHitKind::Lexical => "lexical",
        AgentHitKind::Semantic => "semantic",
        AgentHitKind::Hybrid => "hybrid",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// `agent within`'s hits of `request` in `transcript`, without lines.
    pub(crate) fn run_within_search(
        request: &AgentWithinRequest,
        conversation: &Conversation,
        resolved: &ResolvedConversation,
        transcript: &AgentTranscript,
        semantic_hits: &[SemanticHit],
    ) -> AgentSearchOutput {
        run_within_search_with_lines(
            request,
            conversation,
            resolved,
            transcript,
            None,
            semantic_hits,
        )
    }
    use crate::agent::refs::{AgentConversationKey, Thread, ThreadRange};
    use crate::agent::test_support::{
        assert_each_budget_cuts_short_or_ends_with_warnings, cuts_checking_full, text_message,
        text_message_at, warnings_of_two_kinds, written_at,
    };
    use crate::agent::transcript::{AgentMessage, AgentMessageRole, AgentTranscript};
    use crate::semantic::rank::PreparedChunk;
    use crate::semantic::types::{
        ChunkHits, EmbeddedChunk, SemanticChunkIdentity, SemanticExplanation, SemanticQuality,
        SemanticRationaleKind,
    };
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Duration;

    fn message(ordinal: usize, role: AgentMessageRole, text: &str) -> AgentMessage {
        text_message(ordinal, role, text)
    }

    const TEST_UUID: &str = "12345678-1234-4234-9234-123456789abc";

    fn transcript(messages: Vec<AgentMessage>) -> AgentTranscript {
        crate::agent::test_support::transcript(messages, "session.jsonl")
    }

    fn conversation(path: &str, title: &str) -> Conversation {
        Conversation {
            source: crate::history::Source::Claude,
            subagents: Vec::new(),
            session_id: String::new(),
            path: PathBuf::from(path),
            index: 0,
            timestamp: crate::clock::TestClock::start_local(),
            preview: title.to_string(),
            preview_first: title.to_string(),
            preview_last: title.to_string(),
            full_text: title.to_string(),
            agent_search_text: String::new(),
            thinking_and_tool_call_text: String::new(),
            semantic_turns: vec![title.to_string()],
            semantic_turn_ranges: vec![MessageRange::single(1)],
            search_text_lower: title.to_string(),
            project_name: Some("project-a".to_string()),
            project_path: None,
            cwd: None,
            message_count: 1,
            message_times: crate::history::MessageTimes::default(),
            message_text_starts: crate::history::MessageTextStarts::default(),
            assistant_messages: 0,
            parse_errors: vec![],
            summary: None,
            custom_title: Some(title.to_string()),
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

    fn resolved(path: &str) -> ResolvedConversation {
        let key = AgentConversationKey::new("project-a", path, PathBuf::from(path));
        ResolvedConversation {
            reference: key.conversation_ref(),
            key,
        }
    }

    /// Another agent's session recorded in the workspace is local too.
    #[test]
    fn local_search_covers_every_agents_sessions_recorded_in_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = crate::history::workspace::tests::workspace_at_home(directory.path());
        let claude_project =
            crate::history::provider::claude::convert_path_to_project_dir_name(directory.path());
        let claude_here = conversation(&format!("/projects/{claude_project}/one.jsonl"), "one");
        let claude_elsewhere = conversation("/projects/-elsewhere/two.jsonl", "two");
        let mut codex_here = conversation("/sessions/2026/10/05/rollout.jsonl", "three");
        codex_here.source = crate::history::Source::Codex;
        codex_here.cwd = Some(directory.path().to_path_buf());
        let mut codex_elsewhere = codex_here.clone();
        codex_elsewhere.cwd = Some(PathBuf::from("/elsewhere"));
        let conversations = [claude_here, claude_elsewhere, codex_here, codex_elsewhere];

        let scoped =
            scoped_conversation_inputs(&conversations, AgentSearchScope::Local, Some(&workspace))
                .unwrap();

        assert_eq!(scoped, [0, 2]);
    }

    fn request(query: &str, mode: Option<SearchMode>) -> AgentWithinRequest {
        AgentWithinRequest {
            query: query.to_string(),
            top: 10,
            cli_mode: mode,
            config_mode: None,
            tui_semantic_search: None,
            budget: None,
            window: TimeFilter::default(),
            address: None,
        }
    }

    fn global_request(query: &str, mode: SearchMode, top: usize, flat: bool) -> AgentSearchRequest {
        AgentSearchRequest {
            query: query.to_string(),
            top,
            cli_mode: Some(mode),
            config_mode: None,
            tui_semantic_search: None,
            flat,
            hits_per_conversation: 2,
            retrieval_hits_per_conversation: None,
            all_hits: false,
            budget: None,
            session_offset: 0,
            window: TimeFilter::default(),
        }
    }

    /// `chunks` as ranking returns them: each conversation ranked by its
    /// first chunk hit.
    fn ranked_hits(chunks: Vec<SemanticHit>) -> RankedHits {
        let mut ranked_conversations = std::collections::HashSet::new();
        let conversations = chunks
            .iter()
            .filter(|hit| ranked_conversations.insert(hit.conversation_index))
            .cloned()
            .collect();
        RankedHits {
            conversations,
            chunks,
        }
    }

    fn semantic_hit(index: usize, range: MessageRange, text: &str, score: f32) -> SemanticHit {
        SemanticHit::new(
            SemanticScoreBreakdown::new(score, 0.0),
            SemanticExplanation {
                quality: SemanticQuality::Good,
                quality_label: "good",
                matched_terms: vec![],
                evidence_preview: text.to_string(),
                rationale_kind: SemanticRationaleKind::SemanticOnly,
                chunk: SemanticChunkIdentity {
                    conversation_index: index,
                    session: "session".to_string(),
                    chunk_index: range.start,
                    message_range: range,
                },
            },
        )
    }

    fn test_uuid(_conv: &str) -> String {
        TEST_UUID.to_string()
    }

    fn lexical_dialogue_hit(
        conv: &str,
        title: &str,
        score: f64,
        preview: &str,
        hit_range: MessageRange,
        read_range: MessageRange,
    ) -> AgentOutputHit {
        AgentOutputHit {
            conversation_ref: conv.to_string(),
            project_id: "pr_test".to_string(),
            conversation_uuid: test_uuid(conv),
            session: "session.jsonl".to_string(),
            anchors: vec!["ma_0000000000000000".to_string()],
            title: title.to_string(),
            score,
            evidence_score: score,
            semantic_score_breakdown: None,
            source: AgentHitKind::Lexical,
            evidence_source: AgentHitSource::Dialogue,
            render_options: AgentHitRenderOptions::default(),
            preview: preview.to_string(),
            hit_range,
            times: None,
            addresses: Some(parent_addresses(hit_range, read_range)),
            line: None,
        }
    }

    /// The groups of `hits` in a search ordering hits and groups by score.
    fn groups_by_score(
        hits: Vec<AgentOutputHit>,
        top: usize,
        hits_per_conversation: usize,
        all_hits: bool,
    ) -> Vec<AgentConversationGroup> {
        build_conversation_groups(
            hits,
            Vec::new(),
            GroupLimits {
                top,
                hits_per_conversation,
                all_hits,
                hit_order: HitOrder::Score,
            },
            GroupOrder::FirstHitScore,
        )
    }

    /// The addresses of a hit on `hit`, ordinals of a session without
    /// sub-agents whose last message is `read`'s end: the hit's recipe reads
    /// `read` at the default context when `read` starts one message before
    /// the hit, or at m1.
    fn parent_addresses(hit: MessageRange, read: MessageRange) -> HitAddresses {
        HitAddresses {
            hit: ThreadRange::closed(Thread::Parent, hit.start, hit.end),
            last_readable: read.end,
        }
    }

    fn lexical_tool_hit(
        conv: &str,
        title: &str,
        score: f64,
        preview: &str,
        hit_range: MessageRange,
        read_range: MessageRange,
    ) -> AgentOutputHit {
        AgentOutputHit {
            conversation_ref: conv.to_string(),
            project_id: "pr_test".to_string(),
            conversation_uuid: test_uuid(conv),
            session: "session.jsonl".to_string(),
            anchors: vec!["ma_0000000000000000".to_string()],
            title: title.to_string(),
            score,
            evidence_score: score,
            semantic_score_breakdown: None,
            source: AgentHitKind::Lexical,
            evidence_source: AgentHitSource::Tool,
            render_options: AgentHitRenderOptions::default(),
            preview: preview.to_string(),
            hit_range,
            times: None,
            addresses: Some(parent_addresses(hit_range, read_range)),
            line: None,
        }
    }

    fn semantic_dialogue_hit(
        conv: &str,
        title: &str,
        score: f64,
        preview: &str,
        hit_range: MessageRange,
        read_range: MessageRange,
    ) -> AgentOutputHit {
        AgentOutputHit {
            conversation_ref: conv.to_string(),
            project_id: "pr_test".to_string(),
            conversation_uuid: test_uuid(conv),
            session: "session.jsonl".to_string(),
            anchors: vec!["ma_0000000000000000".to_string()],
            title: title.to_string(),
            score,
            evidence_score: score,
            semantic_score_breakdown: Some(SemanticScoreBreakdown::new(score as f32, 0.0)),
            source: AgentHitKind::Semantic,
            evidence_source: AgentHitSource::Dialogue,
            render_options: AgentHitRenderOptions::default(),
            preview: preview.to_string(),
            hit_range,
            times: None,
            addresses: Some(parent_addresses(hit_range, read_range)),
            line: None,
        }
    }

    /// A hybrid search reads its semantic hits' messages alone: a lexical
    /// or fused hit keeps the anchors its retrieval found.
    #[test]
    fn semantic_hit_metadata_leaves_lexical_and_fused_hits_anchors() {
        let resolved = resolved("a.jsonl");
        let reference = resolved.reference.canonical();
        let retrieval_anchors = vec!["ma_0000000000000001".to_owned()];
        let hit = |source, range| AgentOutputHit {
            source,
            anchors: retrieval_anchors.clone(),
            ..lexical_dialogue_hit(&reference, "a", 1.0, "text", range, range)
        };
        let mut output = AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "cache".to_owned(),
            mode: SearchMode::Hybrid,
            hits: vec![
                hit(AgentHitKind::Lexical, MessageRange::single(1)),
                hit(AgentHitKind::Hybrid, MessageRange::single(2)),
                hit(AgentHitKind::Semantic, MessageRange::single(3)),
            ],
            groups: Vec::new(),
            flat: true,
            budget: None,
            coverage: None,
        };
        let semantic_hit = SearchedTranscript::from(transcript(vec![message(
            3,
            AgentMessageRole::User,
            "cache",
        )]));

        attach_semantic_hit_metadata(&mut output, &resolved, semantic_hit.with_places());

        let anchors = output
            .hits
            .iter()
            .map(|hit| (hit.source, hit.anchors.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            anchors[..2],
            [
                (AgentHitKind::Lexical, retrieval_anchors.clone()),
                (AgentHitKind::Hybrid, retrieval_anchors.clone()),
            ]
        );
        assert_eq!(
            anchors[2],
            (
                AgentHitKind::Semantic,
                HitMetadata::of(
                    semantic_hit.with_places(),
                    &resolved,
                    MessageRange::single(3)
                )
                .anchors
            )
        );
        assert_ne!(anchors[2].1, retrieval_anchors);
    }

    #[test]
    fn semantic_breakdown_is_kept_through_rank_fusion_in_every_layout() {
        let conv = conversation("a.jsonl", "cache warming");
        let resolved = resolved("a.jsonl");
        let inputs = [AgentConversationInput {
            conversation: &conv,
            resolved: resolved.clone(),
            original_index: 0,
        }];
        let transcript = transcript(vec![message(1, AgentMessageRole::User, "cache warming")]);
        for (breakdown, atoms) in [
            (
                SemanticScoreBreakdown::new(0.769, 1.0),
                " similarity=0.769000 word-match=1.000000",
            ),
            (
                SemanticScoreBreakdown::new(0.1, 0.0),
                " similarity=0.100000 word-match=0.000000",
            ),
        ] {
            let mut semantic = semantic_hit(0, MessageRange::single(1), "cache warming", 0.0);
            semantic.score_breakdown = breakdown;
            let semantic = [semantic];
            let ranked = ranked_hits(semantic.to_vec());
            for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
                for flat in [false, true] {
                    let global = global_request("cache", mode, 10, flat);
                    let output = if mode == SearchMode::Semantic {
                        run_global_semantic_search(&global, &inputs, &ranked)
                    } else {
                        let lexical = run_within_search(
                            &request("cache", Some(SearchMode::Lexical)),
                            &conv,
                            &resolved,
                            &transcript,
                            &[],
                        );
                        run_global_hybrid_search(
                            &global,
                            lexical.hits,
                            lexical.coverage,
                            &[resolved.reference.canonical()],
                            &[],
                            &ranked,
                            &inputs,
                        )
                    };
                    let expected_score =
                        rrf_score((mode == SearchMode::Hybrid).then_some(1), Some(1));
                    assert_eq!(output_hits(&output)[0].score, expected_score);
                    assert_eq!(
                        output_hits(&output)[0].semantic_score_breakdown,
                        Some(breakdown)
                    );
                    let rendered = format_agent_output(&output);
                    for record in rendered.lines().filter(|line| {
                        line.starts_with("hit ") || line.starts_with("conversation rank=")
                    }) {
                        assert!(record.contains(atoms), "{record}");
                    }
                }
                let output = run_within_search(
                    &request("cache", Some(mode)),
                    &conv,
                    &resolved,
                    &transcript,
                    &semantic,
                );
                assert_eq!(output.hits[0].semantic_score_breakdown, Some(breakdown));
                assert!(format_agent_output(&output).contains(atoms));
            }
        }
    }

    #[test]
    fn merging_keeps_one_chunks_whole_breakdown_and_ignores_missing_one() {
        let a = SemanticScoreBreakdown::new(0.5, 1.0);
        let b = SemanticScoreBreakdown::new(0.75, 0.0);
        for (first, second) in [(a, b), (b, a)] {
            let mut hit = semantic_dialogue_hit(
                "ch_a",
                "title",
                0.7,
                "preview",
                MessageRange::single(1),
                MessageRange::single(1),
            );
            hit.semantic_score_breakdown = Some(first);
            let mut candidate = hit.clone();
            candidate.semantic_score_breakdown = Some(second);
            merge_duplicate_hit(&mut hit, &candidate);
            assert_eq!(hit.semantic_score_breakdown, Some(b));
            candidate.semantic_score_breakdown = None;
            candidate.evidence_score = 20.0;
            merge_duplicate_hit(&mut hit, &candidate);
            assert_eq!(hit.semantic_score_breakdown, Some(b));
            assert_eq!(hit.evidence_score, 20.0);
        }
        assert_eq!(score_breakdown_atoms(None), "");
        assert_eq!(
            score_breakdown_atoms(Some(SemanticScoreBreakdown::new(-0.2, 1.0))),
            " similarity=-0.200000 word-match=1.000000"
        );
        assert_eq!(
            score_breakdown_atoms(Some(SemanticScoreBreakdown::new(0.9, 0.5))),
            " similarity=0.900000 word-match=0.500000"
        );
    }

    #[test]
    fn semantic_hit_shows_word_match_at_zero() {
        let conv = conversation("a.jsonl", "cache warming");
        let inputs = [AgentConversationInput {
            conversation: &conv,
            resolved: resolved("a.jsonl"),
            original_index: 0,
        }];
        let ranked = ranked_hits(vec![semantic_hit(
            0,
            MessageRange::single(1),
            "cache warming",
            0.8,
        )]);

        let output = run_global_semantic_search(
            &global_request("cache", SearchMode::Semantic, 10, false),
            &inputs,
            &ranked,
        );

        let rendered = format_agent_output(&output);
        let hit = rendered
            .lines()
            .find(|line| line.starts_with("hit "))
            .unwrap();
        assert!(
            hit.contains(" similarity=0.800000 word-match=0.000000"),
            "{hit}"
        );
    }

    #[test]
    fn conversation_breakdown_uses_first_retained_hit() {
        let mut lexical = lexical_dialogue_hit(
            "ch_a",
            "title",
            0.02,
            "lexical",
            MessageRange::single(1),
            MessageRange::single(1),
        );
        lexical.evidence_score = 10.0;
        let mut semantic = semantic_dialogue_hit(
            "ch_a",
            "title",
            0.9,
            "semantic",
            MessageRange::single(2),
            MessageRange::single(2),
        );
        semantic.score = 0.02;
        for all_hits in [false, true] {
            for limit in [1, 2] {
                let groups =
                    groups_by_score(vec![lexical.clone(), semantic.clone()], 1, limit, all_hits);
                let output = AgentSearchOutput {
                    protocol: AgentProtocolKind::Search,
                    target: None,
                    query: "cache".into(),
                    mode: SearchMode::Hybrid,
                    hits: vec![],
                    groups,
                    flat: false,
                    budget: None,
                    coverage: None,
                };
                let rendered = format_agent_output(&output);
                let conversation = rendered
                    .lines()
                    .find(|line| line.starts_with("conversation rank="))
                    .unwrap();
                assert!(!conversation.contains("similarity="));
                assert_eq!(rendered.contains("similarity="), limit == 2);
            }
        }
    }

    #[test]
    fn quoted_query_forces_exact_mode() {
        assert_eq!(
            effective_agent_mode(
                "\"literal needle\"",
                Some(SearchMode::Semantic),
                Some(SearchMode::Hybrid),
                Some(true),
            ),
            SearchMode::Exact
        );
    }

    #[test]
    fn zero_matches_emit_protocol_and_query_only() {
        let output = AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "missing".to_string(),
            mode: SearchMode::Lexical,
            hits: vec![],
            groups: vec![],
            flat: false,
            budget: None,
            coverage: None,
        };

        assert_eq!(
            format_agent_output(&output),
            format!(
                "protocol agent-search mode=lexical cut=none chars=none policy=per-hit groups=0 hits=0{}\nquery text=missing hits=0\ngroups count=0\n",
                tz_now()
            )
        );
    }

    /// ` tz=` of an output without times, on test time.
    fn tz_now() -> String {
        tz_atom(output_offset(None, written_at()))
    }

    #[test]
    fn within_without_hits_still_emits_identity() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(vec![message(1, AgentMessageRole::User, "haystack")]);

        let output = run_within_search(
            &request("missing", Some(SearchMode::Lexical)),
            &conv,
            &resolved,
            &transcript,
            &[],
        );
        let rendered = format_agent_output(&output);

        assert!(rendered.contains("conversation project=pr_"));
        assert!(rendered.contains(&format!("uuid={TEST_UUID} ref=ch_")));
        assert!(rendered.contains(&format!("ref={}", resolved.reference.canonical())));
    }

    #[test]
    fn within_lexical_formats_title_hit_and_read_lines() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "cache title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(vec![
            message(1, AgentMessageRole::User, "question"),
            message(2, AgentMessageRole::Assistant, "cache warming answer"),
        ]);

        let output = run_within_search(
            &request("cache warming", None),
            &conv,
            &resolved,
            &transcript,
            &[],
        );
        let rendered = format_agent_output(&output);

        assert!(rendered.starts_with(&format!(
            "protocol agent-within mode=lexical cut=none chars=none policy=per-hit hits=1{}\n",
            tz_now()
        )));
        assert!(rendered.contains("title project=pr_"));
        assert!(rendered.contains(&format!("uuid={TEST_UUID} ref=ch_")));
        assert!(rendered.contains(" : cache title\n"), "{rendered}");
        assert!(rendered.contains("hit project=pr_"));
        assert!(rendered.contains(&format!("uuid={TEST_UUID} ref=ch_")));
        assert!(rendered.contains(" | cache warming answer"));
        assert!(rendered.contains("read ref=ch_"));
        assert!(rendered.contains("hit=m2 "));
    }

    /// The address `ref_suffix`, naming the messages at `ordinals`.
    fn address(
        ref_suffix: &str,
        ordinals: impl IntoIterator<Item = usize>,
    ) -> Option<WithinAddress> {
        Some(WithinAddress {
            ref_suffix: Some(ref_suffix.to_owned()),
            messages: ordinals.into_iter().collect(),
            last: None,
            called: None,
        })
    }

    #[test]
    fn within_address_searches_its_messages_alone_before_top() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "cache title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(vec![
            message(1, AgentMessageRole::User, "cache cache cache"),
            message(2, AgentMessageRole::Assistant, "question"),
            message(3, AgentMessageRole::User, "cache once"),
        ]);
        let request = AgentWithinRequest {
            top: 1,
            address: address("m2..m3", [2, 3]),
            ..request("cache", Some(SearchMode::Lexical))
        };

        let rendered = format_agent_output(&run_within_search(
            &request,
            &conv,
            &resolved,
            &transcript,
            &[],
        ));

        let reference = resolved.reference.canonical();
        assert!(
            rendered.contains(" hits=1 ") && rendered.contains(" hit=m3 "),
            "--top 1 keeps m3, the best hit inside m2..m3; m1 is outside it: {rendered}"
        );
        assert!(
            rendered.contains(&format!(" ref={reference}:m2..m3\n")),
            "the conversation record prints the address: {rendered}"
        );
        assert!(
            rendered.contains(&format!("read ref={reference}:m2..m3 hit=m3 ")),
            "the recipe names the session's own ref: {rendered}"
        );
    }

    /// m1 contains a text, a user shell command's call and the call's result,
    /// as Codex and Kimi Code write a shell command's call and result in one
    /// message: `within` of the call finds the result's text, and doesn't
    /// find the message's text outside the call.
    #[test]
    fn within_call_searches_result_in_calls_message_and_leaves_out_its_text() {
        use crate::agent::test_support::source;
        use crate::agent::transcript::AgentMessagePart;
        use crate::log_entry::Tool;
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let mut shell = message(
            1,
            AgentMessageRole::User,
            "outsidemarker before the command",
        );
        shell.parts.extend([
            AgentMessagePart::ToolUse {
                id: "shell".to_owned(),
                name: "Bash".to_owned(),
                tool: Tool::Shell,
                input: serde_json::json!({"command": "ls plans"}),
                source: source(AgentMessageRole::User),
            },
            AgentMessagePart::ToolResult {
                tool_use_id: "shell".to_owned(),
                content: Some(serde_json::json!("resultmarker.md")),
                source: source(AgentMessageRole::User),
            },
        ]);
        let transcript = transcript(vec![shell]);
        let within_ref = crate::agent::refs::parse_within_ref("ch_123456789abc:m1.1").unwrap();
        let address =
            crate::agent::service::within_address(&within_ref, &resolved, &transcript, None)
                .unwrap();
        let within = |query| {
            let request = AgentWithinRequest {
                address: address.clone(),
                ..request(query, Some(SearchMode::Lexical))
            };
            format_agent_output(&run_within_search(
                &request,
                &conv,
                &resolved,
                &transcript,
                &[],
            ))
        };

        let result = within("resultmarker");
        let outside = within("outsidemarker");

        assert!(
            result.contains(" hits=1 ")
                && result.contains(" hit=m1 | Bash: ls plans resultmarker.md\n"),
            "the result's text is a hit: {result}"
        );
        assert!(
            outside.contains(" hits=0 "),
            "the message's text outside the call isn't a hit: {outside}"
        );
    }

    #[test]
    fn within_address_narrows_semantic_passage_to_its_messages() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "semantic title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(
            (1..=6)
                .map(|ordinal| message(ordinal, AgentMessageRole::User, "placeholder"))
                .collect(),
        );
        let request = AgentWithinRequest {
            address: address("s1", [3, 4, 6]),
            ..request("semantic", Some(SearchMode::Semantic))
        };

        let output = run_within_search(
            &request,
            &conv,
            &resolved,
            &transcript,
            &[
                semantic_hit(0, MessageRange { start: 1, end: 4 }, "into s1", 0.9),
                semantic_hit(0, MessageRange { start: 1, end: 2 }, "before s1", 0.8),
                semantic_hit(0, MessageRange { start: 4, end: 6 }, "across m5", 0.7),
            ],
        );

        let ranges = output
            .hits
            .iter()
            .map(|hit| hit.hit_range)
            .collect::<Vec<_>>();
        assert_eq!(
            ranges,
            [MessageRange { start: 3, end: 4 }],
            "a passage keeps its messages at the address; one without any, or \
             with a message between them outside it, is left out"
        );
    }

    #[test]
    fn within_address_narrows_both_halves_of_hybrid_search() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "hybrid title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(vec![
            message(1, AgentMessageRole::User, "cache question"),
            message(2, AgentMessageRole::Assistant, "unrelated"),
            message(3, AgentMessageRole::User, "cache answer"),
            message(4, AgentMessageRole::Assistant, "placeholder"),
        ]);
        let request = AgentWithinRequest {
            address: address("m2..m4", [2, 3, 4]),
            ..request("cache", Some(SearchMode::Hybrid))
        };

        let output = run_within_search(
            &request,
            &conv,
            &resolved,
            &transcript,
            &[
                semantic_hit(0, MessageRange { start: 1, end: 1 }, "outside", 0.9),
                semantic_hit(0, MessageRange { start: 4, end: 4 }, "inside", 0.8),
            ],
        );

        let mut ranges = output
            .hits
            .iter()
            .map(|hit| (hit.hit_range.start, hit.hit_range.end))
            .collect::<Vec<_>>();
        ranges.sort_unstable();
        assert_eq!(
            ranges,
            [(3, 3), (4, 4)],
            "m3's lexical hit and m4's semantic hit, inside m2..m4; m1's are outside it"
        );
    }

    #[test]
    fn lexical_quoted_preview_stays_lexical_in_within_and_global_search() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "quoted title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(vec![message(
            1,
            AgentMessageRole::Assistant,
            "\"quoted preview only\"",
        )]);
        let within = run_within_search(
            &request("quoted preview", Some(SearchMode::Lexical)),
            &conv,
            &resolved,
            &transcript,
            &[],
        );
        let global_request = global_request("quoted preview", SearchMode::Lexical, 1, true);
        let global = run_global_lexical_search(
            &global_request,
            std::slice::from_ref(&conv),
            std::slice::from_ref(&resolved.key),
            &[0],
            |_| Ok(transcript.clone()),
        )
        .unwrap();

        for output in [&within, &global] {
            assert_eq!(output.mode, SearchMode::Lexical);
            assert_eq!(output.hits.len(), 1);
            assert_eq!(output.hits[0].source, AgentHitKind::Lexical);
            assert!(output.hits[0].preview.starts_with('"'));
            let rendered = format_agent_output(output);
            assert!(rendered.contains("source=lexical"), "{rendered}");
            assert!(!rendered.contains("source=exact"), "{rendered}");
        }
    }

    #[test]
    fn exact_mode_and_quoted_only_queries_mark_hits_exact() {
        let conv = conversation(&format!("{TEST_UUID}.jsonl"), "exact title");
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(vec![
            message(1, AgentMessageRole::Assistant, "\"quoted preview only\""),
            message(2, AgentMessageRole::Assistant, "cache warming answer"),
        ]);
        let exact = run_within_search(
            &request("cache warming", Some(SearchMode::Exact)),
            &conv,
            &resolved,
            &transcript,
            &[],
        );
        assert_eq!(exact.mode, SearchMode::Exact);
        assert_eq!(exact.hits.len(), 1);
        assert_eq!(exact.hits[0].hit_range, MessageRange::single(2));
        assert_eq!(exact.hits[0].source, AgentHitKind::Exact);
        assert!(format_agent_output(&exact).contains("source=exact"));

        let quoted_only = run_within_search(
            &request("\"quoted preview only\"", Some(SearchMode::Semantic)),
            &conv,
            &resolved,
            &transcript,
            &[],
        );
        assert_eq!(quoted_only.mode, SearchMode::Exact);
        assert_eq!(quoted_only.hits.len(), 1);
        assert_eq!(quoted_only.hits[0].hit_range, MessageRange::single(1));
        assert_eq!(quoted_only.hits[0].source, AgentHitKind::Exact);
        assert!(format_agent_output(&quoted_only).contains("source=exact"));
    }

    #[test]
    fn invalid_session_filename_emits_uuid_none() {
        let conv = conversation("session.jsonl", "cache title");
        let resolved = resolved("session.jsonl");
        let transcript = transcript(vec![
            message(1, AgentMessageRole::User, "question"),
            message(2, AgentMessageRole::Assistant, "cache warming answer"),
        ]);

        let output = run_within_search(
            &request("cache warming", None),
            &conv,
            &resolved,
            &transcript,
            &[],
        );
        let rendered = format_agent_output(&output);

        assert!(rendered.contains("title project=pr_"));
        assert!(rendered.contains("uuid=none ref=ch_"));
        assert!(rendered.contains("hit project=pr_"));
    }

    #[test]
    fn within_semantic_returns_message_level_hits_with_context_recipes() {
        let mut conv = conversation(&format!("{TEST_UUID}.jsonl"), "semantic title");
        conv.message_count = 4;
        let resolved = resolved(&format!("{TEST_UUID}.jsonl"));
        let transcript = transcript(
            (1..=4)
                .map(|ordinal| message(ordinal, AgentMessageRole::User, "placeholder"))
                .collect(),
        );
        let output = run_within_search(
            &request("semantic", Some(SearchMode::Semantic)),
            &conv,
            &resolved,
            &transcript,
            &[
                semantic_hit(0, MessageRange::single(1), "first", 0.8),
                semantic_hit(0, MessageRange::single(3), "third", 0.7),
            ],
        );

        let recipe_reads = output
            .hits
            .iter()
            .map(|hit| {
                hit.addresses
                    .map(|addresses| addresses.recipe_range(HitContext::default()).to_string())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            recipe_reads,
            [Some("m1..m2".to_owned()), Some("m2..m4".to_owned())],
            "each recipe reads its hit and the message before and after it"
        );
    }

    #[test]
    fn semantic_visible_multi_turn_range_does_not_enable_subagents() {
        let conv = conversation("session.jsonl", "semantic title");
        let resolved = resolved("session.jsonl");
        let hits = semantic_output_hits(
            &[semantic_hit(
                0,
                MessageRange { start: 1, end: 1 },
                "first",
                0.8,
            )],
            1,
            &[AgentConversationInput {
                conversation: &conv,
                resolved,
                original_index: 0,
            }],
            TimeFilter::default(),
        );

        assert!(!hits[0].render_options.subagents);
    }

    #[test]
    fn semantic_hits_use_shared_evidence_format_without_changing_recipes() {
        let conv = conversation("session.jsonl", "semantic title");
        let resolved = resolved("session.jsonl");
        let raw = format!("semantic\n\u{1b}[31m{} tail", "🙂 ".repeat(200));

        let hits = semantic_output_hits(
            &[semantic_hit(0, MessageRange::single(3), &raw, 0.8)],
            1,
            &[AgentConversationInput {
                conversation: &conv,
                resolved,
                original_index: 0,
            }],
            TimeFilter::default(),
        );

        assert_eq!(hits[0].preview, format_evidence_preview(&raw));
        assert_eq!(hits[0].preview.chars().count(), 160);
        assert_eq!(hits[0].evidence_source, AgentHitSource::Dialogue);
        assert_eq!(hits[0].hit_range, MessageRange::single(3));
        assert_eq!(hits[0].render_options, AgentHitRenderOptions::default());
    }

    #[test]
    fn hybrid_dedupes_same_hit_range_and_prefers_lexical_preview() {
        let lexical = vec![lexical_dialogue_hit(
            "ch_123456789abc",
            "title",
            10.0,
            "lexical preview",
            MessageRange::single(2),
            MessageRange { start: 1, end: 3 },
        )];
        let semantic = vec![semantic_dialogue_hit(
            "ch_123456789abc",
            "title",
            0.9,
            "semantic preview",
            MessageRange::single(2),
            MessageRange::single(2),
        )];

        let hits = hybrid_hits(lexical, semantic, 10);

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, AgentHitKind::Hybrid);
        assert_eq!(hits[0].preview, "lexical preview");
        assert_eq!(hits[0].semantic_score_breakdown.unwrap().semantic, 0.9);
        assert_eq!(
            hits[0]
                .addresses
                .map(|addresses| addresses.recipe_range(HitContext::default())),
            Some(ThreadRange::closed(Thread::Parent, 1, 3))
        );
    }

    #[test]
    fn hybrid_fuses_different_evidence_ranges_by_conversation() {
        let lexical = vec![
            lexical_tool_hit(
                "ch_aaaaaaaaaaaa",
                "lexical only",
                10.0,
                "lexical only preview",
                MessageRange::single(5),
                MessageRange::single(5),
            ),
            lexical_tool_hit(
                "ch_bbbbbbbbbbbb",
                "reinforced",
                9.0,
                "tool preview",
                MessageRange::single(7),
                MessageRange::single(7),
            ),
        ];
        let semantic = vec![semantic_dialogue_hit(
            "ch_bbbbbbbbbbbb",
            "reinforced",
            0.9,
            "dialogue preview",
            MessageRange::single(2),
            MessageRange::single(2),
        )];

        let hits = hybrid_hits(lexical, semantic, 10);

        assert_eq!(hits[0].conversation_ref, "ch_bbbbbbbbbbbb");
        assert_eq!(hits[0].hit_range, MessageRange::single(7));
        assert!(
            hits.iter()
                .any(|hit| hit.conversation_ref == "ch_bbbbbbbbbbbb"
                    && hit.hit_range == MessageRange::single(2))
        );
    }

    #[test]
    fn hybrid_preserves_tool_render_options() {
        let lexical = vec![AgentOutputHit {
            render_options: AgentHitRenderOptions {
                tool_results: true,
                ..AgentHitRenderOptions::default()
            },
            ..lexical_tool_hit(
                "ch_123456789abc",
                "title",
                10.0,
                "tool preview",
                MessageRange::single(2),
                MessageRange { start: 1, end: 3 },
            )
        }];
        let semantic = vec![semantic_dialogue_hit(
            "ch_123456789abc",
            "title",
            0.9,
            "semantic preview",
            MessageRange::single(2),
            MessageRange::single(2),
        )];

        let rendered = format_agent_output(&AgentSearchOutput {
            protocol: AgentProtocolKind::Within,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Hybrid,
            hits: hybrid_hits(lexical, semantic, 10),
            groups: vec![],
            flat: true,
            budget: None,
            coverage: None,
        });

        assert!(rendered.contains("hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_123456789abc anchors=ma_0000000000000000 source=tool"));
        assert!(
            rendered.contains("read ref=ch_123456789abc:m1..m3 hit=m2 tools=false tool-results=true thinking=false subagents=false")
        );
    }

    #[test]
    fn grouped_search_caps_hits_per_conversation_and_prefers_dialogue_bucket() {
        let group = groups_by_score(
            vec![
                lexical_tool_hit(
                    "ch_a",
                    "title a",
                    10.02,
                    "tool evidence",
                    MessageRange::single(2),
                    MessageRange::single(2),
                ),
                lexical_dialogue_hit(
                    "ch_a",
                    "title a",
                    10.01,
                    "dialogue evidence",
                    MessageRange::single(1),
                    MessageRange::single(1),
                ),
                lexical_dialogue_hit(
                    "ch_a",
                    "title a",
                    9.0,
                    "lower evidence",
                    MessageRange::single(3),
                    MessageRange::single(3),
                ),
            ],
            10,
            2,
            false,
        )
        .pop()
        .unwrap();

        assert_eq!(group.total_hits, 3);
        assert_eq!(group.hits.len(), 2);
        assert_eq!(group.hits[0].preview, "dialogue evidence");
        assert_eq!(group.hits[1].preview, "tool evidence");
    }

    #[test]
    fn hits_without_line_order_dialogue_before_tool_in_same_bucket() {
        let mut hits = vec![
            lexical_tool_hit(
                "ch_a",
                "title a",
                10.02,
                "tool evidence",
                MessageRange::single(2),
                MessageRange::single(2),
            ),
            lexical_dialogue_hit(
                "ch_b",
                "title b",
                10.01,
                "dialogue evidence",
                MessageRange::single(1),
                MessageRange::single(1),
            ),
        ];

        sort_output_hits(&mut hits);

        assert_eq!(
            hits.iter()
                .map(|hit| hit.preview.as_str())
                .collect::<Vec<_>>(),
            ["dialogue evidence", "tool evidence"],
            "the dialogue hit precedes the tool hit of the same score bucket"
        );
    }

    #[test]
    fn grouped_search_keeps_higher_bucket_tool_before_dialogue() {
        let group = groups_by_score(
            vec![
                lexical_tool_hit(
                    "ch_a",
                    "title a",
                    10.9,
                    "tool evidence",
                    MessageRange::single(2),
                    MessageRange::single(2),
                ),
                lexical_dialogue_hit(
                    "ch_a",
                    "title a",
                    10.1,
                    "dialogue evidence",
                    MessageRange::single(1),
                    MessageRange::single(1),
                ),
            ],
            10,
            2,
            false,
        )
        .pop()
        .unwrap();

        assert_eq!(group.hits[0].preview, "tool evidence");
    }

    #[test]
    fn grouped_search_preserves_duplicate_previews_at_distinct_messages() {
        let hit = |ordinal| AgentOutputHit {
            conversation_ref: "ch_a".to_string(),
            project_id: "pr_test".to_string(),
            conversation_uuid: "uuid-a".to_string(),
            session: "session.jsonl".to_string(),
            anchors: vec!["ma_0000000000000000".to_string()],
            title: "title a".to_string(),
            score: 10.0,
            evidence_score: 10.0,
            semantic_score_breakdown: None,
            source: AgentHitKind::Lexical,
            evidence_source: AgentHitSource::Tool,
            render_options: AgentHitRenderOptions {
                tool_results: true,
                ..AgentHitRenderOptions::default()
            },
            preview: "The file /tmp/a has been updated successfully.".to_string(),
            hit_range: MessageRange::single(ordinal),
            times: None,
            addresses: Some(parent_addresses(
                MessageRange::single(ordinal),
                MessageRange::single(ordinal),
            )),
            line: None,
        };

        let groups = groups_by_score(vec![hit(1), hit(2)], 10, 10, false);

        assert_eq!(groups[0].hits.len(), 2);
        assert_eq!(groups[0].hits[0].hit_range, MessageRange::single(1));
        assert_eq!(groups[0].hits[1].hit_range, MessageRange::single(2));
    }

    #[test]
    fn grouped_search_suppresses_same_source_position() {
        let hit = lexical_dialogue_hit(
            "ch_a",
            "title a",
            10.0,
            "same evidence",
            MessageRange::single(1),
            MessageRange::single(1),
        );

        let groups = |hits, all_hits| groups_by_score(hits, 10, 10, all_hits);
        let deduped = groups(vec![hit.clone(), hit.clone()], false);
        let all = groups(vec![hit.clone(), hit], true);

        assert_eq!(deduped[0].hits.len(), 1);
        assert_eq!(all[0].hits.len(), 2);
    }

    #[test]
    fn global_grouped_output_titles_session_after_lone_colon_and_excerpts_hit_after_pipe() {
        let output = AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "cache warming".to_string(),
            mode: SearchMode::Lexical,
            hits: vec![],
            groups: vec![AgentConversationGroup {
                conversation_ref: "ch_1234abcd5678".to_string(),
                project_id: "pr_test".to_string(),
                conversation_uuid: "12345678-1234-4234-9234-123456789abc".to_string(),
                session: "session.jsonl".to_string(),
                title: "cache session".to_string(),
                score: 12.5,
                total_hits: 3,
                hits: vec![lexical_dialogue_hit(
                    "ch_1234abcd5678",
                    "cache session",
                    12.5,
                    "cache warming answer",
                    MessageRange::single(2),
                    MessageRange { start: 1, end: 3 },
                )],
                field_match: None,
            }],
            flat: false,
            budget: None,
            coverage: None,
        };

        let rendered = format_agent_output(&output);

        assert!(rendered.starts_with(&format!(
            "protocol agent-search mode=lexical cut=none chars=none policy=per-hit groups=1 hits=1{}\n",
            tz_now()
        )));
        assert!(rendered.contains("conversation rank=1 project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_1234abcd5678 score=12.500000"));
        assert!(
            rendered.contains(" hits=1 total=3 : cache session\n"),
            "{rendered}"
        );
        assert!(rendered.contains("hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_1234abcd5678 anchors=ma_0000000000000000 source=lexical"));
        assert!(rendered.contains(" | cache warming answer\n"), "{rendered}");
        assert!(rendered.contains("read ref=ch_1234abcd5678:m1..m3 hit=m2 tools=false tool-results=false thinking=false subagents=false\n"));
        assert!(!rendered.contains("similarity="));
        assert!(!rendered.contains("word-match="));
        assert!(!rendered.contains("preview="));
        assert!(!rendered.contains("title ref=ch_1234abcd5678 text="));
    }

    #[test]
    fn grouped_search_ranks_groups_by_best_retained_display_hit() {
        let groups = groups_by_score(
            vec![
                lexical_tool_hit(
                    "ch_a",
                    "title a",
                    10.09,
                    "best tool evidence",
                    MessageRange::single(2),
                    MessageRange::single(2),
                ),
                lexical_dialogue_hit(
                    "ch_a",
                    "title a",
                    10.01,
                    "display dialogue evidence",
                    MessageRange::single(1),
                    MessageRange::single(1),
                ),
                lexical_dialogue_hit(
                    "ch_b",
                    "title b",
                    10.05,
                    "other dialogue evidence",
                    MessageRange::single(1),
                    MessageRange::single(1),
                ),
            ],
            2,
            2,
            false,
        );

        assert_eq!(groups[0].conversation_ref, "ch_b");
        assert_eq!(groups[0].score, 10.05);
        assert_eq!(groups[1].hits[0].preview, "display dialogue evidence");
    }

    #[test]
    fn global_flat_output_uses_output_hits_not_group_order() {
        let first = lexical_dialogue_hit(
            "ch_a",
            "title a",
            12.0,
            "first flat hit",
            MessageRange::single(1),
            MessageRange::single(1),
        );
        let second = lexical_dialogue_hit(
            "ch_b",
            "title b",
            11.0,
            "second flat hit",
            MessageRange::single(1),
            MessageRange::single(1),
        );
        let output = AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "cache warming".to_string(),
            mode: SearchMode::Lexical,
            hits: vec![first.clone()],
            groups: vec![AgentConversationGroup {
                conversation_ref: "ch_b".to_string(),
                project_id: "pr_test".to_string(),
                conversation_uuid: "uuid-b".to_string(),
                session: "session.jsonl".to_string(),
                title: "title b".to_string(),
                score: 11.0,
                total_hits: 1,
                hits: vec![second],
                field_match: None,
            }],
            flat: true,
            budget: None,
            coverage: None,
        };

        let rendered = format_agent_output(&output);

        assert!(rendered.starts_with(&format!(
            "protocol agent-search mode=lexical cut=none chars=none policy=per-hit hits=1{}\n",
            tz_now()
        )));
        assert!(!rendered.contains("conversation rank="));
        assert!(rendered.contains(
            "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a : title a\n"
        ));
        assert!(rendered.contains("first flat hit"));
        assert!(!rendered.contains("second flat hit"));
    }

    fn per_hit_output(
        protocol: AgentProtocolKind,
        hits: Vec<AgentOutputHit>,
        budget: Option<usize>,
    ) -> String {
        format_agent_output(&AgentSearchOutput {
            protocol,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Lexical,
            hits,
            groups: vec![],
            flat: true,
            budget,
            coverage: None,
        })
    }

    fn dialogue_hit_at(conversation_ref: &str, ordinal: usize) -> AgentOutputHit {
        lexical_dialogue_hit(
            conversation_ref,
            &format!("title of {conversation_ref}"),
            10.0 - ordinal as f64,
            &format!("hit {ordinal}"),
            MessageRange::single(ordinal),
            MessageRange::single(ordinal),
        )
    }

    /// The kind of each `title`, `hit` and `read` line, with the ref of a
    /// `title`.
    fn per_hit_records(rendered: &str) -> Vec<String> {
        rendered
            .lines()
            .filter_map(|line| {
                let kind = line.split_whitespace().next()?;
                match kind {
                    "title" => line
                        .split_whitespace()
                        .find_map(|atom| atom.strip_prefix("ref="))
                        .map(|reference| format!("title {reference}")),
                    "hit" | "read" => Some(kind.to_string()),
                    _ => None,
                }
            })
            .collect()
    }

    #[test]
    fn within_shows_one_title_for_its_sessions_hits() {
        let hits = (1..=3)
            .map(|ordinal| dialogue_hit_at("ch_a", ordinal))
            .collect();

        let rendered = per_hit_output(AgentProtocolKind::Within, hits, None);

        assert_eq!(
            per_hit_records(&rendered),
            ["title ch_a", "hit", "read", "hit", "read", "hit", "read"],
            "{rendered}"
        );
    }

    /// January and July: in a zone with daylight saving time, one of them is
    /// in it.
    #[test]
    fn hit_in_another_offset_than_headers_carries_its_own() {
        use crate::agent::test_support::local_time;
        let (winter, summer) = ("2026-01-14T15:00:00Z", "2026-07-14T15:00:00Z");
        let hit_at = |ordinal, utc| AgentOutputHit {
            times: TimeSpan::of_timestamp(utc),
            ..dialogue_hit_at("ch_a", ordinal)
        };
        let offset_of = |utc| output_offset(TimeSpan::of_timestamp(utc), written_at());
        let summer_offset = if offset_of(summer) == offset_of(winter) {
            String::new()
        } else {
            offset_of(summer).to_string()
        };

        let rendered = per_hit_output(
            AgentProtocolKind::Search,
            vec![hit_at(1, winter), hit_at(2, summer)],
            None,
        );

        let hits = rendered
            .lines()
            .filter(|line| line.starts_with("hit "))
            .collect::<Vec<_>>();
        assert!(
            rendered
                .lines()
                .next()
                .unwrap()
                .ends_with(&tz_atom(offset_of(winter))),
            "{rendered}"
        );
        assert!(
            hits[0].contains(&format!(" at={} | ", local_time(winter))),
            "{rendered}"
        );
        assert!(
            hits[1].contains(&format!(" at={}{summer_offset} | ", local_time(summer))),
            "{rendered}"
        );
    }

    #[test]
    fn flat_search_shows_sessions_title_before_its_first_hit_only() {
        let hits = vec![
            dialogue_hit_at("ch_a", 1),
            dialogue_hit_at("ch_b", 2),
            dialogue_hit_at("ch_a", 3),
        ];

        let rendered = per_hit_output(AgentProtocolKind::Search, hits, None);

        assert_eq!(
            per_hit_records(&rendered),
            [
                "title ch_a",
                "hit",
                "read",
                "title ch_b",
                "hit",
                "read",
                "hit",
                "read"
            ],
            "{rendered}"
        );
    }

    #[test]
    fn budgeted_flat_search_doesnt_end_on_title_without_its_hits() {
        let mut hits = (1..=3)
            .map(|ordinal| dialogue_hit_at("ch_a", ordinal))
            .collect::<Vec<_>>();
        hits.push(dialogue_hit_at("ch_b", 4));
        let unbudgeted = per_hit_output(AgentProtocolKind::Search, hits.clone(), None);
        let budget = unbudgeted.chars().count() - 20;

        let rendered = per_hit_output(AgentProtocolKind::Search, hits, Some(budget));

        assert!(rendered.chars().count() <= budget, "{rendered}");
        assert!(
            !per_hit_records(&rendered).contains(&"title ch_b".to_string()),
            "{rendered}"
        );
        assert_eq!(
            per_hit_records(&rendered).last().map(String::as_str),
            Some("read"),
            "{rendered}"
        );
    }

    #[test]
    fn search_output_has_hard_character_budget_and_atomic_recipes() {
        let hits = (1..=20)
            .map(|ordinal| {
                lexical_dialogue_hit(
                    "ch_1234abcd5678",
                    "title",
                    20.0 - ordinal as f64,
                    &format!("hit {ordinal} {}", "x".repeat(200)),
                    MessageRange::single(ordinal),
                    MessageRange::single(ordinal),
                )
            })
            .collect::<Vec<_>>();
        let output = AgentSearchOutput {
            protocol: AgentProtocolKind::Within,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Lexical,
            hits,
            groups: vec![],
            flat: true,
            budget: Some(500),
            coverage: None,
        };

        let rendered = format_agent_output(&output);

        assert!(rendered.chars().count() <= 500);
        assert!(
            rendered.starts_with("protocol agent-within mode=lexical cut=tail chars=500 full="),
            "{rendered}"
        );
        assert!(rendered.contains(" policy=per-hit "), "{rendered}");
        assert!(rendered.contains("over-budget-lines="));
        assert_eq!(
            rendered
                .lines()
                .filter(|line| line.starts_with("hit "))
                .count(),
            rendered
                .lines()
                .filter(|line| line.starts_with("read "))
                .count()
        );
    }

    /// m2 is a sub-agent's message, m3 holds a call alone and m4 its result
    /// alone; m5 holds text beside a call.
    #[test]
    fn hits_recipe_names_flags_its_message_needs_to_show() {
        use crate::agent::transcript::AgentMessagePart;
        use crate::log_entry::Tool;
        use AgentMessageRole::{Assistant, User};
        let call = AgentMessagePart::ToolUse {
            id: "toolu_1".to_owned(),
            name: "Bash".to_owned(),
            tool: Tool::Shell,
            input: serde_json::json!({"command": "cargo test"}),
            source: crate::agent::test_support::source(Assistant),
        };
        let result = AgentMessagePart::ToolResult {
            tool_use_id: "toolu_1".to_owned(),
            content: Some(serde_json::json!("ok")),
            source: crate::agent::test_support::source(User),
        };
        let mut subagent = text_message(2, Assistant, "The sub-agent checks the cache.");
        subagent.parent_tool_use_id = Some("agent-1".to_owned());
        let mut with_text = text_message(5, Assistant, "I'll run it again.");
        with_text.parts.push(call.clone());
        let transcript = transcript(vec![
            text_message(1, User, "Run the tests"),
            subagent,
            AgentMessage {
                parts: vec![call],
                ..text_message(3, Assistant, "")
            },
            AgentMessage {
                parts: vec![result],
                ..text_message(4, User, "")
            },
            with_text,
        ]);
        let resolved = resolved("session.jsonl");
        let reference = resolved.reference.canonical();
        let recipe = |ordinal: usize| {
            let mut output = AgentSearchOutput {
                protocol: AgentProtocolKind::Within,
                target: None,
                query: "tests".to_string(),
                mode: SearchMode::Lexical,
                hits: vec![lexical_dialogue_hit(
                    &reference,
                    "title",
                    1.0,
                    "preview",
                    MessageRange::single(ordinal),
                    MessageRange::single(ordinal),
                )],
                groups: vec![],
                flat: true,
                budget: None,
                coverage: None,
            };
            let places = places_in_whole(&transcript);
            attach_transcript_metadata(
                &mut output,
                &resolved,
                TranscriptPlaces {
                    transcript: &transcript,
                    places: &places,
                    lines: None,
                },
            );
            output.hits[0].render_options
        };
        let flags = |tools, tool_results, subagents| AgentHitRenderOptions {
            tools,
            tool_results,
            thinking: false,
            subagents,
        };

        assert_eq!(recipe(1), flags(false, false, false));
        assert_eq!(recipe(2), flags(false, false, true));
        assert_eq!(recipe(3), flags(true, false, false));
        assert_eq!(recipe(4), flags(false, true, false));
        assert_eq!(recipe(5), flags(false, false, false));
    }

    /// The budget holds the header, the query record, the recovery record
    /// and the warning, without a hit.
    #[test]
    fn budget_too_small_for_hit_prints_warning_whole() {
        let hit = lexical_dialogue_hit(
            "ch_1234abcd5678",
            "title",
            1.0,
            &format!("hit {}", "x".repeat(200)),
            MessageRange::single(1),
            MessageRange::single(1),
        );
        let warning = AgentWarning::partial_index("2472 of 2763 passages missing");
        let warning_record = crate::agent::diagnostic::format_warning(&warning);
        let output = |budget| AgentSearchOutput {
            protocol: AgentProtocolKind::Within,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Lexical,
            hits: vec![hit.clone()],
            groups: vec![],
            flat: true,
            budget,
            coverage: None,
        };
        let unbudgeted = format_agent_output_with_warnings(
            &output(None),
            HitContext::default(),
            std::slice::from_ref(&warning),
            written_at(),
        );
        let hit_lines = unbudgeted
            .lines()
            .filter(|line| {
                line.starts_with("title ") || line.starts_with("hit ") || line.starts_with("read ")
            })
            .map(|line| line.chars().count() + 1)
            .sum::<usize>();
        let budget = unbudgeted.chars().count() - hit_lines + 80;

        let rendered = format_agent_output_with_warnings(
            &output(Some(budget)),
            HitContext::default(),
            &[warning],
            written_at(),
        );

        assert!(rendered.chars().count() <= budget, "{rendered}");
        assert!(!rendered.contains("\nhit "), "{rendered}");
        assert!(rendered.contains("\ncontinue search "), "{rendered}");
        assert!(rendered.ends_with(&warning_record), "{rendered}");
    }

    #[test]
    fn search_at_each_budget_is_cut_short_or_ends_with_its_warnings() {
        let hit = |ordinal| {
            lexical_dialogue_hit(
                "ch_1234abcd5678",
                "title",
                1.0,
                &format!("hit {ordinal} {}", "x".repeat(100)),
                MessageRange::single(ordinal),
                MessageRange::single(ordinal),
            )
        };
        let output = |budget| AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Lexical,
            hits: vec![hit(1), hit(2)],
            groups: vec![],
            flat: true,
            budget,
            coverage: None,
        };
        let warnings = warnings_of_two_kinds();
        let roomy = format_agent_output_with_warnings(
            &output(None),
            HitContext::default(),
            &warnings,
            written_at(),
        )
        .chars()
        .count()
            + 10;

        assert_each_budget_cuts_short_or_ends_with_warnings(roomy, &warnings, |budget| {
            format_agent_output_with_warnings(
                &output(Some(budget)),
                HitContext::default(),
                &warnings,
                written_at(),
            )
        });
    }

    #[test]
    fn truncated_search_and_within_name_budget_printing_every_hit() {
        let hits = (1..=6)
            .map(|ordinal| {
                lexical_dialogue_hit(
                    &format!("ch_{ordinal}"),
                    "title",
                    10.0 - ordinal as f64,
                    &format!("hit {ordinal} {}", "x".repeat(100)),
                    MessageRange::single(ordinal),
                    MessageRange::single(ordinal),
                )
            })
            .collect::<Vec<_>>();
        let groups = hits
            .chunks(2)
            .map(|group_hits| AgentConversationGroup {
                conversation_ref: group_hits[0].conversation_ref.clone(),
                project_id: "pr_test".to_string(),
                conversation_uuid: "uuid".to_string(),
                session: "session.jsonl".to_string(),
                title: "title".to_string(),
                score: group_hits[0].score,
                total_hits: group_hits.len(),
                hits: group_hits.to_vec(),
                field_match: None,
            })
            .collect::<Vec<_>>();
        let warnings = warnings_of_two_kinds();
        let mut cuts = BTreeSet::new();
        for (protocol, flat, warnings) in [
            (AgentProtocolKind::Search, true, &warnings[..]),
            (AgentProtocolKind::Search, false, &warnings[..]),
            (AgentProtocolKind::Within, true, &[][..]),
        ] {
            let output_at = |budget| {
                let output = AgentSearchOutput {
                    protocol,
                    target: None,
                    query: "needle".to_string(),
                    mode: SearchMode::Lexical,
                    hits: if flat { hits.clone() } else { vec![] },
                    groups: if flat { vec![] } else { groups.clone() },
                    flat,
                    budget,
                    coverage: None,
                };
                format_agent_output_with_warnings(
                    &output,
                    HitContext::default(),
                    warnings,
                    written_at(),
                )
            };
            let budgets =
                |unbudgeted: usize| (300..unbudgeted).step_by(37).chain([unbudgeted + 10]);
            cuts.extend(cuts_checking_full(budgets, output_at));
        }

        assert_eq!(
            cuts,
            BTreeSet::from(["none".to_owned(), "tail".to_owned()]),
            "each cut= a search prints"
        );
    }

    #[test]
    fn search_sanitizes_previews_and_declares_recipe_visibility() {
        let output = AgentSearchOutput {
            protocol: AgentProtocolKind::Within,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Lexical,
            hits: vec![AgentOutputHit {
                render_options: AgentHitRenderOptions {
                    tool_results: true,
                    ..AgentHitRenderOptions::default()
                },
                ..lexical_tool_hit(
                    "ch_1234abcd5678",
                    "safe\u{1b}[31mtitle",
                    1.0,
                    "tool\u{1b}]0;title\u{7} result",
                    MessageRange::single(1),
                    MessageRange::single(1),
                )
            }],
            groups: vec![],
            flat: true,
            budget: None,
            coverage: None,
        };

        let rendered = format_agent_output(&output);

        assert!(!rendered.contains('\u{1b}'));
        assert!(rendered.contains(" : safetitle\n"), "{rendered}");
        assert!(rendered.contains(" | tool result\n"), "{rendered}");
        assert!(rendered.contains("tools=false tool-results=true thinking=false subagents=false"));
    }

    /// Sixty sessions with two dialogue chunks each.
    fn ranked_semantic_corpus(chunk_hits: ChunkHits) -> RankedHits {
        const QUERY_EMBEDDING: [f32; 2] = [1.0, 0.5];
        let varied = |seed: usize| vec![(seed % 11) as f32 - 5.0, (seed % 7) as f32 - 3.0];
        let chunk = |conversation_index: usize, chunk_index: usize, embedding: Vec<f32>| {
            PreparedChunk::new(EmbeddedChunk {
                conversation_index,
                session: format!("{conversation_index}"),
                chunk_index,
                text: format!("evidence {conversation_index} {chunk_index}"),
                message_range: MessageRange::single(chunk_index + 1),
                embedding: embedding.into(),
            })
        };
        let mut chunks = Vec::new();
        for index in 0..60 {
            for chunk_index in 0..2 {
                chunks.push(chunk(
                    index,
                    chunk_index,
                    varied(index * 7 + chunk_index * 3),
                ));
            }
        }
        crate::semantic::rank::rank_prepared(
            "evidence",
            &QUERY_EMBEDDING,
            &chunks.iter().collect::<Vec<_>>(),
            chunk_hits,
            &crate::semantic::types::SemanticCancellationToken::new(),
        )
        .unwrap()
    }

    #[test]
    fn semantic_and_hybrid_output_need_only_top_conversations_chunk_hits() {
        let conversations = (0..60)
            .map(|index| conversation(&format!("{index}.jsonl"), &format!("title {index}")))
            .collect::<Vec<_>>();
        let inputs = conversations
            .iter()
            .enumerate()
            .map(|(index, conversation)| AgentConversationInput {
                conversation,
                resolved: resolved(&format!("{index}.jsonl")),
                original_index: index,
            })
            .collect::<Vec<_>>();
        let every_chunk = ranked_semantic_corpus(ChunkHits::TopConversations(usize::MAX));
        let lexical = |inputs: &[AgentConversationInput<'_>]| AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "evidence".to_string(),
            mode: SearchMode::Lexical,
            hits: [0, 59]
                .into_iter()
                .map(|index| {
                    lexical_dialogue_hit(
                        &inputs[index].resolved.reference.canonical(),
                        "title",
                        10.0,
                        "lexical evidence",
                        MessageRange::single(1),
                        MessageRange::single(1),
                    )
                })
                .collect(),
            groups: Vec::new(),
            flat: true,
            budget: None,
            coverage: None,
        };

        for flat in [false, true] {
            let request = global_request("evidence", SearchMode::Semantic, 3, flat);
            let top = ranked_semantic_corpus(ChunkHits::TopConversations(request.top));
            assert_eq!(
                format_agent_output(&run_global_semantic_search(&request, &inputs, &top)),
                format_agent_output(&run_global_semantic_search(&request, &inputs, &every_chunk)),
                "semantic, flat={flat}"
            );

            let request = global_request("evidence", SearchMode::Hybrid, 3, flat);
            let top = ranked_semantic_corpus(ChunkHits::TopConversations(
                modality_candidate_depth(&request),
            ));
            let lexical_order = [0, 59].map(|index| inputs[index].resolved.reference.canonical());
            assert_eq!(
                format_agent_output(&run_global_hybrid_search(
                    &request,
                    lexical(&inputs).hits,
                    None,
                    &lexical_order,
                    &[],
                    &top,
                    &inputs
                )),
                format_agent_output(&run_global_hybrid_search(
                    &request,
                    lexical(&inputs).hits,
                    None,
                    &lexical_order,
                    &[],
                    &every_chunk,
                    &inputs
                )),
                "hybrid, flat={flat}"
            );
        }
    }

    #[test]
    fn grouped_semantic_search_collects_until_top_conversations() {
        let conv_a = conversation("a.jsonl", "title a");
        let conv_b = conversation("b.jsonl", "title b");
        let input_a = AgentConversationInput {
            conversation: &conv_a,
            resolved: resolved("a.jsonl"),
            original_index: 0,
        };
        let input_b = AgentConversationInput {
            conversation: &conv_b,
            resolved: resolved("b.jsonl"),
            original_index: 1,
        };
        let request = AgentSearchRequest {
            query: "semantic".to_string(),
            top: 2,
            cli_mode: Some(SearchMode::Semantic),
            config_mode: None,
            tui_semantic_search: None,
            flat: false,
            hits_per_conversation: 2,
            retrieval_hits_per_conversation: None,
            all_hits: false,
            budget: None,
            session_offset: 0,
            window: TimeFilter::default(),
        };
        let mut hits = (1..=20)
            .map(|index| semantic_hit(0, MessageRange::single(index), "first", 1.0))
            .collect::<Vec<_>>();
        hits.push(semantic_hit(1, MessageRange::single(1), "second", 0.1));
        let expected = vec![
            input_a.resolved.reference.canonical(),
            input_b.resolved.reference.canonical(),
        ];

        let output = run_global_semantic_search(&request, &[input_a, input_b], &ranked_hits(hits));

        assert_eq!(
            output
                .groups
                .iter()
                .map(|group| group.conversation_ref.clone())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn duplicate_uuid_search_records_keep_project_identity() {
        let filename = format!("{TEST_UUID}.jsonl");
        let conversations = vec![
            conversation(&format!("project-a/{filename}"), "needle a"),
            conversation(&format!("project-b/{filename}"), "needle b"),
        ];
        let keys = vec![
            AgentConversationKey::new(
                "project-a",
                &filename,
                PathBuf::from(format!("project-a/{filename}")),
            ),
            AgentConversationKey::new(
                "project-b",
                &filename,
                PathBuf::from(format!("project-b/{filename}")),
            ),
        ];
        let request = global_request("needle", SearchMode::Lexical, 2, false);

        let output = run_global_lexical_search(&request, &conversations, &keys, &[0, 1], |_| {
            Ok(transcript(vec![message(
                1,
                AgentMessageRole::User,
                "needle evidence",
            )]))
        })
        .unwrap();

        assert_eq!(output.groups.len(), 2);
        assert_eq!(
            output.groups[0].conversation_uuid,
            output.groups[1].conversation_uuid
        );
        assert_ne!(output.groups[0].project_id, output.groups[1].project_id);
        assert_ne!(
            output.groups[0].conversation_ref,
            output.groups[1].conversation_ref
        );
    }

    #[test]
    fn global_lexical_loads_only_bounded_shortlist_for_evidence() {
        let conversations = (0..60)
            .map(|index| conversation(&format!("session-{index}.jsonl"), "needle title"))
            .collect::<Vec<_>>();
        let keys = conversations
            .iter()
            .map(|conversation| {
                AgentConversationKey::new(
                    "project-a",
                    conversation.path.file_name().unwrap().to_string_lossy(),
                    conversation.path.clone(),
                )
            })
            .collect::<Vec<_>>();
        let ranked = (0..60).collect::<Vec<_>>();
        let request = global_request("needle", SearchMode::Lexical, 3, false);
        let loads = std::sync::atomic::AtomicUsize::new(0);

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |_| {
            loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(transcript(vec![message(
                1,
                AgentMessageRole::User,
                "needle evidence",
            )]))
        })
        .unwrap();

        assert_eq!(output.hits.len(), 3);
        assert!(loads.into_inner() <= 3 + read_pool());
        assert_eq!(
            output.coverage,
            Some(SessionCoverage {
                matched: 60,
                offset: 0,
                searched: 3,
                failed: 0,
            })
        );
    }

    /// How many sessions a search may read past those it needs.
    fn read_pool() -> usize {
        crate::agent::ordered_scan::ScanPools::for_this_machine().reads
    }

    fn numbered_sessions(count: usize) -> (Vec<Conversation>, Vec<AgentConversationKey>) {
        let conversations = (0..count)
            .map(|index| conversation(&format!("session-{index}.jsonl"), "needle title"))
            .collect::<Vec<_>>();
        let keys = conversations
            .iter()
            .map(|conversation| {
                AgentConversationKey::new(
                    "project-a",
                    conversation.path.file_name().unwrap().to_string_lossy(),
                    conversation.path.clone(),
                )
            })
            .collect();
        (conversations, keys)
    }

    fn needle_transcript() -> AgentTranscript {
        transcript(vec![message(1, AgentMessageRole::User, "needle evidence")])
    }

    #[test]
    fn grouped_search_reports_sessions_it_searched_and_next_offset() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let request = global_request("needle", SearchMode::Lexical, 3, false);

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |_| {
            Ok(needle_transcript())
        })
        .unwrap();
        let rendered = format_agent_output(&output);

        assert!(
            rendered.contains("sessions matched=60 offset=0 searched=3 failed=0\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("continue search offset=3 mode=lexical action=rerun-with-offset\n"),
            "{rendered}"
        );
    }

    #[test]
    fn failed_read_and_session_no_longer_cached_are_reported_apart_and_count_as_failed() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60)
            .map(|index| RankedSession {
                index,
                score: 1.0,
                matched_fields: MatchedFields::default(),
            })
            .collect::<Vec<_>>();
        let request = global_request("needle", SearchMode::Lexical, 3, false);
        let unreadable = conversations[1].path.clone();
        let no_longer_cached = conversations[2].path.clone();

        let run = run_global_lexical_search_reporting(
            &request,
            &conversations,
            &keys,
            &ranked,
            SessionReader {
                read: |_, key: &AgentConversationKey| {
                    if key.path == unreadable {
                        Err(AppError::Io(std::io::Error::other("unreadable")))
                    } else if key.path == no_longer_cached {
                        Ok(None)
                    } else {
                        Ok(Some(needle_transcript().into()))
                    }
                },
                bytes: |_, key: &AgentConversationKey| key.transcript_bytes,
            },
            None,
        )
        .unwrap();
        let output = run.output;

        assert_eq!(
            run.failed_reads
                .iter()
                .map(|(key, _)| &key.path)
                .collect::<Vec<_>>(),
            [&unreadable],
            "the unreadable session is a failed read"
        );
        assert_eq!(
            run.no_longer_cached
                .iter()
                .map(|key| &key.path)
                .collect::<Vec<_>>(),
            [&no_longer_cached],
            "the session no longer in the session cache is reported apart"
        );
        assert_eq!(
            output.coverage,
            Some(SessionCoverage {
                matched: 60,
                offset: 0,
                searched: 5,
                failed: 2,
            }),
            "both sessions count as failed, and three more are searched in their places"
        );
        let formatted = format_agent_output(&output);
        assert!(
            formatted.contains("continue search offset=5 mode=lexical action=rerun-with-offset\n"),
            "the next page starts after the five sessions searched: {formatted}"
        );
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

    #[test]
    fn session_matching_only_outside_window_doesnt_take_place() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let mut request = global_request("needle", SearchMode::Lexical, 3, false);
        request.window = window_from_15_40_to_15_45();
        // The 55 best-ranked sessions match only before the window.
        let matching_inside = conversations[55..]
            .iter()
            .map(|conversation| conversation.path.clone())
            .collect::<std::collections::HashSet<_>>();

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |key| {
            let written = if matching_inside.contains(&key.path) {
                "2026-10-14T15:42:00Z"
            } else {
                "2026-10-14T15:30:00Z"
            };
            Ok(transcript(vec![text_message_at(
                1,
                AgentMessageRole::User,
                "needle evidence",
                written,
            )]))
        })
        .unwrap();

        assert_eq!(output.groups.len(), 3);
        assert_eq!(
            output.coverage,
            Some(SessionCoverage {
                matched: 60,
                offset: 0,
                searched: 58,
                failed: 0,
            })
        );
    }

    /// The sessions at `order`, ranked in that order, each scored 1 below the
    /// one before it. The title of each session of `matched_in_title`
    /// contains a term.
    fn ranked_with_titles_matched(
        order: &[usize],
        matched_in_title: &[usize],
    ) -> Vec<RankedSession> {
        order
            .iter()
            .enumerate()
            .map(|(place, &index)| RankedSession {
                index,
                score: (order.len() - place) as f64,
                matched_fields: MatchedFields {
                    title: matched_in_title.contains(&index),
                    ..MatchedFields::default()
                },
            })
            .collect()
    }

    /// The lexical run of `request` over `ranked`, read by
    /// [`needle_transcript`] except the sessions of `without_needle`, whose
    /// message doesn't contain the needle.
    fn run_with_sessions_without_needle(
        request: &AgentSearchRequest,
        conversations: &[Conversation],
        keys: &[AgentConversationKey],
        ranked: &[RankedSession],
        without_needle: &[usize],
    ) -> LexicalSearchRun {
        let without_needle = without_needle
            .iter()
            .map(|&index| conversations[index].path.clone())
            .collect::<Vec<_>>();
        run_global_lexical_search_reporting(
            request,
            conversations,
            keys,
            ranked,
            SessionReader {
                read: |_, key: &AgentConversationKey| {
                    Ok(Some(
                        if without_needle.contains(&key.path) {
                            transcript(vec![message(1, AgentMessageRole::User, "other words")])
                        } else {
                            needle_transcript()
                        }
                        .into(),
                    ))
                },
                bytes: |_, key: &AgentConversationKey| key.transcript_bytes,
            },
            None,
        )
        .unwrap()
    }

    /// The inputs of `conversations`, each at its index.
    fn inputs_of<'a>(
        conversations: &'a [Conversation],
        keys: &[AgentConversationKey],
    ) -> Vec<AgentConversationInput<'a>> {
        crate::agent::refs::resolved_conversations_for_keys(keys)
            .into_iter()
            .zip(conversations)
            .enumerate()
            .map(|(index, (resolved, conversation))| AgentConversationInput {
                conversation,
                resolved,
                original_index: index,
            })
            .collect()
    }

    #[test]
    fn session_without_hits_matched_in_title_is_listed_at_its_rank_and_counts_toward_top() {
        let (conversations, keys) = numbered_sessions(3);
        let request = global_request("needle", SearchMode::Lexical, 2, false);

        let run = run_with_sessions_without_needle(
            &request,
            &conversations,
            &keys,
            &ranked_with_titles_matched(&[0, 1, 2], &[0]),
            &[0],
        );
        let rendered = format_agent_output(&run.output);

        assert_eq!(
            run.output
                .groups
                .iter()
                .map(|group| (group.session.as_str(), group.hits.len()))
                .collect::<Vec<_>>(),
            [("session-0.jsonl", 0), ("session-1.jsonl", 1)],
            "the first session is listed without hits and takes one of the two places"
        );
        assert!(
            rendered.contains("sessions matched=3 offset=0 searched=2 failed=0\n"),
            "the search stops once two sessions are listed: {rendered}"
        );
        assert!(
            rendered.contains(" score=3.000000 hits=0 total=0 matched-in=title : needle title\n"),
            "the record names the title as the field containing a term: {rendered}"
        );
        let reference = &run.output.groups[0].conversation_ref;
        assert!(
            rendered.contains(&format!(
                "read ref={reference}:m1 tools=false tool-results=false thinking=false subagents=false\n"
            )),
            "the recipe reads the session's one message: {rendered}"
        );
    }

    /// A group listing session `reference` without hits, `fields` containing
    /// a term, its own thread three messages long.
    fn group_without_hits_in(reference: &str, fields: MatchedFields) -> AgentConversationGroup {
        AgentConversationGroup {
            conversation_ref: reference.to_string(),
            project_id: "pr_test".to_string(),
            conversation_uuid: test_uuid(reference),
            session: "session.jsonl".to_string(),
            title: "title".to_string(),
            score: 1.0,
            total_hits: 0,
            hits: Vec::new(),
            field_match: Some(FieldMatch {
                fields,
                first_message: HitAddresses {
                    hit: crate::agent::refs::ThreadRange::one(
                        crate::agent::refs::Thread::Parent,
                        1,
                    ),
                    last_readable: 3,
                },
                render_options: AgentHitRenderOptions::default(),
                flat_place: None,
            }),
        }
    }

    fn grouped_output(
        groups: Vec<AgentConversationGroup>,
        budget: Option<usize>,
    ) -> AgentSearchOutput {
        AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Hybrid,
            hits: Vec::new(),
            groups,
            flat: false,
            budget,
            coverage: None,
        }
    }

    #[test]
    fn record_names_each_field_containing_term_in_ranking_order() {
        let rendered = format_agent_output(&grouped_output(
            vec![
                group_without_hits_in(
                    "ch_a",
                    MatchedFields {
                        title: true,
                        summary: false,
                        project: true,
                    },
                ),
                group_without_hits_in(
                    "ch_b",
                    MatchedFields {
                        title: true,
                        summary: true,
                        project: true,
                    },
                ),
            ],
            None,
        ));

        for record in [
            "ref=ch_a score=1.000000 hits=0 total=0 matched-in=title,project : title\n",
            "ref=ch_b score=1.000000 hits=0 total=0 matched-in=title,summary,project : title\n",
        ] {
            assert!(
                rendered.contains(record),
                "the fields follow title, summary, project, joined by commas: {rendered}"
            );
        }
    }

    #[test]
    fn budget_keeps_session_without_hits_with_its_recipe_after_hit_without_recipe() {
        let semantic_without_recipe = AgentOutputHit {
            addresses: None,
            ..semantic_dialogue_hit(
                "ch_a",
                "title",
                0.9,
                "semantic preview",
                MessageRange::single(1),
                MessageRange::single(1),
            )
        };
        let in_title = MatchedFields {
            title: true,
            ..MatchedFields::default()
        };
        // A budget truncates session c's records before session b's.
        let groups = vec![
            AgentConversationGroup {
                field_match: None,
                total_hits: 1,
                hits: vec![semantic_without_recipe],
                ..group_without_hits_in("ch_a", MatchedFields::default())
            },
            group_without_hits_in("ch_b", in_title),
            group_without_hits_in("ch_c", in_title),
        ];
        let full = format_agent_output(&grouped_output(groups.clone(), None))
            .chars()
            .count();

        for budget in (100..full + 100).step_by(5) {
            let rendered = format_agent_output(&grouped_output(groups.clone(), Some(budget)));
            assert_eq!(
                rendered.contains("ref=ch_b score="),
                rendered.contains("read ref=ch_b:m1..m2 "),
                "the session without hits prints with its recipe or not at all, budget {budget}: {rendered}"
            );
        }
    }

    fn flat_output(
        hits: Vec<AgentOutputHit>,
        groups: Vec<AgentConversationGroup>,
    ) -> AgentSearchOutput {
        AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: "needle".to_string(),
            mode: SearchMode::Lexical,
            hits,
            groups,
            flat: true,
            budget: None,
            coverage: None,
        }
    }

    fn in_title() -> MatchedFields {
        MatchedFields {
            title: true,
            ..MatchedFields::default()
        }
    }

    /// The ranks of the sessions `references` names, in that order.
    fn ranks_in_order(references: &[&str]) -> HashMap<String, usize> {
        let ranking = references
            .iter()
            .map(|reference| RankedConversation {
                conversation_ref: reference.to_string(),
                score: 1.0,
            })
            .collect::<Vec<_>>();
        session_ranks(&[], &[], GroupOrder::Ranking(&ranking))
    }

    /// Flat output of sessions ranked ch_a, ch_b, ch_c, ch_d, at most `top`
    /// entries: ch_a and ch_c have hits, ch_c's first hit the best; ch_b and
    /// ch_d are listed without hits.
    fn flat_output_ranked_a_to_d(top: usize) -> AgentSearchOutput {
        let (hits, groups) = list_flat(
            vec![
                dialogue_hit_at("ch_c", 1),
                dialogue_hit_at("ch_a", 2),
                dialogue_hit_at("ch_c", 3),
            ],
            vec![
                group_without_hits_in("ch_b", in_title()),
                group_without_hits_in("ch_d", in_title()),
            ],
            &ranks_in_order(&["ch_a", "ch_b", "ch_c", "ch_d"]),
            top,
        );
        flat_output(hits, groups)
    }

    #[test]
    fn flat_output_lists_two_sessions_without_hits_before_same_hit() {
        let (hits, groups) = list_flat(
            vec![dialogue_hit_at("ch_c", 1)],
            vec![
                group_without_hits_in("ch_a", in_title()),
                group_without_hits_in("ch_b", in_title()),
            ],
            &ranks_in_order(&["ch_a", "ch_b", "ch_c"]),
            10,
        );
        let rendered = format_agent_output(&flat_output(hits, groups));

        assert_eq!(
            per_hit_records(&rendered),
            [
                "title ch_a",
                "read",
                "title ch_b",
                "read",
                "title ch_c",
                "hit",
                "read"
            ],
            "a and b precede c's hit in rank order: {rendered}"
        );
    }

    #[test]
    fn flat_lexical_search_orders_sessions_with_tied_hits_by_rank() {
        let (conversations, keys) = numbered_sessions(2);
        let refs = crate::agent::refs::resolved_conversations_for_keys(&keys)
            .iter()
            .map(|resolved| resolved.reference.canonical())
            .collect::<Vec<_>>();
        // The session whose reference sorts last ranks first.
        let order = if refs[0] > refs[1] { [0, 1] } else { [1, 0] };
        let ranked = ranked_with_titles_matched(&order, &[]);
        let titles_at_top = |top| {
            let request = global_request("needle", SearchMode::Lexical, top, true);
            let run =
                run_with_sessions_without_needle(&request, &conversations, &keys, &ranked, &[]);
            per_hit_records(&format_agent_output(&run.output))
                .into_iter()
                .filter(|record| record.starts_with("title "))
                .collect::<Vec<_>>()
        };
        let title = |index: usize| format!("title {}", refs[index]);

        assert_eq!(
            titles_at_top(10),
            [title(order[0]), title(order[1])],
            "the tied hits print in the sessions' rank order"
        );
        assert_eq!(
            titles_at_top(1),
            [title(order[0])],
            "--top 1 prints the first-ranked session"
        );
    }

    #[test]
    fn flat_output_lists_session_without_hits_before_first_session_ranked_below_it() {
        let rendered = format_agent_output(&flat_output_ranked_a_to_d(10));

        assert_eq!(
            rendered.strip_prefix(&format!(
                "protocol agent-search mode=lexical cut=none chars=none policy=per-hit hits=3{}\n",
                tz_now()
            )),
            Some(concat!(
                "query text=needle hits=3\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_b matched-in=title : title\n",
                "read ref=ch_b:m1..m2 tools=false tool-results=false thinking=false subagents=false\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_c : title of ch_c\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_c anchors=ma_0000000000000000 source=lexical score=9.000000 hit=m1 | hit 1\n",
                "read ref=ch_c:m1 hit=m1 tools=false tool-results=false thinking=false subagents=false\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a : title of ch_a\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a anchors=ma_0000000000000000 source=lexical score=8.000000 hit=m2 | hit 2\n",
                "read ref=ch_a:m1..m2 hit=m2 tools=false tool-results=false thinking=false subagents=false\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_c anchors=ma_0000000000000000 source=lexical score=7.000000 hit=m3 | hit 3\n",
                "read ref=ch_c:m2..m3 hit=m3 tools=false tool-results=false thinking=false subagents=false\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_d matched-in=title : title\n",
                "read ref=ch_d:m1..m2 tools=false tool-results=false thinking=false subagents=false\n",
            )),
            "b precedes c, the first session ranked below it, and d, ranked last, follows every hit"
        );
    }

    #[test]
    fn flat_session_without_hits_counts_toward_top() {
        let rendered = format_agent_output(&flat_output_ranked_a_to_d(2));

        assert_eq!(
            per_hit_records(&rendered),
            ["title ch_b", "read", "title ch_c", "hit", "read"],
            "session b takes the first of the two places: {rendered}"
        );
    }

    #[test]
    fn flat_lexical_search_lists_first_ranked_session_without_hits_alone_at_top_one() {
        let (conversations, keys) = numbered_sessions(3);
        let ranked = ranked_with_titles_matched(&[0, 1, 2], &[0]);
        let rendered_at_top = |top| {
            let request = global_request("needle", SearchMode::Lexical, top, true);
            let run =
                run_with_sessions_without_needle(&request, &conversations, &keys, &ranked, &[0]);
            format_agent_output(&run.output)
        };

        let first = rendered_at_top(1);
        let session = crate::agent::refs::resolved_conversations_for_keys(&keys)[0]
            .reference
            .canonical();
        assert_eq!(
            per_hit_records(&first),
            [format!("title {session}"), "read".to_string()],
            "--top 1 lists the first-ranked session alone: {first}"
        );
        assert!(
            first.contains(&format!(
                " ref={session} matched-in=title : needle title\nread ref={session}:m1 "
            )),
            "the record names the title as the field containing a term: {first}"
        );
        assert_eq!(
            per_hit_records(&rendered_at_top(2))[..2],
            [format!("title {session}"), "read".to_string()],
            "the session listed without hits precedes the hit of the session ranked below it"
        );
    }

    #[test]
    fn flat_hybrid_search_lists_session_without_hits_at_its_fused_rank() {
        let (conversations, keys) = numbered_sessions(2);
        let request = global_request("needle", SearchMode::Hybrid, 3, true);
        let lexical = run_with_sessions_without_needle(
            &hybrid_lexical_request(&request),
            &conversations,
            &keys,
            &ranked_with_titles_matched(&[0, 1], &[0]),
            &[0],
        );
        let without_hits = lexical.groups_without_hits[0].conversation_ref.clone();
        let fusion_hits = lexical.fusion_hits.expect("the lexical half is flat");
        let with_hits = fusion_hits[0].conversation_ref.clone();

        let output = run_global_hybrid_search(
            &request,
            fusion_hits,
            lexical.output.coverage,
            &lexical.session_order,
            &lexical.groups_without_hits,
            &ranked_hits(Vec::new()),
            &[],
        );
        let rendered = format_agent_output(&output);

        assert_eq!(
            per_hit_records(&rendered),
            [
                format!("title {without_hits}"),
                "read".to_string(),
                format!("title {with_hits}"),
                "hit".to_string(),
                "read".to_string()
            ],
            "the session listed without hits shares the first lexical rank and precedes the \
             session with hits there: {rendered}"
        );
    }

    /// A lexical hit at message `ordinal` of session `reference`, its line
    /// of `origin`, scored as [`dialogue_hit_at`] scores it.
    fn hit_on_line(reference: &str, ordinal: usize, origin: SearchOrigin) -> AgentOutputHit {
        AgentOutputHit {
            line: Some(LineFacts {
                origin,
                place: crate::search::hit_lines::LinePlace::Stop,
                terms: 1,
                term_count: 1,
                result: None,
            }),
            ..dialogue_hit_at(reference, ordinal)
        }
    }

    /// The output of a hybrid search at `--top` `top`, `flat` or grouped,
    /// without semantic hits, of sessions ranked lexically ch_a, ch_b, ch_c:
    /// ch_a has a hit in a prompt, ch_b is listed without hits, and ch_c has a
    /// hit in a prompt and a hit in an edit with a lower lexical score.
    fn hybrid_output_of_prompt_title_and_edit(flat: bool, top: usize) -> String {
        let edit_hit = AgentOutputHit {
            evidence_source: AgentHitSource::Tool,
            ..hit_on_line("ch_c", 2, SearchOrigin::Wrote)
        };
        format_agent_output(&run_global_hybrid_search(
            &global_request("needle", SearchMode::Hybrid, top, flat),
            vec![
                hit_on_line("ch_a", 1, SearchOrigin::Said),
                hit_on_line("ch_c", 1, SearchOrigin::Said),
                edit_hit,
            ],
            None,
            &["ch_a", "ch_b", "ch_c"].map(String::from),
            &[group_without_hits_in("ch_b", in_title())],
            &ranked_hits(Vec::new()),
            &[],
        ))
    }

    #[test]
    fn flat_hybrid_search_prints_hits_by_fused_score_before_origin() {
        let rendered = hybrid_output_of_prompt_title_and_edit(true, 10);

        assert_eq!(
            rendered.strip_prefix(&format!(
                "protocol agent-search mode=hybrid cut=none chars=none policy=per-hit hits=3{}\n",
                tz_now()
            )),
            Some(concat!(
                "query text=needle hits=3\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a : title of ch_a\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a anchors=ma_0000000000000000 source=lexical origin=said score=0.016393 hit=m1 | hit 1\n",
                "read ref=ch_a:m1 hit=m1 tools=false tool-results=false thinking=false subagents=false\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_b matched-in=title : title\n",
                "read ref=ch_b:m1..m2 tools=false tool-results=false thinking=false subagents=false\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_c : title of ch_c\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_c anchors=ma_0000000000000000 source=tool origin=wrote score=0.016129 hit=m2 | hit 2\n",
                "read ref=ch_c:m1..m2 hit=m2 tools=false tool-results=false thinking=false subagents=false\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_c anchors=ma_0000000000000000 source=lexical origin=said score=0.016129 hit=m1 | hit 1\n",
                "read ref=ch_c:m1 hit=m1 tools=false tool-results=false thinking=false subagents=false\n",
            )),
            "a's prompt hit, fused first, precedes the edit hit of c, ranked below b; c's hits, \
             of one fused score, print by origin: {rendered}"
        );
    }

    #[test]
    fn flat_hybrid_search_at_top_one_prints_fused_first_session_alone() {
        let rendered = hybrid_output_of_prompt_title_and_edit(true, 1);

        assert_eq!(
            rendered.strip_prefix(&format!(
                "protocol agent-search mode=hybrid cut=none chars=none policy=per-hit hits=1{}\n",
                tz_now()
            )),
            Some(concat!(
                "query text=needle hits=1\n",
                "title project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a : title of ch_a\n",
                "hit project=pr_test uuid=12345678-1234-4234-9234-123456789abc ref=ch_a anchors=ma_0000000000000000 source=lexical origin=said score=0.016393 hit=m1 | hit 1\n",
                "read ref=ch_a:m1 hit=m1 tools=false tool-results=false thinking=false subagents=false\n",
            )),
            "`--top 1` prints a's records and no other session's: {rendered}"
        );
    }

    /// The session of each `title` record of `rendered`, a flat output.
    fn titled_refs(rendered: &str) -> Vec<String> {
        per_hit_records(rendered)
            .into_iter()
            .filter_map(|record| record.strip_prefix("title ").map(str::to_owned))
            .collect()
    }

    /// The session of each `conversation` record of `rendered`, a grouped
    /// output.
    fn conversation_refs(rendered: &str) -> Vec<String> {
        rendered
            .lines()
            .filter(|line| line.starts_with("conversation rank="))
            .filter_map(|record| crate::agent::test_support::atom(record, "ref"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn flat_hybrid_search_names_sessions_in_grouped_order() {
        let flat = titled_refs(&hybrid_output_of_prompt_title_and_edit(true, 10));
        let grouped = conversation_refs(&hybrid_output_of_prompt_title_and_edit(false, 10));

        assert_eq!(
            grouped,
            ["ch_a", "ch_b", "ch_c"],
            "grouped output lists a, b, c"
        );
        assert_eq!(
            flat, grouped,
            "flat output names the sessions in grouped order"
        );
    }

    #[test]
    fn flat_hybrid_search_prints_hits_of_tied_sessions_by_session_in_grouped_order() {
        let (conversations, keys) = numbered_sessions(2);
        let inputs = inputs_of(&conversations, &keys);
        let refs = inputs
            .iter()
            .map(|input| input.resolved.reference.canonical())
            .collect::<Vec<_>>();
        // Grouped output orders sessions of one score by reference: the
        // session ranked semantically alone is the one sorting first.
        let (semantic, lexical) = if refs[0] < refs[1] { (0, 1) } else { (1, 0) };
        let tool_hit = |ordinal, origin| AgentOutputHit {
            evidence_source: AgentHitSource::Tool,
            ..hit_on_line(&refs[lexical], ordinal, origin)
        };
        let output = |flat| {
            format_agent_output(&run_global_hybrid_search(
                &global_request("needle", SearchMode::Hybrid, 10, flat),
                vec![
                    tool_hit(1, SearchOrigin::Wrote),
                    tool_hit(2, SearchOrigin::Read),
                ],
                None,
                std::slice::from_ref(&refs[lexical]),
                &[],
                &ranked_hits(vec![
                    semantic_hit(semantic, MessageRange::single(1), "needle evidence", 0.9),
                    semantic_hit(semantic, MessageRange::single(2), "needle again", 0.8),
                ]),
                &inputs,
            ))
        };
        let flat = output(true);
        let grouped = output(false);

        let semantic_ref = &refs[semantic];
        let semantic_project = inputs[semantic].resolved.key.project_id();
        let lexical_ref = &refs[lexical];
        let lexical_hit = "project=pr_test uuid=12345678-1234-4234-9234-123456789abc";
        let semantic_hit = format!("hit project={semantic_project} uuid=none ref={semantic_ref}");
        assert_eq!(
            flat.strip_prefix(&format!(
                "protocol agent-search mode=hybrid cut=none chars=none policy=per-hit hits=4{}\n",
                tz_now()
            )),
            Some(
                [
                    "query text=needle hits=4".to_owned(),
                    format!("title project={semantic_project} uuid=none ref={semantic_ref} : needle title"),
                    format!("{semantic_hit} anchors= source=semantic score=0.016393 similarity=0.900000 word-match=0.000000 | needle evidence"),
                    format!("{semantic_hit} anchors= source=semantic score=0.016393 similarity=0.800000 word-match=0.000000 | needle again"),
                    format!("title {lexical_hit} ref={lexical_ref} : title of {lexical_ref}"),
                    format!("hit {lexical_hit} ref={lexical_ref} anchors=ma_0000000000000000 source=tool origin=wrote score=0.016393 hit=m1 | hit 1"),
                    format!("read ref={lexical_ref}:m1 hit=m1 tools=false tool-results=false thinking=false subagents=false"),
                    format!("hit {lexical_hit} ref={lexical_ref} anchors=ma_0000000000000000 source=tool origin=read score=0.016393 hit=m2 | hit 2"),
                    format!("read ref={lexical_ref}:m1..m2 hit=m2 tools=false tool-results=false thinking=false subagents=false"),
                ]
                .map(|record| record + "\n")
                .concat()
                .as_str()
            ),
            "both sessions score 1/61: the semantic session, ranked first, prints its hits \
             before the lexical session's, whose hits print by origin: {flat}"
        );
        assert_eq!(
            conversation_refs(&grouped),
            [refs[semantic].clone(), refs[lexical].clone()],
            "grouped output lists the session sorting first by reference first: {grouped}"
        );
        assert_eq!(
            titled_refs(&flat),
            conversation_refs(&grouped),
            "flat output names the sessions in grouped order"
        );
    }

    #[test]
    fn hybrid_fuses_lexical_hit_that_session_listed_without_hits_pushed_out_of_flat_output() {
        let request = global_request("needle", SearchMode::Hybrid, 3, false);
        let depth = modality_candidate_depth(&request);
        // Session 0, listed without hits, ranks first; sessions 1..=depth have
        // one hit each, more hits than the lexical half's flat output keeps
        // beside session 0.
        let (conversations, keys) = numbered_sessions(depth + 1);
        let lexical = run_with_sessions_without_needle(
            &hybrid_lexical_request(&request),
            &conversations,
            &keys,
            &ranked_with_titles_matched(&(0..=depth).collect::<Vec<_>>(), &[0]),
            &[0],
        );
        let last = crate::agent::refs::resolved_conversations_for_keys(&keys)[depth]
            .reference
            .canonical();
        assert!(
            !lexical
                .output
                .hits
                .iter()
                .any(|hit| hit.conversation_ref == last),
            "the lexical half's output leaves out the last session's hit"
        );

        let output = run_global_hybrid_search(
            &request,
            lexical.fusion_hits.expect("the lexical half is flat"),
            lexical.output.coverage,
            &lexical.session_order,
            &lexical.groups_without_hits,
            &ranked_hits(vec![semantic_hit(
                depth,
                MessageRange::single(1),
                "needle evidence",
                0.9,
            )]),
            &inputs_of(&conversations, &keys),
        );

        let fused = output
            .groups
            .iter()
            .find(|group| group.conversation_ref == last)
            .unwrap_or_else(|| panic!("the last session is listed: {output:?}"));
        assert_eq!(
            fused.score,
            rrf_score(Some(depth), Some(1)),
            "the last session's lexical hit is fused with its semantic hit"
        );
    }

    #[test]
    fn budget_keeps_flat_session_without_hits_with_its_recipe() {
        let output = flat_output_ranked_a_to_d(10);
        let full = format_agent_output(&output).chars().count();

        for budget in (100..full + 100).step_by(5) {
            let rendered = format_agent_output(&AgentSearchOutput {
                budget: Some(budget),
                ..output.clone()
            });
            for session in ["ch_b", "ch_d"] {
                assert_eq!(
                    rendered.contains(&format!("ref={session} matched-in=")),
                    rendered.contains(&format!("read ref={session}:")),
                    "session {session} prints with its recipe or not at all, budget {budget}: \
                     {rendered}"
                );
            }
        }
    }

    /// The lexical run of `request` over sessions 0 to 2, ranked in order,
    /// session 0's title alone containing the needle. Session 0 has one
    /// message per time of `written`, at 15:MM on 14 October; the others one
    /// message containing the needle, written at 15:42.
    fn run_with_title_matched_session_written_at(
        request: &AgentSearchRequest,
        written: &[&str],
    ) -> LexicalSearchRun {
        let (mut conversations, keys) = numbered_sessions(3);
        let first = conversations[0].path.clone();
        let title_matched = transcript(
            written
                .iter()
                .enumerate()
                .map(|(index, minute)| {
                    text_message_at(
                        index + 1,
                        AgentMessageRole::User,
                        "other words",
                        &format!("2026-10-14T15:{minute}:00Z"),
                    )
                })
                .collect(),
        );
        conversations[0].message_times =
            crate::history::MessageTimes::of_messages(&title_matched.messages);
        run_global_lexical_search_reporting(
            request,
            &conversations,
            &keys,
            &ranked_with_titles_matched(&[0, 1, 2], &[0]),
            SessionReader {
                read: |_, key: &AgentConversationKey| {
                    Ok(Some(
                        if key.path == first {
                            title_matched.clone()
                        } else {
                            transcript(vec![text_message_at(
                                1,
                                AgentMessageRole::User,
                                "needle evidence",
                                "2026-10-14T15:42:00Z",
                            )])
                        }
                        .into(),
                    ))
                },
                bytes: |_, key: &AgentConversationKey| key.transcript_bytes,
            },
            None,
        )
        .unwrap()
    }

    #[test]
    fn session_matched_in_title_inside_window_is_listed_with_recipe_inside_it() {
        for flat in [false, true] {
            let mut request = global_request("needle", SearchMode::Lexical, 2, flat);
            request.window = window_from_15_40_to_15_45();

            let run =
                run_with_title_matched_session_written_at(&request, &["30", "42", "43", "50"]);
            let rendered = format_agent_output(&run.output);

            let reference = &run.session_order[0];
            let record = if flat {
                format!(" ref={reference} matched-in=title : needle title\n")
            } else {
                format!(
                    "ref={reference} score=3.000000 hits=0 total=0 matched-in=title : needle title\n"
                )
            };
            assert!(
                rendered.contains(&record),
                "the record names the title, flat {flat}: {rendered}"
            );
            assert!(
                rendered.contains(&format!(
                    "read ref={reference}:m2..m3 tools=false tool-results=false thinking=false \
                     subagents=false\n"
                )),
                "the recipe reads the first two messages inside the window, flat {flat}: \
                 {rendered}"
            );
        }
    }

    #[test]
    fn recipe_of_session_matched_in_title_reads_its_first_run_inside_window() {
        // The window is 15:40 to 15:45.
        let cases: [(&[&str], usize, &str, &str); 3] = [
            (
                &["30", "42", "50"],
                1,
                "m2",
                "one message inside the window",
            ),
            (
                &["30", "42", "43", "44", "50"],
                5,
                "m2..m4",
                "more messages after than the window contains",
            ),
            (
                &["30", "42", "50", "43"],
                1,
                "m2",
                "one message inside, then one outside before another inside",
            ),
        ];
        for (written, after, range, case) in cases {
            let mut request = global_request("needle", SearchMode::Lexical, 2, false);
            request.window = window_from_15_40_to_15_45();
            let run = run_with_title_matched_session_written_at(&request, written);
            let rendered = format_agent_output_with_warnings(
                &run.output,
                HitContext { before: 1, after },
                &[],
                crate::agent::test_support::written_at(),
            );

            let reference = &run.session_order[0];
            assert!(
                rendered.contains(&format!("read ref={reference}:{range} tools=false ")),
                "{case}: the recipe reads {range}: {rendered}"
            );
        }
    }

    /// The groups of a hybrid search of `ranked` without semantic hits, the
    /// sessions of `without_needle` listed without lexical hits: each
    /// group's session, hits and score.
    fn hybrid_groups_of(
        ranked: &[RankedSession],
        without_needle: &[usize],
    ) -> Vec<(String, usize, f64)> {
        let (conversations, keys) = numbered_sessions(ranked.len());
        let request = global_request("needle", SearchMode::Hybrid, 3, false);
        let lexical = run_with_sessions_without_needle(
            &hybrid_lexical_request(&request),
            &conversations,
            &keys,
            ranked,
            without_needle,
        );
        run_global_hybrid_search(
            &request,
            lexical.fusion_hits.expect("the lexical half is flat"),
            lexical.output.coverage,
            &lexical.session_order,
            &lexical.groups_without_hits,
            &ranked_hits(Vec::new()),
            &[],
        )
        .groups
        .into_iter()
        .map(|group| (group.session, group.hits.len(), group.score))
        .collect()
    }

    #[test]
    fn hybrid_lists_session_without_hits_before_next_session_with_lexical_hit() {
        assert_eq!(
            hybrid_groups_of(&ranked_with_titles_matched(&[0, 1], &[0]), &[0]),
            [
                ("session-0.jsonl".to_string(), 0, rrf_score(Some(1), None)),
                ("session-1.jsonl".to_string(), 1, rrf_score(Some(1), None)),
            ],
            "the session with a hit keeps its lexical rank"
        );
    }

    #[test]
    fn hybrid_sessions_without_hits_at_one_score_keep_rank_order() {
        let (_, keys) = numbered_sessions(3);
        let references = crate::agent::refs::resolved_conversations_for_keys(&keys)
            .iter()
            .map(|resolved| resolved.reference.canonical())
            .collect::<Vec<_>>();
        // Ranked against the order of their references.
        let order = if references[0] < references[1] {
            [1, 0, 2]
        } else {
            [0, 1, 2]
        };

        let sessions = hybrid_groups_of(&ranked_with_titles_matched(&order, &[0, 1]), &[0, 1])
            .into_iter()
            .map(|(session, _, _)| session)
            .collect::<Vec<_>>();

        assert_eq!(
            sessions,
            order.map(|index| format!("session-{index}.jsonl")),
            "both sessions without hits score at lexical rank 1 and keep their rank order"
        );
    }

    #[test]
    fn hybrid_session_without_lexical_hits_fuses_its_semantic_hit_at_its_lexical_rank() {
        let (conversations, keys) = numbered_sessions(2);
        let inputs = inputs_of(&conversations, &keys);
        let request = global_request("needle", SearchMode::Hybrid, 3, false);
        let lexical = run_with_sessions_without_needle(
            &hybrid_lexical_request(&request),
            &conversations,
            &keys,
            &ranked_with_titles_matched(&[0, 1], &[0]),
            &[0],
        );
        // The session with a lexical hit ranks first semantically too; the
        // session without lexical hits has a weak semantic hit.
        let semantic = ranked_hits(vec![
            semantic_hit(1, MessageRange::single(1), "needle evidence", 0.9),
            semantic_hit(0, MessageRange::single(1), "other words", 0.1),
        ]);

        let output = run_global_hybrid_search(
            &request,
            lexical.fusion_hits.expect("the lexical half is flat"),
            lexical.output.coverage,
            &lexical.session_order,
            &lexical.groups_without_hits,
            &semantic,
            &inputs,
        );

        assert_eq!(
            output
                .groups
                .iter()
                .map(|group| (
                    group.session.as_str(),
                    group.hits.len(),
                    group.score,
                    group.field_match.is_some()
                ))
                .collect::<Vec<_>>(),
            [
                ("session-1.jsonl", 1, rrf_score(Some(1), Some(1)), false),
                ("session-0.jsonl", 1, rrf_score(Some(1), Some(2)), false),
            ],
            "the semantic hit takes lexical rank 1, the next session's; that session's score is \
             unchanged"
        );
    }

    #[test]
    fn flat_exact_search_opens_one_page_of_matching_sessions() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let opened = Mutex::new(Vec::new());
        let request = global_request("needle", SearchMode::Exact, 3, true);

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |key| {
            opened.lock().unwrap().push(key.path.clone());
            Ok(needle_transcript())
        })
        .unwrap();

        let mut opened = opened.into_inner().unwrap();
        opened.sort();
        let mut first_page = conversations[..50]
            .iter()
            .map(|conversation| conversation.path.clone())
            .collect::<Vec<_>>();
        first_page.sort();
        assert_eq!(opened, first_page);
        assert_eq!(
            output.coverage,
            Some(SessionCoverage {
                matched: 60,
                offset: 0,
                searched: 50,
                failed: 0,
            })
        );
        assert!(
            format_agent_output(&output)
                .contains("continue search offset=50 mode=exact action=rerun-with-offset\n")
        );
    }

    #[test]
    fn offset_searches_matching_sessions_after_it() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let opened = Mutex::new(Vec::new());
        let mut request = global_request("needle", SearchMode::Exact, 3, true);
        request.session_offset = 50;

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |key| {
            opened.lock().unwrap().push(key.path.clone());
            Ok(needle_transcript())
        })
        .unwrap();

        let mut opened = opened.into_inner().unwrap();
        opened.sort();
        let mut last_page = conversations[50..]
            .iter()
            .map(|conversation| conversation.path.clone())
            .collect::<Vec<_>>();
        last_page.sort();
        assert_eq!(opened, last_page);
        assert_eq!(
            output.coverage,
            Some(SessionCoverage {
                matched: 60,
                offset: 50,
                searched: 10,
                failed: 0,
            })
        );
        assert!(!format_agent_output(&output).contains("continue search"));
    }

    #[test]
    fn hybrid_reports_its_lexical_coverage_and_lexical_next_page() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let request = global_request("needle", SearchMode::Hybrid, 3, false);
        let lexical = run_global_lexical_search(
            &hybrid_lexical_request(&request),
            &conversations,
            &keys,
            &ranked,
            |_| Ok(needle_transcript()),
        )
        .unwrap();
        let lexical_order = crate::agent::refs::resolved_conversations_for_keys(&keys)
            .iter()
            .map(|resolved| resolved.reference.canonical())
            .collect::<Vec<_>>();

        let output = run_global_hybrid_search(
            &request,
            lexical.hits,
            lexical.coverage,
            &lexical_order,
            &[],
            &ranked_hits(Vec::new()),
            &[],
        );
        let rendered = format_agent_output(&output);

        assert!(
            rendered.contains("sessions matched=60 offset=0 searched=50 failed=0\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("continue search offset=50 mode=lexical action=rerun-with-offset\n"),
            "{rendered}"
        );
    }

    #[test]
    fn hybrid_search_with_offset_runs_lexical() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let mut request = global_request("needle", SearchMode::Hybrid, 3, false);
        request.session_offset = 50;

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |_| {
            Ok(needle_transcript())
        })
        .unwrap();

        assert_eq!(request.mode(), SearchMode::Lexical);
        assert_eq!(output.mode, SearchMode::Lexical);
        assert_eq!(output.coverage.unwrap().offset, 50);
    }

    #[test]
    fn hybrid_search_without_offset_stays_hybrid() {
        let request = global_request("needle", SearchMode::Hybrid, 3, false);

        assert_eq!(request.mode(), SearchMode::Hybrid);
    }

    #[test]
    fn search_for_hits_reads_no_further_ahead_than_read_pool() {
        let (conversations, keys) = numbered_sessions(60);
        let ranked = (0..60).collect::<Vec<_>>();
        let mut request = global_request("needle", SearchMode::Lexical, 4, true);
        request.retrieval_hits_per_conversation = Some(2);
        let loads = std::sync::atomic::AtomicUsize::new(0);

        let output = run_global_lexical_search(&request, &conversations, &keys, &ranked, |_| {
            loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(transcript(vec![
                message(1, AgentMessageRole::User, "needle one"),
                message(2, AgentMessageRole::User, "needle two"),
            ]))
        })
        .unwrap();

        assert_eq!(output.hits.len(), 4);
        assert_eq!(output.coverage.unwrap().searched, 2);
        assert!(loads.into_inner() <= 2 + read_pool());
    }

    #[test]
    fn slow_read_doesnt_change_which_sessions_give_hits() {
        let (conversations, keys) = numbered_sessions(12);
        let ranked = (0..12).collect::<Vec<_>>();
        let request = global_request("needle", SearchMode::Lexical, 2, false);
        let highest_ranked = [conversations[0].path.clone(), conversations[1].path.clone()];

        let with_slow_reads =
            run_global_lexical_search(&request, &conversations, &keys, &ranked, |key| {
                if highest_ranked.contains(&key.path) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(needle_transcript())
            })
            .unwrap();
        let with_instant_reads =
            run_global_lexical_search(&request, &conversations, &keys, &ranked, |_| {
                Ok(needle_transcript())
            })
            .unwrap();

        assert_eq!(with_slow_reads, with_instant_reads);
        let mut group_paths = with_slow_reads
            .groups
            .iter()
            .map(|group| group.session.clone())
            .collect::<Vec<_>>();
        group_paths.sort();
        assert_eq!(group_paths, ["session-0.jsonl", "session-1.jsonl"]);
        assert_eq!(with_slow_reads.coverage.unwrap().searched, 2);
    }

    #[test]
    fn flat_top_counts_ranked_message_hits_and_keeps_same_conversation_hits() {
        let conversations = vec![conversation("session.jsonl", "needle title")];
        let keys = vec![AgentConversationKey::new(
            "project-a",
            "session.jsonl",
            PathBuf::from("session.jsonl"),
        )];
        let request = global_request("needle", SearchMode::Lexical, 2, true);

        let output = run_global_lexical_search(&request, &conversations, &keys, &[0], |_| {
            Ok(transcript(vec![
                message(1, AgentMessageRole::User, "needle one"),
                message(2, AgentMessageRole::User, "needle two"),
                message(3, AgentMessageRole::User, "needle three"),
            ]))
        })
        .unwrap();

        assert_eq!(output.hits.len(), 2);
        assert!(output.groups.is_empty());
        assert_eq!(
            output.hits[0].conversation_ref,
            output.hits[1].conversation_ref
        );
        assert_ne!(output.hits[0].hit_range, output.hits[1].hit_range);
    }

    #[test]
    fn hybrid_lexical_candidates_bound_evidence_per_conversation() {
        let conversations = vec![
            conversation("a.jsonl", "needle a"),
            conversation("b.jsonl", "needle b"),
            conversation("c.jsonl", "needle c"),
        ];
        let keys = conversations
            .iter()
            .map(|conversation| {
                AgentConversationKey::new(
                    "project-a",
                    conversation.path.file_name().unwrap().to_string_lossy(),
                    conversation.path.clone(),
                )
            })
            .collect::<Vec<_>>();
        let mut request = global_request("needle", SearchMode::Lexical, 2, true);
        request.retrieval_hits_per_conversation = Some(1);

        let output = run_global_lexical_search(&request, &conversations, &keys, &[0, 1, 2], |_| {
            Ok(transcript(vec![
                message(1, AgentMessageRole::User, "needle one"),
                message(2, AgentMessageRole::User, "needle two"),
            ]))
        })
        .unwrap();

        assert_eq!(output.hits.len(), 2);
        assert_eq!(output.coverage.unwrap().searched, 2);
        assert_ne!(
            output.hits[0].conversation_ref,
            output.hits[1].conversation_ref
        );
    }

    #[test]
    fn grouped_top_counts_conversations_and_keeps_per_conversation_hits() {
        let conversations = vec![
            conversation("a.jsonl", "needle a"),
            conversation("b.jsonl", "needle b"),
        ];
        let keys = conversations
            .iter()
            .map(|conversation| {
                AgentConversationKey::new(
                    "project-a",
                    conversation.path.file_name().unwrap().to_string_lossy(),
                    conversation.path.clone(),
                )
            })
            .collect::<Vec<_>>();
        let request = global_request("needle", SearchMode::Lexical, 1, false);

        let output = run_global_lexical_search(&request, &conversations, &keys, &[0, 1], |_| {
            Ok(transcript(vec![
                message(1, AgentMessageRole::User, "needle one"),
                message(2, AgentMessageRole::User, "needle two"),
            ]))
        })
        .unwrap();

        assert_eq!(output.groups.len(), 1);
        assert_eq!(output.groups[0].hits.len(), 2);
        assert_eq!(output.coverage.unwrap().searched, 1);
    }

    #[test]
    fn hybrid_keeps_semantic_only_candidate_outside_lexical_candidates() {
        let conv_a = conversation("a.jsonl", "title a");
        let conv_b = conversation("b.jsonl", "title b");
        let inputs = vec![
            AgentConversationInput {
                conversation: &conv_a,
                resolved: resolved("a.jsonl"),
                original_index: 0,
            },
            AgentConversationInput {
                conversation: &conv_b,
                resolved: resolved("b.jsonl"),
                original_index: 1,
            },
        ];
        let lexical_hit = lexical_dialogue_hit(
            &inputs[0].resolved.reference.canonical(),
            "title a",
            10.0,
            "literal candidate",
            MessageRange::single(1),
            MessageRange::single(1),
        );
        let request = global_request("concept", SearchMode::Hybrid, 2, false);

        let output = run_global_hybrid_search(
            &request,
            vec![lexical_hit],
            None,
            &[inputs[0].resolved.reference.canonical()],
            &[],
            &ranked_hits(vec![semantic_hit(
                1,
                MessageRange::single(4),
                "conceptual candidate",
                0.9,
            )]),
            &inputs,
        );

        assert_eq!(output.groups.len(), 2);
        assert!(
            output
                .groups
                .iter()
                .any(|group| group.conversation_ref == inputs[1].resolved.reference.canonical())
        );
    }

    #[test]
    fn hybrid_fuses_identity_before_ordering_distinct_hits() {
        let lexical = vec![
            lexical_dialogue_hit(
                "ch_a",
                "title",
                10.0,
                "same preview",
                MessageRange::single(1),
                MessageRange::single(1),
            ),
            lexical_dialogue_hit(
                "ch_a",
                "title",
                9.0,
                "same preview",
                MessageRange::single(2),
                MessageRange::single(2),
            ),
        ];
        let semantic = vec![semantic_dialogue_hit(
            "ch_a",
            "title",
            0.9,
            "semantic preview",
            MessageRange::single(1),
            MessageRange::single(1),
        )];

        let hits = hybrid_hits(lexical, semantic, 10);

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].source, AgentHitKind::Hybrid);
        assert_eq!(hits[0].hit_range, MessageRange::single(1));
        assert_eq!(hits[1].hit_range, MessageRange::single(2));
    }

    #[test]
    fn flat_unicode_budget_preserves_visibility_recipes() {
        let mut request = global_request("needle", SearchMode::Lexical, 2, true);
        request.budget = Some(900);
        let candidate_hits = (1..=2)
            .map(|ordinal| AgentOutputHit {
                semantic_score_breakdown: Some(SemanticScoreBreakdown::new(0.769, 1.0)),
                source: AgentHitKind::Hybrid,
                render_options: AgentHitRenderOptions {
                    tool_results: true,
                    ..AgentHitRenderOptions::default()
                },
                ..lexical_tool_hit(
                    "ch_a",
                    "unicode title",
                    2.0 - ordinal as f64,
                    &"🙂".repeat(300),
                    MessageRange::single(ordinal),
                    MessageRange::single(ordinal),
                )
            })
            .collect();
        let FinalHits { hits, groups, .. } = finalize_global_hits(
            candidate_hits,
            Vec::new(),
            &request,
            GroupOrder::FirstHitScore,
            HitOrder::Score,
        );
        let rendered = format_agent_output(&AgentSearchOutput {
            protocol: AgentProtocolKind::Search,
            target: None,
            query: request.query.clone(),
            mode: SearchMode::Lexical,
            hits,
            groups,
            flat: true,
            budget: request.budget,
            coverage: None,
        });

        assert!(rendered.chars().count() <= 900);
        assert!(rendered.contains("cut=tail"));
        assert!(rendered.contains("tool-results=true"));
        assert!(rendered.contains("similarity=0.769000 word-match=1.000000"));
        assert_eq!(
            rendered
                .lines()
                .filter(|line| line.starts_with("hit "))
                .count(),
            rendered
                .lines()
                .filter(|line| line.starts_with("read "))
                .count()
        );
    }
}
