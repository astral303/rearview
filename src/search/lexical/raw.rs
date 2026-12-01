//! Query words counted in a search text as they occur in the text after
//! normalisation: each run of whitespace one space, lowercased, and each word
//! separator a space. The count reads the text without normalising it:
//! `agent search` passes the text as the session cache stores it, without
//! terminal codes, and the session list passes it with whitespace normalised.
//!
//! An ASCII word is found by a byte search that ignores ASCII case. Text
//! holding a character lowercasing to ASCII follows the exact path, one
//! character at a time through the normalisation, as do words outside ASCII.

use super::hit_messages::{MessageTerms, RetrievalTerms};
use crate::search::byte_search::{AsciiCaselessFinder, DOTTED_CAPITAL_I, KELVIN_SIGN};
use crate::search::literal::Literal;
use crate::text_match::{contains_cjk, is_word_separator};
use std::ops::{ControlFlow, Range};

/// The most prefix matches a word counts in a session's body.
pub(super) const PREFIX_LIMIT: usize = 10;
/// The most texts a literal counts in a query without words, where it scores
/// as a word does.
pub(super) const LITERAL_TEXT_LIMIT: usize = PREFIX_LIMIT;
/// The most adjacent pairs a session's body counts.
pub(super) const ADJACENCY_LIMIT: usize = 3;

/// The query's matches in a session's body, summed over its texts.
#[derive(Clone)]
pub(super) struct Counts {
    pub(super) contains: Vec<bool>,
    pub(super) prefixes: Vec<usize>,
    pub(super) adjacency: usize,
    /// The number of texts containing each literal, up to `literal_limit`.
    pub(super) literals: Vec<usize>,
    pub(super) has_text: bool,
    /// [`LITERAL_TEXT_LIMIT`] in a query without words; 1 in a query with
    /// words, where a literal filters.
    literal_limit: usize,
}

impl Counts {
    /// Resets every count to not found, keeping the lengths.
    pub(super) fn clear(&mut self) {
        self.contains.fill(false);
        self.prefixes.fill(0);
        self.adjacency = 0;
        self.literals.fill(0);
        self.has_text = false;
    }

    /// True when the counted text contains each word at a word start and
    /// each literal, and the query has a word or a literal.
    pub(super) fn contains_every_term(&self) -> bool {
        (!self.prefixes.is_empty() || !self.literals.is_empty())
            && self.prefixes.iter().all(|count| *count > 0)
            && self.contains_every_literal()
    }

    /// The count of the query's terms the counted text contains: each word
    /// at a word start and each literal.
    pub(super) fn distinct_terms(&self) -> usize {
        self.prefixes.iter().filter(|count| **count > 0).count()
            + self.literals.iter().filter(|texts| **texts > 0).count()
    }

    /// True when the counted texts contain each literal.
    pub(super) fn contains_every_literal(&self) -> bool {
        self.literals.iter().all(|texts| *texts > 0)
    }

    /// Adds `other`, the counts of other texts of the same session, as
    /// counting those texts after these would.
    pub(super) fn add(&mut self, other: &Counts) {
        for (found, other) in self.contains.iter_mut().zip(&other.contains) {
            *found |= *other;
        }
        for (count, other) in self.prefixes.iter_mut().zip(&other.prefixes) {
            *count = (*count + other).min(PREFIX_LIMIT);
        }
        self.adjacency = (self.adjacency + other.adjacency).min(ADJACENCY_LIMIT);
        for (texts, other) in self.literals.iter_mut().zip(&other.literals) {
            *texts = (*texts + other).min(self.literal_limit);
        }
        self.has_text |= other.has_text;
    }
}

/// A search text, or a part of one, with whether its words follow the exact
/// path.
#[derive(Clone, Copy)]
pub(super) struct SearchedText<'t> {
    text: &'t str,
    /// True when the text can contain a character outside ASCII that
    /// lowercases to ASCII: the byte search cannot see its words.
    words_need_exact_path: bool,
}

impl<'t> SearchedText<'t> {
    pub(super) fn new(text: &'t str) -> Self {
        Self::known(text, holds_character_lowercasing_to_ascii(text))
    }

