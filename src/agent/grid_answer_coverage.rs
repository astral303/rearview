//! The whole output of the agent commands of the agent command grid, parsed
//! as the binary parses them and run through [`AgentService`] on the Claude
//! Code every-record session; one test reads every agent's. The test's
//! current date is in December, in US Eastern Time (`-05:00`); the session
//! was written in September (`-04:00`).

use crate::agent::service::AgentService;
use crate::agent::test_support::{atom, percent_decoded, without_ignored_flag_records};
use crate::cache_file::test_support::TemporaryCacheDirectory;
use crate::clock::{TestClock, Zone};
use crate::history;
use crate::history::provider::SessionStorage;
use crate::history::provider::contract_tests::{
    ProviderFixture, kept_storage_under, registered_fixtures,
};
use std::sync::Arc;

/// An agent's every-record session in a session cache, and the reference
/// `agent sessions` prints for it; [`Self::new`] builds Claude Code's.
struct EveryRecordSession {
    storage: &'static dyn SessionStorage,
    cache: TemporaryCacheDirectory,
    reference: String,
    _home: tempfile::TempDir,
}

impl EveryRecordSession {
    fn new() -> Self {
        let fixture = registered_fixtures()
            .into_iter()
            .find(|fixture| fixture.provider().source() == history::Source::Claude)
            .expect("Claude Code has a registered fixture");
        Self::of(fixture)
    }

    /// The every-record session of `fixture`, any agent's.
    fn of(fixture: &'static dyn ProviderFixture) -> Self {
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
        self.run_words(&command.split(' ').collect::<Vec<_>>())
    }

    /// The output of the `agent read` command the `read` record of `output`
    /// names, each `match=` decoded into a `--match`.
    fn run_read_record(&self, output: &str) -> String {
        let record = output
            .lines()
            .find(|line| line.starts_with("read "))
            .unwrap_or_else(|| panic!("the output ends with a read record:\n{output}"));
        self.run_recipe(record)
    }

    /// [`Self::run_read_record`] of the `continue read` record of `output`.
    fn run_continue_read_record(&self, output: &str) -> String {
        let record = continue_read_record(output)
            .unwrap_or_else(|| panic!("the output ends with a continue read record:\n{output}"));
        self.run_recipe(record)
    }

    /// [`Self::run_words`] of the [`recipe_words`] of `record`.
    fn run_recipe(&self, record: &str) -> String {
        let words = recipe_words(record);
        self.run_words(&words.iter().map(String::as_str).collect::<Vec<_>>())
    }

    /// The pages of `command` under `--budget budget`: its output, then the
    /// output of the `continue read` record of each page under the same
    /// budget, until a page doesn't contain one.
    fn pages(&self, command: &str, budget: usize) -> Vec<String> {
        const MAX_PAGES: usize = 10;
        let mut pages = vec![self.run(&format!("{command} --budget {budget}"))];
        while let Some(record) = pages
            .last()
            .and_then(|page| continue_read_record(page))
            .map(str::to_owned)
        {
            assert!(
                pages.len() < MAX_PAGES,
                "the pages of {command} end at --budget {budget}:\n{}",
                pages.join("\n")
            );
            let mut words = recipe_words(&record);
            words.extend(["--budget".to_owned(), budget.to_string()]);
            pages.push(self.run_words(&words.iter().map(String::as_str).collect::<Vec<_>>()));
        }
        pages
    }

    /// [`Self::run`] of the command's words. A command that doesn't parse
    /// prints its `agent-error` record, or the parser's usage text.
    fn run_words(&self, words: &[&str]) -> String {
        let words = words
            .iter()
            .map(|word| word.replace("REF", &self.reference))
            .collect::<Vec<_>>();
        let arguments = ["rearview", "agent"]
            .into_iter()
            .chain(words.iter().map(String::as_str));
        let command = match crate::cli::parse_args(arguments) {
            Ok(crate::cli::Args {
                command: Some(crate::cli::Commands::Agent { command }),
                ..
            }) => *command,
            Ok(_) => panic!("{words:?} is an agent command"),
            Err(crate::cli::ArgsFailure::Agent(error)) => {
                return crate::agent::diagnostic::format_error(&error);
            }
            Err(crate::cli::ArgsFailure::Parser(error)) => return error.render().to_string(),
        };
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
            .execute(command)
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

    /// Fails naming each of `cases`, a command and its expected output as
    /// [`Self::expected`] reads it, whose output differs.
    fn assert_prints(&self, cases: &[(&str, &str)]) {
        let differing = cases
            .iter()
            .filter_map(|(command, expected)| {
                let (output, expected) = (self.run(command), self.expected(expected));
                (output != expected)
                    .then(|| format!("{command}\n  prints:   {output:?}\n  expected: {expected:?}"))
            })
            .collect::<Vec<_>>();
        assert!(
            differing.is_empty(),
            "each command prints its expected output:\n{}",
            differing.join("\n")
        );
    }
}

/// The first `continue read` record of `output`, after `continue `. A read
/// of one conversation prints one at most.
fn continue_read_record(output: &str) -> Option<&str> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("continue "))
}

/// The words of `record`, a `read` recipe, as an `agent read` command:
/// `refs=` as one argument, each `match=` decoded into a `--match`.
fn recipe_words(record: &str) -> Vec<String> {
    let mut words = vec!["read".to_owned()];
    for field in record.split_whitespace().skip(1) {
        let (name, value) = field.split_once('=').unwrap();
        match (name, value) {
            ("ref" | "refs", refs) => words.push(refs.to_owned()),
            ("hit", hit) => words.extend(["--hit".to_owned(), hit.to_owned()]),
            ("match", text) => words.extend(["--match".to_owned(), percent_decoded(text)]),
            ("context", lines) => words.extend(["--context".to_owned(), lines.to_owned()]),
            ("lines", range) => words.extend(["--lines".to_owned(), range.to_owned()]),
            (flag, "true") => words.push(format!("--{flag}")),
            (_, "false") => {}
            _ => panic!("the test reads each atom of {record}"),
        }
    }
    words
}

/// The records of `output` naming messages, `m5 …` or `s2:m1..m3 hidden …`,
/// without their content lines and without `calls=`. A `hidden` record names
/// the calls its results answer when the read doesn't contain them, and the
/// calls a page contains depend on the message it starts at.
fn message_records(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|line| {
            let mut chars = line.chars();
            matches!(chars.next(), Some('m' | 's'))
                && chars.next().is_some_and(|second| second.is_ascii_digit())
        })
        .map(|record| {
            record
                .split(' ')
                .filter(|atom| !atom.starts_with("calls="))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

/// True when `output` prints text of the fixture's sub-agents.
fn prints_subagent_text(output: &str) -> bool {
    [
        "INLINE_SUBAGENT_SENTINEL",
        "SPLICED_SUBAGENT_SENTINEL",
        "FORKED_SUBAGENT_SENTINEL",
    ]
    .iter()
    .any(|sentinel| output.contains(sentinel))
}

/// A `--match` read prints the `hidden` records of the hidden messages that
/// match, in runs of consecutive ones, counts them in
/// `hidden-matched-messages=`, and leaves out the other hidden messages.
/// Without a shown match, it ends with the `read` record of its ref with
/// the `--match` and the flags that show those messages. A `--lines` read of
/// a hidden message ends with that record carrying `lines=`.
#[test]
fn match_and_lines_reads_name_hidden_messages_they_slice() {
    let session = EveryRecordSession::new();
    let hidden_plugin_records = "\
        subagent s1 type=general-purpose launch=m4 span=s1:m1 report=m5 : Read the README\n\
        subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the plugin starts\n\
        subagent s3 type=fork span=s3:m1 : fork\n\
        day 2026-09-01\n";
    let hidden_plugin_runs = "\
        m3 hidden 06:00:03 tool-results=1 calls=m2.1\n\
        s1:m1 hidden 06:00:06 subagent-messages=1\n\
        m5..m6 hidden 06:00:07..06:00:08 launches=s2 tools=1 tool-results=1 calls=m4.1\n\
        s2:m1..m2 hidden 06:00:12..06:00:16 subagent-messages=2\n\
        m7 hidden 06:00:20 tool-results=1 calls=m6.1\n\
        s3:m1 hidden 06:00:30 subagent-messages=1\n";
    let header_atoms = "tz=-04:00 hidden-tools=3 hidden-tool-results=3 hidden-thinking=1 \
                        hidden-subagent-messages=5";
    session.assert_prints(&[
        (
            "read REF:m2..m8 --match plugin",
            &format!(
                "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
                 matched-messages=0 hidden-matched-messages=8 {header_atoms}\n\
                 CONVERSATION\n\
                 {hidden_plugin_records}{hidden_plugin_runs}\
                 read ref=REF:m2..m8 match=plugin context=3 tools=true tool-results=true \
                 thinking=false subagents=true\n"
            ),
        ),
        (
            "read REF:m1..m8 --match plugin --match listing -C 0",
            &format!(
                "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
                 matched-messages=2 hidden-matched-messages=8 {header_atoms}\n\
                 CONVERSATION\n\
                 {hidden_plugin_records}\
                 m1 user 06:00:00 slice=match=plugin match=listing context=0 matches=1 \
                 anchor=ma_b70d0050c8cbc1e7\n\
                 | >1: USER_TEXT_SENTINEL: check the plugin's files and how it starts\n\
                 m2 06:00:02 hidden-tools=Bash hidden-thinking=1 slice=match=plugin \
                 match=listing context=0 matches=1 anchor=ma_9118b1c616e424d6\n\
                 | >1: ASSISTANT_TEXT_SENTINEL: listing the files first.\n\
                 {hidden_plugin_runs}"
            ),
        ),
        (
            "read REF:m3 --lines 1..2",
            "protocol agent-read cut=none chars=20000 policy=text over-budget=none tz=-04:00 \
             hidden-tool-results=1\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m3 hidden 06:00:03 tool-results=1 calls=m2.1\n\
             read ref=REF:m3 lines=1..2 tools=false tool-results=true thinking=false \
             subagents=false\n",
        ),
    ]);
    let recipe = session.run_read_record(&session.run("read REF:m2..m8 --match plugin"));
    let header = recipe.lines().next().unwrap();
    assert!(
        header.contains(" matched-messages=8 ") && !header.contains("hidden-matched-messages"),
        "the read the recipe names shows the 8 hidden messages that match:\n{recipe}"
    );
}

/// The `read` record of a `--match` read percent-encodes each text, and the
/// read it names, with each `match=` decoded, shows the hidden messages that
/// match.
#[test]
fn match_read_record_names_encoded_texts_of_read_showing_hidden_matches() {
    let session = EveryRecordSession::new();
    let read = session.run_words(&[
        "read",
        "REF:m2..m8",
        "--match",
        "the plugin",
        "--match",
        "100% sure",
    ]);
    let header = read.lines().next().unwrap();
    assert!(
        header.contains(" matched-messages=0 hidden-matched-messages=7 ")
            && read.contains(" match=the%20plugin match=100%25%20sure "),
        "the read counts 7 hidden messages that match and encodes each text:\n{read}"
    );
    let recipe = session.run_read_record(&read);
    let header = recipe.lines().next().unwrap();
    assert!(
        header.contains(" matched-messages=7 ") && !header.contains("hidden-matched-messages"),
        "the read the recipe names shows the 7 hidden messages that match:\n{recipe}"
    );
}

/// A `--match` read finds a line in a part a hidden message with text
/// hides, such as a sub-agent message's thinking: it prints the message's
/// `hidden` record, and its `read` record adds the flag that shows the part.
#[test]
fn match_read_finds_line_in_part_of_hidden_message_with_text() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "read REF:m6..m7 --match SUBAGENT_THINKING_SENTINEL",
        "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
         matched-messages=0 hidden-matched-messages=1 tz=-04:00 hidden-tools=1 \
         hidden-tool-results=1 hidden-subagent-messages=4\n\
         CONVERSATION\n\
         subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the plugin starts\n\
         day 2026-09-01\n\
         s2:m1 hidden 06:00:12..06:00:15 subagent-messages=1\n\
         read ref=REF:m6..m7 match=SUBAGENT_THINKING_SENTINEL context=3 tools=false \
         tool-results=false thinking=true subagents=true\n",
    )]);
    let recipe = session.run(
        "read REF:m6..m7 --match SUBAGENT_THINKING_SENTINEL --context 3 --thinking --subagents",
    );
    assert!(
        recipe
            .lines()
            .next()
            .unwrap()
            .contains(" matched-messages=1 "),
        "the read the recipe names shows the match:\n{recipe}"
    );
}

