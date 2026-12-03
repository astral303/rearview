//! The lines of a session's texts the viewer's `n` and `N` stop on, matched
//! as the session list matches: each word at the start of a word, in any
//! order, and each quoted phrase or word containing `_` as exact text. A stop is
//! a line containing every term; in a session without one, a line containing
//! the most terms. The ranking's line bonus counts its lines with the same
//! matcher.

use super::CountedTerms;
use super::in_memory::SessionSearchTexts;
use super::raw::{Counts, LineBreaks, RawMatcher, RawQuery, SearchedText};
use crate::agent::refs::MessageRange;
use crate::search::SearchOrigin;
use crate::search::query::ParsedQuery;
use crate::text_match::is_word_separator;
use std::ops::{ControlFlow, Range};

/// The texts a search covers between two calls of its `keep_going`.
const TEXTS_BETWEEN_STOP_CHECKS: usize = 1024;

/// A query's terms, as the session list counts them.
pub(crate) struct StopQuery {
    terms: CountedTerms,
    /// Each word's normalised characters, for [`StopFinder::term_ranges`].
    word_chars: Vec<Vec<char>>,
}

impl StopQuery {
    pub(crate) fn parse(query: &str) -> Self {
        Self::of_terms(CountedTerms::of_query(&ParsedQuery::parse(query)))
    }

    pub(super) fn of_terms(terms: CountedTerms) -> Self {
        let word_chars = terms
            .words()
            .iter()
            .map(|word| word.chars().collect())
            .collect();
        Self { terms, word_chars }
    }

    /// True when the query has a word or a literal.
    pub(crate) fn has_terms(&self) -> bool {
        self.term_count() > 0
    }

    /// The count of the query's words and literals.
    pub(crate) fn term_count(&self) -> usize {
        self.word_chars.len() + self.terms.literals.len()
    }

    /// The query's terms with their byte searches built.
    pub(crate) fn finder(&self) -> StopFinder<'_> {
        StopFinder {
            query: self,
            raw: RawQuery::new(&self.terms.words(), &[], &self.terms.literals),
        }
    }
}

/// The rule that made a session's lines stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopRule {
    /// A stop contains every term.
    EveryTerm,
    /// No line contains every term: a stop contains this many terms, the
    /// most any line contains.
    MostTerms(usize),
}

/// One stop: the byte range of its line in its text, the text by its index
/// among the session's texts, and the text's origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stop {
    pub(crate) text: usize,
    pub(crate) line: Range<usize>,
    pub(crate) origin: SearchOrigin,
}

/// A session's stops, in the order of its texts and lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionStops {
    pub(crate) rule: StopRule,
    pub(crate) stops: Vec<Stop>,
}

impl SessionStops {
    /// The index of the first stop of the origin that precedes the others
    /// ([`SearchOrigin::precedes`]); `None` without stops.
    pub(crate) fn first_by_precedence(&self) -> Option<usize> {
        self.first_by_precedence_among(|_| true)
    }

    /// [`Self::first_by_precedence`] among the stops `is_candidate` accepts;
    /// `None` when it accepts none.
    pub(crate) fn first_by_precedence_among(
        &self,
        is_candidate: impl Fn(&Stop) -> bool,
    ) -> Option<usize> {
        let mut first: Option<usize> = None;
        for (index, stop) in self.stops.iter().enumerate() {
            if is_candidate(stop)
                && first.is_none_or(|first| stop.origin.precedes(self.stops[first].origin))
            {
                first = Some(index);
            }
        }
        first
    }
}

/// A session's first stop by precedence, and the rule that made its lines
/// stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FirstStop {
    pub(crate) rule: StopRule,
    pub(crate) stop: Stop,
}

/// A search stopped by its `keep_going` before it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stopped;

/// A text the stops are found in, with its origin and its line breaks.
#[derive(Clone, Copy)]
pub(super) struct LinedText<'t> {
    pub(super) origin: SearchOrigin,
    pub(super) text: SearchedText<'t>,
    pub(super) breaks: LineBreaks<'t>,
}

