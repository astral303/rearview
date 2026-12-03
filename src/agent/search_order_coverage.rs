//! `agent search` lists the sessions with hits in the order the session
//! list's search ranks them for the same query, and prints that ranking's
//! score on each `conversation` record. The sessions are Claude Code
//! sessions loaded through the session cache: one that edited a line, and
//! two newer ones that read it several times. A reader's read result is a
//! shorter message than the edit, so its best hit scores above the editing
//! session's.

use crate::agent::refs::{AgentConversationKey, resolved_conversations_for_keys};
use crate::agent::search::{
    AgentConversationInput, AgentSearchRequest, AgentSearchScope, SessionReader,
    format_agent_output, hybrid_lexical_request, retrieval_hits_per_session,
    run_global_hybrid_search, run_global_lexical_search_reporting,
};
use crate::agent::service::{
    AgentService, ScopedSessions, lexically_rank_scoped, read_hit_messages,
};
use crate::agent::test_support::{agent_command, atom};
use crate::clock::{Clock, TestClock, Zone};
use crate::history::WaitStatus;
use crate::history::path::CanonicalDirectories;
use crate::search::mode::SearchMode;
use crate::search::{SearchTextsInMemory, precompute_search_text_within, try_debug_search};
use crate::semantic::rank::RankedHits;
use crate::time_filter::TimeFilter;
use crate::tui::claude_home::ClaudeHome;
use chrono::DateTime;
use serde_json::{Value, json};

const LINE: &str = "self.assertNotIn(\"Fix Version\", fields)";
const AUTHOR: &str = "0a000000-0000-4000-8000-000000000001";
const READER: &str = "0a000000-0000-4000-8000-000000000002";
const REREADER: &str = "0a000000-0000-4000-8000-000000000003";
/// A query of the line's words, and its quoted phrase.
const QUERIES: [&str; 2] = ["assertNotIn Fix Version", "\"Fix Version\""];

fn at(hour: u32) -> String {
    format!("2026-06-20T{hour:02}:00:00Z")
}

fn asking(hour: u32, text: &str) -> Value {
    json!({"type": "user", "timestamp": at(hour), "message": {"role": "user", "content": text}})
}

/// The assistant's call `id` of the tool `name` with `input`, at `hour`.
fn call(hour: u32, id: &str, name: &str, input: Value) -> Value {
    json!({"type": "assistant", "timestamp": at(hour), "message": {"role": "assistant",
        "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}})
}

/// The result `content` of the call `id`, at `hour`.
fn result(hour: u32, id: &str, content: &str) -> Value {
    json!({"type": "user", "timestamp": at(hour), "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": id, "content": content}]}})
}

/// A session that edits [`LINE`] into `tests/test_fields.py`, with a comment
/// naming the phrase again, at `hour`.
fn writing(hour: u32) -> Vec<Value> {
    vec![
        asking(hour, "add the check"),
        call(
            hour,
            "toolu_edit",
            "Edit",
            json!({"file_path": "tests/test_fields.py", "old_string": "    pass",
                "new_string": format!(
                    "    # The exported fields leave out \"Fix Version\".\n    {LINE}")}),
        ),
        result(
            hour,
            "toolu_edit",
            "The file tests/test_fields.py has been updated.",
        ),
    ]
}

/// A session that reads [`LINE`] `reads` times, at `hour`.
fn reading(hour: u32, reads: usize) -> Vec<Value> {
    let mut records = vec![asking(hour, "review the tests")];
    for read in 0..reads {
        let id = format!("toolu_read_{read}");
        records.push(call(
            hour,
            &id,
            "Read",
            json!({"file_path": "tests/test_fields.py"}),
        ));
        records.push(result(hour, &id, &format!("    {LINE}\n")));
    }
    records
}

/// The editing session and its two newer readers, in a Claude Code
/// configuration directory of their own.
struct AuthorAndReaders {
    home: ClaudeHome,
}

impl AuthorAndReaders {
    fn new() -> Self {
        let home = ClaudeHome::new();
        home.write_records(AUTHOR, &writing(9));
        home.write_records(READER, &reading(11, 3));
        home.write_records(REREADER, &reading(12, 5));
        Self { home }
    }

    /// The output of `agent search` with `args`.
    fn agent_search(&self, args: &[&str]) -> String {
        let args = [&["search"], args].concat();
        AgentService::new(self.home.environment())
            .execute(agent_command(&args))
            .unwrap()
    }

