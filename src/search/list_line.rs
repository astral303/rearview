//! The line the session list shows under a lexical search result: the
//! session's first stop by precedence, the line the viewer opens at
//! (`Enter`), with its origin in front of it.

use crate::agent::refs::MessageRange;
use crate::history::Conversation;
use crate::search::evidence::MAX_EVIDENCE_ROWS;
use crate::search::lexical::stops::{FirstStop, StopQuery, Stopped};
use crate::search::query::ParsedQuery;
use crate::search::{
    LexicalEvidence, ListResult, SearchOrigin, SearchTextsInMemory, SearchableConversation,
    SessionSearchTexts, build_session_list_evidence,
};
use rayon::prelude::*;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::Arc;

/// A session's first stop by precedence, in the texts the viewer shows.
#[derive(Clone)]
pub struct ListLine {
    texts: Arc<SessionSearchTexts>,
    first: FirstStop,
}

impl ListLine {
    /// The line of `texts` at `first`, a stop of the texts the viewer shows.
    pub(crate) fn new(texts: Arc<SessionSearchTexts>, first: FirstStop) -> Self {
        Self { texts, first }
    }

    pub fn origin(&self) -> SearchOrigin {
        self.first.stop.origin
    }

    /// The line's text, its whitespace normalised.
    pub fn text(&self) -> &str {
        &self.texts.viewer_text(self.first.stop.text)[self.first.stop.line.clone()]
    }

    /// The session's texts the line was found in.
    pub fn texts(&self) -> &Arc<SessionSearchTexts> {
        &self.texts
    }
}

impl std::fmt::Debug for ListLine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ListLine")
            .field("origin", &self.origin())
            .field("text", &self.text())
            .finish()
    }
}

/// A result's texts held in memory, and the runs of its messages inside the
/// list's window: its line is a line of those messages' texts.
#[derive(Clone)]
pub struct LineTexts {
    pub texts: Arc<SessionSearchTexts>,
    /// `None` without a window.
    pub messages_inside_window: Option<Arc<[MessageRange]>>,
}

impl LineTexts {
    /// The texts of the result at `index` held in `texts`, with its messages
    /// inside the window `searchable` was built for; `None` when its texts
    /// aren't held.
    fn of<C: Borrow<Conversation>>(
        conversations: &[C],
        searchable: &[SearchableConversation],
        texts: &SearchTextsInMemory,
        index: usize,
    ) -> Option<Self> {
        Some(Self {
            texts: Arc::clone(texts.shared(conversations[index].borrow())?),
            messages_inside_window: searchable[index].messages_inside_window().cloned(),
        })
    }
}

/// The lines of the results among the first [`MAX_EVIDENCE_ROWS`] of
/// `results` whose texts are held in `texts` and contain a line with every
/// term of `query`, by conversation index; under the window `searchable`
/// was built for, a line of the messages inside it. Reads each session's
/// texts from its ranking's line origin on, in parallel across sessions.
pub fn every_term_lines<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    results: &[ListResult],
    query: &StopQuery,
) -> HashMap<usize, ListLine> {
    results
        .par_iter()
        .take(MAX_EVIDENCE_ROWS)
        .filter_map(|result| {
            let line_origin = result.line_origin?;
            let held = texts.shared(conversations[result.index].borrow())?;
            let messages = searchable[result.index]
                .messages_inside_window()
                .map(|messages| &**messages);
            let first = query
                .finder()
                .every_term_stop_in(held, messages, line_origin)?;
            Some((result.index, ListLine::new(Arc::clone(held), first)))
        })
        .collect()
}

/// The lines and evidence the results of a lexical list search show as they
/// show, and the results whose lines are found after.
pub struct ShownWithResults {
    /// The line of each result with a line containing every term, by
    /// conversation index.
    pub lines: HashMap<usize, ListLine>,
    /// The evidence of the other results among the first
    /// [`MAX_EVIDENCE_ROWS`], by conversation index.
    pub evidence: HashMap<usize, LexicalEvidence>,
    /// The results whose lines are found after the results show, in rank
    /// order, each with its texts: [`results_without_lines`].
    pub lines_to_find: Vec<(ListResult, LineTexts)>,
}

/// The lines and evidence `results`, a lexical list search for `query`
/// over `conversations` and their `searchable` data, show as they show, and
/// the results whose lines are found after. The search worker and
/// `--debug-search` build them here.
pub fn lines_and_evidence<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    results: &[ListResult],
    query: &str,
) -> ShownWithResults {
    let lines = every_term_lines(
        conversations,
        searchable,
        texts,
        results,
        &StopQuery::parse(query),
    );
    let evidence = evidence_without_lines(
        conversations,
        searchable,
        texts,
        results,
        &lines,
        &ParsedQuery::parse(query),
    );
    let lines_to_find = results_without_lines(conversations, searchable, texts, results, &lines);
    ShownWithResults {
        lines,
        evidence,
        lines_to_find,
    }
}

