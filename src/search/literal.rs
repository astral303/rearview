use crate::agent::refs::MessageRange;
use crate::history::Conversation;
use crate::history::message_texts::push_separated;
use crate::search::byte_search::{AsciiCaselessFinder, NonAsciiCapitals};
#[cfg(test)]
use crate::time_filter::TimeFilter;
use chrono::{DateTime, Local};
use memchr::memmem;
use rayon::prelude::*;
use std::borrow::Borrow;
use std::ops::ControlFlow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseMode {
    Sensitive,
    Insensitive,
}

/// Quoted query text. It ignores case unless it contains an uppercase
/// letter. Each run of whitespace in it matches any run of whitespace in the
/// text, so the cached text, which collapses whitespace, and an opened
/// transcript give the same answer.
#[derive(Debug, Clone)]
pub struct Literal {
    text: String,
    case_mode: CaseMode,
    /// `text` folded for `case_mode`: the characters a match compares.
    folded: Vec<char>,
    /// For each prefix of `folded`, the length of its longest proper prefix
    /// that is also its suffix: where a partial match resumes after a
    /// mismatch.
    resume_at: Vec<usize>,
    /// `folded` split at its whitespace: each must appear in a text that
    /// contains a match.
    words: Vec<String>,
    search: LiteralSearch,
}

/// Every other field follows from these two.
impl PartialEq for Literal {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text && self.case_mode == other.case_mode
    }
}

impl Eq for Literal {}

/// The literal's search for its matches in a text.
#[derive(Debug, Clone)]
enum LiteralSearch {
    /// The literal starts and ends with a word: find its first word, then
    /// check the rest from there.
    FirstWord(WordFinders),
    /// Check that the text contains each word, when the literal has finders
    /// for them, then fold the text one character at a time.
    EachChar(Option<WordFinders>),
}

/// What a search knows of a text's dotted capitals I (`İ`) and Kelvin signs:
/// a case-insensitive literal's matches around one depend on more than the
/// text's ASCII bytes.
#[derive(Clone, Copy)]
enum TextCapitals {
    /// The search looks for them.
    Unknown,
    /// The caller knows the text contains neither.
    Absent,
}

impl TextCapitals {
    /// The byte where `text` first contains one of `matchable`.
    fn first_in(self, matchable: NonAsciiCapitals, text: &str) -> Option<usize> {
        match self {
            Self::Unknown => matchable.first_in(text),
            Self::Absent => None,
        }
    }
}

/// A finder for each of the literal's words.
#[derive(Debug, Clone)]
enum WordFinders {
    /// A case-sensitive literal's words, as written.
    Exact {
        finders: Box<[memmem::Finder<'static>]>,
    },
    /// A case-insensitive ASCII literal's words, lowercase, ignoring ASCII
    /// case.
    IgnoringAsciiCase {
        finders: Box<[AsciiCaselessFinder]>,
        capitals: NonAsciiCapitals,
    },
}

impl WordFinders {
    /// `folded` is the literal folded for `case_mode`, and `words` its words.
    fn new(case_mode: CaseMode, folded: &str, words: &[String]) -> Option<Self> {
        match case_mode {
            CaseMode::Sensitive => Some(Self::Exact {
                finders: words
                    .iter()
                    .map(|word| memmem::Finder::new(word.as_bytes()).into_owned())
                    .collect(),
            }),
            CaseMode::Insensitive if folded.is_ascii() => Some(Self::IgnoringAsciiCase {
                finders: words
                    .iter()
                    .map(|word| AsciiCaselessFinder::new(word.as_bytes()))
                    .collect(),
                capitals: NonAsciiCapitals::matchable_by(folded.as_bytes()),
            }),
            CaseMode::Insensitive => None,
        }
    }

    /// The byte where word `index` next occurs in `text` from byte `from`.
    fn find(&self, index: usize, text: &str, from: usize) -> Option<usize> {
        match self {
            Self::Exact { finders, .. } => finders[index]
                .find(&text.as_bytes()[from..])
                .map(|offset| from + offset),
            Self::IgnoringAsciiCase { finders, .. } => finders[index].find(text.as_bytes(), from),
        }
    }