    /// The session ID of each session the session list's search shows for
    /// `query` under `window`, best first, with its score.
    fn listed(&self, query: &str, window: &TimeFilter) -> Vec<(String, f64)> {
        let rows = self.home.rows(&self.home.environment());
        let now = TestClock::default().wall().with_timezone(&chrono::Local);
        try_debug_search(
            &rows,
            &precompute_search_text_within(&rows, window),
            &SearchTextsInMemory::read(&rows),
            query,
            now,
            |_| true,
        )
        .unwrap()
        .results
        .into_iter()
        .map(|(index, score)| (rows[index].session_id.clone(), score.total))
        .collect()
    }

    fn listed_ids(&self, query: &str) -> Vec<String> {
        self.listed(query, &TimeFilter::default())
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// The output of a hybrid search for `query`, `flat` or grouped, without
    /// any semantic hit: its lexical half searches the sessions as
    /// `agent search` does, reading their hit messages and lines from the
    /// session cache.
    fn hybrid_output_without_semantic_hits(&self, query: &str, flat: bool) -> String {
        let rows = self.home.rows(&self.home.environment());
        let keys = rows
            .iter()
            .map(|row| {
                AgentConversationKey::from_conversation(row, &CanonicalDirectories::of_system())
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let request = AgentSearchRequest {
            query: query.to_owned(),
            top: 10,
            cli_mode: Some(SearchMode::Hybrid),
            config_mode: None,
            tui_semantic_search: None,
            flat,
            hits_per_conversation: 2,
            retrieval_hits_per_conversation: None,
            all_hits: false,
            budget: None,
            session_offset: 0,
            window: TimeFilter::default(),
        };
        let every_row = (0..rows.len()).collect::<Vec<_>>();
        let ranking = lexically_rank_scoped(
            &rows,
            query,
            ScopedSessions {
                indices: &every_row,
                scope: AgentSearchScope::Global,
            },
            SearchMode::Lexical,
            &request.window,
            &TestClock::default(),
        )
        .unwrap();
        let lexical_request = hybrid_lexical_request(&request);
        let clock = TestClock::default();
        let wait = WaitStatus::default();
        let lexical = run_global_lexical_search_reporting(
            &lexical_request,
            &rows,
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
                        retrieval_hits_per_session(&lexical_request),
                        key,
                    )?)
                },
                bytes: |_, key: &AgentConversationKey| key.transcript_bytes,
            },
            None,
        )
        .unwrap();
        let inputs = resolved_conversations_for_keys(&keys)
            .into_iter()
            .zip(&rows)
            .enumerate()
            .map(|(index, (resolved, conversation))| AgentConversationInput {
                conversation,
                resolved,
                original_index: index,
            })
            .collect::<Vec<_>>();
        let without_semantic_hits = RankedHits {
            conversations: Vec::new(),
            chunks: Vec::new(),
        };
        format_agent_output(&run_global_hybrid_search(
            &request,
            lexical
                .fusion_hits
                .expect("a hybrid search's lexical half is flat"),
            lexical.output.coverage,
            &lexical.session_order,
            &lexical.groups_without_hits,
            &without_semantic_hits,
            &inputs,
        ))
    }
}

/// The `conversation` records of `output`.
fn conversation_records(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter(|line| line.starts_with("conversation rank="))
        .collect()
}

/// The session ID of each `conversation` record of `output`, in order.
fn printed_ids(output: &str) -> Vec<String> {
    conversation_records(output)
        .into_iter()
        .map(|record| atom(record, "uuid").unwrap().to_owned())
        .collect()
}

/// The session ID of each `title` record of `output`, a flat output, in
/// order.
fn titled_ids(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|line| line.starts_with("title "))
        .map(|record| atom(record, "uuid").unwrap().to_owned())
        .collect()
}

/// The `score=` of the first `hit` record of session `id` in `output`.
fn best_hit_score(output: &str, id: &str) -> f64 {
    output
        .lines()
        .find(|line| line.starts_with("hit ") && atom(line, "uuid") == Some(id))
        .and_then(|hit| atom(hit, "score"))
        .unwrap_or_else(|| panic!("{id} has a hit:\n{output}"))
        .parse()
        .unwrap()
}

#[test]
fn agent_search_prints_sessions_in_list_order_for_words_and_quoted_phrase() {
    let sessions = AuthorAndReaders::new();

    for query in QUERIES {
        let listed = sessions.listed_ids(query);
        let output = sessions.agent_search(&[query]);

        assert_eq!(
            listed,
            [AUTHOR, REREADER, READER],
            "{query:?}: the list ranks the author first"
        );
        let author_hit = best_hit_score(&output, AUTHOR);
        assert!(
            [READER, REREADER]
                .iter()
                .any(|reader| best_hit_score(&output, reader) > author_hit),
            "{query:?}: a reader's best hit scores above the author's:\n{output}"
        );
        assert_eq!(
            printed_ids(&output),
            listed,
            "{query:?}: agent search prints the sessions in the list's order:\n{output}"
        );
    }
}

