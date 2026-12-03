//! Matches the search texts held in memory in chunks of about equal cost
//! across threads, whichever session holds them, then adds each session's
//! counts together, so one large session doesn't keep one thread busy while
//! the others wait.

use super::in_memory::SessionSearchTexts;
use super::origin_counts::OriginCounts;
use super::raw::RawQuery;
use crate::agent::refs::MessageRange;
use rayon::prelude::*;
use std::collections::HashMap;
use std::ops::Range;

/// Chunks per thread: texts differ in size, so more chunks than threads
/// keep every thread busy until the last chunk ends.
const CHUNKS_PER_THREAD: usize = 4;
/// The least cost a chunk holds, so a search of little text is not split
/// into chunks costing more to schedule than to match.
const MIN_CHUNK_COST: usize = 256 * 1024;
/// A text's cost beyond its bytes, in bytes: counting a text of a few bytes
/// takes about as long as scanning 200 to 400 bytes of a long one, as
/// measured with the list's search counting words and quoted text over
/// sessions of long texts and of very short ones. Without it, a session of
/// many short texts fits in one chunk and keeps one thread busy after the
/// others finish.
const COST_PER_TEXT: usize = 256;

/// The cost of counting a text of `length` bytes, in bytes.
fn text_cost(length: usize) -> usize {
    length + COST_PER_TEXT
}

/// One session's texts a count reads, in layout order.
pub(super) struct CountedTexts<'t> {
    index: usize,
    texts: &'t SessionSearchTexts,
    /// The runs of positions of the texts read; `None` reads every text.
    message_positions: Option<Vec<Range<usize>>>,
}

impl<'t> CountedTexts<'t> {
    /// The texts of the conversation at `index`: every text, or with
    /// `messages`, those of the messages it numbers.
    pub(super) fn of_messages(
        index: usize,
        texts: &'t SessionSearchTexts,
        messages: Option<&[MessageRange]>,
    ) -> Self {
        Self {
            index,
            texts,
            message_positions: messages.map(|messages| texts.positions_of_messages(messages)),
        }
    }

    /// The runs of positions of the texts read, in layout order.
    fn runs(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let every_text = self
            .message_positions
            .is_none()
            .then(|| 0..self.texts.text_lengths().len());
        every_text
            .into_iter()
            .chain(self.message_positions.iter().flatten().cloned())
    }

    /// The byte length of each text counted.
    fn text_lengths(&self) -> impl Iterator<Item = usize> + '_ {
        self.runs()
            .flat_map(|positions| positions.map(|position| self.texts.text_length(position)))
    }
}