/// A `--match` read prints, for a shown message whose only match is in a
/// hidden part, its thinking or a call, the message's record without content
/// lines, with its hidden atoms, and counts it in `hidden-matched-messages=`.
/// Without a shown match, the read ends with the `read` record that repeats
/// the slice, with the flag that shows the match; that read shows it.
#[test]
fn match_read_prints_record_of_shown_message_matching_in_hidden_part() {
    let session = EveryRecordSession::new();
    let header = |matched| {
        format!(
            "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
             matched-messages={matched} hidden-matched-messages=1 tz=-04:00 hidden-tools=1 \
             hidden-tool-results=1 hidden-thinking=1\n\
             CONVERSATION\n\
             day 2026-09-01\n"
        )
    };
    let m2 = "m2 06:00:02 hidden-tools=Bash hidden-thinking=1\n";
    session.assert_prints(&[
        (
            "read REF:m1..m3 --match THINKING_SENTINEL",
            &format!(
                "{}{m2}\
                 read ref=REF:m1..m3 match=THINKING_SENTINEL context=3 tools=false \
                 tool-results=false thinking=true subagents=false\n",
                header(0)
            ),
        ),
        (
            "read REF:m1..m3 --match TOOL_CALL_SENTINEL",
            &format!(
                "{}{m2}\
                 read ref=REF:m1..m3 match=TOOL_CALL_SENTINEL context=3 tools=true \
                 tool-results=false thinking=false subagents=false\n",
                header(0)
            ),
        ),
        (
            "read REF:m1..m3 --match THINKING_SENTINEL --match USER_TEXT_SENTINEL",
            &format!(
                "{}m1 user 06:00:00 slice=match=THINKING_SENTINEL match=USER_TEXT_SENTINEL \
                 context=3 matches=1 anchor=ma_b70d0050c8cbc1e7\n\
                 | >1: USER_TEXT_SENTINEL: check the plugin's files and how it starts\n\
                 {m2}",
                header(1)
            ),
        ),
    ]);
    for text in ["THINKING_SENTINEL", "TOOL_CALL_SENTINEL"] {
        let read = session.run(&format!("read REF:m1..m3 --match {text}"));
        let recipe = session.run_read_record(&read);
        assert!(
            recipe.contains(" matched-messages=1 ")
                && recipe
                    .lines()
                    .any(|line| line.starts_with("| >") && line.contains(text)),
            "the read the recipe names shows the match:\n{recipe}"
        );
    }
}

/// A `--match` read prints the slice of a message with a match in a shown
/// part and in a hidden part, and doesn't count it in
/// `hidden-matched-messages=`: m2's text, thinking and call contain
/// `SENTINEL`. A read of a call's address doesn't print a record for a match
/// in the rest of the call's message.
#[test]
fn match_read_prints_slice_of_shown_match_beside_hidden_one_and_nothing_outside_call() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "read REF:m2 --match SENTINEL",
            "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
             matched-messages=1 tz=-04:00 hidden-tools=1 hidden-thinking=1\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m2 06:00:02 hidden-tools=Bash hidden-thinking=1 slice=match=SENTINEL context=3 \
             matches=1 anchor=ma_9118b1c616e424d6\n\
             | >1: ASSISTANT_TEXT_SENTINEL: listing the files first.\n",
        ),
        (
            "read REF:m2.1 --match ASSISTANT_TEXT_SENTINEL",
            "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results \
             over-budget=none matched-messages=0 tz=-04:00\n\
             CONVERSATION\n",
        ),
    ]);
}

/// A `--match` read whose budget keeps runs of hidden messages that match,
/// and no message it shows, ends with the `read` record of the runs it
/// keeps and the `continue read` record of the messages it leaves out.
#[test]
fn budgeted_match_read_of_hidden_messages_names_kept_runs_and_continues_with_rest() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "read REF:m2..m8 --match plugin --budget 800",
        "protocol agent-read cut=tail chars=800 full=940 policy=text over-budget=m5..m8 \
         matched-messages=0 hidden-matched-messages=8 tz=-04:00 hidden-tools=2 \
         hidden-tool-results=1 hidden-thinking=1 hidden-subagent-messages=2\n\
         CONVERSATION\n\
         subagent s1 type=general-purpose launch=m4 span=s1:m1 report=m5 : Read the README\n\
         day 2026-09-01\n\
         m3 hidden 06:00:03 tool-results=1 calls=m2.1\n\
         s1:m1 hidden 06:00:06 subagent-messages=1\n\
         read ref=REF:m3..m4 match=plugin context=3 tools=false tool-results=true \
         thinking=false subagents=true\n\
         continue read refs=REF:m5..m8 match=plugin context=3 tools=false tool-results=false \
         thinking=false subagents=false\n",
    )]);
}

/// On a call's address, `-B`, `-A` and `-C` cover the call's message, the
/// messages containing its results and the messages before and after them.
/// The call and its result print whole, and the rest by the read's flags:
/// m2's text beside its call. In the session's own thread and in a
/// sub-agent's, and for a call with its result in its own message.
#[test]
fn context_on_call_adds_its_message_and_messages_around_call_and_its_result() {
    let session = EveryRecordSession::new();
    let m1_to_m3 = "\
        m1 user 06:00:00\n\
        | USER_TEXT_SENTINEL: check the plugin's files and how it starts\n\
        m2 06:00:02 hidden-thinking=1\n\
        | ASSISTANT_TEXT_SENTINEL: listing the files first.\n\
        m2.1 06:00:02 result=m3\n\
        | Bash: ls TOOL_CALL_SENTINEL\n\
        m3 06:00:03 call=m2.1\n\
        | TOOL_RESULT_SENTINEL\n\
        | plugin.json\n";
    session.assert_prints(&[
        (
            "read REF:m2.1 -B 1",
            &format!(
                "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results \
                 over-budget=none tz=-04:00 hidden-thinking=1\n\
                 CONVERSATION\n\
                 day 2026-09-01\n\
                 {m1_to_m3}"
            ),
        ),
        (
            "read REF:m2.1 -C 1",
            &format!(
                "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results \
                 over-budget=none tz=-04:00 hidden-tools=1 hidden-thinking=1 \
                 hidden-subagent-messages=1\n\
                 CONVERSATION\n\
                 subagent s1 type=general-purpose launch=m4 span=s1:m1 report=m5 : Read the README\n\
                 day 2026-09-01\n\
                 {m1_to_m3}\
                 m4 hidden 06:00:04 launches=s1 tools=1\n\
                 s1:m1 hidden 06:00:06 subagent-messages=1\n"
            ),
        ),
        (
            "read REF:s2:m2.1 -C 1",
            "protocol agent-read cut=none chars=20000 \
             policy=text+tools+tool-results+subagents over-budget=none tz=-04:00 \
             hidden-thinking=1\n\
             CONVERSATION\n\
             subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the plugin starts\n\
             day 2026-09-01\n\
             s2:m1 06:00:12..06:00:15 hidden-thinking=1\n\
             | SPLICED_SUBAGENT_SENTINEL: the plugin starts from plugin.json.\n\
             s2:m2.1 06:00:16 result=s2:m3\n\
             | tool SubagentHandback input_keys=message\n\
             | UNDELIVERED_REPORT_SENTINEL: the plugin starts from plugin.json.\n\
             s2:m3 06:00:16 call=s2:m2.1\n\
             | {\"success\":false,\"message\":\"Nothing was sent: SubagentHandback is not active \
             for this agent. Write your report as plain text instead.\"}\n",
        ),
        (
            "read REF:m14.1 -C 1",
            "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results \
             over-budget=none tz=-04:00 hidden-tools=1 hidden-tool-results=1\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m13 user 06:02:02\n\
             | QUEUED_PROMPT_SENTINEL: and run the tests\n\
             m14 user 06:02:03\n\
             m14.1 06:02:03\n\
             | List dir: plans\n\
             m14.1 result 06:02:03\n\
             | DIRECTORY_LISTING_SENTINEL.md\n\
             | notes.md\n\
             m15 hidden 06:02:03 tools=1 tool-results=1\n",
        ),
    ]);
}