impl<'t> LinedText<'t> {
    /// `text`, of `origin`, its lines each ending at a line feed.
    fn of_line_feeds(origin: SearchOrigin, text: &'t str) -> Self {
        Self {
            origin,
            text: SearchedText::new(text),
            breaks: LineBreaks::LineFeeds,
        }
    }

    fn line_at(self) -> impl Fn(usize) -> Range<usize> + 't {
        let LinedText { text, breaks, .. } = self;
        move |byte| breaks.line_around(text.as_str(), byte)
    }
}

/// A session's text as [`StopFinder::session_stops`] counted it whole.
struct CountedText<'t> {
    text: LinedText<'t>,
    /// The count of the query's terms the whole text contains.
    terms: usize,
}

/// A [`StopQuery`] with its byte searches built, for one search.
pub(crate) struct StopFinder<'q> {
    query: &'q StopQuery,
    raw: RawQuery<'q>,
}

impl StopFinder<'_> {
    /// The stops of a session whose texts are `texts`, each with its origin,
    /// in reading order. Each text's lines end at a line feed.
    ///
    /// Calls `keep_going` before the first text and every
    /// [`TEXTS_BETWEEN_STOP_CHECKS`] texts after it; `None` once it returns
    /// false.
    pub(crate) fn session_stops<'t>(
        &self,
        texts: impl Iterator<Item = (SearchOrigin, &'t str)>,
        keep_going: &dyn Fn() -> bool,
    ) -> Option<SessionStops> {
        self.stops_of(
            texts.map(|(origin, text)| LinedText::of_line_feeds(origin, text)),
            keep_going,
        )
    }

    /// The stops of the texts of `texts` the viewer shows, in its order: each
    /// stop's text is its index there. `None` once `keep_going` returns
    /// false, as [`Self::session_stops`].
    pub(crate) fn stops_in(
        &self,
        texts: &SessionSearchTexts,
        keep_going: &dyn Fn() -> bool,
    ) -> Option<SessionStops> {
        self.stops_of(texts.viewer_texts(), keep_going)
    }

    /// [`Self::first_stop`] of the texts of `texts` the viewer shows: the
    /// stop's text is its index in the viewer's order. When `messages` is
    /// given, reads only the texts of those messages.
    pub(crate) fn first_stop_in(
        &self,
        texts: &SessionSearchTexts,
        messages: Option<&[MessageRange]>,
        line_origin: Option<SearchOrigin>,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<Option<FirstStop>, Stopped> {
        self.first_stop(
            |origin| texts.viewer_texts_of(origin, messages),
            line_origin,
            keep_going,
        )
    }

    /// The first stop by precedence of the texts of `texts` the viewer
    /// shows, when a line contains every term: [`Self::first_stop_in`]
    /// without reading for the lines containing the most terms. When
    /// `messages` is given, reads only the texts of those messages. `None`
    /// when no line contains every term.
    pub(crate) fn every_term_stop_in(
        &self,
        texts: &SessionSearchTexts,
        messages: Option<&[MessageRange]>,
        line_origin: SearchOrigin,
    ) -> Option<FirstStop> {
        self.first_line_with_every_term(
            |origin| texts.viewer_texts_of(origin, messages),
            line_origin,
        )
    }

    /// The first line by precedence of the texts the viewer shows at
    /// `indices` in `texts`, under their own rule: a line containing every
    /// term, else a line containing the most terms. `None` when no line
    /// contains a term.
    pub(crate) fn first_line_at(
        &self,
        texts: &SessionSearchTexts,
        indices: &[usize],
    ) -> Option<FirstStop> {
        self.first_stop(
            |origin| texts.viewer_texts_at(indices, origin),
            Some(SearchOrigin::ALL[0]),
            &|| true,
        )
        .expect("a search that keeps going finishes")
    }

    /// [`Self::session_stops`] of texts with their line breaks.
    fn stops_of<'t>(
        &self,
        texts: impl Iterator<Item = LinedText<'t>>,
        keep_going: &dyn Fn() -> bool,
    ) -> Option<SessionStops> {
        let mut matcher = self.raw.matcher();
        let mut scratch = matcher.counts();
        let mut line = matcher.counts();
        let mut stops = Vec::new();
        let mut counted = Vec::new();
        for (index, text) in texts.enumerate() {
            if index.is_multiple_of(TEXTS_BETWEEN_STOP_CHECKS) && !keep_going() {
                return None;
            }
            scratch.clear();
            matcher.count_searched(text.text, &mut scratch);
            counted.push(CountedText {
                text,
                terms: scratch.distinct_terms(),
            });
            if !scratch.contains_every_term() {
                continue;
            }
            let _ = matcher.for_each_line_with_every_term(
                text.text,
                text.line_at(),
                &mut line,
                |range| {
                    stops.push(Stop {
                        text: index,
                        line: range,
                        origin: text.origin,
                    });
                    ControlFlow::Continue(())
                },
            );
        }
        if !stops.is_empty() || !self.query.has_terms() {
            return Some(SessionStops {
                rule: StopRule::EveryTerm,
                stops,
            });
        }
        self.lines_with_most_terms(&mut matcher, &counted, keep_going)
    }

    /// The lines containing the most terms, when no line contains every
    /// term. Skips a text containing fewer terms than the most found so far:
    /// none of its lines can contain more. In the others, counts the lines
    /// where a term occurs, or every line when a word is outside ASCII or the
    /// text follows the exact path.
    fn lines_with_most_terms(
        &self,
        matcher: &mut RawMatcher<'_>,
        counted: &[CountedText<'_>],
        keep_going: &dyn Fn() -> bool,
    ) -> Option<SessionStops> {
        let mut line_counts = matcher.counts();
        let mut most = 0;
        let mut stops = Vec::new();
        for (index, text) in counted.iter().enumerate() {
            if index.is_multiple_of(TEXTS_BETWEEN_STOP_CHECKS) && !keep_going() {
                return None;
            }
            if text.terms == 0 || text.terms < most {
                continue;
            }
            let LinedText {
                origin,
                text: searched,
                ..
            } = text.text;
            matcher.for_each_line_with_a_term(
                searched,
                text.text.line_at(),
                &mut line_counts,
                |line, counts| {
                    let terms = counts.distinct_terms();
                    if terms == 0 || terms < most {
                        return ControlFlow::Continue(());
                    }
                    if terms > most {
                        most = terms;
                        stops.clear();
                    }
                    stops.push(Stop {
                        text: index,
                        line,
                        origin,
                    });
                    ControlFlow::Continue(())
                },
            );
        }
        Some(SessionStops {
            rule: StopRule::MostTerms(most),
            stops,
        })
    }

    /// The first stop by precedence of a session's texts:
    /// [`SessionStops::first_by_precedence`] of [`Self::stops_of`], found
    /// without finding every stop. `texts_of` gives the texts of an origin,
    /// each with its index among the session's texts, in their order.
    ///
    /// `line_origin` is the first origin, by precedence, whose texts can
    /// contain a line with every term: the session list's ranking finds it
    /// for its line bonus. `None` when no text contains such a line. The
    /// texts of the origins preceding it aren't read for such a line.
    ///
    /// Calls `keep_going` every [`TEXTS_BETWEEN_STOP_CHECKS`] texts it reads
    /// for the lines containing the most terms, and stops once it returns
    /// false.
    fn first_stop<'t, Texts>(
        &self,
        texts_of: impl Fn(SearchOrigin) -> Texts,
        line_origin: Option<SearchOrigin>,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<Option<FirstStop>, Stopped>
    where
        Texts: Iterator<Item = (usize, LinedText<'t>)>,
    {
        if let Some(stop) =
            line_origin.and_then(|origin| self.first_line_with_every_term(&texts_of, origin))
        {
            return Ok(Some(stop));
        }
        self.first_line_with_most_terms(texts_of, keep_going)
    }

    /// The first line by precedence of those containing every term, read
    /// from the texts of `line_origin` on ([`Self::first_stop`]).
    fn first_line_with_every_term<'t, Texts>(
        &self,
        texts_of: impl Fn(SearchOrigin) -> Texts,
        line_origin: SearchOrigin,
    ) -> Option<FirstStop>
    where
        Texts: Iterator<Item = (usize, LinedText<'t>)>,
    {
        if !self.query.has_terms() {
            return None;
        }
        let mut matcher = self.raw.matcher();
        let mut scratch = matcher.counts();
        let mut line = matcher.counts();
        let origins = SearchOrigin::ALL
            .into_iter()
            .filter(|origin| !origin.precedes(line_origin));
        for origin in origins {
            for (index, text) in texts_of(origin) {
                scratch.clear();
                matcher.count_searched(text.text, &mut scratch);
                if !scratch.contains_every_term() {
                    continue;
                }
                let mut first = None;
                let _ = matcher.for_each_line_with_every_term(
                    text.text,
                    text.line_at(),
                    &mut line,
                    |range| {
                        first = Some(range);
                        ControlFlow::Break(())
                    },
                );
                if let Some(range) = first {
                    return Some(FirstStop {
                        rule: StopRule::EveryTerm,
                        stop: Stop {
                            text: index,
                            line: range,
                            origin,
                        },
                    });
                }
            }
        }
        None
    }

    /// The first line by precedence of those containing the most terms, when
    /// no line contains every term. Skips a text containing no more terms
    /// than the line found so far, and stops once a line contains every term
    /// but one.
    fn first_line_with_most_terms<'t, Texts>(
        &self,
        texts_of: impl Fn(SearchOrigin) -> Texts,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<Option<FirstStop>, Stopped>
    where
        Texts: Iterator<Item = (usize, LinedText<'t>)>,
    {
        let most_possible = self.query.term_count().saturating_sub(1);
        let mut matcher = self.raw.matcher();
        let mut scratch = matcher.counts();
        let mut line_counts = matcher.counts();
        let mut first: Option<(usize, Stop)> = None;
        let most = |first: &Option<(usize, Stop)>| first.as_ref().map_or(0, |(most, _)| *most);
        let mut texts_read = 0usize;
        for origin in SearchOrigin::ALL {
            for (index, text) in texts_of(origin) {
                if most(&first) == most_possible {
                    break;
                }
                if texts_read.is_multiple_of(TEXTS_BETWEEN_STOP_CHECKS) && !keep_going() {
                    return Err(Stopped);
                }
                texts_read += 1;
                scratch.clear();
                matcher.count_searched(text.text, &mut scratch);
                if scratch.distinct_terms() <= most(&first) {
                    continue;
                }
                matcher.for_each_line_with_a_term(
                    text.text,
                    text.line_at(),
                    &mut line_counts,
                    |line, counts| {
                        let terms = counts.distinct_terms();
                        if terms > most(&first) {
                            first = Some((
                                terms,
                                Stop {
                                    text: index,
                                    line,
                                    origin,
                                },
                            ));
                        }
                        if terms == most_possible {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                );
            }
        }
        Ok(first.map(|(most, stop)| FirstStop {
            rule: StopRule::MostTerms(most),
            stop,
        }))
    }

    /// The test of a line being a stop under `rule`: it contains every term,
    /// or at least the count of terms the rule names. One matcher counts
    /// every line the test is given.
    pub(crate) fn stop_line_test(&self, rule: StopRule) -> impl FnMut(&str) -> bool + '_ {
        let mut matcher = self.raw.matcher();
        let mut counts: Counts = matcher.counts();
        move |line| {
            counts.clear();
            matcher.count_searched(SearchedText::new(line), &mut counts);
            match rule {
                StopRule::EveryTerm => counts.contains_every_term(),
                StopRule::MostTerms(most) => most > 0 && counts.distinct_terms() >= most,
            }
        }
    }

    /// The byte ranges of `text` each term matches, in order and without
    /// overlap: each word where it starts a word, after the list's
    /// normalisation, and each literal.
    pub(crate) fn term_ranges(&self, text: &str) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        if !self.query.word_chars.is_empty() {
            let normalised = NormalisedChars::of(text);
            for word in &self.query.word_chars {
                normalised.push_word_starts(word, &mut ranges);
            }
        }
        for literal in &self.query.terms.literals {
            ranges.extend(
                literal
                    .match_ranges(text)
                    .into_iter()
                    .map(|(start, end)| start..end),
            );
        }
        merged(ranges)
    }
}

/// `ranges` sorted, overlapping ranges joined.
fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| (range.start, range.end));
    let mut joined: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match joined.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => joined.push(range),
        }
    }
    joined
}