/// `query`'s counts over the texts of each of `sessions`, by its index.
pub(super) fn count_held(
    sessions: &[CountedTexts<'_>],
    query: &RawQuery<'_>,
) -> HashMap<usize, OriginCounts> {
    let total_cost: usize = sessions
        .iter()
        .flat_map(CountedTexts::text_lengths)
        .map(text_cost)
        .sum();
    let chunk_cost =
        (total_cost / (rayon::current_num_threads() * CHUNKS_PER_THREAD)).max(MIN_CHUNK_COST);
    count_in_chunks(sessions, query, chunk_cost)
}

/// [`count_held`], each chunk holding texts costing at least `chunk_cost`,
/// or the rest.
fn count_in_chunks(
    sessions: &[CountedTexts<'_>],
    query: &RawQuery<'_>,
    chunk_cost: usize,
) -> HashMap<usize, OriginCounts> {
    let matcher = query.matcher();
    let mut counts: HashMap<usize, OriginCounts> = sessions
        .iter()
        .map(|session| (session.index, OriginCounts::new(&matcher)))
        .collect();
    let chunk_counts = chunks(sessions, chunk_cost)
        .into_par_iter()
        .map(|chunk| {
            let mut matcher = query.matcher();
            let mut scratch = matcher.counts();
            chunk
                .into_iter()
                .map(|run| {
                    let mut counts = OriginCounts::new(&matcher);
                    for position in run.positions {
                        let (text, origin) = run.texts.searched_at(position);
                        counts.count_text(
                            origin,
                            text,
                            &mut matcher,
                            || run.texts.line_at(position),
                            &mut scratch,
                        );
                    }
                    (run.index, counts)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for (index, run_counts) in chunk_counts.into_iter().flatten() {
        if let Some(session) = counts.get_mut(&index) {
            session.add(&run_counts);
        }
    }
    counts
}

/// Consecutive texts of one session in a chunk.
struct Run<'t> {
    index: usize,
    texts: &'t SessionSearchTexts,
    positions: Range<usize>,
}

/// The counted texts of `sessions` in order, split into chunks once each
/// contains texts costing `chunk_cost`.
fn chunks<'t>(sessions: &[CountedTexts<'t>], chunk_cost: usize) -> Vec<Vec<Run<'t>>> {
    let mut chunks = Vec::new();
    let mut chunk = Vec::new();
    let mut cost = 0;
    for session in sessions {
        let (index, texts) = (session.index, session.texts);
        for positions in session.runs() {
            let mut start = positions.start;
            for position in positions.clone() {
                cost += text_cost(texts.text_length(position));
                if cost >= chunk_cost {
                    chunk.push(Run {
                        index,
                        texts,
                        positions: start..position + 1,
                    });
                    chunks.push(std::mem::take(&mut chunk));
                    cost = 0;
                    start = position + 1;
                }
            }
            if start < positions.end {
                chunk.push(Run {
                    index,
                    texts,
                    positions: start..positions.end,
                });
            }
        }
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchOrigin;
    use crate::search::lexical::raw::{ADJACENCY_LIMIT, PREFIX_LIMIT};
    use crate::search::literal::Literal;
    use crate::search::test_fixtures::{cached_claude_sessions, claude_user_record, october};

    type CountsSummary = (Vec<bool>, Vec<usize>, usize, Vec<usize>, bool);

    /// Each origin's counts, in [`SearchOrigin::ALL`] order, then the origin
    /// of the line earning the line bonus.
    fn summary(counts: &OriginCounts) -> (Vec<CountsSummary>, Option<SearchOrigin>) {
        let by_origin = SearchOrigin::ALL
            .map(|origin| {
                let counts = counts.of(origin);
                (
                    counts.contains.clone(),
                    counts.prefixes.clone(),
                    counts.adjacency,
                    counts.literals.clone(),
                    counts.has_text,
                )
            })
            .to_vec();
        (by_origin, counts.best_line_origin)
    }

    #[test]
    fn session_split_into_chunks_counts_as_one_thread_does() {
        let texts = [
            "word word",
            "a needle",
            "word",
            "word, word word",
            "word_word",
            "  ",
            "Word WORD",
            "words",
            "tail word",
        ];
        let records = texts
            .iter()
            .enumerate()
            .map(|(hour, text)| claude_user_record(text, october(1, hour as u32)))
            .collect();
        let sessions = cached_claude_sessions(&[("session", records)]);
        let held =
            SessionSearchTexts::read(sessions.rows[0].cached_session.as_ref().unwrap()).unwrap();
        let literals = [Literal::new("a needle".to_owned())];
        let pairs = ["word word".to_owned()];
        let query = RawQuery::new(&["word", "needle", "missing"], &pairs, &literals);
        let sessions = [CountedTexts::of_messages(7, &held, None)];

        let one_thread = summary(&count_in_chunks(&sessions, &query, usize::MAX)[&7]);
        let said = &one_thread.0[SearchOrigin::Said.index()];
        assert_eq!(
            (&said.1, said.2),
            (&vec![PREFIX_LIMIT, 1, 0], ADJACENCY_LIMIT),
            "the session's counts of the user's texts reach their limits"
        );
        for chunk_cost in [1, 5, 12, 30, COST_PER_TEXT + 30, 3 * COST_PER_TEXT] {
            assert!(
                chunks(&sessions, chunk_cost).len() > 1,
                "the session spans several chunks costing {chunk_cost}"
            );
            assert_eq!(
                summary(&count_in_chunks(&sessions, &query, chunk_cost)[&7]),
                one_thread,
                "chunks costing {chunk_cost} give one thread's counts"
            );
        }
    }

    #[test]
    fn count_of_some_messages_reads_their_texts_alone_in_chunks_of_any_cost() {
        let records = ["needle one", "haystack", "needle two", "haystack again"]
            .iter()
            .enumerate()
            .map(|(hour, text)| claude_user_record(text, october(1, hour as u32)))
            .collect();
        let sessions = cached_claude_sessions(&[("session", records)]);
        let held =
            SessionSearchTexts::read(sessions.rows[0].cached_session.as_ref().unwrap()).unwrap();
        let query = RawQuery::new(&["needle", "haystack"], &[], &[]);
        let inside = [MessageRange { start: 2, end: 3 }];
        let counted = [CountedTexts::of_messages(0, &held, Some(&inside))];

        for chunk_cost in [1, usize::MAX] {
            let counts = count_in_chunks(&counted, &query, chunk_cost);
            assert_eq!(
                counts[&0].of(SearchOrigin::Said).prefixes,
                [1, 1],
                "m2 and m3 contain one needle and one haystack, in chunks costing {chunk_cost}"
            );
        }
    }

    #[test]
    fn sessions_of_short_texts_spread_over_chunks_by_their_count_and_count_as_one_thread_does() {
        let short_texts = |word: &str| {
            (0..12)
                .map(|hour| claude_user_record(&format!("{word} {hour}"), october(1, hour)))
                .collect::<Vec<_>>()
        };
        let cached = cached_claude_sessions(&[
            ("first", short_texts("needle")),
            ("second", short_texts("haystack needle")),
        ]);
        let held = cached
            .rows
            .iter()
            .map(|row| SessionSearchTexts::read(row.cached_session.as_ref().unwrap()).unwrap())
            .collect::<Vec<_>>();
        let sessions = [
            CountedTexts::of_messages(0, &held[0], None),
            CountedTexts::of_messages(1, &held[1], None),
        ];
        let bytes: usize = sessions.iter().flat_map(CountedTexts::text_lengths).sum();
        let chunk_cost = 4 * COST_PER_TEXT;
        assert!(
            bytes < chunk_cost && chunks(&sessions, chunk_cost).len() > 2,
            "{bytes} bytes of text, less than one chunk's cost, spread over several chunks by their count"
        );

        let literals = [Literal::new("needle 1".to_owned())];
        let pairs = ["haystack needle".to_owned()];
        for query in [
            RawQuery::new(&["needle", "haystack"], &pairs, &[]),
            RawQuery::new(&[], &[], &literals),
        ] {
            let one_thread = count_in_chunks(&sessions, &query, usize::MAX);
            assert_eq!(
                one_thread[&1].best_line_origin,
                Some(SearchOrigin::Said),
                "the second session has a line containing every term"
            );
            let spread = count_in_chunks(&sessions, &query, chunk_cost);
            for index in [0, 1] {
                assert_eq!(
                    summary(&spread[&index]),
                    summary(&one_thread[&index]),
                    "session {index} counts as one thread counts it"
                );
            }
        }
    }
}