/// `--tail` on a call's address counts the call and its result as one and
/// prints both.
#[test]
fn tail_on_call_counts_call_and_its_result_as_one() {
    let session = EveryRecordSession::new();
    let differing = differing_outputs(
        &session,
        &[
            ("read REF:m2.1 --tail 1", "read REF:m2.1"),
            ("read REF:s2:m2.1 --tail 1", "read REF:s2:m2.1"),
        ],
    );
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// A read of a call with `-B` or `-C`, under a budget the messages around
/// the call don't fit, keeps the call and its result, and its `continue
/// read` record reads the messages it leaves out. The `hidden` record of the
/// sub-agent messages between a call and its result is kept with the call:
/// m6.1's s2:m1..m3.
#[test]
fn budgeted_context_on_call_keeps_call_and_its_result_and_continues_with_rest() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "read REF:m14.1 -B 4 --budget 524",
            "protocol agent-read cut=head chars=524 full=618 policy=text+tools+tool-results \
             over-budget=m10..m13 tz=-04:00\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m14 user 06:02:03\n\
             m14.1 06:02:03\n\
             | List dir: plans\n\
             m14.1 result 06:02:03\n\
             | DIRECTORY_LISTING_SENTINEL.md\n\
             | notes.md\n\
             continue read refs=REF:m10..m13 tools=false tool-results=false thinking=false \
             subagents=false\n",
        ),
        (
            "read REF:m6.1 -B 3 --budget 882",
            "protocol agent-read cut=head chars=882 full=971 policy=text+tools+tool-results \
             over-budget=m3..m4 tz=-04:00 hidden-tool-results=1 hidden-subagent-messages=4\n\
             CONVERSATION\n\
             subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the \
             plugin starts\n\
             subagent s3 type=fork span=s3:m1 : fork\n\
             day 2026-09-01\n\
             m5 hidden 06:00:07 tool-results=1 calls=m4.1\n\
             m6.1 06:00:08 launches=s2 result=m7\n\
             | Agent (Explore): Check how the plugin starts\n\
             | LAUNCH_PROMPT_SENTINEL: check how the plugin starts\n\
             s2:m1..m3 hidden 06:00:12..06:00:16 subagent-messages=3\n\
             m7 06:00:20 from=s2 call=m6.1\n\
             | The plugin starts from plugin.json.\n\
             s3:m1 hidden 06:00:30 subagent-messages=1\n\
             continue read refs=REF:m3..m4 tools=false tool-results=false thinking=false \
             subagents=false\n",
        ),
    ]);
    let unbudgeted = session.run("read REF:m2.1 -C 1");
    let budgeted = session.run("read REF:m2.1 -C 1 --budget 600");
    let continued = session.run_continue_read_record(&budgeted);
    let omitted = [
        "\nm1 user 06:00:00\n",
        "\nm4 hidden 06:00:04 launches=s1 tools=1\n",
        "\ns1:m1 hidden 06:00:06 subagent-messages=1\n",
    ];
    assert!(
        omitted
            .iter()
            .all(|record| unbudgeted.contains(record) && continued.contains(record))
            && !continued.contains("agent-error"),
        "the read its `continue read` record names prints the omitted messages as the read \
         without a budget prints them:\n{unbudgeted}\n{budgeted}\n{continued}"
    );
}

/// `read` and `outline` of a call's address with `-C 0`, `-B 1`, `-A 1` or
/// `-C 1` print each record they print without it: for a call with its
/// result in a later message, in its own message or without a result, a
/// range of one call, and a sub-agent's call. With `-B 1` and `-C 1`, the
/// read also prints a record `-C 0` doesn't: the message before the call's.
#[test]
fn context_on_call_keeps_each_record_of_its_read_and_outline() {
    use crate::agent::test_support::records_left_out;
    let session = EveryRecordSession::new();
    let mut left_out = Vec::new();
    let mut not_added = Vec::new();
    for command in ["read", "outline"] {
        for address in ["m2.1", "m14.1", "m16.1", "m2.1..1", "s2:m2.1"] {
            let alone = session.run(&format!("{command} REF:{address}"));
            let whole = session.run(&format!("{command} REF:{address} -C 0"));
            for context in ["-C 0", "-B 1", "-A 1", "-C 1"] {
                let widened = format!("{command} REF:{address} {context}");
                let output = session.run(&widened);
                let missing = records_left_out(&alone, &output);
                if !missing.is_empty() || output.contains("agent-error") {
                    left_out.push(format!("{widened}:\n{}\n{output}", missing.join("\n")));
                }
                let adds_message_before = !records_left_out(&output, &whole).is_empty();
                if command == "read" && ["-B 1", "-C 1"].contains(&context) && !adds_message_before
                {
                    not_added.push(format!("{widened}:\n{output}"));
                }
            }
        }
    }
    assert!(
        left_out.is_empty(),
        "each record of the call's read and outline prints with the context flags:\n{}",
        left_out.join("\n\n")
    );
    assert!(
        not_added.is_empty(),
        "-B 1 and -C 1 print a record -C 0 doesn't print:\n{}",
        not_added.join("\n\n")
    );
}

/// A read of a call's ref and a message's ref with `-C` shows calls and
/// results of the call alone.
#[test]
fn context_on_call_and_message_refs_shows_calls_of_call_alone() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "read REF:m2.1 REF:m15 -C 1",
        "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results \
         over-budget=none tz=-04:00 hidden-tools=4 hidden-tool-results=2 hidden-thinking=1 \
         hidden-subagent-messages=1\n\
         CONVERSATION\n\
         subagent s1 type=general-purpose launch=m4 span=s1:m1 report=m5 : Read the README\n\
         day 2026-09-01\n\
         m1 user 06:00:00\n\
         | USER_TEXT_SENTINEL: check the plugin's files and how it starts\n\
         m2 06:00:02 hidden-thinking=1\n\
         | ASSISTANT_TEXT_SENTINEL: listing the files first.\n\
         m2.1 06:00:02 result=m3\n\
         | Bash: ls TOOL_CALL_SENTINEL\n\
         m3 06:00:03 call=m2.1\n\
         | TOOL_RESULT_SENTINEL\n\
         | plugin.json\n\
         m4 hidden 06:00:04 launches=s1 tools=1\n\
         s1:m1 hidden 06:00:06 subagent-messages=1\n\
         m14..m16 hidden 06:02:03 tools=3 tool-results=2\n",
    )]);
}

/// A call's address names the call and its result: an outline prints a
/// record for each, `within` searches the call's lines and its result, and
/// a `--match` read slices them, numbering the call's lines as its message
/// numbers them.
#[test]
fn call_address_names_call_and_its_result_on_outline_within_and_match() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "outline REF:m2.1",
            "protocol agent-outline cut=none chars=20000 policy=text+tools+tool-results \
             messages=49 subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 \
             to=2026-09-01T06:34:01 tz=-04:00\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m2.1 06:00:02 result=m3 chars=27 | Bash: ls TOOL_CALL_SENTINEL\n\
             m3 06:00:03 call=m2.1 tool=Bash chars=32 | TOOL_RESULT_SENTINEL plugin.json\n",
        ),
        (
            "within REF:m2.1 TOOL --mode lexical",
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=2 \
             tz=-04:00\n\
             query text=TOOL hits=2\n\
             CONVERSATION:m2.1\n\
             title project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 \
             ref=REF : USER_TEXT_SENTINEL: check the plugin's files and how it starts ... \
             ASSISTANT_TEXT_SENTINEL: listing the files first. ... Agent \"Background check\" \
             finished\n\
             hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             anchors=ma_9118b1c616e424d6 source=tool origin=ran score=4.037037 hit=m2 \
             at=2026-09-01T06:00:02 | Bash: ls TOOL_CALL_SENTINEL\n\
             read ref=REF:m1..m3 hit=m2 tools=true tool-results=false thinking=false \
             subagents=false\n\
             hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             anchors=ma_b64d652b4fc9ffef source=tool origin=output score=4.031250 hit=m3 \
             at=2026-09-01T06:00:03 | Bash: ls TOOL_CALL_SENTINEL · TOOL_RESULT_SENTINEL\n\
             read ref=REF:m2..m4 hit=m3 tools=false tool-results=true thinking=false \
             subagents=false\n",
        ),
        (
            "read REF:m2.1 --match TOOL",
            "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results \
             over-budget=none matched-messages=2 tz=-04:00\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m2.1 06:00:02 result=m3 slice=match=TOOL context=3 matches=1\n\
             | >2: Bash: ls TOOL_CALL_SENTINEL\n\
             m3 06:00:03 call=m2.1 slice=match=TOOL context=3 matches=1 \
             anchor=ma_b64d652b4fc9ffef\n\
             | >1: TOOL_RESULT_SENTINEL\n\
             |  2: plugin.json\n",
        ),
    ]);
}

/// Each call address a read prints in `calls=` reads, outlines and searches
/// the call and its result on `read`, `outline` and `within`.
#[test]
fn printed_call_addresses_run_on_every_command() {
    let session = EveryRecordSession::new();
    let read = session.run("read REF:m2..m8");
    let calls = read
        .lines()
        .filter_map(|record| atom(record, "calls"))
        .flat_map(|calls| calls.split(','))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(calls.len() >= 3, "the read names its hidden calls:\n{read}");
    let mut failing = Vec::new();
    for call in &calls {
        let result = format!("call={call}");
        for command in [
            format!("read REF:{call}"),
            format!("outline REF:{call}"),
            format!("within REF:{call} plugin --mode lexical"),
        ] {
            let output = session.run(&command);
            let names_result = command.starts_with("within") || output.contains(&result);
            if output.contains("agent-error") || !names_result {
                failing.push(format!("{command}:\n{output}"));
            }
        }
    }
    assert!(
        failing.is_empty(),
        "each command shows the call's result:\n{}",
        failing.join("\n")
    );
}

/// A call's result in the call's own message, a Claude Code attachment, is
/// a hit of `within` of the call, with its line and `origin=`.
#[test]
fn within_of_call_finds_result_in_calls_own_message() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "within REF:m14.1 DIRECTORY_LISTING_SENTINEL --mode lexical",
        "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=1 \
         tz=-04:00\n\
         query text=DIRECTORY_LISTING_SENTINEL hits=1\n\
         CONVERSATION:m14.1\n\
         title project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 \
         ref=REF : USER_TEXT_SENTINEL: check the plugin's files and how it starts ... \
         ASSISTANT_TEXT_SENTINEL: listing the files first. ... Agent \"Background check\" \
         finished\n\
         hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
         anchors=ma_cd3e593aaa38e102 source=tool origin=read score=7.038462 hit=m14 \
         at=2026-09-01T06:02:03 | List dir: plans · DIRECTORY_LISTING_SENTINEL.md\n\
         read ref=REF:m13..m15 hit=m14 tools=true tool-results=true thinking=false \
         subagents=false\n",
    )]);
}

/// A match in a call's message outside the call is not a hit of `within`
/// of the call, and a `--match` read of the call doesn't show it.
#[test]
fn call_address_leaves_out_rest_of_its_message() {
    let session = EveryRecordSession::new();
    let within = session.run("within REF:m2.1 ASSISTANT_TEXT_SENTINEL --mode lexical");
    assert!(
        within.starts_with(
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=0 "
        ),
        "within of the call doesn't find its message's text:\n{within}"
    );
    let read = session.run("read REF:m2.1 --match ASSISTANT_TEXT_SENTINEL");
    assert!(
        read.contains(" matched-messages=0 ") && !read.contains("ASSISTANT_TEXT_SENTINEL: "),
        "a --match read of the call doesn't show its message's text:\n{read}"
    );
}

