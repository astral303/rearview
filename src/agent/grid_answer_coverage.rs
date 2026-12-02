//! The whole output of `agent read`, `agent outline` and `agent within` for
//! the commands of the agent command grid, run through [`AgentService`] on the
//! Claude Code every-record session. The test's current date is in December,
//! in US Eastern Time (`-05:00`); the session was written in September
//! (`-04:00`).

use crate::agent::service::AgentService;
use crate::agent::test_support::agent_command;
use crate::cache_file::test_support::TemporaryCacheDirectory;
use crate::clock::{TestClock, Zone};
use crate::history;
use crate::history::provider::SessionStorage;
use crate::history::provider::contract_tests::{kept_storage_under, registered_fixtures};
use std::sync::Arc;

/// The Claude Code every-record session in a session cache, and the
/// reference `agent sessions` prints for it.
struct ClaudeSession {
    storage: &'static dyn SessionStorage,
    cache: TemporaryCacheDirectory,
    reference: String,
    _home: tempfile::TempDir,
}

impl ClaudeSession {
    fn new() -> Self {
        let fixture = registered_fixtures()
            .into_iter()
            .find(|fixture| fixture.provider().source() == history::Source::Claude)
            .expect("Claude Code has a registered fixture");
        let home = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let mut session = Self {
            storage: kept_storage_under(fixture, home.path()),
            cache: crate::tui::claude_home::admitted_cache(),
            reference: String::new(),
            _home: home,
        };
        let listing = session.run("sessions --all");
        session.reference = listing
            .split_whitespace()
            .find_map(|atom| atom.strip_prefix("ref="))
            .expect("agent sessions lists the session")
            .to_owned();
        session
    }

    /// The output of `command`, `agent` and its words after it, each `REF`
    /// in a word replaced by the session's reference; the error record for a
    /// command that fails.
    fn run(&self, command: &str) -> String {
        let words = command
            .split(' ')
            .map(|word| word.replace("REF", &self.reference))
            .collect::<Vec<_>>();
        let words = words.iter().map(String::as_str).collect::<Vec<_>>();
        let clock = TestClock::in_zone(Zone::UsEastern);
        clock.set_wall(
            chrono::DateTime::parse_from_rfc3339("2026-12-02T12:00:00Z")
                .unwrap()
                .to_utc(),
        );
        let environment = history::environment::test_support::environment_on_clock(
            vec![self.storage],
            Some(self.cache.path()),
            Arc::new(clock),
        );
        AgentService::new(environment)
            .execute(agent_command(&words))
            .unwrap_or_else(crate::error_report)
    }

    /// `text` with each `REF` replaced by the session's reference, and each
    /// `CONVERSATION` by its `conversation` record without the line break.
    fn expected(&self, text: &str) -> String {
        text.replace(
            "CONVERSATION",
            "conversation project=pr_21cafa6a9e25db55 \
             uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF",
        )
        .replace("REF", &self.reference)
    }
}

/// An output without any message names the session's offset, `-04:00`, in
/// `tz=`, and an outline's `at=` and `to=` don't repeat it.
#[test]
fn outputs_without_a_message_name_sessions_offset() {
    let session = ClaudeSession::new();
    for (command, expected) in [
        (
            "read REF:m3 --match zzqqxx",
            "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
             matched-messages=0 tz=-04:00 hidden-tool-results=1\n\
             CONVERSATION\n",
        ),
        (
            "outline REF:m3 --after 2026-11-01",
            "protocol agent-outline cut=none chars=20000 policy=text messages=49 subagents=3 \
             subagent-messages=5 at=2026-09-01T06:00:00 to=2026-09-01T06:34:01 tz=-04:00 \
             messages-in-window=0\n\
             CONVERSATION\n",
        ),
        (
            "within REF:m3 zzqqxx --mode lexical",
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=0 \
             tz=-04:00\n\
             query text=zzqqxx hits=0\n\
             CONVERSATION:m3\n",
        ),
    ] {
        assert_eq!(
            session.run(command),
            session.expected(expected),
            "{command} names the session's offset"
        );
    }
}