    /// `text`, whose [`holds_character_lowercasing_to_ascii`] is
    /// `words_need_exact_path`.
    pub(super) fn known(text: &'t str, words_need_exact_path: bool) -> Self {
        Self {
            text,
            words_need_exact_path,
        }
    }

    pub(super) fn as_str(self) -> &'t str {
        self.text
    }

    /// The bytes `range` of the text. They follow the exact path when the
    /// text does. The exact path and the byte search count a part alike.
    fn part(self, range: Range<usize>) -> Self {
        Self {
            text: &self.text[range],
            ..self
        }
    }
}

/// The query's words, adjacent pairs and literals, with their byte searches
/// built once for every session a search scores.
pub(super) struct RawQuery<'q> {
    words: Vec<Pattern>,
    pairs: Vec<Pattern>,
    literals: &'q [Literal],
    /// [`Counts::literal_limit`].
    literal_limit: usize,
    line_anchor: LineAnchor,
}

/// The term the line check searches a text for: it counts only the lines
/// containing the term, because a line containing every term contains it.
/// A text following the exact path has every line checked.
enum LineAnchor {
    /// The longest ASCII word, by its index.
    Word(usize),
    /// The first literal, for a query without an ASCII word.
    FirstLiteral,
    /// Every line is checked.
    EveryLine,
}

impl LineAnchor {
    fn of(words: &[Pattern], literals: &[Literal]) -> Self {
        let longest_ascii_word = words
            .iter()
            .enumerate()
            .filter(|(_, word)| matches!(word.ascii, Some(AsciiForm::Word(_))))
            .max_by_key(|(_, word)| word.chars.len());
        match longest_ascii_word {
            Some((index, _)) => Self::Word(index),
            None if !literals.is_empty() => Self::FirstLiteral,
            None => Self::EveryLine,
        }
    }
}

impl<'q> RawQuery<'q> {
    /// `words` are normalised query words; each of `pairs` is two of them
    /// joined by a space.
    pub(super) fn new(words: &[&str], pairs: &[String], literals: &'q [Literal]) -> Self {
        let words = words
            .iter()
            .map(|word| Pattern::word(word))
            .collect::<Vec<_>>();
        Self {
            line_anchor: LineAnchor::of(&words, literals),
            pairs: pairs.iter().map(|pair| Pattern::pair(pair)).collect(),
            literals,
            literal_limit: if words.is_empty() {
                LITERAL_TEXT_LIMIT
            } else {
                1
            },
            words,
        }
    }

    /// The first byte at or after `from` of a line of `text` that can contain
    /// every term: where the line anchor next occurs, or `from` when every
    /// line is checked.
    fn line_candidate(&self, text: SearchedText<'_>, from: usize) -> Option<usize> {
        match self.line_anchor {
            LineAnchor::Word(index) => self.next_occurrence(text, index, from),
            LineAnchor::FirstLiteral => self.next_occurrence(text, self.words.len(), from),
            LineAnchor::EveryLine => Some(from),
        }
    }

    pub(super) fn literals(&self) -> &'q [Literal] {
        self.literals
    }

    /// The terms a message must hold to be a hit message under `terms`.
    pub(super) fn required_terms(&self, terms: &RetrievalTerms) -> MessageTerms {
        match terms {
            RetrievalTerms::WordsAndLiterals => MessageTerms {
                words: MessageTerms::first(self.words.len()),
                literals: MessageTerms::first(self.literals.len()),
            },
            RetrievalTerms::Phrase(phrase) => MessageTerms {
                words: 0,
                literals: MessageTerms::bits(
                    self.literals.iter().map(|literal| phrase.contains(literal)),
                ),
            },
        }
    }

    /// A matcher for one session's texts.
    pub(super) fn matcher(&self) -> RawMatcher<'_> {
        RawMatcher {
            query: self,
            word_states: self.words.iter().map(PatternState::new).collect(),
            pair_states: self.pairs.iter().map(PatternState::new).collect(),
            prefixes_before: Vec::with_capacity(self.words.len()),
            literals_before: Vec::with_capacity(self.literals.len()),
            next_occurrences: Vec::with_capacity(self.words.len() + self.literals.len()),
        }
    }

    /// The first byte at or after `from` where a term occurs in `text`: an
    /// ASCII word anywhere its bytes occur, ignoring ASCII case, and a
    /// literal where a match starts. `term_index` indexes the words, then
    /// the literals. `from` itself when the byte search can't find the term:
    /// a word outside ASCII, or any term of a text following the exact path.
    /// `None` when the term doesn't occur again at or after `from`, or
    /// `from` is past the end of `text`.
    fn next_occurrence(
        &self,
        text: SearchedText<'_>,
        term_index: usize,
        from: usize,
    ) -> Option<usize> {
        if from > text.text.len() {
            return None;
        }
        if text.words_need_exact_path {
            return Some(from);
        }
        match self.words.get(term_index) {
            Some(word) => match &word.ascii {
                Some(AsciiForm::Word(finder)) => finder.find(text.text.as_bytes(), from),
                _ => Some(from),
            },
            None => self.literals[term_index - self.words.len()]
                .first_match_start_without_capitals(&text.text[from..])
                .map(|start| from + start),
        }
    }
}