/// A range of one call reads, outlines and searches what the call's address
/// does.
#[test]
fn range_of_one_call_names_what_the_call_names() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "read REF:m2.1..1",
        "protocol agent-read cut=none chars=20000 policy=text+tools+tool-results over-budget=none \
         tz=-04:00\n\
         CONVERSATION\n\
         day 2026-09-01\n\
         m2.1 06:00:02 result=m3\n\
         | Bash: ls TOOL_CALL_SENTINEL\n\
         m3 06:00:03 call=m2.1\n\
         | TOOL_RESULT_SENTINEL\n\
         | plugin.json\n",
    )]);
    let differing = differing_outputs(
        &session,
        &[
            ("outline REF:m2.1..1", "outline REF:m2.1"),
            (
                "within REF:s2:m2.1..1 Subagent --mode lexical",
                "within REF:s2:m2.1 Subagent --mode lexical",
            ),
            (
                "read REF:m2.1..1 --match TOOL",
                "read REF:m2.1 --match TOOL",
            ),
        ],
    );
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// `<ref>:ma_…` names the anchored message on `read`, `outline` and
/// `within`, as `--anchor` does on each.
#[test]
fn anchor_after_ref_names_its_message_on_every_command() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "outline REF:ma_cb848a543e3d8e2d",
            "protocol agent-outline cut=none chars=20000 policy=text+subagents messages=49 \
             subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 to=2026-09-01T06:34:01 \
             tz=-04:00 hidden-thinking=1\n\
             CONVERSATION\n\
             subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the plugin starts\n\
             day 2026-09-01\n\
             s2:m1 06:00:12..06:00:15 chars=62 | SPLICED_SUBAGENT_SENTINEL: the plugin starts from \
             plugin.json.\n",
        ),
        (
            "within REF:ma_cb848a543e3d8e2d plugin --mode lexical",
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=1 \
             tz=-04:00\n\
             query text=plugin hits=1\n\
             CONVERSATION:s2:m1\n\
             title project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 \
             ref=REF : USER_TEXT_SENTINEL: check the plugin's files and how it starts ... \
             ASSISTANT_TEXT_SENTINEL: listing the files first. ... Agent \"Background check\" \
             finished\n\
             hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             anchors=ma_cb848a543e3d8e2d source=lexical origin=said score=4.008772 hit=s2:m1 \
             at=2026-09-01T06:00:12 to=2026-09-01T06:00:15 | SUBAGENT_THINKING_SENTINEL: read \
             plugin.json first.\n\
             read ref=REF:s2:m1..m2 hit=s2:m1 tools=false tool-results=false thinking=true \
             subagents=true\n",
        ),
    ]);
    let differing = differing_outputs(
        &session,
        &[
            (
                "read REF:ma_cb848a543e3d8e2d",
                "read REF --anchor ma_cb848a543e3d8e2d",
            ),
            (
                "read REF:ma_cb848a543e3d8e2d -C 1",
                "read REF --anchor ma_cb848a543e3d8e2d -C 1",
            ),
            (
                "outline REF --anchor ma_cb848a543e3d8e2d",
                "outline REF:ma_cb848a543e3d8e2d",
            ),
            (
                "outline REF:ma_cb848a543e3d8e2d -C 1",
                "outline REF:s2:m1 -C 1",
            ),
            (
                "within REF --anchor ma_cb848a543e3d8e2d plugin --mode lexical",
                "within REF:ma_cb848a543e3d8e2d plugin --mode lexical",
            ),
        ],
    );
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// Each anchor a `within` hit prints in `anchors=` runs after the ref on
/// `read`, `outline` and `within`, as `--anchor` does.
#[test]
fn printed_anchors_run_after_ref_on_every_command() {
    let session = EveryRecordSession::new();
    let hits = session.run("within REF plugin --mode lexical");
    let anchors = hits
        .lines()
        .filter_map(|record| atom(record, "anchors"))
        .flat_map(|anchors| anchors.split(','))
        .collect::<Vec<_>>();
    assert!(anchors.len() >= 3, "the hits print anchors:\n{hits}");
    let pairs = anchors
        .iter()
        .flat_map(|anchor| {
            [
                (
                    format!("read REF:{anchor}"),
                    format!("read REF --anchor {anchor}"),
                ),
                (
                    format!("outline REF:{anchor}"),
                    format!("outline REF --anchor {anchor}"),
                ),
                (
                    format!("within REF:{anchor} plugin --mode lexical"),
                    format!("within REF --anchor {anchor} plugin --mode lexical"),
                ),
            ]
        })
        .collect::<Vec<_>>();
    let pairs = pairs
        .iter()
        .map(|(command, equivalent)| (command.as_str(), equivalent.as_str()))
        .collect::<Vec<_>>();
    let differing = differing_outputs(&session, &pairs);
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// In a read of two refs, an anchor or a call as the first doesn't change
/// how the second reads.
#[test]
fn anchor_or_call_beside_another_ref_doesnt_change_how_it_reads() {
    let session = EveryRecordSession::new();
    let m9 = |command: &str| {
        let output = session.run(command);
        output
            .split_once("\nm9 ")
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_else(|| panic!("{command} reads m9:\n{output}"))
    };
    let beside_a_message = m9("read REF:m8 REF:m9");
    for command in [
        "read REF:ma_cb848a543e3d8e2d REF:m9",
        "read REF:m2.1 REF:m9",
    ] {
        assert_eq!(
            m9(command),
            beside_a_message,
            "{command} reads m9 as a read beside m8 does"
        );
    }
}

/// `read` reads a list of refs joined by `,` in one argument, as `refs=`
/// prints it, and a part without a conversation ref uses the conversation
/// ref before it. `outline` and `within` cover one ref: a list fails there,
/// naming `read`.
#[test]
fn read_reads_list_of_refs_in_one_argument() {
    let session = EveryRecordSession::new();
    let m3_and_m5 = "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
                     tz=-04:00 hidden-tool-results=2\n\
                     CONVERSATION\n\
                     day 2026-09-01\n\
                     m3 hidden 06:00:03 tool-results=1 calls=m2.1\n\
                     m5 hidden 06:00:07 tool-results=1 calls=m4.1\n\
                     read refs=REF:m3,REF:m5 tools=false tool-results=true thinking=false \
                     subagents=false\n";
    session.assert_prints(&[
        ("read REF:m3,m5", m3_and_m5),
        ("read REF:m3 REF:m5", m3_and_m5),
        ("read REF:m3 m5", m3_and_m5),
        (
            "outline REF:m3,m5",
            "protocol agent-error kind=invalid-ref ref=REF:m3%2Cm5 \
             detail=outline%20covers%20one%20ref%3B%20read%20a%20list%20of%20refs%20with%20\
             agent%20read%20REF:m3%2Cm5\n",
        ),
        (
            "within REF:m3,m5 plugin",
            "protocol agent-error kind=invalid-ref ref=REF:m3%2Cm5 \
             detail=within%20covers%20one%20ref%3B%20read%20a%20list%20of%20refs%20with%20\
             agent%20read%20REF:m3%2Cm5\n",
        ),
    ]);
    let recipe = session.run_read_record(&session.run("read REF:m3,m5"));
    assert!(
        recipe.contains("\nm3 06:00:03 call=m2.1 tool=Bash\n")
            && recipe.contains("\nm5 06:00:07 from=s1 call=m4.1 tool=Task\n"),
        "the printed refs=, as one argument, reads both refs:\n{recipe}"
    );
    let budgeted = session.run("read REF:m1..m8 --hit REF:m5 --budget 740");
    let continued = session.run_continue_read_record(&budgeted);
    assert!(
        budgeted.contains(&format!(
            "\ncontinue read refs={0}:m1..m4,{0}:m7..m8 ",
            session.reference
        )) && ["\nm1 user ", "\nm7 "]
            .iter()
            .all(|record| continued.contains(record)),
        "the continue read record's refs=, as one argument, reads each ref:\n{budgeted}\n{continued}"
    );
}

/// A flag of another agent command fails with an `invalid-flag` error naming
/// the commands whose help lists it, and several refs on `outline` with the
/// error of their list. An unknown flag, such as a misspelt one, keeps the
/// parser's usage text.
#[test]
fn flag_of_another_command_and_refs_on_outline_print_typed_errors() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "read REF --top 3",
            "protocol agent-error kind=invalid-flag flag=--top command=read \
             detail=--top%20is%20a%20flag%20of%20sessions%2C%20search%20and%20within\n",
        ),
        (
            "outline REF -n 3",
            "protocol agent-error kind=invalid-flag flag=-n command=outline \
             detail=-n%20is%20a%20flag%20of%20sessions\n",
        ),
        (
            "search plugin --anchor ma_cb848a543e3d8e2d",
            "protocol agent-error kind=invalid-flag flag=--anchor command=search \
             detail=--anchor%20is%20a%20flag%20of%20within%2C%20read%20and%20outline\n",
        ),
    ]);
    assert_eq!(
        session.run("outline REF:m3 m5"),
        session.run("outline REF:m3,m5"),
        "an outline of two refs prints the error of their list"
    );
    let unknown = session.run("read REF --zz");
    assert!(
        unknown.starts_with("error: unexpected argument '--zz' found"),
        "an unknown flag prints the parser's usage text:\n{unknown}"
    );
}

/// `--lines` on a call's address fails naming the reads of the call's
/// message and of the message containing its result, and each read the
/// error names shows the call or its result: a call with its result in a
/// later message, in its own message or without a result, and a sub-agent's
/// call.
#[test]
fn lines_on_call_names_reads_of_its_messages() {
    let session = EveryRecordSession::new();
    let error = |detail: &str| {
        format!(
            "protocol agent-error kind=invalid-ref ref=command detail={}\n",
            crate::agent::protocol::escape_atom(detail)
        )
    };
    session.assert_prints(&[
        (
            "read REF:m2.1 --lines 1..1",
            &error(
                "--lines slices one message; use REF:m2 --tools for the call or REF:m3 \
                 --tool-results for its result",
            ),
        ),
        (
            "read REF:m2.1..1 --lines 1..1",
            &error(
                "--lines slices one message; use REF:m2 --tools for the call or REF:m3 \
                 --tool-results for its result",
            ),
        ),
        (
            "read REF:m14.1 --lines 1..1",
            &error(
                "--lines slices one message; use REF:m14 --tools --tool-results for the \
                 call and its result",
            ),
        ),
        (
            "read REF:m16.1 --lines 1..1",
            &error("--lines slices one message; use REF:m16 --tools for the call"),
        ),
        (
            "read REF:s2:m2.1 --lines 1..1",
            &error(
                "--lines slices one message; use REF:s2:m2 --tools for the call or \
                 REF:s2:m3 --tool-results for its result",
            ),
        ),
    ]);
    let mut missing = Vec::new();
    for (call, lines) in [
        (
            "m2.1",
            &["Bash: ls TOOL_CALL_SENTINEL", "TOOL_RESULT_SENTINEL"][..],
        ),
        (
            "m14.1",
            &["List dir: plans", "DIRECTORY_LISTING_SENTINEL.md"],
        ),
        ("m16.1", &["Reference: src/REFERENCE_SENTINEL.rs"]),
        ("s2:m2.1", &["tool SubagentHandback", "Nothing was sent"]),
    ] {
        let failure = session.run(&format!("read REF:{call} --lines 1..1"));
        let detail = percent_decoded(atom(&failure, "detail").unwrap());
        let reads = detail
            .split_once("; use ")
            .unwrap()
            .1
            .split(" or ")
            .map(|read| read.split_once(" for ").unwrap().0)
            .map(|read| session.run(&format!("read {read}")))
            .collect::<String>();
        for line in lines {
            if reads.contains("agent-error") || !reads.contains(line) {
                missing.push(format!("{call}: {line}\n{reads}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "the reads each error names show the call and its result:\n{}",
        missing.join("\n")
    );
}

/// The `budget-too-small` error names the smallest budget printing output.
#[test]
fn budget_too_small_names_smallest_budget_printing_output() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "outline REF --budget 507",
        "protocol agent-error kind=budget-too-small minimum=508 \
         detail=output%20budget%20cannot%20fit%20a%20complete%20compact%20record%3B%20rerun\
         %20with%20--budget%20508\n",
    )]);
}

