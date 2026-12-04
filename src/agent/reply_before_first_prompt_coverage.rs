//! A Claude Code session can open with a reply before its first prompt: an
//! API error notice, or a background session's copy of the call whose result
//! is its first user entry. Over both:
//!
//! - `agent read`, `agent outline` and `agent within` number the reply `m1`,
//!   and the list counts it among the session's messages;
//! - `agent search` for text only that reply holds prints a hit on `m1`,
//!   showing the line and origin the session list shows.
//!
//! A `Warmup` prompt and its reply stay unnumbered.

use super::hit_line_coverage::{first_hit_shows_list_line, list_line};
use crate::agent::service::AgentService;
use crate::agent::test_support::{
    MessageKey, PositionalRecord, addressed_messages, agent_command, atom, outline_records,
    read_records,
};
use crate::tui::claude_home::ClaudeHome;
use serde_json::{Value, json};
use std::path::PathBuf;

fn timestamp(second: u32) -> String {
    format!("2026-10-01T12:00:{second:02}Z")
}

fn prompt(second: u32, text: &str) -> Value {
    json!({"type": "user", "timestamp": timestamp(second),
        "message": {"role": "user", "content": text}})
}

fn reply(second: u32, id: &str, text: &str) -> Value {
    json!({"type": "assistant", "timestamp": timestamp(second), "message": {"role": "assistant",
        "id": id, "model": "claude-opus-5", "content": [{"type": "text", "text": text}]}})
}

/// A session holding a reply before its first prompt.
struct ReplyBeforePromptCase {
    shape: &'static str,
    records: Vec<Value>,
    /// Text the reply before the first prompt holds and no other message
    /// does.
    marker: &'static str,
    message_count: usize,
}

fn reply_before_prompt_cases() -> [ReplyBeforePromptCase; 2] {
    let api_error_notice = json!({"type": "assistant", "timestamp": timestamp(0),
        "isApiErrorMessage": true, "error": "authentication_failed",
        "message": {"role": "assistant", "id": "msg_error", "model": "<synthetic>",
            "content": [{"type": "text", "text": "Login expired · Please run /login"}]}});
    let copied_call = json!({"type": "assistant", "timestamp": timestamp(0), "sessionKind": "bg",
        "message": {"role": "assistant", "id": "msg_copied", "model": "claude-opus-5",
            "content": [{"type": "tool_use", "id": "toolu_copied", "name": "Bash",
                "input": {"command": "cargo nextest run --workspace"}}]}});
    let copied_result = json!({"type": "user", "timestamp": timestamp(1), "sessionKind": "bg",
        "message": {"role": "user", "content": [{"type": "tool_result",
            "tool_use_id": "toolu_copied", "content": "test result: ok"}]}});
    [
        ReplyBeforePromptCase {
            shape: "API error notice",
            records: vec![
                api_error_notice,
                prompt(2, "Start the release"),
                reply(3, "msg_a1", "Starting the release."),
            ],
            marker: "Login expired",
            message_count: 3,
        },
        ReplyBeforePromptCase {
            shape: "background session's copied call",
            records: vec![
                copied_call,
                copied_result,
                prompt(2, "Check the release"),
                reply(3, "msg_a1", "The release passes."),
            ],
            marker: "nextest",
            message_count: 4,
        },
    ]
}

/// One session in a Claude Code configuration directory of its own.
struct OneSession {
    home: ClaudeHome,
    transcript: PathBuf,
}

impl OneSession {
    fn of(records: &[Value]) -> Self {
        let home = ClaudeHome::new();
        let transcript = home.write_records("0b000000-0000-4000-8000-000000000001", records);
        Self { home, transcript }
    }

    /// The output of the agent command `command` on the session, with
    /// `args` after its ref.
    fn run_on_session(&self, command: &str, args: &[&str]) -> String {
        let reference = self.transcript.to_string_lossy();
        self.run(&[&[command, &reference], args].concat())
    }