/// A query matched against one session's texts, with the state the exact
/// path keeps while it scans one text.
pub(super) struct RawMatcher<'a> {
    query: &'a RawQuery<'a>,
    word_states: Vec<PatternState>,
    pair_states: Vec<PatternState>,
    /// Each word's and each literal's count before the text
    /// [`Self::count_and_find_every_term`] counted last.
    prefixes_before: Vec<usize>,
    literals_before: Vec<usize>,
    /// Each term's next occurrence in the text
    /// [`Self::for_each_line_with_a_term`] reads.
    next_occurrences: Vec<Option<usize>>,
}

impl RawMatcher<'_> {
    pub(super) fn counts(&self) -> Counts {
        Counts {
            contains: vec![false; self.query.words.len()],
            prefixes: vec![0; self.query.words.len()],
            adjacency: 0,
            literals: vec![0; self.query.literals.len()],
            has_text: false,
            literal_limit: self.query.literal_limit,
        }
    }

    /// The terms `text`, whose counts are `counts`, holds as `agent search`'s
    /// retrieval matches a message: a word starting a word of the text, or a
    /// word holding CJK anywhere in it, and a literal inside it. Unlike
    /// `counts`, a literal starting or ending with whitespace also matches
    /// the whitespace at the text's edges, as it matches a message's part.
    pub(super) fn message_terms(&self, text: &str, counts: &Counts) -> MessageTerms {
        let words = self
            .query
            .words
            .iter()
            .zip(counts.prefixes.iter().zip(&counts.contains))
            .map(|(word, (&prefixes, &contains))| prefixes > 0 || (word.holds_cjk && contains));
        let literals =
            self.query
                .literals
                .iter()
                .zip(&counts.literals)
                .map(|(literal, &in_trimmed_text)| {
                    in_trimmed_text > 0 || (has_edge_whitespace(literal) && literal.matches(text))
                });
        MessageTerms {
            words: MessageTerms::bits(words),
            literals: MessageTerms::bits(literals),
        }
    }

    /// True when a line of `text` contains every term of the query
    /// ([`Counts::contains_every_term`] of the line's own counts). `line_at`
    /// gives the byte range of the line containing a byte. Counts only the
    /// lines containing the query's line anchor, when it has one. `scratch`
    /// receives each counted line's counts.
    pub(super) fn has_line_with_every_term(
        &mut self,
        text: SearchedText<'_>,
        line_at: impl Fn(usize) -> Range<usize>,
        scratch: &mut Counts,
    ) -> bool {
        self.for_each_line_with_every_term(text, line_at, scratch, |_| ControlFlow::Break(()))
            .is_break()
    }

    /// Calls `on_line` with the byte range of each line of `text` containing
    /// every term of the query, in order, until it breaks. Counts lines as
    /// [`Self::has_line_with_every_term`] does.
    pub(super) fn for_each_line_with_every_term(
        &mut self,
        text: SearchedText<'_>,
        line_at: impl Fn(usize) -> Range<usize>,
        scratch: &mut Counts,
        mut on_line: impl FnMut(Range<usize>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let query = self.query;
        let mut from = 0;
        while from <= text.text.len() {
            let Some(candidate) = query.line_candidate(text, from) else {
                return ControlFlow::Continue(());
            };
            let line = line_at(candidate);
            scratch.clear();
            self.count_searched(text.part(line.clone()), scratch);
            if scratch.contains_every_term() {
                on_line(line.clone())?;
            }
            from = line.end + 1;
        }
        ControlFlow::Continue(())
    }

    /// Calls `on_line` with the byte range and the counts of each line of
    /// `text` containing an occurrence of a term
    /// ([`RawQuery::next_occurrence`]), in order, until it breaks. `line_at`
    /// gives the byte range of the line containing a byte. `scratch`
    /// receives each counted line's counts.
    pub(super) fn for_each_line_with_a_term(
        &mut self,
        text: SearchedText<'_>,
        line_at: impl Fn(usize) -> Range<usize>,
        scratch: &mut Counts,
        mut on_line: impl FnMut(Range<usize>, &Counts) -> ControlFlow<()>,
    ) {
        let query = self.query;
        let mut next = std::mem::take(&mut self.next_occurrences);
        next.clear();
        next.extend(
            (0..query.words.len() + query.literals.len())
                .map(|term_index| query.next_occurrence(text, term_index, 0)),
        );
        while let Some(candidate) = next.iter().flatten().min().copied() {
            let line = line_at(candidate);
            scratch.clear();
            self.count_searched(text.part(line.clone()), scratch);
            if on_line(line.clone(), scratch).is_break() {
                break;
            }
            let from = line.end + 1;
            for (term_index, at) in next.iter_mut().enumerate() {
                if at.is_some_and(|at| at < from) {
                    *at = query.next_occurrence(text, term_index, from);
                }
            }
        }
        self.next_occurrences = next;
    }

    /// Adds `text` to `counts` as [`Self::count`] does. Returns true when
    /// `text` alone contains every term of the query
    /// ([`Counts::contains_every_term`] of its own counts). A term at its
    /// limit in `counts` is not counted: `text` is searched for it once,
    /// after the counted terms, and only while no term is missing. `scratch`
    /// receives `text`'s own counts when such a word follows the exact path.
    pub(super) fn count_and_find_every_term(
        &mut self,
        text: SearchedText<'_>,
        counts: &mut Counts,
        scratch: &mut Counts,
    ) -> bool {
        self.prefixes_before.clone_from(&counts.prefixes);
        self.literals_before.clone_from(&counts.literals);
        if !self.is_complete(counts) {
            self.count_searched(text, counts);
        }
        if self.prefixes_before.is_empty() && self.literals_before.is_empty() {
            return false;
        }
        let lacks_counted_term = |before: &[usize], after: &[usize], limit: usize| {
            before
                .iter()
                .zip(after)
                .any(|(before, after)| *before < limit && after == before)
        };
        if lacks_counted_term(&self.prefixes_before, &counts.prefixes, PREFIX_LIMIT)
            || lacks_counted_term(
                &self.literals_before,
                &counts.literals,
                counts.literal_limit,
            )
        {
            return false;
        }
        self.contains_terms_at_limit(text, counts.literal_limit, scratch)
    }

    /// True when `text` contains each term whose count before it was at its
    /// limit.
    fn contains_terms_at_limit(
        &mut self,
        text: SearchedText<'_>,
        literal_limit: usize,
        scratch: &mut Counts,
    ) -> bool {
        let query = self.query;
        for (index, word) in query.words.iter().enumerate() {
            if self.prefixes_before[index] < PREFIX_LIMIT {
                continue;
            }
            match &word.ascii {
                Some(AsciiForm::Word(finder)) if !text.words_need_exact_path => {
                    if !starts_a_word_in(text.text, finder) {
                        return false;
                    }
                }
                _ => {
                    scratch.clear();
                    self.count_searched(text, scratch);
                    return scratch.contains_every_term();
                }
            }
        }
        query
            .literals
            .iter()
            .zip(&self.literals_before)
            .all(|(literal, before)| *before < literal_limit || literal.matches(text.text.trim()))
    }

    /// True once more text cannot change `counts`.
    pub(super) fn is_complete(&self, counts: &Counts) -> bool {
        counts.has_text
            && counts.contains.iter().all(|found| *found)
            && counts.prefixes.iter().all(|count| *count == PREFIX_LIMIT)
            && (self.query.pairs.is_empty() || counts.adjacency == ADJACENCY_LIMIT)
            && counts
                .literals
                .iter()
                .all(|texts| *texts == counts.literal_limit)
    }

    /// Adds what `text` holds of the query to `counts`: one more text for
    /// each literal it contains.
    pub(super) fn count(&mut self, text: &str, counts: &mut Counts) {
        self.count_searched(SearchedText::new(text), counts);
    }

    /// [`Self::count`] of a text whose need of the exact path is known.
    pub(super) fn count_searched(&mut self, text: SearchedText<'_>, counts: &mut Counts) {
        let SearchedText {
            text,
            words_need_exact_path,
        } = text;
        let mut needs_exact_path = false;
        for (index, word) in self.query.words.iter().enumerate() {
            let state = &mut self.word_states[index];
            state.active = false;
            if counts.contains[index] && counts.prefixes[index] == PREFIX_LIMIT {
                continue;
            }
            match &word.ascii {
                Some(AsciiForm::Word(finder)) if !words_need_exact_path => {
                    count_word(text, finder, index, counts);
                }
                _ if word.may_occur_in(text) => {
                    state.active = true;
                    needs_exact_path = true;
                }
                _ => {}
            }
        }
        for (index, pair) in self.query.pairs.iter().enumerate() {
            let state = &mut self.pair_states[index];
            state.active = false;
            if counts.adjacency == ADJACENCY_LIMIT {
                continue;
            }
            match &pair.ascii {
                Some(AsciiForm::Pair { first, second }) if !words_need_exact_path => {
                    counts.adjacency = count_pair(text, first, second, counts.adjacency);
                }
                _ if pair.may_occur_in(text) => {
                    state.active = true;
                    needs_exact_path = true;
                }
                _ => {}
            }
        }
        for (index, literal) in self.query.literals.iter().enumerate() {
            if counts.literals[index] < counts.literal_limit && literal.matches(text.trim()) {
                counts.literals[index] += 1;
            }
        }
        counts.has_text |= !text.trim().is_empty();
        if needs_exact_path {
            self.count_exactly(text, counts);
        }
    }

    /// [`Self::count`] for the active patterns, by normalising `text` one
    /// character at a time.
    fn count_exactly(&mut self, text: &str, counts: &mut Counts) {
        for state in self.word_states.iter_mut().chain(&mut self.pair_states) {
            state.restart();
        }
        let words = &self.query.words;
        let pairs = &self.query.pairs;
        let word_states = &mut self.word_states;
        let pair_states = &mut self.pair_states;
        let mut previous: Option<char> = None;
        let mut feed_normalised = |ch: char, counts: &mut Counts| {
            let starts_word = previous.is_none_or(|previous| !previous.is_alphanumeric());
            previous = Some(ch);
            for (index, state) in word_states.iter_mut().enumerate() {
                if !state.active {
                    continue;
                }
                if let Some(match_starts_word) = state.feed(&words[index], ch, starts_word) {
                    counts.contains[index] = true;
                    if match_starts_word && counts.prefixes[index] < PREFIX_LIMIT {
                        counts.prefixes[index] += 1;
                    }
                }
            }
            for (index, state) in pair_states.iter_mut().enumerate() {
                if state.active
                    && state.feed(&pairs[index], ch, starts_word) == Some(true)
                    && counts.adjacency < ADJACENCY_LIMIT
                {
                    counts.adjacency += 1;
                }
            }
        };
        for_each_collapsed_char(text, |ch| {
            // The collapsed text's only whitespace is a space.
            if ch.is_ascii() {
                let is_separator = matches!(ch, ' ' | '_' | '-' | '/');
                feed_normalised(
                    if is_separator {
                        ' '
                    } else {
                        ch.to_ascii_lowercase()
                    },
                    counts,
                );
            } else if is_word_separator(ch) {
                feed_normalised(' ', counts);
            } else {
                for lower in ch.to_lowercase() {
                    feed_normalised(lower, counts);
                }
            }
        });
    }
}