    /// The characters outside ASCII whose lowercase contains a letter of a
    /// case-insensitive literal: around one of them in a text, its ASCII
    /// bytes alone cannot settle a match. `None` for a case-sensitive
    /// literal.
    fn non_ascii_capitals(&self) -> Option<NonAsciiCapitals> {
        match self {
            Self::Exact { .. } => None,
            Self::IgnoringAsciiCase { capitals, .. } => Some(*capitals),
        }
    }

    fn contains_word(&self, index: usize, text: &str) -> bool {
        self.find(index, text, 0).is_some()
    }

    /// True when `candidate`, bytes of a text, matches `word`.
    fn matches(&self, candidate: &[u8], word: &str) -> bool {
        match self {
            Self::Exact { .. } => candidate == word.as_bytes(),
            Self::IgnoringAsciiCase { .. } => candidate.eq_ignore_ascii_case(word.as_bytes()),
        }
    }
}

impl Literal {
    pub fn new(text: String) -> Self {
        let case_mode = if text.chars().any(char::is_uppercase) {
            CaseMode::Sensitive
        } else {
            CaseMode::Insensitive
        };
        Self::with_case_mode(text, case_mode)
    }

    fn with_case_mode(text: String, case_mode: CaseMode) -> Self {
        let text = collapse_whitespace(&text);
        let mut folded = Vec::with_capacity(text.len());
        for ch in text.chars() {
            match case_mode {
                CaseMode::Sensitive => folded.push(ch),
                CaseMode::Insensitive => folded.extend(ch.to_lowercase()),
            }
        }
        let resume_at = resume_positions(&folded);
        let folded_text = folded.iter().collect::<String>();
        let words: Vec<String> = folded_text
            .split(' ')
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        let finders = WordFinders::new(case_mode, &folded_text, &words);
        let search = match finders {
            Some(finders)
                if !words.is_empty() && !text.starts_with(' ') && !text.ends_with(' ') =>
            {
                LiteralSearch::FirstWord(finders)
            }
            finders => LiteralSearch::EachChar(finders),
        };
        Self {
            text,
            case_mode,
            folded,
            resume_at,
            words,
            search,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn case_mode(&self) -> CaseMode {
        self.case_mode
    }

    pub fn matches(&self, text: &str) -> bool {
        let mut found = false;
        self.scan(text, |_, _| {
            found = true;
            ControlFlow::Break(())
        });
        found
    }

    /// The byte where the first match in `text` starts, in a text without a
    /// dotted capital I (`İ`) or a Kelvin sign. Reads `text` up to about the
    /// end of the match, or to its end without one, so a search on from each
    /// match reads the text about once.
    pub fn first_match_start_without_capitals(&self, text: &str) -> Option<usize> {
        let mut first = None;
        self.scan_text(text, TextCapitals::Absent, |start, _| {
            first = Some(start);
            ControlFlow::Break(())
        });
        first
    }

    pub fn match_ranges(&self, text: &str) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        self.scan(text, |start, end| {
            ranges.push((start, end));
            ControlFlow::Continue(())
        });
        ranges
    }

    /// Calls `on_match` with the byte range of each match in `text`, left to
    /// right and not overlapping, until it breaks.
    ///
    /// A literal that starts and ends with a word, case-sensitive or ASCII,
    /// is found by searching for its first word and checking the rest from
    /// there. Around each character whose lowercase contains a letter of a
    /// case-insensitive literal, that search folds the text a match
    /// containing the character can cover one character at a time. Any other
    /// literal first checks that `text` contains each of its words, when it
    /// can, then folds `text` one character at a time.
    fn scan(&self, text: &str, on_match: impl FnMut(usize, usize) -> ControlFlow<()>) {
        self.scan_text(text, TextCapitals::Unknown, on_match);
    }

    /// [`Self::scan`] of a text whose [`TextCapitals`] are `capitals`.
    fn scan_text(
        &self,
        text: &str,
        capitals: TextCapitals,
        mut on_match: impl FnMut(usize, usize) -> ControlFlow<()>,
    ) {
        if self.folded.is_empty() {
            return;
        }
        let finders = match &self.search {
            LiteralSearch::FirstWord(finders) => finders,
            LiteralSearch::EachChar(finders) => {
                if finders
                    .as_ref()
                    .is_none_or(|finders| self.may_occur_in(text, finders, capitals))
                {
                    self.scan_each_char(text, on_match);
                }
                return;
            }
        };
        let first_capital = finders
            .non_ascii_capitals()
            .and_then(|matchable| capitals.first_in(matchable, text));
        let mut from = 0;
        let mut last_match_end = 0;
        loop {
            let start = finders.find(0, text, from);
            if let Some(first_capital) = first_capital
                && start.is_none_or(|start| start > first_capital)
            {
                self.scan_around_capitals(text, finders, last_match_end, start, on_match);
                return;
            }
            let Some(start) = start else { return };
            match self.match_end(text, start, finders) {
                Some(end) => {
                    if on_match(start, end).is_break() {
                        return;
                    }
                    from = end;
                    last_match_end = end;
                }
                None => from = start + 1,
            }
        }
    }

    /// [`Self::scan`] from byte `scanned_to`, the end of the last match or 0,
    /// of a text containing a character outside ASCII whose lowercase
    /// contains one of the literal's letters. `word_start` is where the
    /// literal's first word next occurs at or after `scanned_to`, past
    /// occurrences that don't start a byte match.
    ///
    /// Fold one character at a time around each such character, from the
    /// earliest start a match containing it can have until past it without a
    /// partial match, and compare bytes elsewhere: only a match containing
    /// one of them can differ from what comparing bytes finds. Kept out of
    /// line because the same search sharing the byte loop in [`Self::scan`]
    /// slowed each call on a text containing neither character.
    #[cold]
    #[inline(never)]
    fn scan_around_capitals(
        &self,
        text: &str,
        finders: &WordFinders,
        mut scanned_to: usize,
        mut word_start: Option<usize>,
        mut on_match: impl FnMut(usize, usize) -> ControlFlow<()>,
    ) {
        let mut capitals = finders
            .non_ascii_capitals()
            .into_iter()
            .flat_map(|capitals| capitals.positions_in(text))
            .peekable();
        let mut matcher = FoldedMatcher::new(self);
        loop {
            while capitals
                .next_if(|capital| capital.start < scanned_to)
                .is_some()
            {}
            let capital = capitals.next();
            let earliest_start = capital.as_ref().map_or(text.len(), |capital| {
                self.earliest_match_start(text, scanned_to, capital.start)
            });
            while let Some(start) = word_start
                && start < earliest_start
            {
                match self.match_end(text, start, finders) {
                    Some(end) => {
                        if on_match(start, end).is_break() {
                            return;
                        }
                        scanned_to = end;
                        word_start = finders.find(0, text, end);
                    }
                    None => word_start = finders.find(0, text, start + 1),
                }
            }
            let Some(capital) = capital else { return };
            // Fold on through each next character starting within twice the
            // literal's length: stopping, then folding again from its
            // earliest match start, would fold about as much text and add a
            // restart.
            let mut capital_end = capital.end;
            while let Some(next) =
                capitals.next_if(|next| next.start < capital_end + 2 * self.folded.len())
            {
                capital_end = next.end;
            }
            let fold_from = scanned_to.max(earliest_start);
            match self.fold_until_idle(&mut matcher, text, fold_from, capital_end, &mut on_match) {
                ControlFlow::Break(()) => return,
                ControlFlow::Continue(stop) => scanned_to = stop,
            }
            if word_start.is_some_and(|start| start < scanned_to) {
                word_start = finders.find(0, text, scanned_to);
            }
        }
    }

    /// The earliest byte at or after `scanned_to` a match containing the
    /// character at byte `capital` can start at: `folded.len() - 1` folded
    /// characters before it, each run of whitespace one of them, and each
    /// other character at least one.
    fn earliest_match_start(&self, text: &str, scanned_to: usize, capital: usize) -> usize {
        let mut start = capital;
        let mut folded = 0;
        let mut previous_was_whitespace = false;
        for ch in text[scanned_to..capital].chars().rev() {
            let is_whitespace = ch.is_whitespace();
            if !(is_whitespace && previous_was_whitespace) {
                if folded + 1 == self.folded.len() {
                    break;
                }
                folded += 1;
            }
            previous_was_whitespace = is_whitespace;
            start -= ch.len_utf8();
        }
        start
    }

    /// The end of the match starting with the literal's first word at
    /// `start`: each later word follows a run of whitespace. `None` when the
    /// text there departs from the literal.
    fn match_end(&self, text: &str, start: usize, finders: &WordFinders) -> Option<usize> {
        let mut end = start + self.words[0].len();
        for word in &self.words[1..] {
            let word_start = text[end..]
                .char_indices()
                .find(|(_, ch)| !ch.is_whitespace())
                .map_or(text.len(), |(offset, _)| end + offset);
            if word_start == end {
                return None;
            }
            let word_end = word_start + word.len();
            if !finders.matches(text.as_bytes().get(word_start..word_end)?, word) {
                return None;
            }
            end = word_end;
        }
        Some(end)
    }

    /// False when `text` lacks one of the literal's words and can't contain
    /// a match. A case-insensitive literal may match any text containing a
    /// character whose lowercase contains one of its letters.
    fn may_occur_in(&self, text: &str, finders: &WordFinders, capitals: TextCapitals) -> bool {
        finders
            .non_ascii_capitals()
            .is_some_and(|matchable| capitals.first_in(matchable, text).is_some())
            || (0..self.words.len()).all(|index| finders.contains_word(index, text))
    }

    /// [`Self::scan`] by folding `text` one character at a time: each run of
    /// whitespace as one space, and each character lowercased unless the
    /// literal is case-sensitive.
    fn scan_each_char(&self, text: &str, on_match: impl FnMut(usize, usize) -> ControlFlow<()>) {
        let mut matcher = FoldedMatcher::new(self);
        let _ = self.fold_until_idle(&mut matcher, text, 0, text.len(), on_match);
    }

    /// [`Self::scan_each_char`] from byte `fold_from` until the first
    /// character at or after byte `capital_end` that `matcher` meets without
    /// a partial match. Returns `Continue` with that character's byte, or
    /// the text's length, unless `on_match` breaks. `matcher` must be
    /// without a partial match, and no match may start between the end of
    /// the last match and `fold_from`.
    fn fold_until_idle(
        &self,
        matcher: &mut FoldedMatcher,
        text: &str,
        fold_from: usize,
        capital_end: usize,
        mut on_match: impl FnMut(usize, usize) -> ControlFlow<()>,
    ) -> ControlFlow<(), usize> {
        let mut feed =
            |matcher: &mut FoldedMatcher, ch: char, start: usize, end: usize| match matcher
                .feed(ch, start, end)
            {
                Some((match_start, match_end)) => on_match(match_start, match_end),
                None => ControlFlow::Continue(()),
            };
        let mut previous_was_whitespace = false;
        for (offset, ch) in text[fold_from..].char_indices() {
            let start = fold_from + offset;
            if start >= capital_end && matcher.is_idle() {
                return ControlFlow::Continue(start);
            }
            let end = start + ch.len_utf8();
            if ch.is_whitespace() {
                if !previous_was_whitespace {
                    feed(matcher, ' ', start, end)?;
                }
                previous_was_whitespace = true;
            } else {
                previous_was_whitespace = false;
                match self.case_mode {
                    CaseMode::Sensitive => feed(matcher, ch, start, end)?,
                    CaseMode::Insensitive => ch
                        .to_lowercase()
                        .try_for_each(|folded| feed(matcher, folded, start, end))?,
                }
            }
        }
        ControlFlow::Continue(text.len())
    }
}

/// A Knuth–Morris–Pratt match of a literal's folded characters against a
/// text fed one folded character at a time.
struct FoldedMatcher<'a> {
    folded: &'a [char],
    resume_at: &'a [usize],
    matched: usize,
    /// The byte where each of the last `folded.len()` fed characters starts,
    /// as a ring: `next_slot` holds the oldest and receives the next.
    starts: Vec<usize>,
    next_slot: usize,
}

impl<'a> FoldedMatcher<'a> {
    fn new(literal: &'a Literal) -> Self {
        Self {
            folded: &literal.folded,
            resume_at: &literal.resume_at,
            matched: 0,
            starts: vec![0; literal.folded.len()],
            next_slot: 0,
        }
    }