/// On every command, for each address and flag, the `budget-too-small`
/// error of a budget of 1 names a `minimum=` that prints output, and the
/// budget one below it prints the same error.
#[test]
fn minimum_budget_prints_output_and_one_below_it_doesnt() {
    let session = EveryRecordSession::new();
    let mut wrong = Vec::new();
    for command in [
        "sessions --all",
        "sessions --all --mode semantic -B 2",
        "search plugin --all --mode lexical",
        "search plugin --all --mode lexical --flat",
        "within REF plugin --mode lexical",
        "within REF:m2.1 TOOL --mode lexical",
        "within REF:s2 plugin --mode lexical",
        "within REF release --mode lexical --tail 3",
        "read REF",
        "read REF --tools --tool-results --thinking --subagents",
        "read REF:m2..m8",
        "read REF:m2.1",
        "read REF:m3",
        "read REF:m3,m5",
        "read REF:s2",
        "read REF:ma_cb848a543e3d8e2d",
        "read REF:m8 -C 2",
        "read REF:m2.1 -C 1",
        "read REF --tail 3",
        "read REF:m1..m8 --hit m5",
        "read REF:m2..m3 --hit m9",
        "read REF:m2..m8 --match plugin",
        "read REF:m3 --lines 1..2",
        "read REF:m46..m60",
        "outline REF",
        "outline REF --tools --tool-results --thinking --subagents",
        "outline REF:m3",
        "outline REF:m14..m22",
        "outline REF:m2.1",
        "outline REF:s2",
        "outline REF:ma_cb848a543e3d8e2d",
        "outline REF:m8 -C 2",
        "outline REF:m2.1 -C 1",
        "outline REF:m3 --after 2026-11-01",
        "outline REF --tail 3",
        "outline REF --hit m3",
        "outline REF --tail 3 --hit m3",
    ] {
        let failure = session.run(&format!("{command} --budget 1"));
        let Some(minimum) = atom(&failure, "minimum") else {
            wrong.push(format!(
                "{command} --budget 1 doesn't name a minimum:\n{failure}"
            ));
            continue;
        };
        let minimum = minimum.parse::<usize>().unwrap();
        let output = session.run(&format!("{command} --budget {minimum}"));
        if output.contains("agent-error") {
            wrong.push(format!("{command} --budget {minimum} fails:\n{output}"));
        }
        let below = session.run(&format!("{command} --budget {}", minimum - 1));
        if below != failure {
            wrong.push(format!(
                "{command} --budget {} doesn't print the error of --budget 1:\n{below}",
                minimum - 1
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "each command's minimum budget prints output, and the budget one below it prints \
         the error of --budget 1:\n{}",
        wrong.join("\n")
    );
}

/// `--tail N` outlines the last N messages a read with the outline's flags
/// shows, and `within` searches the last N a read with every flag shows.
#[test]
fn tail_outlines_and_searches_last_messages_read_shows() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "outline REF --tail 3",
            "protocol agent-outline cut=none chars=20000 policy=text messages=49 subagents=3 \
             subagent-messages=5 at=2026-09-01T06:00:00 to=2026-09-01T06:34:01 tz=-04:00 \
             hidden-tools=1 hidden-tool-results=1\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m45 user 06:33:30 chars=23 | Write the release notes\n\
             m48 user 06:34:00 chars=59 | is <command-name>/model</command-name> \
             QUOTED_TAG_SENTINEL?\n\
             m49 user 06:34:01 chars=22 | *Skill: release-notes*\n",
        ),
        (
            "within REF release --mode lexical --tail 3",
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=2 \
             tz=-04:00\n\
             query text=release hits=2\n\
             CONVERSATION\n\
             title project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 \
             ref=REF : USER_TEXT_SENTINEL: check the plugin's files and how it starts ... \
             ASSISTANT_TEXT_SENTINEL: listing the files first. ... Agent \"Background check\" \
             finished\n\
             hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             anchors=ma_fcab25381fcd2769 source=lexical origin=said score=4.045455 hit=m49 \
             at=2026-09-01T06:34:01 | *Skill: release-notes*\n\
             read ref=REF:m48..m49 hit=m49 tools=false tool-results=false thinking=false \
             subagents=false\n\
             hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             anchors=ma_f6e3937c9e8b432b source=tool origin=output score=4.013699 hit=m47 \
             at=2026-09-01T06:33:32 | Write: …/RELEASE.md · ly at: \
             /tmp/claude-every-record-fixture/RELEASE.md\n\
             read ref=REF:m46..m48 hit=m47 tools=false tool-results=true thinking=false \
             subagents=false\n",
        ),
    ]);
}

