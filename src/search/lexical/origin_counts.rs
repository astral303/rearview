//! A session body's counts of the query, one for each origin of its texts:
//! a match scores by its text's origin, each origin within its own limits.

use super::raw::{Counts, RawMatcher, SearchedText, line_around};
use crate::search::SearchOrigin;
use std::ops::Range;

/// The query's matches in a session's body, by the origin of the texts
/// containing them.
pub(super) struct OriginCounts {
    by_origin: [Counts; SearchOrigin::ALL.len()],
    /// True when the body contains a text with more than whitespace, of any
    /// origin.
    pub(super) has_text: bool,
    /// The literals the session's project name contains: they match the
    /// session without adding to its body.
    pub(super) project_literals: Vec<bool>,
    /// The first origin, by [`SearchOrigin::precedes`], of a text with a
    /// line containing every query term: the session's line bonus is
    /// weighted by it.
    pub(super) best_line_origin: Option<SearchOrigin>,
    /// True when the session's texts contain a term, counted before its
    /// title and summary count as said texts: false for a session matching
    /// in its title, summary or project alone.
    pub(super) texts_contain_term: bool,
}

impl OriginCounts {
    pub(super) fn new(matcher: &RawMatcher<'_>) -> Self {
        let empty = matcher.counts();
        Self {
            project_literals: vec![false; empty.literals.len()],
            by_origin: std::array::from_fn(|_| matcher.counts()),
            has_text: false,
            best_line_origin: None,
            texts_contain_term: false,
        }
    }

    /// True when the texts counted contain a term.
    pub(super) fn contains_a_term(&self) -> bool {
        self.by_origin
            .iter()
            .any(|counts| counts.distinct_terms() > 0)
    }

    /// True when a line of a text of `origin` would raise the session's
    /// line bonus.
    pub(super) fn would_raise_line(&self, origin: SearchOrigin) -> bool {
        self.best_line_origin
            .is_none_or(|best| origin.precedes(best))
    }

    /// Adds `counts`, the counts of `text`, of `origin`, as the session cache
    /// stores it. Checks the text's lines, each ending at a line feed, for
    /// one containing every query term when the text contains every term
    /// and its origin would raise the line bonus. `line` receives each
    /// checked line's counts.
    pub(super) fn add_text(
        &mut self,
        origin: SearchOrigin,
        text: &str,
        counts: &Counts,
        matcher: &mut RawMatcher<'_>,
        line: &mut Counts,
    ) {
        if self.would_raise_line(origin)
            && counts.contains_every_term()
            && matcher.has_line_with_every_term(
                SearchedText::new(text),
                |byte| line_around(text, byte),
                line,
            )
        {
            self.best_line_origin = Some(origin);
        }
        self.of_mut(origin).add(counts);
    }

    /// Counts `text`, of `origin`, into the origin's counts, each term up to
    /// its limit there. Checks the text's lines as [`Self::add_text`] does;
    /// `line_at` returns the function giving the byte range of the line
    /// containing a byte of `text`. `scratch` receives the counts of the text
    /// or of a line.
    pub(super) fn count_text<Line: Fn(usize) -> Range<usize>>(
        &mut self,
        origin: SearchOrigin,
        text: SearchedText<'_>,
        matcher: &mut RawMatcher<'_>,
        line_at: impl FnOnce() -> Line,
        scratch: &mut Counts,
    ) {
        if !self.would_raise_line(origin) {
            if !matcher.is_complete(self.of(origin)) {
                matcher.count_searched(text, self.of_mut(origin));
            }
        } else if matcher.count_and_find_every_term(text, self.of_mut(origin), scratch)
            && matcher.has_line_with_every_term(text, line_at(), scratch)
        {
            self.best_line_origin = Some(origin);
        }
    }

    /// The counts of the texts of `origin`.
    pub(super) fn of(&self, origin: SearchOrigin) -> &Counts {
        &self.by_origin[origin.index()]
    }

    pub(super) fn of_mut(&mut self, origin: SearchOrigin) -> &mut Counts {
        &mut self.by_origin[origin.index()]
    }

    /// Adds `other`, the counts of other texts of the same session, as
    /// counting those texts after these would.
    pub(super) fn add(&mut self, other: &Self) {
        for (counts, other) in self.by_origin.iter_mut().zip(&other.by_origin) {
            counts.add(other);
        }
        self.has_text |= other.has_text;
        for (found, other) in self
            .project_literals
            .iter_mut()
            .zip(&other.project_literals)
        {
            *found |= *other;
        }
        if let Some(origin) = other.best_line_origin
            && self.would_raise_line(origin)
        {
            self.best_line_origin = Some(origin);
        }
    }

    /// The counts of every origin together, with the project name's
    /// literals counted as one text: what decides whether the session
    /// matches.
    pub(super) fn union(&self) -> Counts {
        let mut union = self.by_origin[0].clone();
        for counts in &self.by_origin[1..] {
            union.add(counts);
        }
        union.has_text |= self.has_text;
        for (texts, in_project) in union.literals.iter_mut().zip(&self.project_literals) {
            *texts = (*texts).max(usize::from(*in_project));
        }
        union
    }
}