/// A query word or adjacent pair, normalised.
struct Pattern {
    chars: Vec<char>,
    /// For each prefix of `chars`, the length of its longest proper prefix
    /// that is also its suffix: where a partial match resumes.
    resume_at: Vec<usize>,
    ascii: Option<AsciiForm>,
    holds_cjk: bool,
}

enum AsciiForm {
    Word(AsciiCaselessFinder),
    Pair {
        first: AsciiCaselessFinder,
        second: Box<[u8]>,
    },
}

impl Pattern {
    fn word(word: &str) -> Self {
        let ascii = word
            .is_ascii()
            .then(|| AsciiForm::Word(AsciiCaselessFinder::new(word.as_bytes())));
        Self::with_ascii_form(word, ascii)
    }

    fn pair(pair: &str) -> Self {
        let ascii = pair
            .is_ascii()
            .then(|| pair.split_once(' '))
            .flatten()
            .filter(|(first, second)| !first.is_empty() && !second.is_empty())
            .map(|(first, second)| AsciiForm::Pair {
                first: AsciiCaselessFinder::new(first.as_bytes()),
                second: second.as_bytes().into(),
            });
        Self::with_ascii_form(pair, ascii)
    }

    /// False when `text` cannot hold the pattern once normalised: it lacks a
    /// byte every match holds.
    fn may_occur_in(&self, text: &str) -> bool {
        match &self.ascii {
            Some(AsciiForm::Word(finder) | AsciiForm::Pair { first: finder, .. }) => {
                finder.anchor_may_occur_in(text)
            }
            None => true,
        }
    }