/// On each address form, `--tail N` on `outline` covers the messages `read`
/// with `--tail N` reads, and on `within` the messages such a read with
/// every flag reads: each command prints what it prints for the address of
/// those messages, `within` apart from its `conversation` record, and
/// `messages-in-window=` counts the window's messages before the tail. The
/// recipes the hits print run.
#[test]
fn tail_on_outline_and_within_covers_messages_read_tail_reads() {
    let session = EveryRecordSession::new();
    let every_flag = "--tools --tool-results --thinking --subagents";
    let without_conversation = |output: String| {
        output
            .lines()
            .filter(|line| !line.starts_with("conversation "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut differing = Vec::new();
    for (tail, messages) in [
        ("REF --tail 3", "REF:m45.."),
        ("REF --tail 3 --subagents", "REF:m45.. --subagents"),
        ("REF:m30..m44 --tail 2", "REF:m31..m44"),
        ("REF:m1..m8 --tail 2 --subagents", "REF:m2..m8 --subagents"),
        ("REF:m45..m99 --tail 2", "REF:m48..m99"),
        (
            "REF --before 2026-09-01T06:20 --tail 2",
            "REF:m24.. --before 2026-09-01T06:20",
        ),
        ("REF:s2 --tail 2", "REF:s2"),
        ("REF:s2:m1.. --tail 1 --tools", "REF:s2:m2.. --tools"),
        ("REF:m2.1..1 --tail 1", "REF:m2.1"),
        (
            "REF:ma_cb848a543e3d8e2d --tail 1",
            "REF:ma_cb848a543e3d8e2d",
        ),
    ] {
        for command in ["read", "outline"] {
            differing.extend(tail_differences(
                &session,
                &format!("{command} {tail}"),
                &format!("{command} {messages}"),
            ));
        }
    }
    for (tail, messages, text) in [
        ("REF --tail 3", "REF:m47..", "release"),
        ("REF:m30..m44 --tail 2", "REF:m43..m44", "window"),
        ("REF:m45..m99 --tail 2", "REF:m48..m99", "release"),
        (
            "REF --before 2026-09-01T06:20 --tail 2",
            "REF:m24.. --before 2026-09-01T06:20",
            "diagnostic",
        ),
        ("REF:s2 --tail 4", "REF:s2", "plugin"),
        ("REF:s2:m1.. --tail 2", "REF:s2:m2..", "plugin"),
        ("REF:m2.1..1 --tail 1", "REF:m2.1", "TOOL"),
        (
            "REF:ma_cb848a543e3d8e2d --tail 1",
            "REF:ma_cb848a543e3d8e2d",
            "plugin",
        ),
    ] {
        differing.extend(tail_differences(
            &session,
            &format!("read {tail} {every_flag}"),
            &format!("read {messages} {every_flag}"),
        ));
        let within = session.run(&format!("within {tail} {text} --mode lexical"));
        let expected = session.run(&format!("within {messages} {text} --mode lexical"));
        if !within.contains(" hit=") || within.contains("agent-error") {
            differing.push(format!("within {tail} {text} finds a hit:\n{within}"));
        }
        if without_conversation(within.clone()) != without_conversation(expected.clone()) {
            differing.push(format!(
                "within {tail} {text} returns the hits of within {messages}:\n{within}\n{expected}"
            ));
        }
        for recipe in within.lines().filter(|line| line.starts_with("read ")) {
            let read = session.run_recipe(recipe);
            if read.contains("agent-error") {
                differing.push(format!("{recipe} runs:\n{read}"));
            }
        }
    }
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// A message for each difference of `tail`, a command with `--tail`: its
/// output from that of `messages`, the address of the messages the tail
/// covers, apart from `messages-in-window=`; and that count from the count
/// without `--tail`, since it counts the window's messages before the tail.
fn tail_differences(session: &EveryRecordSession, tail: &str, messages: &str) -> Vec<String> {
    let (output, expected) = (session.run(tail), session.run(messages));
    let untailed = without_tail(tail);
    let untailed_output = session.run(&untailed);
    let mut differing = Vec::new();
    if without_window_counts(&output) != without_window_counts(&expected)
        || output.contains("agent-error")
    {
        differing.push(format!(
            "{tail} prints what {messages} prints, apart from messages-in-window=:\n\
             {output}\n{expected}"
        ));
    }
    if window_counts(&output) != window_counts(&untailed_output) {
        differing.push(format!(
            "{tail} counts messages-in-window= as {untailed} counts it:\n\
             {output}\n{untailed_output}"
        ));
    }
    differing
}

/// `command` without its `--tail` and the count after it.
fn without_tail(command: &str) -> String {
    let mut words = command.split(' ');
    let mut kept = Vec::new();
    while let Some(word) = words.next() {
        if word == "--tail" {
            words.next();
        } else {
            kept.push(word);
        }
    }
    kept.join(" ")
}

/// The `messages-in-window=` and `subagent-messages-in-window=` atoms of
/// `output`'s header.
fn window_counts(output: &str) -> Vec<&str> {
    let header = output.lines().next().unwrap_or_default();
    header
        .split(' ')
        .filter(|atom| is_window_count(atom))
        .collect()
}

/// `output` without the atoms [`window_counts`] reads.
fn without_window_counts(output: &str) -> String {
    let (header, records) = output.split_once('\n').unwrap_or((output, ""));
    let header = header
        .split(' ')
        .filter(|atom| !is_window_count(atom))
        .collect::<Vec<_>>()
        .join(" ");
    format!("{header}\n{records}")
}

fn is_window_count(atom: &str) -> bool {
    atom.starts_with("messages-in-window=") || atom.starts_with("subagent-messages-in-window=")
}

/// `--anchor` beside `--tail` prints what the anchor's address after the
/// ref prints with it, on every command.
#[test]
fn anchor_flag_beside_tail_prints_what_anchor_address_prints() {
    let session = EveryRecordSession::new();
    let differing = differing_outputs(
        &session,
        &[
            (
                "read REF --anchor ma_cb848a543e3d8e2d --tail 1",
                "read REF:ma_cb848a543e3d8e2d --tail 1",
            ),
            (
                "outline REF --anchor ma_cb848a543e3d8e2d --tail 1",
                "outline REF:ma_cb848a543e3d8e2d --tail 1",
            ),
            (
                "within REF --anchor ma_cb848a543e3d8e2d plugin --mode lexical --tail 1",
                "within REF:ma_cb848a543e3d8e2d plugin --mode lexical --tail 1",
            ),
        ],
    );
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// The tail of a sub-agent counts its messages, and covers the messages
/// after the first it counts: its report.
#[test]
fn tail_of_sub_agent_covers_its_report() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "outline REF:s2 --tail 1",
            "protocol agent-outline cut=none chars=20000 policy=text+subagents messages=49 \
             subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 to=2026-09-01T06:34:01 \
             tz=-04:00 hidden-tools=1 hidden-tool-results=2 hidden-thinking=1\n\
             CONVERSATION\n\
             subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the plugin starts\n\
             day 2026-09-01\n\
             s2:m1 06:00:12..06:00:15 chars=62 | SPLICED_SUBAGENT_SENTINEL: the plugin starts from \
             plugin.json.\n",
        ),
        (
            "within REF:s2 plugin --mode lexical --tail 1",
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=1 \
             tz=-04:00\n\
             query text=plugin hits=1\n\
             CONVERSATION:s2\n\
             title project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 \
             ref=REF : USER_TEXT_SENTINEL: check the plugin's files and how it starts ... \
             ASSISTANT_TEXT_SENTINEL: listing the files first. ... Agent \"Background check\" \
             finished\n\
             hit project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             anchors=ma_d559b4719b288feb source=tool origin=said score=4.028571 hit=m7 \
             at=2026-09-01T06:00:20 | The plugin starts from plugin.json.\n\
             read ref=REF:m6..m8 hit=m7 tools=false tool-results=true thinking=false \
             subagents=false\n",
        ),
    ]);
}

/// `sessions --top N` lists N sessions, as `-n N` does.
#[test]
fn sessions_top_lists_as_many_sessions_as_limit() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "sessions --all --top 1",
        "protocol agent-sessions cut=none chars=6000 tz=-04:00\n\
         sessions matched=1 offset=0 listed=1\n\
         session project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
         agent=claude messages=49 subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 \
         to=2026-09-01T06:34:01 : USER_TEXT_SENTINEL: check the plugin's files and how it \
         starts ... ASSISTANT_TEXT_SENTINEL: listing the files first. ...\n",
    )]);
    let differing = differing_outputs(
        &session,
        &[("sessions --all --top 1", "sessions --all -n 1")],
    );
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// A flag a command accepts without effect prints an `ignored-flag`
/// warning naming it as typed, one for each flag, in the order typed, and
/// before a `budget-too-small` or `not-found` error.
#[test]
fn flags_without_effect_print_ignored_flag_warnings() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
        (
            "sessions --mode semantic -B 2",
            "protocol agent-sessions cut=none chars=6000 tz=-04:00 warnings=2 warning-records=2\n\
             sessions matched=1 offset=0 listed=1\n\
             session project=pr_21cafa6a9e25db55 uuid=5c0f1a2b-3d4e-4f60-8172-93a4b5c6d7e8 ref=REF \
             agent=claude messages=49 subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 \
             to=2026-09-01T06:34:01 : USER_TEXT_SENTINEL: check the plugin's files and how it \
             starts ... ASSISTANT_TEXT_SENTINEL: listing the files first. ...\n\
             protocol agent-warning kind=ignored-flag flag=--mode command=sessions \
             detail=--mode%20has%20no%20effect%20on%20sessions\n\
             protocol agent-warning kind=ignored-flag flag=-B command=sessions \
             detail=-B%20has%20no%20effect%20on%20sessions\n",
        ),
        (
            "outline REF --hit m3",
            "protocol agent-outline cut=none chars=20000 policy=text messages=49 subagents=3 \
             subagent-messages=5 at=2026-09-01T06:00:00 to=2026-09-01T06:34:01 tz=-04:00 \
             hidden-tools=18 hidden-tool-results=16 hidden-thinking=1 hidden-subagent-messages=5 \
             warnings=1 warning-records=1\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m1 user 06:00:00 chars=62 | USER_TEXT_SENTINEL: check the plugin's files and how it \
             starts\n\
             m2 06:00:02 chars=49 | ASSISTANT_TEXT_SENTINEL: listing the files first.\n\
             m8 report 06:01:00 chars=85 | Agent \"Background check\" finished \
             TASK_REPORT_SENTINEL: the background check pas\n\
             m9 user 06:02:00 chars=29 | /model SLASH_COMMAND_SENTINEL\n\
             m10 user 06:02:01 chars=42 | SLASH_OUTPUT_SENTINEL: set model to Opus 5\n\
             m11 user 06:02:01 chars=8 | /compact\n\
             m12 user 06:02:01 chars=96 | FAILED_SLASH_COMMAND_SENTINEL: Error during compaction: \
             API Error: Connection lo\n\
             m13 user 06:02:02 chars=41 | QUEUED_PROMPT_SENTINEL: and run the tests\n\
             m23 user 06:02:07 chars=75 | [Hook] UserPromptSubmit: HOOK_ROW_SENTINEL: run the \
             tests before you finish\n\
             m24 user 06:02:09 chars=62 | [Hook] Stop error: STOP_HOOK_ERROR_SENTINEL: notify: \
             not found\n\
             m25 user 06:02:10 chars=137 | Found 1 new diagnostic issue in 1 file src/main.rs: \
             [Line 3:5] DIAGNOSTICS_SENTI\n\
             m26 user 06:30:00 chars=59 | [Recap] RECAP_SENTINEL: fix the parser, then run the \
             tests.\n\
             m27 user 06:31:00 chars=74 | [Notice] NOTICE_SENTINEL: safeguards flagged this \
             message; switched model.\n\
             m30 06:32:02 chars=70 | NUMBERED_REPLY_SENTINEL: the reader keeps its numbering in \
             one module.\n\
             m31 user 06:33:00 chars=37 | Fix the tokenizer, then plan the rest\n\
             m42 user 06:33:19 chars=15 | Show the window\n\
             m45 user 06:33:30 chars=23 | Write the release notes\n\
             m48 user 06:34:00 chars=59 | is <command-name>/model</command-name> \
             QUOTED_TAG_SENTINEL?\n\
             m49 user 06:34:01 chars=22 | *Skill: release-notes*\n\
             protocol agent-warning kind=ignored-flag flag=--hit command=outline \
             detail=--hit%20has%20no%20effect%20on%20outline\n",
        ),
        (
            "sessions -B 2 --budget 1",
            "protocol agent-warning kind=ignored-flag flag=-B command=sessions \
             detail=-B%20has%20no%20effect%20on%20sessions\n\
             protocol agent-error kind=budget-too-small minimum=292 \
             detail=output%20budget%20cannot%20fit%20a%20complete%20compact%20record%3B%20rerun\
             %20with%20--budget%20292\n",
        ),
        (
            "outline ch_000000000000 --hit m3",
            "protocol agent-warning kind=ignored-flag flag=--hit command=outline \
             detail=--hit%20has%20no%20effect%20on%20outline\n\
             protocol agent-error kind=not-found ref=ch_000000000000 \
             detail=conversation%20ref%20ch_000000000000%20was%20not%20found\n",
        ),
    ]);
}

