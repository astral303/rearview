//! `agent search`'s line on each lexical hit: the hit message's first stop
//! by precedence under its session's rule, with `origin=`, and `terms=` on a
//! line containing some of the terms; the session list's line first.

use crate::agent::diagnostic::AgentWarning;
use crate::agent::refs::AgentConversationKey;
use crate::agent::search::{
    AgentSearchRequest, SessionReader, format_agent_output, run_global_lexical_search_reporting,
};
use crate::agent::service::{
    ScopedSessions, lexically_rank_scoped, read_and_show_answered_calls, read_hit_messages,
};
use crate::clock::{Clock, TestClock};
use crate::history::provider::contract_tests::every_record_sessions;
use crate::history::sqlite_cache::tests::rearview_at;
use crate::history::{Conversation, WaitStatus};
use crate::search::lexical::stops::StopQuery;
use crate::search::list_line::{every_term_lines, most_terms_line, results_without_lines};
use crate::search::mode::SearchMode;
use crate::search::test_fixtures::{
    CachedClaudeSessions, cached_claude_sessions, claude_call_record, claude_result_record,
    claude_user_record, october,
};
use crate::search::{SearchOrigin, SearchTextsInMemory};
use crate::time_filter::TimeFilter;
use serde_json::{Value, json};
use std::path::Path;

/// Each hit's `origin=`, `terms=` and preview, in the order `agent search`
/// prints them, for `query` over every session of `sessions`.
fn hit_lines(sessions: &CachedClaudeSessions, query: &str, hits_per_conv: usize) -> Vec<String> {
    lines_of_hits(&search_records(sessions, query, hits_per_conv).0)
}

/// Each hit's `origin=`, `terms=` and preview in `records`, in order.
fn lines_of_hits(records: &str) -> Vec<String> {
    records
        .lines()
        .filter_map(|record| record.strip_prefix("hit "))
        .map(|hit| {
            let (atoms, preview) = hit.split_once(" | ").expect("a hit has a preview");
            let line_atoms = atoms
                .split(' ')
                .filter(|atom| atom.starts_with("origin=") || atom.starts_with("terms="))
                .collect::<Vec<_>>()
                .join(" ");
            format!("{line_atoms} | {preview}")
        })
        .collect()
}

/// [`search_cache`] over every session of `sessions`.
fn search_records(
    sessions: &CachedClaudeSessions,
    query: &str,
    hits_per_conv: usize,
) -> (String, Vec<AgentWarning>) {
    search_cache(sessions.cache_path(), &sessions.rows, query, hits_per_conv)
}