/// A text's characters as the list's normalisation leaves them, each with
/// the byte range of the character it came from: each run of whitespace one
/// space, each word separator a space, letters lowercased.
struct NormalisedChars {
    chars: Vec<(char, Range<usize>)>,
}

impl NormalisedChars {
    fn of(text: &str) -> Self {
        let mut chars: Vec<(char, Range<usize>)> = Vec::with_capacity(text.len());
        for (start, ch) in text.char_indices() {
            let source = start..start + ch.len_utf8();
            if ch.is_whitespace() || is_word_separator(ch) {
                if chars.last().is_none_or(|(last, _)| *last != ' ') || !ch.is_whitespace() {
                    chars.push((' ', source));
                }
            } else {
                chars.extend(ch.to_lowercase().map(|lower| (lower, source.clone())));
            }
        }
        Self { chars }
    }

    /// Adds the source range of each occurrence of `word` that starts a
    /// word, from the left and without overlap.
    fn push_word_starts(&self, word: &[char], ranges: &mut Vec<Range<usize>>) {
        let length = word.len();
        if length == 0 || length > self.chars.len() {
            return;
        }
        let mut index = 0;
        while index + length <= self.chars.len() {
            let starts_word = index == 0 || !self.chars[index - 1].0.is_alphanumeric();
            let candidate = &self.chars[index..index + length];
            if starts_word && candidate.iter().zip(word).all(|((ch, _), want)| ch == want) {
                ranges.push(candidate[0].1.start..candidate[length - 1].1.end);
                index += length;
            } else {
                index += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SearchOrigin::{Output, Ran, Read, Said, Wrote};

    fn stops(query: &str, texts: &[(SearchOrigin, &str)]) -> SessionStops {
        let query = StopQuery::parse(query);
        query
            .finder()
            .session_stops(texts.iter().copied(), &|| true)
            .expect("a search that keeps going finishes")
    }

    /// Each stop as its line's text.
    fn stop_lines(query: &str, texts: &[(SearchOrigin, &str)]) -> Vec<String> {
        stops(query, texts)
            .stops
            .iter()
            .map(|stop| texts[stop.text].1[stop.line.clone()].to_string())
            .collect()
    }

    fn ranges(query: &str, text: &str) -> Vec<String> {
        StopQuery::parse(query)
            .finder()
            .term_ranges(text)
            .into_iter()
            .map(|range| text[range].to_string())
            .collect()
    }

    #[test]
    fn stop_is_line_containing_every_word_in_any_order() {
        let texts = [
            (Said, "fix the version\nversion of the fix\nfix alone"),
            (Ran, "Version fix"),
        ];
        assert_eq!(
            stop_lines("fix version", &texts),
            ["fix the version", "version of the fix", "Version fix"]
        );
    }

    #[test]
    fn word_matches_only_at_word_start() {
        let texts = [(Said, "assertNotIn here\nnot_in there\nNotIn alone")];
        assert_eq!(
            stop_lines("NotIn", &texts),
            ["NotIn alone"],
            "`NotIn` starts a word only in the last line"
        );
        assert_eq!(
            ranges("notin", "assertNotIn NotIn"),
            ["NotIn"],
            "the word inside `assertNotIn` isn't coloured"
        );
    }

    #[test]
    fn word_matches_after_separator() {
        assert_eq!(
            stop_lines("release", &[(Read, "tests/test_release_notes.py")]),
            ["tests/test_release_notes.py"]
        );
        assert_eq!(
            ranges("release", "tests/test_release_notes.py"),
            ["release"]
        );
    }

    #[test]
    fn quoted_phrase_matches_inside_word_with_smart_case() {
        let texts = [(Wrote, "self.assertNotIn(x)\nself.assertnotin(y)")];
        assert_eq!(
            stop_lines("\"NotIn\"", &texts),
            ["self.assertNotIn(x)"],
            "a phrase with a capital matches its case"
        );
        assert_eq!(stop_lines("\"notin\"", &texts).len(), 2);
        assert_eq!(ranges("\"NotIn\"", "self.assertNotIn(x)"), ["NotIn"]);
    }

    #[test]
    fn word_containing_underscore_is_exact_text() {
        let texts = [(Said, "test_release_notes\ntest release notes")];
        assert_eq!(stop_lines("test_release", &texts), ["test_release_notes"]);
    }

    #[test]
    fn session_without_line_of_every_term_stops_on_lines_with_most() {
        let texts = [(Said, "alpha beta\nalpha\ngamma"), (Ran, "beta gamma")];
        let found = stops("alpha beta gamma", &texts);
        assert_eq!(found.rule, StopRule::MostTerms(2));
        assert_eq!(
            stop_lines("alpha beta gamma", &texts),
            ["alpha beta", "beta gamma"]
        );
    }

    #[test]
    fn later_text_with_more_terms_replaces_earlier_most_terms_stops() {
        let texts = [
            (Said, "alpha\ngamma"),
            (Ran, "beta"),
            (Read, "alpha beta\nbeta"),
            (Said, "gamma"),
            (Wrote, "gamma beta"),
        ];
        let found = stops("alpha beta gamma", &texts);
        assert_eq!(found.rule, StopRule::MostTerms(2));
        assert_eq!(
            found.stops,
            [
                Stop {
                    text: 2,
                    line: 0..10,
                    origin: Read,
                },
                Stop {
                    text: 4,
                    line: 0..10,
                    origin: Wrote,
                },
            ]
        );
    }

    #[test]
    fn most_terms_ties_across_texts_stop_in_text_order() {
        let texts = [
            (Wrote, "beta gamma"),
            (Ran, "alpha\ngamma"),
            (Said, "x\ngamma alpha\ny"),
            (Read, "alpha beta"),
        ];
        assert_eq!(
            stop_lines("alpha beta gamma", &texts),
            ["beta gamma", "gamma alpha", "alpha beta"],
            "a text's terms spread over its lines don't make a stop"
        );
    }

    #[test]
    fn line_with_repeated_term_is_one_stop() {
        let texts = [(Said, "beta beta beta\nalpha gamma alpha")];
        let found = stops("alpha beta gamma", &texts);
        assert_eq!(found.rule, StopRule::MostTerms(2));
        assert_eq!(
            stop_lines("alpha beta gamma", &texts),
            ["alpha gamma alpha"],
            "the line is one stop, whatever the count of its occurrences"
        );
    }

    #[test]
    fn most_terms_line_with_word_found_only_by_lowercasing_is_stop() {
        let texts = [(Said, "\u{212A}elvin\nalpha")];
        assert_eq!(
            stop_lines("kelvin alpha beta", &texts),
            ["\u{212A}elvin", "alpha"],
            "the line whose Kelvin sign lowercases to `k` is a stop"
        );
    }

    #[test]
    fn phrase_across_line_break_is_not_term_of_either_line() {
        let texts = [(Said, "alpha\nbeta gamma"), (Ran, "alpha beta")];
        assert_eq!(
            stop_lines("gamma \"alpha beta\"", &texts),
            ["beta gamma", "alpha beta"]
        );
    }

    /// Each line of `texts` as a stop would name it.
    fn every_line(texts: &[(SearchOrigin, &str)]) -> Vec<Stop> {
        let mut lines = Vec::new();
        for (index, (origin, text)) in texts.iter().enumerate() {
            let mut start = 0;
            for line in text.split('\n') {
                lines.push(Stop {
                    text: index,
                    line: start..start + line.len(),
                    origin: *origin,
                });
                start += line.len() + 1;
            }
        }
        lines
    }

    #[test]
    fn stops_are_exactly_lines_passing_their_rule() {
        let texts = [
            (Said, "fix the version\nversion alone\nnothing here"),
            (Ran, "Café au lait\ncafé fix\n"),
            (Read, "\u{130}stanbul fix\nistanbul version\nplain fix line"),
            (Wrote, "session\ncache miss\nthe session cache"),
            (Output, "Session Cache\nkelvin \u{212A}elvin"),
        ];
        let queries = [
            "fix version",
            "fix version zzz",
            "\"session cache\"",
            "\"Session Cache\" fix",
            "session cache zzz",
            "café fix",
            "lait zzz \"au lait\"",
            "istanbul fix",
            "kelvin zzz",
        ];
        let lines = every_line(&texts);
        let line_text = |stop: &Stop| &texts[stop.text].1[stop.line.clone()];
        for query in queries {
            let found = stops(query, &texts);
            let stop_query = StopQuery::parse(query);
            let finder = stop_query.finder();
            let mut is_stop = finder.stop_line_test(found.rule);
            let expected: Vec<Stop> = lines
                .iter()
                .filter(|line| is_stop(line_text(line)))
                .cloned()
                .collect();
            assert_eq!(
                found.stops, expected,
                "{query}: stops are the lines passing their rule"
            );
            if let StopRule::MostTerms(most) = found.rule {
                let mut contains_more = finder.stop_line_test(StopRule::MostTerms(most + 1));
                assert!(
                    !lines.iter().any(|line| contains_more(line_text(line))),
                    "{query}: no line contains more than {most} terms"
                );
            }
        }
    }

    #[test]
    fn query_without_any_match_or_term_has_no_stops() {
        assert!(stops("delta", &[(Said, "alpha")]).stops.is_empty());
        assert!(stops("", &[(Said, "alpha")]).stops.is_empty());
    }

    #[test]
    fn first_stop_is_first_of_preceding_origin() {
        let texts = [
            (Read, "fix"),
            (Said, "fix"),
            (Ran, "fix"),
            (Wrote, "fix one"),
            (Wrote, "fix two"),
        ];
        let found = stops("fix", &texts);
        assert_eq!(found.first_by_precedence(), Some(3));
        assert_eq!(
            stops("fix", &texts[..3]).first_by_precedence(),
            Some(1),
            "said precedes ran at the same weight"
        );
        assert_eq!(
            stops("fix", &[(Output, "none")]).first_by_precedence(),
            None
        );
    }

    fn first_stop_until(
        query: &str,
        texts: &[(SearchOrigin, &str)],
        line_origin: Option<SearchOrigin>,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<Option<FirstStop>, Stopped> {
        StopQuery::parse(query).finder().first_stop(
            |origin| {
                texts
                    .iter()
                    .enumerate()
                    .filter(move |(_, (text_origin, _))| *text_origin == origin)
                    .map(|(index, (origin, text))| (index, LinedText::of_line_feeds(*origin, text)))
            },
            line_origin,
            keep_going,
        )
    }

    fn first_stop(
        query: &str,
        texts: &[(SearchOrigin, &str)],
        line_origin: Option<SearchOrigin>,
    ) -> Option<FirstStop> {
        first_stop_until(query, texts, line_origin, &|| true)
            .expect("a search that keeps going finishes")
    }

    #[test]
    fn first_stop_of_most_terms_stops_when_keep_going_fails_and_every_term_doesnt_check_it() {
        let texts = [(Said, "alpha beta"), (Read, "alpha beta gamma")];
        assert_eq!(
            first_stop_until("alpha beta delta", &texts, None, &|| false),
            Err(Stopped),
            "the read for the lines with the most terms stops"
        );
        assert_eq!(
            first_stop_until("alpha gamma", &texts, Some(Read), &|| false)
                .map(|first| first.map(|first| first.stop.text)),
            Ok(Some(1)),
            "a line of every term is found without checking whether to keep going"
        );
    }

    #[test]
    fn first_stop_is_first_by_precedence_of_every_stop() {
        let sessions: [&[(SearchOrigin, &str)]; 6] = [
            &[
                (Said, "fix the version\nversion alone\nnothing here"),
                (Ran, "Café au lait\ncafé fix\n"),
                (Read, "\u{130}stanbul fix\nistanbul version\nplain fix line"),
                (Wrote, "session\ncache miss\nthe session cache"),
                (Output, "Session Cache\nkelvin \u{212A}elvin"),
            ],
            &[
                (Said, "alpha\ngamma"),
                (Ran, "beta"),
                (Read, "alpha beta\nbeta"),
                (Said, "gamma"),
                (Wrote, "gamma beta"),
            ],
            &[
                (Wrote, "beta gamma"),
                (Ran, "alpha\ngamma"),
                (Said, "x\ngamma alpha\ny"),
                (Read, "alpha beta"),
            ],
            &[(Said, "beta beta beta\nalpha gamma alpha")],
            &[
                (Read, "fix version"),
                (Output, "version fix"),
                (Ran, "fix\nversion"),
                (Said, "fix it\nthe fix version"),
                (Said, "version fix again"),
            ],
            &[
                (Read, "alpha beta"),
                (Said, "beta\ngamma alpha"),
                (Ran, "alpha"),
            ],
        ];
        let queries = [
            "fix version",
            "fix version zzz",
            "\"session cache\"",
            "session cache zzz",
            "café fix",
            "istanbul fix",
            "kelvin zzz",
            "alpha beta gamma",
            "alpha beta gamma delta",
            "alpha",
            "zzz",
            "",
        ];
        for texts in sessions {
            for query in queries {
                let every_stop = stops(query, texts);
                let first = every_stop.first_by_precedence();
                let expected = first.map(|index| FirstStop {
                    rule: every_stop.rule,
                    stop: every_stop.stops[index].clone(),
                });
                let line_origin = match every_stop.rule {
                    StopRule::EveryTerm => first.map(|index| every_stop.stops[index].origin),
                    StopRule::MostTerms(_) => None,
                };
                assert_eq!(
                    first_stop(query, texts, line_origin),
                    expected,
                    "{query:?} in {texts:?}: given the first origin with a line of every term"
                );
                assert_eq!(
                    first_stop(query, texts, Some(Wrote)),
                    expected,
                    "{query:?} in {texts:?}: read from the first origin on"
                );
            }
        }
    }

    #[test]
    fn stop_line_follows_rule() {
        let query = StopQuery::parse("alpha beta");
        let finder = query.finder();
        let mut every_term = finder.stop_line_test(StopRule::EveryTerm);
        assert!(every_term("beta and alpha"));
        assert!(
            !every_term("gamma"),
            "an earlier line's counts don't carry over"
        );
        assert!(!every_term("alpha"));
        let mut most_terms = finder.stop_line_test(StopRule::MostTerms(1));
        assert!(most_terms("alpha"));
        assert!(!most_terms("gamma"));
    }

    #[test]
    fn term_ranges_cover_each_occurrence_outside_ascii_too() {
        assert_eq!(
            ranges("café fix", "Café: FIX the café, prefix"),
            ["Café", "FIX", "café"]
        );
        assert_eq!(
            ranges("kelvin", "5 \u{212A}elvin"),
            ["\u{212A}elvin"],
            "the Kelvin sign lowercases to k"
        );
    }

    #[test]
    fn term_ranges_join_overlapping_terms() {
        assert_eq!(ranges("fix \"fix ver\"", "a fix version"), ["fix ver"]);
    }
}