/// A flag without effect beside a flag its command reads prints its
/// `ignored-flag` warning, and otherwise what the command prints with the
/// other flag alone.
#[test]
fn flag_without_effect_beside_flag_with_effect_prints_its_warning_and_that_output() {
    let session = EveryRecordSession::new();
    let wrong = [
        (
            "sessions --all --mode semantic --top 1",
            "sessions --all --top 1",
            "--mode",
        ),
        (
            "outline REF --hit m3 --tail 3",
            "outline REF --tail 3",
            "--hit",
        ),
        (
            "outline REF:m8 --hit m3 -C 1",
            "outline REF:m8 -C 1",
            "--hit",
        ),
    ]
    .into_iter()
    .filter_map(|(with_flag, without, flag)| {
        ignored_flag_difference(&session, with_flag, without, flag)
    })
    .collect::<Vec<_>>();
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// Each hidden flag of each agent command, in each spelling, prints the
/// `ignored-flag` warning naming it, and otherwise prints what the command
/// prints without the flag, apart from the header's `warnings=` and
/// `warning-records=`.
#[test]
fn every_hidden_flag_prints_ignored_flag_warning_and_changes_nothing_else() {
    let session = EveryRecordSession::new();
    let agent = <crate::cli::Args as clap::CommandFactory>::command()
        .find_subcommand("agent")
        .expect("rearview has an agent command")
        .clone();
    let mut wrong = Vec::new();
    let mut flags = 0;
    for command in agent.get_subcommands() {
        let hidden = command
            .get_arguments()
            .filter(|argument| argument.is_hide_set())
            .collect::<Vec<_>>();
        if hidden.is_empty() {
            continue;
        }
        let required = command
            .get_positionals()
            .filter(|positional| positional.is_required_set())
            .map(|_| "REF");
        let without_flag = std::iter::once(command.get_name())
            .chain(required)
            .collect::<Vec<_>>()
            .join(" ");
        for argument in hidden {
            let value = argument.get_action().takes_values().then(|| {
                argument
                    .get_possible_values()
                    .first()
                    .map_or_else(|| "1".to_owned(), |value| value.get_name().to_owned())
            });
            for spelling in every_spelling(argument) {
                flags += 1;
                let with_flag = match &value {
                    Some(value) => format!("{without_flag} {spelling} {value}"),
                    None => format!("{without_flag} {spelling}"),
                };
                wrong.extend(ignored_flag_difference(
                    &session,
                    &with_flag,
                    &without_flag,
                    &spelling,
                ));
            }
        }
    }
    assert!(
        flags > 0 && wrong.is_empty(),
        "each of {flags} hidden flags prints its warning and changes nothing else:\n{}",
        wrong.join("\n\n")
    );
}

/// A message when `with_flag`, a command with `flag` typed, fails or doesn't
/// print `flag`'s `ignored-flag` record and, apart from that record and the
/// header's `warnings=` and `warning-records=`, what `without` prints.
fn ignored_flag_difference(
    session: &EveryRecordSession,
    with_flag: &str,
    without: &str,
    flag: &str,
) -> Option<String> {
    let command = with_flag.split(' ').next().unwrap();
    let (output, expected) = (session.run(with_flag), session.run(without));
    let record = crate::agent::diagnostic::format_warning(
        &crate::agent::diagnostic::AgentWarning::ignored_flag(flag, command),
    );
    (output.contains("agent-error")
        || !output.contains(&record)
        || without_ignored_flag_records(&output) != without_ignored_flag_records(&expected))
    .then(|| {
        format!(
            "{with_flag} prints {record:?} beside the output of {without}:\n{output}\n{expected}"
        )
    })
}

/// Each spelling of `argument`'s flag: `--long`, `-s` and every alias.
fn every_spelling(argument: &clap::Arg) -> Vec<String> {
    let longs = argument
        .get_long()
        .into_iter()
        .chain(argument.get_all_aliases().into_iter().flatten())
        .map(|long| format!("--{long}"));
    let shorts = argument
        .get_short()
        .into_iter()
        .chain(argument.get_all_short_aliases().into_iter().flatten())
        .map(|short| format!("-{short}"));
    longs.chain(shorts).collect()
}

/// A message for each of `pairs` that differs, with both outputs. A pair
/// differs when its first command prints another output than the second, or
/// an error.
fn differing_outputs(session: &EveryRecordSession, pairs: &[(&str, &str)]) -> Vec<String> {
    pairs
        .iter()
        .filter_map(|(command, equivalent)| {
            let (output, expected) = (session.run(command), session.run(equivalent));
            (output != expected || output.contains("agent-error")).then(|| {
                format!("{command} prints what {equivalent} prints:\n{output}\n{expected}")
            })
        })
        .collect()
}

/// On a sub-agent's call, an outline prints the call's record and its
/// result's.
#[test]
fn outline_of_sub_agents_call_prints_call_and_its_result() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "outline REF:s2:m2.1",
        "protocol agent-outline cut=none chars=20000 policy=text+tools+tool-results+subagents \
         messages=49 subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 \
         to=2026-09-01T06:34:01 tz=-04:00\n\
         CONVERSATION\n\
         subagent s2 type=Explore launch=m6 span=s2:m1..m3 report=m7 : Check how the plugin starts\n\
         day 2026-09-01\n\
         s2:m2.1 06:00:16 result=s2:m3 chars=105 | tool SubagentHandback input_keys=message \
         UNDELIVERED_REPORT_SENTINEL: the plugin\n\
         s2:m3 06:00:16 call=s2:m2.1 tool=SubagentHandback chars=135 | \
         {\"success\":false,\"message\":\"Nothing was sent: SubagentHandback is not active for\n",
    )]);
}

/// On a call's address, `-C` outlines the call's message, then the call and
/// its result, and the messages around them, those by the outline's flags.
#[test]
fn context_on_call_address_outlines_messages_around_call_and_its_result() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[(
        "outline REF:m2.1 -C 1",
        "protocol agent-outline cut=none chars=20000 policy=text+tools+tool-results \
         messages=49 subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 \
         to=2026-09-01T06:34:01 tz=-04:00 hidden-tools=1 hidden-thinking=1 \
         hidden-subagent-messages=1\n\
         CONVERSATION\n\
         day 2026-09-01\n\
         m1 user 06:00:00 chars=62 | USER_TEXT_SENTINEL: check the plugin's files and how it \
         starts\n\
         m2 06:00:02 chars=49 | ASSISTANT_TEXT_SENTINEL: listing the files first.\n\
         m2.1 06:00:02 result=m3 chars=27 | Bash: ls TOOL_CALL_SENTINEL\n\
         m3 06:00:03 call=m2.1 tool=Bash chars=32 | TOOL_RESULT_SENTINEL plugin.json\n",
    )]);
}

/// A `--hit` on a call's result is inside a read of the call.
#[test]
fn hit_on_calls_result_is_inside_read_of_call() {
    let session = EveryRecordSession::new();
    let differing = differing_outputs(
        &session,
        &[
            ("read REF:m2.1 --hit m3", "read REF:m2.1"),
            (
                "read REF:m2.1 --match TOOL --hit m3",
                "read REF:m2.1 --match TOOL",
            ),
        ],
    );
    assert!(differing.is_empty(), "{}", differing.join("\n\n"));
}

/// An outline of an address whose messages are all hidden prints the
/// `hidden` records and the `read` record `agent read` of it prints.
#[test]
fn outline_of_hidden_messages_prints_hidden_records_read_prints() {
    let session = EveryRecordSession::new();
    let header = "protocol agent-outline cut=none chars=20000 policy=text messages=49 \
                  subagents=3 subagent-messages=5 at=2026-09-01T06:00:00 \
                  to=2026-09-01T06:34:01 tz=-04:00";
    session.assert_prints(&[
        (
            "outline REF:m3",
            &format!(
                "{header} hidden-tool-results=1\n\
                 CONVERSATION\n\
                 day 2026-09-01\n\
                 m3 hidden 06:00:03 tool-results=1 calls=m2.1\n\
                 read ref=REF:m3 tools=false tool-results=true thinking=false \
                 subagents=false\n"
            ),
        ),
        (
            "outline REF:m14..m22",
            &format!(
                "{header} hidden-tools=7 hidden-tool-results=5\n\
                 CONVERSATION\n\
                 day 2026-09-01\n\
                 m14..m22 hidden 06:02:03..06:02:06 tools=7 tool-results=5\n\
                 read ref=REF:m14..m22 tools=true tool-results=true thinking=false \
                 subagents=false\n"
            ),
        ),
    ]);
}

/// The output of `command` with `atom` added to its header after `after`.
fn with_header_atom(output: String, after: &str, atom: &str) -> String {
    output.replacen(after, &format!("{after} {atom}"), 1)
}

/// `read` with a `--hit` outside its range reads the range and names the
/// hit in `hit-outside=`: a hit after the range, past the session's last
/// message, of an unknown sub-agent, or naming the session. A hit inside the
/// range doesn't.
#[test]
fn read_with_hit_outside_its_range_reads_range_and_names_hit() {
    let session = EveryRecordSession::new();
    let read_m2_m3 = |hit: &str| {
        format!(
            "protocol agent-read cut=none chars=20000 policy=text over-budget=none \
             hit-outside={hit} tz=-04:00 hidden-tools=1 hidden-tool-results=1 hidden-thinking=1\n\
             CONVERSATION\n\
             day 2026-09-01\n\
             m2 06:00:02 hidden-tools=Bash hidden-thinking=1\n\
             | ASSISTANT_TEXT_SENTINEL: listing the files first.\n\
             m3 hidden 06:00:03 tool-results=1 calls=m2.1\n"
        )
    };
    session.assert_prints(&[
        ("read REF:m2..m3 --hit m9", &read_m2_m3("m9")),
        ("read REF:m2..m3 --hit m999", &read_m2_m3("m999")),
        ("read REF:m2..m3 --hit s9:m1", &read_m2_m3("s9:m1")),
    ]);
    let mut differing = Vec::new();
    for (command, expected) in [
        (
            "read REF:m1 --hit REF:m9",
            with_header_atom(
                session.run("read REF:m1"),
                "over-budget=none",
                &format!("hit-outside={}:m9", session.reference),
            ),
        ),
        ("read REF:m2..m3 --hit m3", session.run("read REF:m2..m3")),
    ] {
        let output = session.run(command);
        if output != expected {
            differing.push(format!(
                "{command}\n  prints:   {output:?}\n  expected: {expected:?}"
            ));
        }
    }
    assert!(differing.is_empty(), "{}", differing.join("\n"));
}

/// `within` of a range ending past the last message searches to it and
/// names it in `last=`.
#[test]
fn within_past_last_message_searches_to_it_and_names_it() {
    let session = EveryRecordSession::new();
    let within_to_the_end = session.run("within REF:m46..m49 release --mode lexical");
    assert!(
        within_to_the_end.starts_with(
            "protocol agent-within mode=lexical cut=none chars=6000 policy=per-hit hits=3 tz="
        ),
        "within finds 3 hits to the last message:\n{within_to_the_end}"
    );
    let expected = with_header_atom(within_to_the_end, "hits=3", "last=m49").replace(
        &format!("ref={}:m46..m49\n", session.reference),
        &format!("ref={}:m46..m60\n", session.reference),
    );
    let output = session.run("within REF:m46..m60 release --mode lexical");
    assert_eq!(
        output, expected,
        "within searches to the last message and names it in last="
    );
}

/// An output without any message names the session's offset, `-04:00`, in
/// `tz=`, and an outline's `at=` and `to=` don't repeat it.
#[test]
fn outputs_without_a_message_name_sessions_offset() {
    let session = EveryRecordSession::new();
    session.assert_prints(&[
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
    ]);
}

/// Each budget ends the first page right after or right before the `hidden`
/// records of sub-agent messages, at the record each case names: after s1's
/// record, after s2's, before m6's call and s2's record, before s1's record
/// in a `--match` read where m4, the session's own message before s1's
/// messages, doesn't match, and before m6 and s2's record. Following the `continue read` records page after page
/// prints the records of the read without a budget, in order, and doesn't
/// print any sub-agent text.
#[test]
fn continued_pages_of_read_hiding_subagents_print_its_records_without_a_budget() {
    let session = EveryRecordSession::new();
    let mut differing = Vec::new();
    for (command, budget, first_page_end) in [
        ("read REF:m1..m10", 900, "s1:m1"),
        ("read REF:m1..m10", 1080, "s2:m1..m3"),
        ("read REF:m1..m10 --tools", 1110, "m5"),
        ("read REF:m1..m10 --match plugin", 780, "m3"),
        ("read REF:m3,m6,m8", 570, "m3"),
    ] {
        let unbudgeted = session.run(command);
        let pages = session.pages(command, budget);
        let printed = pages
            .iter()
            .flat_map(|page| message_records(page))
            .collect::<Vec<_>>();
        let ends_at_boundary = message_records(&pages[0])
            .last()
            .is_some_and(|last| last.starts_with(&format!("{first_page_end} ")));
        if pages.len() == 1
            || !ends_at_boundary
            || printed != message_records(&unbudgeted)
            || pages.iter().any(|page| prints_subagent_text(page))
        {
            differing.push(format!(
                "{command} --budget {budget}\n{}\n--- read without a budget\n{unbudgeted}",
                pages.join("--- next page\n")
            ));
        }
    }
    assert!(
        differing.is_empty(),
        "the first page ends beside hidden sub-agent records, and the pages print the records \
         of the read without a budget in order, without sub-agent text:\n{}",
        differing.join("\n\n")
    );
}