/// The records of a lexical `agent search` of `query` over `rows`, each read
/// from the session cache in `cache`, without a budget, and its warnings of
/// failed reads.
fn search_cache(
    cache: &Path,
    rows: &[Conversation],
    query: &str,
    hits_per_conv: usize,
) -> (String, Vec<AgentWarning>) {
    let clock = TestClock::default();
    let scope = (0..rows.len()).collect::<Vec<_>>();
    let ranking = lexically_rank_scoped(
        rows,
        query,
        ScopedSessions {
            indices: &scope,
            scope: crate::agent::search::AgentSearchScope::Global,
        },
        SearchMode::Lexical,
        &TimeFilter::default(),
        &clock,
    )
    .unwrap();
    let keys = rows
        .iter()
        .map(|row| {
            AgentConversationKey::from_conversation(
                row,
                &crate::history::path::CanonicalDirectories::of_system(),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    let request = AgentSearchRequest {
        query: query.to_owned(),
        top: 10,
        cli_mode: Some(SearchMode::Lexical),
        config_mode: None,
        tui_semantic_search: None,
        flat: false,
        hits_per_conversation: hits_per_conv,
        retrieval_hits_per_conversation: None,
        all_hits: false,
        budget: None,
        session_offset: 0,
        window: TimeFilter::default(),
    };
    let wait = WaitStatus::default();
    let run = run_global_lexical_search_reporting(
        &request,
        rows,
        &keys,
        &ranking.ranked,
        SessionReader {
            read: |index, key: &AgentConversationKey| {
                let hits = ranking.hit_messages.of(index).expect("the scan counted it");
                Ok(read_hit_messages(
                    &clock as &dyn Clock,
                    &wait,
                    &ranking,
                    &rows[index],
                    hits,
                    crate::agent::search::retrieval_hits_per_session(&request),
                    key,
                )?)
            },
            bytes: |_, key: &AgentConversationKey| key.transcript_bytes,
        },
        None,
    )
    .unwrap();
    let mut output = run.output;
    let warnings =
        read_and_show_answered_calls(&clock, &wait, &rearview_at(cache), &mut output, rows, &keys)
            .unwrap();
    (format_agent_output(&output), warnings)
}

/// The session list's line under `row` for `query`, with its origin, as the
/// search worker finds it; `None` for a row without a line.
pub(super) fn list_line(row: &Conversation, query: &str) -> Option<(SearchOrigin, String)> {
    let rows = std::slice::from_ref(row);
    let searchable = crate::search::precompute_search_text(rows);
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
        if let Some(line) =
            most_terms_line(&held, &stop_query, &|| true).expect("a search that keeps going ends")
        {
            lines.insert(result.index, line);
        }
    }
    lines
        .get(&0)
        .map(|line| (line.origin(), line.text().to_owned()))
}

/// The text between a call's first line and the hit's line in a preview.
const CALL_SEPARATOR: &str = " · ";

/// The `origin=` and preview of the first hit of `records`.
fn first_hit(records: &str) -> Option<(Option<&str>, &str)> {
    let hit = records
        .lines()
        .find_map(|record| record.strip_prefix("hit "))?;
    let (atoms, preview) = hit.split_once(" | ")?;
    let origin = atoms
        .split(' ')
        .find_map(|atom| atom.strip_prefix("origin="));
    Some((origin, preview))
}

/// True when the first hit of `records` shows the session list's `line` of
/// `origin`: its preview is that line from before its first term, after the
/// call's first line for a line in a tool call or a tool result.
pub(super) fn first_hit_shows_list_line(
    records: &str,
    (origin, line): &(SearchOrigin, String),
) -> bool {
    let normalised = line.split_whitespace().collect::<Vec<_>>().join(" ");
    // A call's first line can contain the separator itself.
    let shows_line = |preview: &str| {
        normalised.contains(preview)
            || (origin.is_tool_call() || origin.is_tool_result())
                && preview
                    .match_indices(CALL_SEPARATOR)
                    .any(|(at, _)| normalised.contains(&preview[at + CALL_SEPARATOR.len()..]))
    };
    first_hit(records).is_some_and(|(hit_origin, preview)| {
        hit_origin == Some(origin.name()) && shows_line(preview)
    })
}

/// For every agent's every-record session and each lexical query drawn
/// from its texts, the first `agent search` hit shows the session list's
/// line and origin.
#[test]
fn first_hit_shows_list_line_for_every_agent() {
    let base = tempfile::tempdir().unwrap();
    let mut wrong = Vec::new();
    let mut compared = 0;
    for session in every_record_sessions().iter() {
        let row = crate::history::sqlite_cache::tests::cached_row(base.path(), session);
        let copy = row.cached_session.as_ref().expect("the row reads its copy");
        let whole = crate::agent::transcript::AgentTranscript::from_stored(
            &row.path,
            copy.read_copy(|held| held.numbered_entries(None)).unwrap(),
        )
        .unwrap();
        let label = row.source.label();
        for (query, _) in super::hit_read_coverage::queries(&whole)
            .into_iter()
            .filter(|(_, mode)| *mode == SearchMode::Lexical)
        {
            let Some(listed) = list_line(&row, &query) else {
                continue;
            };
            compared += 1;
            let (records, _) = search_cache(base.path(), std::slice::from_ref(&row), &query, 1);
            if !first_hit_shows_list_line(&records, &listed) {
                let (origin, line) = listed;
                wrong.push(format!(
                    "{label} {query:?}: the list shows {} | {line}\nagent search:\n{records}",
                    origin.name()
                ));
            }
        }
    }
    assert!(compared > 0, "some query has a list line");
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// An assistant message at `hour` on 10 October with a reply, then a call of
/// `name` with `input`, its id `id`.
fn reply_and_call(hour: u32, reply: &str, id: &str, name: &str, input: Value) -> Value {
    json!({"type": "assistant", "timestamp": october(10, hour).to_rfc3339(),
        "message": {"role": "assistant", "content": [
            {"type": "text", "text": reply},
            {"type": "tool_use", "id": id, "name": name, "input": input}]}})
}

fn asking(hour: u32, text: &str) -> Value {
    claude_user_record(text, october(10, hour))
}

const EDITED_LINE: &str = "self.assertNotIn(\"Fix Version\", notes)";
const QUERY: &str = "assertNotIn Fix Version";
const NOTES_PATH: &str = "C:\\Users\\someone\\projects\\release-tools\\tests\\test_notes.py";

#[test]
fn edit_hit_shows_its_line_after_calls_first_line_and_precedes_replies() {
    let mut records = (0..10)
        .map(|hour| asking(hour, "the test uses assertNotIn on Fix Version"))
        .collect::<Vec<_>>();
    records.push(reply_and_call(
        11,
        "I will use assertNotIn for Fix Version.",
        "toolu_edit",
        "Edit",
        json!({"file_path": NOTES_PATH, "old_string": "pass", "new_string": EDITED_LINE}),
    ));
    records.push(claude_result_record(
        october(10, 11),
        "toolu_edit",
        "The file has been updated.",
    ));
    records.push(claude_call_record(
        october(10, 12),
        "toolu_read",
        "Read",
        json!({"file_path": NOTES_PATH}),
    ));
    records.push(claude_result_record(
        october(10, 12),
        "toolu_read",
        &format!("def test_notes(self):\n    {EDITED_LINE}\n"),
    ));
    let sessions = cached_claude_sessions(&[("edited", records)]);

    let lines = hit_lines(&sessions, QUERY, 2);

    assert_eq!(
        lines,
        [
            format!("origin=wrote | Edit: …\\tests\\test_notes.py · +{EDITED_LINE}"),
            "origin=said | the test uses assertNotIn on Fix Version".to_owned(),
        ],
        "the edit's message shows the edited line, after the call's first line, before the \
         ten prompts containing the terms"
    );
}

#[test]
fn session_without_message_of_every_term_shows_its_most_terms_lines() {
    let sessions = cached_claude_sessions(&[(
        "spread",
        vec![
            asking(9, "rename the Fix"),
            asking(10, "then bump the Fix Version"),
            claude_call_record(
                october(10, 11),
                "toolu_read",
                "Read",
                json!({"file_path": "notes.py"}),
            ),
            claude_result_record(october(10, 11), "toolu_read", "assertNotIn(Fix)"),
        ],
    )]);

    let lines = hit_lines(&sessions, QUERY, 4);

    assert_eq!(
        lines,
        [
            "origin=said terms=2/3 | then bump the Fix Version".to_owned(),
            "origin=read terms=2/3 | Read: notes.py · assertNotIn(Fix)".to_owned(),
        ],
        "each message containing a line with the most terms is a hit, the said line first, \
         the read line after the first line of the call it answers"
    );
}

#[test]
fn session_with_each_phrase_in_another_message_shows_its_most_terms_lines() {
    let sessions = cached_claude_sessions(&[(
        "phrases",
        vec![
            asking(9, "first rename the module"),
            asking(10, "then bump the version"),
        ],
    )]);

    let lines = hit_lines(&sessions, "\"rename the\" \"bump the\"", 4);

    assert_eq!(
        lines,
        [
            "origin=said terms=1/2 | first rename the module".to_owned(),
            "origin=said terms=1/2 | then bump the version".to_owned(),
        ],
        "each message containing one of the quoted phrases is a hit"
    );
}

#[test]
fn session_with_each_identifier_in_another_message_shows_its_most_terms_lines() {
    let sessions = cached_claude_sessions(&[(
        "identifiers",
        vec![
            asking(9, "seed it with ignition_seed"),
            asking(10, "then call raise_value_error"),
        ],
    )]);

    let lines = hit_lines(&sessions, "ignition_seed raise_value_error", 4);

    assert_eq!(
        lines,
        [
            "origin=said terms=1/2 | seed it with ignition_seed".to_owned(),
            "origin=said terms=1/2 | then call raise_value_error".to_owned(),
        ],
        "each message containing one of the identifiers is a hit"
    );
}

#[test]
fn output_hit_shows_its_line_after_first_line_of_call_it_answers() {
    let sessions = cached_claude_sessions(&[(
        "ran",
        vec![
            asking(9, "run the notes test"),
            claude_call_record(
                october(10, 10),
                "toolu_test",
                "Bash",
                json!({"command": "pytest tests/test_notes.py\necho done"}),
            ),
            claude_result_record(
                october(10, 10),
                "toolu_test",
                "collected 1 item\nAssertionError: assertNotIn found Fix Version\n",
            ),
        ],
    )]);

    let lines = hit_lines(&sessions, QUERY, 2);

    assert_eq!(
        lines,
        [
            "origin=output | Bash: pytest tests/test_notes.py · AssertionError: assertNotIn \
          found Fix Version"
                .to_owned()
        ],
        "the command's output shows its line after the command's first line"
    );
}

/// A session that reads `path`, whose content is `content`.
fn reading(path: &str, content: &str) -> Vec<Value> {
    vec![
        asking(10, "read the file"),
        claude_call_record(
            october(10, 11),
            "toolu_read",
            "Read",
            json!({"file_path": path}),
        ),
        claude_result_record(october(10, 11), "toolu_read", content),
    ]
}

#[test]
fn failed_call_read_warns_and_keeps_that_sessions_line_alone() {
    let sessions = cached_claude_sessions(&[
        ("damaged", reading("notes.py", "assertNotIn(Fix Version)")),
        (
            "intact",
            reading("tests.py", "assertNotIn keeps Fix Version"),
        ),
    ]);
    sessions.damage_call_inputs(0);

    let (records, warnings) = search_records(&sessions, QUERY, 1);

    let mut lines = lines_of_hits(&records);
    lines.sort();
    assert_eq!(
        lines,
        [
            "origin=read | Read: tests.py · assertNotIn keeps Fix Version",
            "origin=read | assertNotIn(Fix Version)",
        ],
        "the session whose call read fails shows its line without the call: {records}"
    );
    let damaged_reference = records
        .lines()
        .find(|record| record.ends_with("| assertNotIn(Fix Version)"))
        .and_then(|hit| hit.split(' ').find_map(|atom| atom.strip_prefix("ref=")))
        .expect("the damaged session has a hit");
    assert_eq!(
        warnings
            .iter()
            .map(|warning| warning.reference.as_deref())
            .collect::<Vec<_>>(),
        [Some(damaged_reference)],
        "one warning names the session whose call read fails: {warnings:?}"
    );
}

/// A session retrieves four times the hits a session shows. With four
/// messages containing a stop, the stops fill the retrieval of one shown
/// hit, and the two messages without a stop don't get their own lines.
#[test]
fn own_lines_show_as_computing_every_own_line_does() {
    let mut records = (0..4)
        .map(|hour| {
            asking(
                hour,
                &format!("assertNotIn keeps the Fix Version out {hour}"),
            )
        })
        .collect::<Vec<_>>();
    records.extend((4..6).map(|hour| asking(hour, &format!("Fix Version {hour}\nassertNotIn"))));
    let sessions = cached_claude_sessions(&[("split", records)]);

    let every_hit = hit_lines(&sessions, QUERY, 6);
    let first_hit = hit_lines(&sessions, QUERY, 1);

    assert!(
        every_hit.len() == 6 && every_hit.iter().all(|line| line.starts_with("origin=")),
        "when the stops don't fill the retrieval, every message shows a line: {every_hit:#?}"
    );
    assert_eq!(
        first_hit,
        every_hit[..1],
        "when the stops fill the retrieval, the hits shown are those of every own line computed"
    );
}

#[test]
fn message_without_stop_shows_own_line_after_stops() {
    let sessions = cached_claude_sessions(&[(
        "split",
        vec![
            asking(9, "Fix Version\nchecked with assertNotIn"),
            asking(10, "assertNotIn keeps the Fix Version out"),
        ],
    )]);

    let lines = hit_lines(&sessions, QUERY, 2);

    assert_eq!(
        lines,
        [
            "origin=said | assertNotIn keeps the Fix Version out".to_owned(),
            "origin=said terms=2/3 | Fix Version".to_owned(),
        ],
        "a message whose terms are on two lines follows the stop, with its own line"
    );
}
