//! Lexical search weighs each match by the origin of its text: a session that
//! wrote a line ranks above the sessions that read it. Each test parses Claude
//! transcripts into a session cache, and searches the session list's texts in
//! memory and `agent search`'s texts in the cache alike.

use super::*;
use crate::search::SearchOrigin;
use crate::search::test_fixtures::{
    CachedClaudeSessions, cached_claude_sessions, claude_user_record, october,
};
use serde_json::{Value, json};

/// A Claude record at `hour` on October 10 in which the assistant sends
/// `block`.
fn assistant(hour: u32, block: Value) -> Value {
    json!({"type": "assistant", "timestamp": october(10, hour).to_rfc3339(),
        "message": {"role": "assistant", "content": [block]}})
}

/// The assistant's call `id` of the tool `name` with `input`, at `hour`.
fn call(hour: u32, id: &str, name: &str, input: Value) -> Value {
    assistant(
        hour,
        json!({"type": "tool_use", "id": id, "name": name, "input": input}),
    )
}

/// The result `content` of the call `id`, at `hour`.
fn result(hour: u32, id: &str, content: &str) -> Value {
    json!({"type": "user", "timestamp": october(10, hour).to_rfc3339(),
        "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": content}]}})
}

fn asking(hour: u32, text: &str) -> Value {
    claude_user_record(text, october(10, hour))
}

/// A session that edits `line` into `tests/test_fields.py`, at `hour`.
fn writing(hour: u32, line: &str) -> Vec<Value> {
    vec![
        asking(hour, "add the check"),
        call(
            hour,
            "toolu_edit",
            "Edit",
            json!({"file_path": "tests/test_fields.py", "old_string": "    pass",
                "new_string": format!("    {line}")}),
        ),
        result(
            hour,
            "toolu_edit",
            "The file tests/test_fields.py has been updated.",
        ),
    ]
}

/// A session that reads `tests/test_fields.py`, containing `line`, `reads`
/// times, at `hour`.
fn reading(hour: u32, line: &str, reads: usize) -> Vec<Value> {
    let mut records = vec![asking(hour, "review the tests")];
    for read in 0..reads {
        let id = format!("toolu_read_{read}");
        records.push(call(
            hour,
            &id,
            "Read",
            json!({"file_path": "tests/test_fields.py"}),
        ));
        records.push(result(
            hour,
            &id,
            &format!("def test_fields(self):\n    {line}\n"),
        ));
    }
    records
}