#[test]
fn flat_search_names_sessions_in_list_order_when_readers_hits_tie() {
    let sessions = AuthorAndReaders::new();

    for query in QUERIES {
        let output = sessions.agent_search(&[query, "--flat"]);

        assert_eq!(
            titled_ids(&output),
            [AUTHOR, REREADER, READER],
            "{query:?}: the readers' tied hits print in the list's order:\n{output}"
        );
    }
}

#[test]
fn top_one_prints_first_ranked_session_and_offset_continues_in_order() {
    let sessions = AuthorAndReaders::new();

    for query in QUERIES {
        let listed = sessions.listed_ids(query);
        let pages = (0..listed.len())
            .map(|offset| {
                let offset = offset.to_string();
                printed_ids(&sessions.agent_search(&[query, "--top", "1", "--offset", &offset]))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            pages,
            listed.iter().map(|id| vec![id.clone()]).collect::<Vec<_>>(),
            "{query:?}: `--top 1` prints the session ranked first, and each offset the next"
        );
    }
}

#[test]
fn hybrid_search_ranks_sessions_lexically_in_list_order() {
    let sessions = AuthorAndReaders::new();
    // A quoted phrase alone searches in exact mode, whatever the mode asked.
    let [words, _] = QUERIES;

    assert_eq!(
        printed_ids(&sessions.hybrid_output_without_semantic_hits(words, false)),
        sessions.listed_ids(words),
        "without semantic hits, the fusion keeps the list's order"
    );
}

#[test]
fn flat_hybrid_search_of_session_cache_names_sessions_in_grouped_order() {
    let sessions = AuthorAndReaders::new();
    let [words, _] = QUERIES;

    let flat = sessions.hybrid_output_without_semantic_hits(words, true);
    let grouped = sessions.hybrid_output_without_semantic_hits(words, false);

    assert!(
        flat.contains(" origin=wrote ") && flat.contains(" origin=read "),
        "the hits show the lines of the edit and of the reads: {flat}"
    );
    assert_eq!(
        titled_ids(&flat),
        printed_ids(&grouped),
        "flat output names the sessions in grouped order:\n{flat}\n{grouped}"
    );
}

/// `hour` on the sessions' day, as a `--after` or `--before` value in this
/// machine's zone, and as an instant.
fn bound_at(hour: u32) -> (String, DateTime<Zone>) {
    let instant = DateTime::parse_from_rfc3339(&at(hour))
        .unwrap()
        .with_timezone(&Zone::System);
    (instant.format("%Y-%m-%dT%H:%M:%S").to_string(), instant)
}

#[test]
fn conversation_score_is_list_score_and_descends_with_rank() {
    let sessions = AuthorAndReaders::new();
    let (after, after_instant) = bound_at(10);
    let (before, before_instant) = bound_at(13);
    // The window leaves out the author's session, written at 09:00.
    let readers_window = TimeFilter {
        after: Some(after_instant),
        before: Some(before_instant),
    };
    let windows: [(Vec<&str>, TimeFilter, &[&str]); 2] = [
        (
            Vec::new(),
            TimeFilter::default(),
            &[AUTHOR, REREADER, READER],
        ),
        (
            vec!["--after", &after, "--before", &before],
            readers_window,
            &[REREADER, READER],
        ),
    ];

    for (window_args, window, listed_ids) in &windows {
        for query in QUERIES {
            let output = sessions.agent_search(&[&[query], window_args.as_slice()].concat());
            let printed = conversation_records(&output)
                .into_iter()
                .map(|record| {
                    (
                        atom(record, "uuid").unwrap().to_owned(),
                        atom(record, "score").unwrap().to_owned(),
                    )
                })
                .collect::<Vec<_>>();

            let listed = sessions
                .listed(query, window)
                .into_iter()
                .map(|(id, score)| (id, format!("{score:.6}")))
                .collect::<Vec<_>>();
            assert_eq!(
                listed.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
                *listed_ids,
                "{query:?} {window_args:?}: the list's sessions"
            );
            assert_eq!(
                printed, listed,
                "{query:?} {window_args:?}: each `conversation` record's score is the list's \
                 score of its session"
            );
            let scores = printed
                .iter()
                .map(|(_, score)| score.parse::<f64>().unwrap())
                .collect::<Vec<_>>();
            assert!(
                scores.windows(2).all(|pair| pair[0] > pair[1]),
                "{query:?} {window_args:?}: the scores descend with rank: {scores:?}"
            );
        }
    }
}