    fn with_ascii_form(text: &str, ascii: Option<AsciiForm>) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let mut resume_at = vec![0; chars.len()];
        let mut length = 0;
        for index in 1..chars.len() {
            while length > 0 && chars[index] != chars[length] {
                length = resume_at[length - 1];
            }
            if chars[index] == chars[length] {
                length += 1;
            }
            resume_at[index] = length;
        }
        Self {
            chars,
            resume_at,
            ascii,
            holds_cjk: contains_cjk(text),
        }
    }
}

/// A Knuth–Morris–Pratt match of one pattern against normalised characters,
/// starting again after each match, as a search from the end of the last
/// match does.
struct PatternState {
    active: bool,
    matched: usize,
    /// True for each of the last `chars.len()` characters fed that starts a
    /// word, as a ring: `next_slot` holds the oldest and receives the next.
    word_starts: Vec<bool>,
    next_slot: usize,
}

impl PatternState {
    fn new(pattern: &Pattern) -> Self {
        Self {
            active: false,
            matched: 0,
            word_starts: vec![false; pattern.chars.len()],
            next_slot: 0,
        }
    }

    fn restart(&mut self) {
        self.matched = 0;
        self.next_slot = 0;
    }

    /// `Some` when `ch` completes a match, holding whether the match starts a
    /// word.
    fn feed(&mut self, pattern: &Pattern, ch: char, starts_word: bool) -> Option<bool> {
        let length = pattern.chars.len();
        if length == 0 {
            return None;
        }
        self.word_starts[self.next_slot] = starts_word;
        self.next_slot = if self.next_slot + 1 == length {
            0
        } else {
            self.next_slot + 1
        };
        while self.matched > 0 && pattern.chars[self.matched] != ch {
            self.matched = pattern.resume_at[self.matched - 1];
        }
        if pattern.chars[self.matched] != ch {
            return None;
        }
        self.matched += 1;
        if self.matched < length {
            return None;
        }
        self.matched = 0;
        Some(self.word_starts[self.next_slot])
    }
}

