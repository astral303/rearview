//! The line `agent search` and `agent within` show for each hit message:
//! the message's first stop by precedence under the session's rule, a line
//! the viewer's next and previous match (`n`, `N`) visit; in a message
//! without one, the message's own line containing the most terms. The
//! message containing the session's first stop, the line the session list
//! shows, is the session's first hit.

use crate::error::Result;
use crate::history::sqlite_cache::{HeldCopy, ReadOrder};
use crate::search::lexical::stops::{FirstStop, SessionStops, Stop, StopQuery, StopRule};
use crate::search::{SearchOrigin, SessionHitMessages, SessionSearchTexts};
use std::collections::{BTreeMap, HashMap};

/// A hit line's place among its session's hits, in the order they sort.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinePlace {
    /// The session's first stop by precedence: the session list's line.
    ListLine,
    /// The first stop by precedence of a message, under the session's rule.
    Stop,
    /// The message's own line containing the most terms, in a message
    /// without a stop.
    OwnLine,
}

/// The line shown for a hit message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HitLine {
    pub origin: SearchOrigin,
    pub place: LinePlace,
    /// The count of the query's terms the line contains.
    pub terms: usize,
    /// The line, its whitespace normalised.
    pub text: String,
    /// The byte offset in `text` of the line's first term.
    pub first_term: usize,
    /// The first line of the tool call the line is in, when the line is a
    /// later line of a call.
    pub call: Option<String>,
    /// The place of the tool result the line is in.
    pub result: Option<ResultPlace>,
}

/// The place of a tool result's text in a session's cached copy. A search
/// reads the first line of the call it answers once it has chosen the hits
/// it prints ([`read_answered_calls`]), not for every hit message: a
/// session can have hundreds of hit messages in tool results.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ResultPlace {
    /// The generation of the copy the text was read from.
    pub generation: i64,
    /// The text's place in the session.
    pub place: ReadOrder,
}

/// The lines of one session's hit messages, found in the texts of its
/// messages the viewer shows.
pub struct HitLines {
    texts: SessionSearchTexts,
    /// The generation of the copy the texts were read from.
    generation: i64,
    /// Each text's place in the session, by its index in the viewer's order.
    places: Vec<ReadOrder>,
    stops: SessionStops,
    query: StopQuery,
    /// The viewer's indices of each message's texts, in its order, by the
    /// message's number.
    messages: HashMap<usize, Vec<usize>>,
    /// The index in `stops` of each message's first stop by precedence, by
    /// the message's number.
    first_stops: HashMap<usize, usize>,
    /// The message containing the session's first stop by precedence.
    list_line_message: Option<usize>,
}

impl HitLines {
    /// The lines of `query`'s stops in the texts of `held`'s messages
    /// numbered `ordinals`, in ascending order, those `keeps_text` keeps
    /// ([`SessionSearchTexts::read_messages`]).
    fn read(
        held: &HeldCopy<'_>,
        ordinals: &[usize],
        query: StopQuery,
        keeps_text: &dyn Fn(usize, &str) -> bool,
    ) -> Result<Self> {
        let (texts, places) = SessionSearchTexts::read_messages(held, ordinals, keeps_text)?;
        let stops = query
            .finder()
            .stops_in(&texts, &|| true)
            .expect("a search that keeps going finishes");
        let mut messages: HashMap<usize, Vec<usize>> = HashMap::new();
        for index in 0..texts.viewer_text_count() {
            if let Some(ordinal) = texts.viewer_message(index) {
                messages.entry(ordinal).or_default().push(index);
            }
        }
        let mut first_stops: HashMap<usize, usize> = HashMap::new();
        for (index, stop) in stops.stops.iter().enumerate() {
            let Some(ordinal) = texts.viewer_message(stop.text) else {
                continue;
            };
            first_stops
                .entry(ordinal)
                .and_modify(|first| {
                    if stop.origin.precedes(stops.stops[*first].origin) {
                        *first = index;
                    }
                })
                .or_insert(index);
        }
        let list_line_message = stops
            .first_by_precedence()
            .and_then(|first| texts.viewer_message(stops.stops[first].text));
        Ok(Self {
            texts,
            generation: held.generation(),
            places,
            stops,
            query,
            messages,
            first_stops,
            list_line_message,
        })
    }

    /// The query, its texts dropped.
    fn into_query(self) -> StopQuery {
        self.query
    }

    /// True when a line contains every term.
    fn has_lines_with_every_term(&self) -> bool {
        self.stops.rule == StopRule::EveryTerm && !self.stops.stops.is_empty()
    }

    /// The count of terms each stop contains; 0 without a stop.
    fn most_terms(&self) -> usize {
        match (self.stops.rule, self.stops.stops.is_empty()) {
            (_, true) => 0,
            (StopRule::EveryTerm, false) => self.term_count(),
            (StopRule::MostTerms(terms), false) => terms,
        }
    }

    /// The count of the query's terms.
    pub fn term_count(&self) -> usize {
        self.query.term_count()
    }

    /// True when the message `ordinal` contains a stop.
    pub fn contains_stop(&self, ordinal: usize) -> bool {
        self.first_stops.contains_key(&ordinal)
    }