    /// The output of `agent search` with `args`.
    fn search(&self, args: &[&str]) -> String {
        self.run(&[&["search"], args].concat())
    }

    fn run(&self, words: &[&str]) -> String {
        AgentService::new(self.home.environment())
            .execute(agent_command(words))
            .unwrap()
    }

    /// The session's row in the list.
    fn row(&self) -> crate::history::Conversation {
        let mut rows = self.home.rows(&self.home.environment());
        assert_eq!(rows.len(), 1, "the list shows the session");
        rows.remove(0)
    }
}

/// The messages of the first record of `records` holding `text`.
fn messages_holding(records: &[PositionalRecord<'_>], text: &str) -> Option<Vec<MessageKey>> {
    records
        .iter()
        .find(|record| record.content.iter().any(|line| line.contains(text)))
        .map(|record| addressed_messages(record.address))
}

/// The `hit=` address of each `hit` record of `output`, in order.
fn hit_addresses(output: &str) -> Vec<Option<&str>> {
    output
        .lines()
        .filter(|line| line.starts_with("hit "))
        .map(|line| atom(line, "hit"))
        .collect()
}

#[test]
fn reply_before_first_prompt_is_m1_in_read_outline_within_and_list() {
    for case in reply_before_prompt_cases() {
        let (shape, marker) = (case.shape, case.marker);
        let session = OneSession::of(&case.records);

        let read = session.run_on_session("read", &["--tools", "--tool-results"]);
        assert_eq!(
            messages_holding(&read_records(&read), marker),
            Some(vec![(None, 1)]),
            "{shape}: agent read prints the reply as m1:\n{read}"
        );
        let outline = session.run_on_session("outline", &["--tools"]);
        assert_eq!(
            messages_holding(&outline_records(&outline), marker),
            Some(vec![(None, 1)]),
            "{shape}: agent outline prints the reply as m1:\n{outline}"
        );
        let within = session.run_on_session("within", &[marker, "--mode", "lexical"]);
        assert_eq!(
            hit_addresses(&within),
            [Some("m1")],
            "{shape}: agent within finds the reply at m1:\n{within}"
        );
        assert_eq!(
            session.row().message_count,
            case.message_count,
            "{shape}: the list counts the reply among the messages"
        );
    }
}

#[test]
fn search_matching_only_reply_before_first_prompt_prints_hit_on_list_line() {
    for case in reply_before_prompt_cases() {
        let (shape, marker) = (case.shape, case.marker);
        let session = OneSession::of(&case.records);
        let listed = list_line(&session.row(), marker)
            .unwrap_or_else(|| panic!("{shape}: the list shows a line for {marker}"));

        let search = session.search(&[marker, "--mode", "lexical"]);

        assert!(
            search.contains("\nsessions matched=1 ") && hit_addresses(&search) == [Some("m1")],
            "{shape}: agent search prints the session's hit on m1:\n{search}"
        );
        assert!(
            first_hit_shows_list_line(&search, &listed),
            "{shape}: the hit shows the list's line {listed:?}:\n{search}"
        );
    }
}

#[test]
fn warmup_and_its_reply_stay_unnumbered() {
    let session = OneSession::of(&[
        prompt(0, "Warmup"),
        reply(1, "msg_warmup", "Ready to help with the release."),
        prompt(2, "Start the release"),
        reply(3, "msg_a1", "Starting the release."),
    ]);

    let read = session.run_on_session("read", &[]);

    let records = read_records(&read);
    assert_eq!(
        (
            messages_holding(&records, "Start the release"),
            messages_holding(&records, "Ready to help"),
        ),
        (Some(vec![(None, 1)]), None),
        "agent read numbers the first prompt m1, and leaves out the warmup's reply:\n{read}"
    );
    assert_eq!(
        session.row().message_count,
        2,
        "the list counts neither the warmup nor its reply"
    );
}