/// The search results of `query` over `sessions`' rows, best first, read
/// from the session list's texts in memory. Fails unless `agent search`'s
/// texts in the cache give the same results and scores.
fn ranked(sessions: &CachedClaudeSessions, query: &str) -> Vec<(usize, ScoreDebug)> {
    let rows = &sessions.rows;
    let searchable = precompute_search_text(rows);
    let in_memory = SearchTextsInMemory::read(rows);
    let window = TimeFilter::default();
    let now = october(20, 12);
    let search = |surface| {
        debug_search_with_surface(rows, &searchable, query, now, surface, |_| true)
            .unwrap()
            .results
    };
    let from_memory = search(SearchSurface::List(&in_memory));
    let from_cache = search(SearchSurface::Agent {
        window: &window,
        retrieval: &RetrievalTerms::WordsAndLiterals,
        scope: ScanScope::AllWorkspaces,
    });
    let totals = |results: &[(usize, ScoreDebug)]| {
        results
            .iter()
            .map(|(index, score)| (*index, score.total.to_bits()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        totals(&from_memory),
        totals(&from_cache),
        "{query:?}: the texts in memory rank as the cache's texts"
    );
    from_memory
}

fn order(results: &[(usize, ScoreDebug)]) -> Vec<usize> {
    results.iter().map(|(index, _)| *index).collect()
}

/// The body field of the session at `index` among `results`.
fn body(results: &[(usize, ScoreDebug)], index: usize) -> &FieldDebug {
    let (_, score) = results
        .iter()
        .find(|(result, _)| *result == index)
        .expect("the session matches");
    score
        .fields
        .iter()
        .find(|field| field.name == "body")
        .expect("the session's body scores")
}

/// The body field's term score of the session at `index` among `results`.
fn body_terms(results: &[(usize, ScoreDebug)], index: usize) -> f64 {
    body(results, index).tf_score
}

/// The line bonus of the session at `index` among `results`.
fn line_bonus_of(results: &[(usize, ScoreDebug)], index: usize) -> f64 {
    body(results, index).line_bonus
}

/// A session in which the user says `said`, and a `Read` call's result is
/// `read`.
fn saying_and_reading(said: &str, read: &str) -> Vec<Value> {
    vec![
        asking(9, said),
        call(9, "toolu_read", "Read", json!({"file_path": "notes.md"})),
        result(9, "toolu_read", read),
    ]
}

const LINE: &str = "self.assertNotIn(\"Fix Version\", fields)";

#[test]
fn session_that_edited_line_ranks_above_newer_sessions_that_read_it_more_often() {
    let sessions = cached_claude_sessions(&[
        ("author", writing(9, LINE)),
        ("reader", reading(11, LINE, 3)),
        ("rereader", reading(12, LINE, 5)),
    ]);

    let results = ranked(&sessions, "assertNotIn Fix Version");

    assert_eq!(
        order(&results)[0],
        0,
        "the author ranks first, above the newer readers"
    );
}

#[test]
fn session_that_edited_line_ranks_above_newer_readers_for_quoted_phrase_and_identifier() {
    let line = "self.assert_not_in(\"Fix Version\", fields)";
    let sessions = cached_claude_sessions(&[
        ("author", writing(9, line)),
        ("reader", reading(11, line, 3)),
        ("rereader", reading(12, line, 5)),
    ]);

    for query in ["\"Fix Version\"", "assert_not_in"] {
        let results = ranked(&sessions, query);

        assert_eq!(
            order(&results),
            [0, 2, 1],
            "{query:?}: the author ranks first, then the reader of more texts"
        );
        assert_eq!(
            body_terms(&results, 2),
            SearchOrigin::Read.weight() * 6_f64.ln(),
            "{query:?}: the rereader's five read texts count five"
        );
    }
}

#[test]
fn match_in_each_origin_scores_by_origin_weight() {
    let sessions = cached_claude_sessions(&[(
        "every origin",
        vec![
            asking(9, "check quillwort"),
            call(
                9,
                "toolu_edit",
                "Edit",
                json!({"file_path": "notes.md", "old_string": "a", "new_string": "quillwort"}),
            ),
            result(9, "toolu_edit", "The file notes.md has been updated."),
            call(9, "toolu_grep", "Grep", json!({"pattern": "quillwort"})),
            result(9, "toolu_grep", "No matches found"),
            call(9, "toolu_bash", "Bash", json!({"command": "make notes"})),
            result(9, "toolu_bash", "quillwort built"),
            call(9, "toolu_read", "Read", json!({"file_path": "notes.md"})),
            result(9, "toolu_read", "quillwort"),
        ],
    )]);

    let results = ranked(&sessions, "quillwort");

    let weights: f64 = SearchOrigin::ALL.iter().map(|origin| origin.weight()).sum();
    assert_eq!(
        body_terms(&results, 0),
        weights * std::f64::consts::LN_2,
        "one match in each origin scores each origin's weight × ln 2"
    );
}

#[test]
fn each_origin_counts_matches_within_its_own_limit() {
    let repeated = "quillwort ".repeat(12);
    let sessions = cached_claude_sessions(&[(
        "said and read",
        vec![
            asking(9, &repeated),
            call(9, "toolu_read", "Read", json!({"file_path": "notes.md"})),
            result(9, "toolu_read", &repeated),
        ],
    )]);

    let results = ranked(&sessions, "quillwort");

    let limited = (1.0 + raw::PREFIX_LIMIT as f64).ln();
    assert_eq!(
        body_terms(&results, 0),
        (SearchOrigin::Said.weight() + SearchOrigin::Read.weight()) * limited,
        "12 matches in the user's text and 12 in a read each count 10"
    );
}

#[test]
fn line_containing_every_word_adds_one_bonus_by_highest_weighted_origin() {
    let sessions = cached_claude_sessions(&[
        (
            "split",
            saying_and_reading("quillwort\r\n\nmarsh", "quillwort\nmarsh"),
        ),
        (
            "said and read",
            saying_and_reading(
                "quillwort marsh\nthen quillwort marsh again",
                "a quillwort marsh",
            ),
        ),
        (
            "read",
            saying_and_reading("nothing here", "a quillwort marsh"),
        ),
    ]);

    let results = ranked(&sessions, "quillwort marsh");

    let bonus = super::streamed::line_bonus(2);
    assert_eq!(
        line_bonus_of(&results, 0),
        0.0,
        "words on separate lines don't get the bonus"
    );
    assert_eq!(
        line_bonus_of(&results, 1),
        SearchOrigin::Said.weight() * bonus,
        "lines in two origins and two lines in one give one bonus, by the said line"
    );
    assert_eq!(
        line_bonus_of(&results, 2),
        SearchOrigin::Read.weight() * bonus,
        "a line in a read gives the bonus by its weight"
    );
}

#[test]
fn bonus_line_is_found_among_lines_containing_some_of_the_terms() {
    let sessions = cached_claude_sessions(&[
        (
            "last line",
            saying_and_reading(
                "marsh first\nquillwort second\n\nmarsh again\nthe marsh quillwort",
                "nothing here",
            ),
        ),
        (
            "across a line break",
            saying_and_reading("the marsh\nquillwort", "nothing here"),
        ),
        (
            "after a line break",
            saying_and_reading(
                "the marsh\nquillwort\nand a marsh quillwort",
                "nothing here",
            ),
        ),
    ]);

    for (query, terms) in [("marsh quillwort", 2), ("\"marsh quillwort\"", 1)] {
        let results = ranked(&sessions, query);

        let bonus = SearchOrigin::Said.weight() * super::streamed::line_bonus(terms);
        assert_eq!(
            [0, 1, 2].map(|session| line_bonus_of(&results, session)),
            [bonus, 0.0, bonus],
            "{query:?}: a last line gets the bonus, terms across a line break don't, and a \
             line after such a break does"
        );
    }
}

#[test]
fn word_written_with_kelvin_sign_matches_and_gets_the_bonus_in_memory_as_in_the_cache() {
    let sessions = cached_claude_sessions(&[(
        "kelvin sign",
        vec![
            asking(9, "first words"),
            asking(10, "plain text\nthe \u{212A}elp marsh"),
        ],
    )]);

    let results = ranked(&sessions, "kelp marsh");

    assert_eq!(
        line_bonus_of(&results, 0),
        SearchOrigin::Said.weight() * super::streamed::line_bonus(2),
        "KELVIN SIGN lowercases to k: the line contains both words"
    );
}

#[test]
fn line_after_each_term_reached_its_limit_adds_the_bonus() {
    let sessions = cached_claude_sessions(&[(
        "late line",
        vec![
            asking(9, "marsh_reed alone"),
            asking(10, &"quillwort ".repeat(12)),
            asking(11, &"marsh ".repeat(12)),
            asking(12, "a text without the query"),
            asking(13, "quillwort alone"),
            asking(14, "a quillwort marsh marsh_reed"),
        ],
    )]);

    for (query, words) in [("quillwort marsh", 2), ("quillwort marsh_reed", 1)] {
        let results = ranked(&sessions, query);

        assert_eq!(
            line_bonus_of(&results, 0),
            SearchOrigin::Said.weight() * super::streamed::line_bonus(words),
            "{query:?}: the last text's line gets the bonus after each term reached its limit"
        );
    }
}

#[test]
fn bonus_line_must_contain_each_literal() {
    let sessions = cached_claude_sessions(&[
        (
            "apart",
            saying_and_reading("quillwort\nmarsh_reed", "nothing here"),
        ),
        (
            "together",
            saying_and_reading("quillwort marsh_reed", "nothing here"),
        ),
    ]);

    let results = ranked(&sessions, "quillwort marsh_reed");

    assert_eq!(
        line_bonus_of(&results, 0),
        0.0,
        "a session with the literal on another line than the word doesn't get the bonus"
    );
    assert_eq!(
        line_bonus_of(&results, 1),
        SearchOrigin::Said.weight() * super::streamed::line_bonus(1),
        "the line contains the word and the literal; the bonus counts the word"
    );
}