    /// The messages containing a stop, the first `limit` by place, origin
    /// and reading order.
    fn first_stop_messages(&self, limit: usize) -> Vec<usize> {
        let mut firsts = self
            .first_stops
            .iter()
            .map(|(&ordinal, &stop)| {
                (
                    (
                        self.stop_place(ordinal),
                        self.stops.stops[stop].origin.index(),
                        stop,
                    ),
                    ordinal,
                )
            })
            .collect::<Vec<_>>();
        firsts.sort_unstable();
        firsts.truncate(limit);
        firsts.into_iter().map(|(_, ordinal)| ordinal).collect()
    }

    /// The line of the message `ordinal` when it contains a stop: its first
    /// stop by precedence.
    pub fn stop_line_of(&self, ordinal: usize) -> Option<HitLine> {
        let &index = self.first_stops.get(&ordinal)?;
        let first = FirstStop {
            rule: self.stops.rule,
            stop: self.stops.stops[index].clone(),
        };
        Some(self.hit_line(self.stop_place(ordinal), first))
    }

    /// The place of the message `ordinal`'s first stop.
    fn stop_place(&self, ordinal: usize) -> LinePlace {
        if Some(ordinal) == self.list_line_message {
            LinePlace::ListLine
        } else {
            LinePlace::Stop
        }
    }

    /// The line of the message `ordinal` when it doesn't contain a stop: its
    /// own line containing the most terms. `None` when no line of its texts
    /// contains a term. A message's own line sorts after every stop.
    pub fn own_line_of(&self, ordinal: usize) -> Option<HitLine> {
        if self.contains_stop(ordinal) {
            return None;
        }
        let first = self
            .query
            .finder()
            .first_line_at(&self.texts, self.messages.get(&ordinal)?)?;
        Some(self.hit_line(LinePlace::OwnLine, first))
    }

    /// The line `first` shows at `place`.
    fn hit_line(&self, place: LinePlace, first: FirstStop) -> HitLine {
        let FirstStop {
            rule,
            stop: Stop { text, line, origin },
        } = first;
        let whole = self.texts.viewer_text(text);
        let shown = &whole[line.clone()];
        let first_line = self.texts.viewer_first_line(text);
        let call = (origin.is_tool_call() && first_line.start != line.start)
            .then(|| whole[first_line].to_owned());
        let result = origin.is_tool_result().then(|| ResultPlace {
            generation: self.generation,
            place: self.places[text],
        });
        HitLine {
            origin,
            place,
            terms: match rule {
                StopRule::EveryTerm => self.term_count(),
                StopRule::MostTerms(terms) => terms,
            },
            first_term: self
                .query
                .finder()
                .term_ranges(shown)
                .first()
                .map_or(0, |range| range.start),
            text: shown.to_owned(),
            call,
            result,
        }
    }
}

/// The hit messages of the copy `held` and their lines: `hits`' messages,
/// each containing every term retrieval requires. In a session without a
/// line containing every term, also the first `limit` messages containing
/// a stop, and the lines found there.
///
/// Finds those stops in the messages `hits` counts at least `n` terms in,
/// for `n` from one term fewer than every term down, until a line contains
/// `n` terms: a line contains at most its message's terms.
pub(crate) fn read_hit_lines(
    held: &HeldCopy<'_>,
    hits: &SessionHitMessages,
    query: StopQuery,
    limit: usize,
) -> Result<(Vec<usize>, HitLines)> {
    let every_text = |_, _: &str| true;
    let mut lines = HitLines::read(held, &hits.ordinals, query, &every_text)?;
    if lines.has_lines_with_every_term() {
        return Ok((hits.ordinals.clone(), lines));
    }
    let mut least = lines.term_count().saturating_sub(1).min(hits.most_terms());
    while least > 0 {
        let query = lines.into_query();
        lines = HitLines::read(held, &hits.with_at_least(least), query, &every_text)?;
        if lines.most_terms() >= least {
            break;
        }
        least -= 1;
    }
    let mut hit = hits.ordinals.clone();
    hit.extend(lines.first_stop_messages(limit));
    hit.sort_unstable();
    hit.dedup();
    Ok((hit, lines))
}

/// The first line of the call each of `results` answers, by result, read
/// from `held`. A result read from another copy than `held`, and a result
/// answering a call the copy doesn't store, are left out.
pub(crate) fn read_answered_calls(
    held: &HeldCopy<'_>,
    results: &[ResultPlace],
) -> Result<BTreeMap<ResultPlace, String>> {
    let mut calls = BTreeMap::new();
    for &result in results {
        if result.generation == held.generation()
            && let Some(call) = held.answered_call_first_line(result.place)?
        {
            calls.insert(result, call);
        }
    }
    Ok(calls)
}

/// The lines of the copy `held`'s messages numbered `ordinals`, in
/// ascending order, in the texts `keeps_text` keeps: those of `agent
/// within`'s messages.
pub(crate) fn read_lines_of_messages(
    held: &HeldCopy<'_>,
    ordinals: &[usize],
    query: StopQuery,
    keeps_text: &dyn Fn(usize, &str) -> bool,
) -> Result<HitLines> {
    HitLines::read(held, ordinals, query, keeps_text)
}