/// The evidence for `parsed` of the results among the first
/// [`MAX_EVIDENCE_ROWS`] of `results` that `lines` doesn't have a line for,
/// by conversation index; under the window `searchable` was built for, of
/// their messages inside it.
pub fn evidence_without_lines<C: Borrow<Conversation> + Sync>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    results: &[ListResult],
    lines: &HashMap<usize, ListLine>,
    parsed: &ParsedQuery,
) -> HashMap<usize, LexicalEvidence> {
    let without_lines = results
        .iter()
        .take(MAX_EVIDENCE_ROWS)
        .map(|result| result.index)
        .filter(|index| !lines.contains_key(index))
        .collect::<Vec<_>>();
    build_session_list_evidence(conversations, searchable, texts, &without_lines, parsed)
}

/// The results among the first [`MAX_EVIDENCE_ROWS`] of `results` whose
/// texts are held in `texts` and contain a term, and that `lines` doesn't
/// have a line for, in rank order, each with its texts. A result found by
/// its title, summary or project alone doesn't have a line.
pub fn results_without_lines<C: Borrow<Conversation>>(
    conversations: &[C],
    searchable: &[SearchableConversation],
    texts: &SearchTextsInMemory,
    results: &[ListResult],
    lines: &HashMap<usize, ListLine>,
) -> Vec<(ListResult, LineTexts)> {
    results
        .iter()
        .take(MAX_EVIDENCE_ROWS)
        .filter(|result| result.texts_contain_term && !lines.contains_key(&result.index))
        .filter_map(|result| {
            let held = LineTexts::of(conversations, searchable, texts, result.index)?;
            Some((*result, held))
        })
        .collect()
}

/// The line of `texts` for `query` when no line contains every term: the
/// first line by precedence of those containing the most terms, of the
/// messages inside the window under one. `Ok(None)` when no line contains
/// a term; `Err` once `keep_going` returns false.
pub fn most_terms_line(
    texts: &LineTexts,
    query: &StopQuery,
    keep_going: &dyn Fn() -> bool,
) -> Result<Option<ListLine>, Stopped> {
    let first = query.finder().first_stop_in(
        &texts.texts,
        texts.messages_inside_window.as_deref(),
        None,
        keep_going,
    )?;
    Ok(first.map(|first| ListLine::new(Arc::clone(&texts.texts), first)))
}

/// A count for each origin, in [`SearchOrigin::ALL`] order.
pub type OriginStopCounts = [usize; SearchOrigin::ALL.len()];