/// A read of a hit or of a call's address keeps its hit or the call and its
/// results, and its `continue read` record reads the rest. The first page
/// keeps the `hidden` record of s1's or s2's messages after the call. The
/// pages print each record of the read without a budget once, and don't
/// print any sub-agent text.
#[test]
fn continued_pages_of_hit_and_call_reads_print_each_record_once() {
    let session = EveryRecordSession::new();
    let mut differing = Vec::new();
    for (command, budget, kept_record) in [
        ("read REF:m1..m10 --hit REF:m5", 830, "\ns2:m1..m3 hidden "),
        ("read REF:m4.1 -A 2", 700, "\ns1:m1 hidden "),
        ("read REF:m6.1 -B 3", 800, "\ns2:m1..m3 hidden "),
    ] {
        let unbudgeted = session.run(command);
        let pages = session.pages(command, budget);
        let mut printed = pages
            .iter()
            .flat_map(|page| message_records(page))
            .collect::<Vec<_>>();
        printed.sort_unstable();
        let mut expected = message_records(&unbudgeted);
        expected.sort_unstable();
        if pages.len() == 1
            || !pages[0].contains(kept_record)
            || printed != expected
            || pages.iter().any(|page| prints_subagent_text(page))
        {
            differing.push(format!(
                "{command} --budget {budget}\n{}\n--- read without a budget\n{unbudgeted}",
                pages.join("--- next page\n")
            ));
        }
    }
    assert!(
        differing.is_empty(),
        "the first page keeps the hidden sub-agent record after the call, and the pages print \
         each record of the read without a budget once, without sub-agent text:\n{}",
        differing.join("\n\n")
    );
}

/// A budgeted `--tail` read keeps m6's call and the `hidden` record of s2's
/// messages after it together: at each budget, a page printing that record
/// prints the call, and the `continue read` record doesn't name a
/// sub-agent's ref.
#[test]
fn budgeted_tail_read_keeps_call_with_hidden_subagent_record_after_it() {
    let session = EveryRecordSession::new();
    let mut differing = Vec::new();
    let mut omitted_call = false;
    for budget in (300..=1_500).step_by(20) {
        let command = format!("read REF:m1..m10 --tools --tail 5 --budget {budget}");
        let output = session.run(&command);
        let prints_s2_record = output.contains("\ns2:m1..m3 hidden ");
        let prints_call = output.contains("\nm6.1 ");
        omitted_call |= !prints_call && output.contains("\nm7 ");
        let names_subagent_ref = continue_read_record(&output)
            .is_some_and(|record| atom(record, "refs").is_some_and(|refs| refs.contains(":s")));
        if prints_s2_record != prints_call || names_subagent_ref {
            differing.push(format!("{command}\n{output}"));
        }
    }
    assert!(omitted_call, "a page omits m6's call and prints m7");
    assert!(
        differing.is_empty(),
        "each page prints m6's call and s2's hidden record together, and continues without a \
         sub-agent's ref:\n{}",
        differing.join("\n\n")
    );
}

/// A `--match` read of `m7,m6,m4` that omits m6 and s1's `hidden` record
/// continues with m4, the session's own message before s1's messages, and
/// doesn't name s1's ref. m4 doesn't match: the read prints s1's `hidden`
/// record without it.
#[test]
fn match_read_of_descending_refs_continues_with_own_message_before_hidden_subagent_record() {
    let session = EveryRecordSession::new();
    let mut differing = Vec::new();
    let mut continued_with_m4 = false;
    for budget in (300..=1_200).step_by(10) {
        let command = format!("read REF:m7,m6,m4 --match plugin --budget {budget}");
        let output = session.run(&command);
        let Some(refs) = continue_read_record(&output).and_then(|record| atom(record, "refs"))
        else {
            continue;
        };
        continued_with_m4 |= refs.split(',').any(|reference| reference.ends_with(":m4"));
        if refs.contains(":s") {
            differing.push(format!("{command}\n{output}"));
        }
    }
    assert!(continued_with_m4, "a page continues with m4");
    assert!(
        differing.is_empty(),
        "each page continues without a sub-agent's ref:\n{}",
        differing.join("\n\n")
    );
}

/// In each agent's every-record session with sub-agents, following the
/// `continue read` records of the whole session's read page after page
/// prints the records of the read without a budget, in order, and the
/// records don't name a sub-agent's ref. The budgets step by a tenth of the
/// length of the read without a budget; a budget too small for a page
/// is skipped, and each session pages under one budget at least.
#[test]
fn continued_pages_of_every_agents_session_print_its_records_without_a_budget() {
    let mut differing = Vec::new();
    for fixture in registered_fixtures() {
        let session = EveryRecordSession::of(fixture);
        let unbudgeted = session.run("read REF");
        if !unbudgeted.contains("\nsubagent s") {
            continue;
        }
        let mut paged = false;
        let length = unbudgeted.chars().count();
        for budget in (3..10).map(|tenths| length * tenths / 10) {
            let pages = session.pages("read REF", budget);
            if pages.len() == 1
                || pages
                    .iter()
                    .any(|page| page.contains(" kind=budget-too-small "))
            {
                continue;
            }
            paged = true;
            let printed = pages
                .iter()
                .flat_map(|page| message_records(page))
                .collect::<Vec<_>>();
            let names_subagent_ref = pages
                .iter()
                .filter_map(|page| continue_read_record(page))
                .any(|record| atom(record, "refs").is_some_and(|refs| refs.contains(":s")));
            if printed != message_records(&unbudgeted) || names_subagent_ref {
                differing.push(format!(
                    "{} --budget {budget}\n{}\n--- read without a budget\n{unbudgeted}",
                    fixture.provider().labels().name,
                    pages.join("--- next page\n")
                ));
            }
        }
        if !paged {
            differing.push(format!(
                "{} doesn't page under any budget",
                fixture.provider().labels().name
            ));
        }
    }
    assert!(
        differing.is_empty(),
        "each session's pages print the records of the read without a budget in order, and \
         continue without a sub-agent's ref:\n{}",
        differing.join("\n\n")
    );
}

/// A truncated outline of a call's address continues with the call's ref
/// and the session's messages after its results. The hidden messages of s1
/// and s2 after the calls and of s3 after m7's result don't have a record in
/// the outline, and the record leaves them out: their sub-agent refs would
/// print their text.
#[test]
fn truncated_outline_of_call_continues_without_hidden_subagent_messages() {
    let session = EveryRecordSession::new();
    for (command, refs) in [
        ("outline REF:m6.1 -A 4 --budget 540", "REF:m6.1,REF:m8..m11"),
        ("outline REF:m4.1 -A 4 --budget 550", "REF:m4.1,REF:m6..m9"),
    ] {
        let output = session.run(command);
        let continued = session.run_continue_read_record(&output);
        assert!(
            output.contains(&session.expected(&format!(
                "\ncontinue read refs={refs} tools=false tool-results=false thinking=false \
                 subagents=false\n"
            ))) && !prints_subagent_text(&continued),
            "{command} continues with {refs}, without sub-agent text:\n{output}\n{continued}"
        );
    }
}

/// A truncated outline of a call's address with `-B` or `-C` continues
/// without a sub-agent's ref, and the continued read doesn't print any
/// sub-agent text, at each budget that truncates it.
#[test]
fn truncated_outlines_of_call_with_context_before_continue_without_subagent_refs() {
    let session = EveryRecordSession::new();
    let mut differing = Vec::new();
    for outline in ["outline REF:m6.1 -B 3", "outline REF:m6.1 -C 2"] {
        let mut truncated = false;
        for budget in (300..=1_200).step_by(20) {
            let command = format!("{outline} --budget {budget}");
            let output = session.run(&command);
            let Some(record) = continue_read_record(&output) else {
                continue;
            };
            truncated = true;
            let continued = session.run_continue_read_record(&output);
            if atom(record, "refs").is_some_and(|refs| refs.contains(":s"))
                || prints_subagent_text(&continued)
            {
                differing.push(format!("{command}\n{output}\n{continued}"));
            }
        }
        if !truncated {
            differing.push(format!("{outline} isn't truncated under any budget"));
        }
    }
    assert!(
        differing.is_empty(),
        "each truncated outline continues without a sub-agent's ref or text:\n{}",
        differing.join("\n\n")
    );
}

/// When a read's first message and the `hidden` records of the sub-agent
/// messages after it don't fit, the command reports `budget-too-small`. m6
/// and the `hidden` record of s2's messages after it fit a budget of 627; a
/// page printing m6 alone would continue with s2's messages or with m6 again.
#[test]
fn first_message_and_hidden_subagent_record_over_budget_report_budget_too_small() {
    let session = EveryRecordSession::new();
    let too_small = session.run("read REF:m6..m10 --budget 626");
    assert!(
        too_small.starts_with("protocol agent-error kind=budget-too-small minimum=627 "),
        "a budget below m6 and s2's record reports the budget fitting both:\n{too_small}"
    );
    let fitting = session.run("read REF:m6..m10 --budget 627");
    assert!(
        fitting.contains("\nm6 ")
            && fitting.contains("\ns2:m1..m3 hidden ")
            && fitting.contains(&session.expected(
                "\ncontinue read refs=REF:m7..m10 tools=false tool-results=false thinking=false \
                 subagents=false\n"
            )),
        "the page prints m6 and s2's record and continues with m7:\n{fitting}"
    );
}

/// A read showing sub-agent messages, and a read of a sub-agent's ref, end a
/// page between a session's own message and the sub-agent messages after
/// it, and continue with the sub-agent's ref under `subagents=true`. The
/// refs after a sub-agent's ref aren't checked: a read of s2 continues with
/// the report's ref, `m7`. That ref also reads the fork s3's messages.
#[test]
fn reads_showing_subagent_messages_continue_with_subagent_refs() {
    let session = EveryRecordSession::new();
    let mut differing = Vec::new();
    for (command, refs, flags) in [
        (
            "read REF:m1..m10 --subagents --tools --budget 780",
            "REF:s1:m1,REF:m5..m10 ",
            "tools=true tool-results=false thinking=false subagents=true",
        ),
        (
            "read REF:m1..m10 --subagents --tools --budget 1140",
            "REF:s2:m1..m3,REF:m7..m10 ",
            "tools=true tool-results=false thinking=false subagents=true",
        ),
        (
            "read REF:s2 --budget 580",
            "REF:s2:m1..m3,",
            "tools=false tool-results=false thinking=false subagents=true",
        ),
    ] {
        let output = session.run(command);
        let continues = continue_read_record(&output).is_some_and(|record| {
            record.starts_with(&session.expected(&format!("read refs={refs}")))
                && record.ends_with(flags)
        });
        if !continues {
            differing.push(format!("{command}:\n{output}"));
        }
    }
    assert!(
        differing.is_empty(),
        "each read continues with the sub-agent's ref under subagents=true:\n{}",
        differing.join("\n\n")
    );
}