    /// True without a partial match.
    fn is_idle(&self) -> bool {
        self.matched == 0
    }

    /// The byte range of the match `ch` completes, if it completes one.
    /// `start..end` is the text character `ch` was folded from.
    fn feed(&mut self, ch: char, start: usize, end: usize) -> Option<(usize, usize)> {
        let length = self.folded.len();
        self.starts[self.next_slot] = start;
        self.next_slot = if self.next_slot + 1 == length {
            0
        } else {
            self.next_slot + 1
        };
        while self.matched > 0 && self.folded[self.matched] != ch {
            self.matched = self.resume_at[self.matched - 1];
        }
        if self.folded[self.matched] != ch {
            return None;
        }
        self.matched += 1;
        if self.matched < length {
            return None;
        }
        self.matched = 0;
        Some((self.starts[self.next_slot], end))
    }
}

fn resume_positions(folded: &[char]) -> Vec<usize> {
    let mut resume_at = vec![0; folded.len()];
    let mut length = 0;
    for index in 1..folded.len() {
        while length > 0 && folded[index] != folded[length] {
            length = resume_at[length - 1];
        }
        if folded[index] == folded[length] {
            length += 1;
        }
        resume_at[index] = length;
    }
    resume_at
}

/// `text` with each run of whitespace as one space.
fn collapse_whitespace(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut previous_was_whitespace = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !previous_was_whitespace {
                collapsed.push(' ');
            }
            previous_was_whitespace = true;
        } else {
            collapsed.push(ch);
            previous_was_whitespace = false;
        }
    }
    collapsed
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiteralCorpusEntry {
    pub index: usize,
    pub text: String,
}