/// True when `literal` starts or ends with whitespace: only then can it
/// match a text and not the text without the whitespace at its edges.
fn has_edge_whitespace(literal: &Literal) -> bool {
    literal.text().starts_with(' ') || literal.text().ends_with(' ')
}

/// True when `text` holds a character outside ASCII that lowercases to
/// ASCII: the byte search cannot see its words.
pub(super) fn holds_character_lowercasing_to_ascii(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memchr2_iter(0xC4, 0xE2, bytes).any(|index| {
        bytes[index..].starts_with(DOTTED_CAPITAL_I.as_bytes())
            || bytes[index..].starts_with(KELVIN_SIGN.as_bytes())
    })
}

/// Calls `visit` with each character of `text` as whitespace normalisation
/// leaves it: each run of whitespace one space, without leading or trailing
/// whitespace.
fn for_each_collapsed_char(text: &str, mut visit: impl FnMut(char)) {
    let mut pending_space = false;
    let mut has_visited = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && has_visited {
            visit(' ');
        }
        pending_space = false;
        has_visited = true;
        visit(ch);
    }
}

/// Adds the occurrences of the lowercase ASCII word `finder` finds in `text`
/// to the word's counts at `index`, from the left and not overlapping.
fn count_word(text: &str, finder: &AsciiCaselessFinder, index: usize, counts: &mut Counts) {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(start) = finder.find(bytes, from) {
        counts.contains[index] = true;
        if starts_word(text, start) {
            counts.prefixes[index] += 1;
            if counts.prefixes[index] == PREFIX_LIMIT {
                return;
            }
        }
        from = start + finder.needle().len();
    }
}

