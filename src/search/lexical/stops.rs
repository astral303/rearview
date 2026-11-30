//! The lines of a session's texts the viewer's `n` and `N` stop on, matched
//! as the session list matches: each word at the start of a word, in any
//! order, and each quoted phrase or word containing `_` as exact text. A stop is
//! a line containing every term; in a session without one, a line containing
//! the most terms. The ranking's line bonus counts its lines with the same
//! matcher.

use super::CountedTerms;
use super::raw::{Counts, RawMatcher, RawQuery, SearchedText, line_around};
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
        let terms = CountedTerms::of_query(&ParsedQuery::parse(query));
        let word_chars = terms
            .words()
            .iter()
            .map(|word| word.chars().collect())
            .collect();
        Self { terms, word_chars }
    }

    /// True when the query has a word or a literal.
    pub(crate) fn has_terms(&self) -> bool {
        !self.word_chars.is_empty() || !self.terms.literals.is_empty()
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
        let mut first: Option<usize> = None;
        for (index, stop) in self.stops.iter().enumerate() {
            if first.is_none_or(|first| stop.origin.precedes(self.stops[first].origin)) {
                first = Some(index);
            }
        }
        first
    }

    /// The count of stops of each origin, by [`SearchOrigin::index`].
    pub(crate) fn count_by_origin(&self) -> [usize; SearchOrigin::ALL.len()] {
        let mut counts = [0; SearchOrigin::ALL.len()];
        for stop in &self.stops {
            counts[stop.origin.index()] += 1;
        }
        counts
    }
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
        texts: impl Iterator<Item = (SearchOrigin, &'t str)> + Clone,
        keep_going: &dyn Fn() -> bool,
    ) -> Option<SessionStops> {
        let mut matcher = self.raw.matcher();
        let mut scratch = matcher.counts();
        let mut line = matcher.counts();
        let mut stops = Vec::new();
        for (index, (origin, text)) in texts.clone().enumerate() {
            if index.is_multiple_of(TEXTS_BETWEEN_STOP_CHECKS) && !keep_going() {
                return None;
            }
            scratch.clear();
            let searched = SearchedText::new(text);
            matcher.count_searched(searched, &mut scratch);
            if !scratch.contains_every_term() {
                continue;
            }
            let _ = matcher.for_each_line_with_every_term(
                searched,
                |byte| line_around(text, byte),
                &mut line,
                |range| {
                    stops.push(Stop {
                        text: index,
                        line: range,
                        origin,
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
        self.lines_with_most_terms(&mut matcher, texts, keep_going)
    }

    /// The lines containing the most terms, when no line contains every
    /// term: every line is counted.
    fn lines_with_most_terms<'t>(
        &self,
        matcher: &mut RawMatcher<'_>,
        texts: impl Iterator<Item = (SearchOrigin, &'t str)>,
        keep_going: &dyn Fn() -> bool,
    ) -> Option<SessionStops> {
        let mut line_counts = matcher.counts();
        let mut most = 0;
        let mut stops = Vec::new();
        for (index, (origin, text)) in texts.enumerate() {
            if index.is_multiple_of(TEXTS_BETWEEN_STOP_CHECKS) && !keep_going() {
                return None;
            }
            for line in line_ranges(text) {
                line_counts.clear();
                matcher.count_searched(SearchedText::new(&text[line.clone()]), &mut line_counts);
                let terms = line_counts.distinct_terms();
                if terms == 0 || terms < most {
                    continue;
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
            }
        }
        Some(SessionStops {
            rule: StopRule::MostTerms(most),
            stops,
        })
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

/// The byte range of each line of `text`, each ending at a line feed.
fn line_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = 0;
    text.split('\n').map(move |line| {
        let range = start..start + line.len();
        start = range.end + 1;
        range
    })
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
        assert_eq!(found.count_by_origin(), [2, 1, 1, 0, 1]);
        assert_eq!(
            stops("fix", &[(Output, "none")]).first_by_precedence(),
            None
        );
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