/// Each session's texts an exact search reads: its title, summary, dialogue,
/// sub-agents' text, thinking and tool calls, and its project name.
pub fn build_literal_corpus<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
) -> Vec<LiteralCorpusEntry> {
    conversations
        .par_iter()
        .enumerate()
        .map(|(index, conversation)| LiteralCorpusEntry {
            index,
            text: literal_text(conversation.borrow()),
        })
        .collect()
}

/// [`build_literal_corpus`] without an active `window`. With `window`
/// active, each session's entry contains only the text of its messages
/// inside the window.
#[cfg(test)]
pub fn build_literal_corpus_within<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    window: &TimeFilter,
) -> Vec<LiteralCorpusEntry> {
    if !window.is_active() {
        return build_literal_corpus(conversations);
    }
    conversations
        .par_iter()
        .enumerate()
        .map(|(index, conversation)| {
            let conversation = conversation.borrow();
            let messages = conversation.message_times.ranges_within(window);
            LiteralCorpusEntry {
                index,
                text: literal_text_of(conversation, Some(&messages)),
            }
        })
        .collect()
}

/// The text quoted text matches in `conversation`: [`literal_text`], or of
/// its messages numbered `messages` alone.
pub(crate) fn literal_text_of(
    conversation: &Conversation,
    messages: Option<&[MessageRange]>,
) -> String {
    let Some(messages) = messages else {
        return literal_text(conversation);
    };
    let mut text = String::new();
    for search_text in conversation.texts_of(messages).into_array() {
        push_separated(&mut text, &search_text);
    }
    text
}