/// The byte range of the line of `text` containing `byte`, each line ending
/// at a line feed. A line feed ends the line before it.
pub(super) fn line_around(text: &str, byte: usize) -> Range<usize> {
    let bytes = text.as_bytes();
    let start = memchr::memrchr(b'\n', &bytes[..byte]).map_or(0, |feed| feed + 1);
    let end = memchr::memchr(b'\n', &bytes[byte..]).map_or(bytes.len(), |feed| byte + feed);
    start..end
}

/// The bytes ending a search text's lines.
#[derive(Clone, Copy, Debug)]
pub(super) enum LineBreaks<'t> {
    /// Each line feed.
    LineFeeds,
    /// The spaces whitespace normalisation put in place of line breaks, each
    /// by its offset in the text, in order.
    Spaces(&'t [u32]),
}

impl LineBreaks<'_> {
    /// The byte range of the line of `text` containing `byte`. A break ends
    /// the line before it.
    pub(super) fn line_around(self, text: &str, byte: usize) -> Range<usize> {
        match self {
            Self::LineFeeds => line_around(text, byte),
            Self::Spaces(breaks) => {
                let next = breaks.partition_point(|&line_break| (line_break as usize) < byte);
                let start = next
                    .checked_sub(1)
                    .map_or(0, |previous| breaks[previous] as usize + 1);
                let end = breaks
                    .get(next)
                    .map_or(text.len(), |&line_break| line_break as usize);
                start..end
            }
        }
    }
}

/// True when an occurrence of the lowercase ASCII word `finder` finds in
/// `text` starts a word, among the occurrences [`count_word`] counts.
fn starts_a_word_in(text: &str, finder: &AsciiCaselessFinder) -> bool {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(start) = finder.find(bytes, from) {
        if starts_word(text, start) {
            return true;
        }
        from = start + finder.needle().len();
    }
    false
}

/// `adjacency` plus the occurrences in `text` of `first`, one space after
/// normalisation, then `second`, that start a word, up to the limit.
fn count_pair(
    text: &str,
    first: &AsciiCaselessFinder,
    second: &[u8],
    mut adjacency: usize,
) -> usize {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(start) = first.find(bytes, from) {
        let second_start = separator_end(text, start + first.needle().len());
        let end = second_start.map(|second_start| second_start + second.len());
        match (second_start, end) {
            (Some(second_start), Some(end))
                if bytes
                    .get(second_start..end)
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(second)) =>
            {
                if starts_word(text, start) {
                    adjacency += 1;
                    if adjacency == ADJACENCY_LIMIT {
                        return adjacency;
                    }
                }
                from = end;
            }
            _ => from = start + 1,
        }
    }
    adjacency
}

/// The end of what normalises to one space at byte `at`: a run of
/// whitespace, or one other word separator. `None` when `at` holds neither.
fn separator_end(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    let first = rest.chars().next()?;
    if first.is_whitespace() {
        let run = rest
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
            .map_or(rest.len(), |(offset, _)| offset);
        Some(at + run)
    } else if is_word_separator(first) {
        Some(at + first.len_utf8())
    } else {
        None
    }
}

/// True when the character before byte `start` of `text` is not
/// alphanumeric, or `start` begins the text. Its normalised form is
/// alphanumeric when it is, outside LATIN CAPITAL LETTER I WITH DOT ABOVE,
/// whose text follows the exact path.
fn starts_word(text: &str, start: usize) -> bool {
    text[..start]
        .chars()
        .next_back()
        .is_none_or(|previous| !previous.is_alphanumeric())
}

#[cfg(test)]
mod tests;