/// The count of each origin's stops of `query` in `texts`: the stops the
/// viewer's `n` and `N` visit, whose sum is their count. `Err` once
/// `keep_going` returns false.
pub fn stop_counts(
    texts: &SessionSearchTexts,
    query: &StopQuery,
    keep_going: &dyn Fn() -> bool,
) -> Result<OriginStopCounts, Stopped> {
    let stops = query.finder().stops_in(texts, keep_going).ok_or(Stopped)?;
    let mut counts = [0; SearchOrigin::ALL.len()];
    for stop in &stops.stops {
        counts[stop.origin.index()] += 1;
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::test_fixtures::{
        CachedClaudeSessions, cached_claude_sessions, claude_call_record, claude_result_record,
        claude_user_record, october, window_on_october_10,
    };
    use crate::time_filter::TimeFilter;
    use SearchOrigin::{Read, Said, Wrote};
    use serde_json::{Value, json};

    const LINE: &str = "self.assertNotIn(\"Fix Version\", notes)";
    const QUERY: &str = "assertNotIn Fix Version";

    fn asking(text: &str) -> Value {
        claude_user_record(text, october(10, 9))
    }

    fn edit(new_string: &str) -> [Value; 2] {
        [
            claude_call_record(
                october(10, 9),
                "toolu_edit",
                "Edit",
                json!({"file_path": "tests/test_notes.py", "old_string": "pass",
                    "new_string": new_string}),
            ),
            claude_result_record(october(10, 9), "toolu_edit", "The file has been updated."),
        ]
    }

    fn read(content: &str) -> [Value; 2] {
        [
            claude_call_record(
                october(10, 9),
                "toolu_read",
                "Read",
                json!({"file_path": "tests/test_notes.py"}),
            ),
            claude_result_record(october(10, 9), "toolu_read", content),
        ]
    }

    /// The session list's line for `query` in each session under `window`,
    /// as the search worker finds them.
    fn lines_within(
        sessions: &CachedClaudeSessions,
        query: &str,
        window: &TimeFilter,
    ) -> Vec<Option<ListLine>> {
        let rows = &sessions.rows;
        let searchable = crate::search::precompute_search_text_within(rows, window);
        let texts = SearchTextsInMemory::read(rows);
        let stop_query = StopQuery::parse(query);
        let results = crate::search::search_list(
            rows,
            &searchable,
            &texts,
            query,
            crate::clock::TestClock::start_local(),
        );
        let mut lines = every_term_lines(rows, &searchable, &texts, &results, &stop_query);
        for (result, held) in results_without_lines(rows, &searchable, &texts, &results, &lines) {
            if let Some(line) = most_terms_line(&held, &stop_query, &|| true)
                .expect("a search that keeps going ends")
            {
                lines.insert(result.index, line);
            }
        }
        (0..rows.len()).map(|index| lines.remove(&index)).collect()
    }

    /// The session list's line and counts for `query` in each session, as
    /// the search worker finds them.
    fn lines_and_counts(
        sessions: &CachedClaudeSessions,
        query: &str,
    ) -> Vec<Option<(SearchOrigin, String, OriginStopCounts)>> {
        let stop_query = StopQuery::parse(query);
        lines_within(sessions, query, &TimeFilter::default())
            .into_iter()
            .map(|line| {
                let line = line?;
                let counts = stop_counts(line.texts(), &stop_query, &|| true)
                    .expect("a count that keeps going ends");
                Some((line.origin(), line.text().to_owned(), counts))
            })
            .collect()
    }

    #[test]
    fn line_under_window_is_line_of_messages_inside_it() {
        let on_october_9 = |text| claude_user_record(text, october(9, 9));
        let sessions = cached_claude_sessions(&[
            (
                "every term inside",
                [
                    vec![on_october_9("the test uses assertNotIn on Fix Version")],
                    read(&format!("    {LINE}\n")).to_vec(),
                ]
                .concat(),
            ),
            (
                "most terms inside",
                vec![
                    on_october_9("the test uses assertNotIn on Fix Version"),
                    asking("rename the Fix Version"),
                    asking("then call assertNotIn"),
                ],
            ),
        ]);
        let shown = |window: &TimeFilter| {
            lines_within(&sessions, QUERY, window)
                .into_iter()
                .map(|line| line.map(|line| (line.origin(), line.text().to_owned())))
                .collect::<Vec<_>>()
        };
        let said_before_window =
            Some((Said, "the test uses assertNotIn on Fix Version".to_owned()));

        assert_eq!(
            shown(&TimeFilter::default()),
            [said_before_window.clone(), said_before_window],
            "without a window, the line said on 9 October precedes the others"
        );
        assert_eq!(
            shown(&window_on_october_10()),
            [
                Some((Read, LINE.to_owned())),
                Some((Said, "rename the Fix Version".to_owned())),
            ],
            "under the window, each line is of a message on 10 October"
        );
    }

    #[test]
    fn line_of_each_session_is_its_first_line_of_every_term_by_origin() {
        let sessions = cached_claude_sessions(&[
            (
                "wrote",
                [
                    vec![asking("use assertNotIn for Fix Version")],
                    edit(LINE).to_vec(),
                ]
                .concat(),
            ),
            (
                "said",
                [
                    vec![asking("the test uses assertNotIn on Fix Version")],
                    read(&format!("def test_notes(self):\n    {LINE}\n")).to_vec(),
                ]
                .concat(),
            ),
            (
                "read",
                [
                    vec![asking("review the notes test")],
                    read(&format!("    {LINE}\n")).to_vec(),
                ]
                .concat(),
            ),
        ]);

        assert_eq!(
            lines_and_counts(&sessions, QUERY),
            [
                Some((Wrote, format!("+{LINE}"), [1, 1, 0, 0, 0])),
                Some((
                    Said,
                    "the test uses assertNotIn on Fix Version".to_owned(),
                    [0, 1, 0, 0, 1]
                )),
                Some((Read, LINE.to_owned(), [0, 0, 0, 0, 1])),
            ],
            "the line written precedes the line said, which precedes the line read; each \
             origin counts its stops"
        );
    }

    #[test]
    fn line_of_session_without_line_of_every_term_contains_the_most_terms() {
        let sessions = cached_claude_sessions(&[(
            "spread",
            [
                vec![asking("rename the Fix\nthen bump the Fix Version")],
                read("assertNotIn(Fix)\nassertNotIn(Version)\n").to_vec(),
            ]
            .concat(),
        )]);

        assert_eq!(
            lines_and_counts(&sessions, QUERY),
            [Some((
                Said,
                "then bump the Fix Version".to_owned(),
                [0, 1, 0, 0, 2]
            ))],
            "a said line with two terms precedes the read lines with two; the viewer's \
             stops are each line with two"
        );
    }

    #[test]
    fn result_found_by_its_summary_alone_doesnt_wait_for_line() {
        let sessions = cached_claude_sessions(&[
            (
                "spread",
                vec![asking("rename the Fix"), asking("assertNotIn the Version")],
            ),
            (
                "summary",
                vec![
                    json!({"type": "summary", "summary": "assertNotIn Fix Version notes",
                        "leafUuid": "leaf"}),
                    asking("start the work"),
                ],
            ),
        ]);
        let rows = &sessions.rows;
        let texts = SearchTextsInMemory::read(rows);
        let searchable = crate::search::precompute_search_text(rows);
        let results = crate::search::search_list(
            rows,
            &searchable,
            &texts,
            QUERY,
            crate::clock::TestClock::start_local(),
        );

        let shown = lines_and_evidence(rows, &searchable, &texts, &results, QUERY);

        assert_eq!(
            (
                results.len(),
                shown
                    .lines_to_find
                    .iter()
                    .map(|(result, _)| rows[result.index].session_id.as_str())
                    .collect::<Vec<_>>()
            ),
            (2, vec!["spread"]),
            "the result found by its summary alone shows its evidence, without a line to find"
        );
    }
}