pub fn matches_all_literals(text: &str, literals: &[Literal]) -> bool {
    literals.iter().all(|literal| literal.matches(text))
}

pub fn match_literal_ranges(text: &str, literals: &[Literal]) -> Vec<(usize, usize)> {
    literals
        .iter()
        .flat_map(|literal| literal.match_ranges(text))
        .collect()
}

/// The indices of the entries in scope that match every literal, newest
/// first by `time`.
pub fn exact_fallback(
    corpus: &[LiteralCorpusEntry],
    literals: &[Literal],
    scope: impl Fn(usize) -> bool + Sync,
    time: impl Fn(usize) -> DateTime<Local> + Sync,
) -> Vec<usize> {
    if literals.is_empty() {
        return Vec::new();
    }

    let mut matches = corpus
        .par_iter()
        .filter(|entry| scope(entry.index) && matches_all_literals(&entry.text, literals))
        .map(|entry| (entry.index, time(entry.index)))
        .collect::<Vec<_>>();

    matches.sort_unstable_by_key(|(_, timestamp)| std::cmp::Reverse(*timestamp));
    matches.into_iter().map(|(index, _)| index).collect()
}

/// A session's texts joined with separators, so quoted text does not match
/// across two of them.
fn literal_text(conversation: &Conversation) -> String {
    let mut text = String::new();
    for piece in conversation.title_and_summary_texts().chain([
        conversation.full_text.as_str(),
        conversation.agent_search_text.as_str(),
        conversation.thinking_and_tool_call_text.as_str(),
    ]) {
        push_separated(&mut text, piece);
    }
    push_separated(
        &mut text,
        conversation.project_name.as_deref().unwrap_or_default(),
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use crate::search::test_fixtures::one_message_conversation;
    use chrono::{Duration, Local};

    fn make_conv_full(
        text: &str,
        project: Option<&str>,
        title: Option<&str>,
        summary: Option<&str>,
        timestamp: chrono::DateTime<Local>,
    ) -> Conversation {
        one_message_conversation(text, timestamp, summary, title, project)
    }

    /// The ranges folding `text` one character at a time finds, which every
    /// faster search must reproduce.
    fn ranges_folding_each_char(literal: &Literal, text: &str) -> Vec<(usize, usize)> {
        let mut ranges = Vec::new();
        literal.scan_each_char(text, |start, end| {
            ranges.push((start, end));
            ControlFlow::Continue(())
        });
        ranges
    }

    #[test]
    fn every_search_finds_ranges_folding_each_character_finds() {
        let literals = [
            "isolated",
            "--isolated",
            "cache rebuild",
            "a a",
            "k",
            "i",
            " leading space",
            "trailing space ",
            "Mixed Case",
            "café",
            "rust_backtrace",
            "abck",
            "k k",
            "Retry Backoff",
            "A A",
            "Ab Ab C",
            "SQLITE_PROTOCOL",
            "日本 語",
            "abi",
            "kit",
            "kit kit",
            "kiki k",
            "mise run check",
        ]
        .map(|literal| Literal::new(literal.to_owned()));
        let far_apart = format!(
            "\u{212A}it kit{}kit \u{212A}it\n{}mise run chec\u{212A} m\u{130}se run check",
            " x".repeat(200),
            "mise run check ".repeat(20)
        );
        let texts = [
            far_apart.as_str(),
            "\u{212A}it mise run check, mise run chec\u{212A}, mise run check \u{212A}",
            "m\u{130}se run check, mise run check, MISE RUN CHEC\u{212A}",
            "mise \t run\n\n \u{212A}it check, mise\u{212A} run check",
            "k \t \u{212A} \n k, \u{212A}\t\t k k \u{212A}",
            "\u{212A}\u{212A}it \u{212A}it\u{130}t kit \u{212A}i\u{130}",
            "kit kit \u{212A}it kit, \u{212A}it kit kit, \u{212A}i kit kit kit",
            "kiki\u{212A}iki  k kiki k, kikiki \u{212A}",
            "",
            "pass --isolated to panache, not --Isolated twice: --ISOLATED",
            "cache rebuild, Cache\tRebuild, cache\n\n rebuild, CACHE\u{a0}REBUILD, cacherebuild",
            "a a a a",
            "a\u{3000}a",
            "KELVIN \u{212A} and k and K",
            "\u{130}stanbul and istanbul",
            "text with a leading space and a trailing space ",
            "Mixed Case and mixed case",
            "CAFÉ and café",
            "RUST_BACKTRACE=1",
            "mycache rebuilds",
            "abc\u{212A}",
            "k k then \u{212A} k k",
            "\u{212A} k k",
            "isolated",
            "xisolatedx éisolatedé isolated中",
            "SQLITE_PROTOCOL",
            "sqlite_protocol, then SQLITE_PROTOCOL and SQLITE_PROTOCOLS",
            "Retry  Backoff, retry backoff, Retry\n\tBackoff, RetryBackoff",
            "A A A a",
            "Ab Ab Ab C",
            "日本 語 日本\u{3000}語 日本語",
            "abİ abi ABI",
            "kit \u{212A}it KIT",
        ];
        for literal in &literals {
            for text in texts {
                let expected = ranges_folding_each_char(literal, text);
                assert_eq!(
                    literal.match_ranges(text),
                    expected,
                    "the search finds the ranges folding finds for {:?} in {text:?}",
                    literal.text()
                );
                assert_eq!(
                    literal.matches(text),
                    !expected.is_empty(),
                    "the search matches where folding finds a range for {:?} in {text:?}",
                    literal.text()
                );
            }
        }
    }

    #[test]
    fn search_finds_ranges_folding_each_character_finds_in_texts_of_letters_capitals_and_whitespace()
     {
        const ALPHABET: [char; 7] = ['k', 'i', 'K', '\u{212A}', '\u{130}', ' ', '\t'];
        const MAX_TEXT_CHARS: u32 = 5;
        let literals = ["k", "i", "kk", "ki", "k i", "kik", "iki k"]
            .map(|literal| Literal::new(literal.to_owned()));
        let mut text = String::new();
        for length in 0..=MAX_TEXT_CHARS {
            for combination in 0..ALPHABET.len().pow(length) {
                text.clear();
                let mut rest = combination;
                for _ in 0..length {
                    text.push(ALPHABET[rest % ALPHABET.len()]);
                    rest /= ALPHABET.len();
                }
                for literal in &literals {
                    let expected = ranges_folding_each_char(literal, &text);
                    assert_eq!(
                        literal.match_ranges(&text),
                        expected,
                        "the search finds the ranges folding finds for {:?} in {text:?}",
                        literal.text()
                    );
                    assert_eq!(
                        literal.matches(&text),
                        !expected.is_empty(),
                        "the search matches where folding finds a range for {:?} in {text:?}",
                        literal.text()
                    );
                }
            }
        }
    }

    #[test]
    fn literal_uses_smart_case() {
        assert!(Literal::new("exact_phrase".to_string()).matches("EXACT_PHRASE"));
        assert!(!Literal::new("Exact_Phrase".to_string()).matches("exact_phrase"));
        assert!(Literal::new("Exact_Phrase".to_string()).matches("Exact_Phrase"));
    }

    #[test]
    fn literal_ranges_use_smart_case() {
        let insensitive = Literal::new("exact_phrase".to_string());
        let sensitive = Literal::new("Exact_Phrase".to_string());

        assert_eq!(insensitive.match_ranges("EXACT_PHRASE"), vec![(0, 12)]);
        assert_eq!(sensitive.match_ranges("exact_phrase"), Vec::new());
        assert_eq!(sensitive.match_ranges("Exact_Phrase"), vec![(0, 12)]);
    }

    #[test]
    fn insensitive_literal_ranges_are_original_text_boundaries() {
        let text = "pre İSTANBUL post";
        let literal = Literal::new("i\u{307}stanbul".to_string());
        let ranges = literal.match_ranges(text);

        assert_eq!(ranges, vec![(4, 13)]);
        assert_eq!(&text[ranges[0].0..ranges[0].1], "İSTANBUL");
    }

    #[test]
    fn insensitive_literal_match_uses_smart_case() {
        let literal = Literal::new("i\u{307}stanbul".to_string());

        assert!(literal.matches("pre İSTANBUL post"));
        assert!(!literal.matches("pre constantinople post"));
    }

    #[test]
    fn whitespace_run_matches_spaces_tabs_and_line_breaks() {
        let insensitive = Literal::new("retry  backoff".to_string());
        let sensitive = Literal::new("Retry Backoff".to_string());

        for text in ["retry backoff", "retry\tbackoff", "retry\n  \r\nbackoff"] {
            assert!(insensitive.matches(text), "{text:?}");
        }
        assert!(sensitive.matches("see Retry\n\tBackoff here"));
        assert_eq!(
            insensitive.match_ranges("x RETRY\n\nbackoff y"),
            vec![(2, 16)]
        );
    }

    #[test]
    fn whitespace_run_doesnt_match_text_without_whitespace() {
        let literal = Literal::new("retry backoff".to_string());

        assert!(!literal.matches("retrybackoff"));
        assert!(literal.match_ranges("retry-backoff").is_empty());
    }

    #[test]
    fn matching_resumes_inside_partial_match() {
        let literal = Literal::new("abab c".to_string());

        assert_eq!(literal.match_ranges("ababab   c"), vec![(2, 10)]);
    }

    #[test]
    fn corpus_preserves_punctuation_and_metadata() {
        let now = TestClock::start_local();
        let conversations = vec![make_conv_full(
            "body_with_under_score and punctuation: yes",
            Some("project_name/raw-value"),
            Some("Title: Raw_Value"),
            Some("Summary.with punctuation"),
            now,
        )];

        let corpus = build_literal_corpus(&conversations);

        assert!(corpus[0].text.contains("body_with_under_score"));
        assert!(corpus[0].text.contains("punctuation: yes"));
        assert!(corpus[0].text.contains("project_name/raw-value"));
        assert!(corpus[0].text.contains("Title: Raw_Value"));
        assert!(corpus[0].text.contains("Summary.with punctuation"));
    }

    #[test]
    fn corpus_does_not_duplicate_title_and_summary() {
        let now = TestClock::start_local();
        let conversations = vec![make_conv_full(
            "body sentinel",
            None,
            Some("TitleA"),
            Some("SummaryB"),
            now,
        )];

        let corpus = build_literal_corpus(&conversations);

        assert!(!corpus[0].text.contains("SummaryB TitleA"));
    }

    #[test]
    fn exact_fallback_returns_scoped_matches_newest_first() {
        let now = TestClock::start_local();
        let conversations = vec![
            make_conv_full("needle phrase", None, None, None, now - Duration::days(1)),
            make_conv_full("needle phrase", None, None, None, now),
            make_conv_full("needle phrase", None, None, None, now - Duration::hours(1)),
        ];
        let corpus = build_literal_corpus(&conversations);
        let literal = Literal::new("needle phrase".to_string());

        let results = exact_fallback(
            &corpus,
            &[literal],
            |index| index != 1,
            |index| conversations[index].timestamp,
        );

        assert_eq!(results, vec![2, 0]);
    }

    #[test]
    fn exact_fallback_requires_all_literals() {
        let now = TestClock::start_local();
        let conversations = vec![
            make_conv_full("alpha beta", None, None, None, now),
            make_conv_full("alpha gamma", None, None, None, now),
        ];
        let corpus = build_literal_corpus(&conversations);
        let literals = vec![
            Literal::new("alpha".to_string()),
            Literal::new("beta".to_string()),
        ];

        let results = exact_fallback(
            &corpus,
            &literals,
            |_| true,
            |index| conversations[index].timestamp,
        );

        assert_eq!(results, vec![0]);
    }

    fn conversation_with_agent_texts(
        full_text: &str,
        agent_search_text: &str,
        thinking_and_tool_call_text: &str,
    ) -> Conversation {
        let mut conversation =
            make_conv_full(full_text, None, None, None, TestClock::start_local());
        conversation.agent_search_text = agent_search_text.to_owned();
        conversation.thinking_and_tool_call_text = thinking_and_tool_call_text.to_owned();
        conversation
    }

    #[test]
    fn agent_literal_spanning_two_cached_texts_doesnt_match() {
        let conversation = conversation_with_agent_texts("ends with alpha", "beta starts", "");

        assert!(
            build_literal_corpus_within(&[conversation], &TimeFilter::default())
                .iter()
                .all(|entry| !Literal::new("alpha beta".to_owned()).matches(&entry.text))
        );
    }

    #[test]
    fn literal_doesnt_match_across_separator_between_two_messages() {
        for (end, start, phrase) in [
            ("ends with alpha", "beta starts", "alpha beta"),
            ("ends with Alpha", "Beta starts", "Alpha Beta"),
        ] {
            let literal = Literal::new(phrase.to_owned());
            let mut separated = end.to_owned();
            push_separated(&mut separated, start);

            assert!(literal.matches(&format!("{end} {start}")), "{phrase}");
            assert!(!literal.matches(&separated), "{phrase}");
        }
    }
}
