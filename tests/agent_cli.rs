mod common;

use chrono::TimeZone;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The isolated binary, reading Claude sessions from `config`: a test that
/// launches it from inside an agent's session sets that agent's variable
/// itself.
fn rearview_in(config: &Path) -> Command {
    let mut command = common::isolated_rearview(config);
    command.env("CLAUDE_CONFIG_DIR", config);
    command
}

fn run(config: &Path, args: &[&str]) -> Output {
    rearview_in(config)
        .args(args)
        .output()
        .expect("run rearview")
}

fn run_pi(config: &Path, sessions: &Path, args: &[&str]) -> Output {
    rearview_in(config)
        .env("PI_CODING_AGENT_SESSION_DIR", sessions)
        .args(args)
        .output()
        .expect("run rearview with Pi sessions")
}

fn run_codex(config: &Path, codex_home: &Path, args: &[&str]) -> Output {
    rearview_in(config)
        .env("CODEX_HOME", codex_home)
        .args(args)
        .output()
        .expect("run rearview with Codex sessions")
}

fn run_kimi(config: &Path, kimi_home: &Path, args: &[&str]) -> Output {
    rearview_in(config)
        .env("KIMI_CODE_HOME", kimi_home)
        .args(args)
        .output()
        .expect("run rearview with Kimi sessions")
}

fn run_opencode(config: &Path, database: &Path, args: &[&str]) -> Output {
    rearview_in(config)
        .env("OPENCODE_DB", database)
        .args(args)
        .output()
        .expect("run rearview with an OpenCode database")
}

const CODEX_THREAD: &str = "019f0000-0000-7000-8000-00000000000a";
const CODEX_SUBAGENT_THREAD: &str = "019f0000-0000-7000-8000-00000000000b";
const CODEX_MIGRATED_SUBAGENT_THREAD: &str = "019f0000-0000-7000-8000-00000000000e";

/// The dated directory a Codex rollout has to sit in: discovery lists only
/// files exactly three levels below `sessions/`.
fn codex_sessions_day(codex_home: &Path) -> PathBuf {
    let day = codex_home.join("sessions/2026/08/01");
    std::fs::create_dir_all(&day).expect("create Codex sessions tree");
    day
}

/// Copies a Codex fixture into `day` under the name Codex gives a rollout.
/// Discovery reads the thread from that name, so the name is built from the
/// id and start time in the fixture's own header.
fn copy_codex_fixture(day: &Path, fixture: &str) -> PathBuf {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex")
        .join(fixture);
    let text = std::fs::read_to_string(&source).expect("read the Codex fixture");
    let header: serde_json::Value =
        serde_json::from_str(text.lines().next().expect("the fixture's first line"))
            .expect("the fixture opens with its session_meta line");
    let thread_id = header["payload"]["id"]
        .as_str()
        .expect("the header names a thread");
    let stamp = header["payload"]["timestamp"]
        .as_str()
        .and_then(|started| started.get(..19))
        .expect("the header carries an RFC 3339 start time")
        .replace(':', "-");
    let rollout = day.join(format!("rollout-{stamp}-{thread_id}.jsonl"));
    std::fs::copy(&source, &rollout).expect("copy the Codex fixture");
    rollout
}

fn project(config: &Path) -> PathBuf {
    let project = config.join("projects").join("-tmp-agent-phase3-tests");
    std::fs::create_dir_all(&project).expect("create project");
    project
}

/// Today's local date, `YYYY-MM-DD`, for a transcript inside the default time
/// window of the binary under test.
#[allow(
    clippy::disallowed_methods,
    reason = "the binary under test reads the system clock; a test clock doesn't reach another process"
)]
fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn write_transcript(path: &Path, needle: &str) {
    write_transcript_at(path, needle, &today());
}

fn set_modified(path: &Path, date: &str) {
    let midnight = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .expect("parse date")
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time");
    let at = chrono::Local
        .from_local_datetime(&midnight)
        .single()
        .expect("local midnight is unambiguous on these dates");
    std::fs::File::options()
        // Windows sets the timestamp through the handle, so a read-only one
        // cannot.
        .write(true)
        .open(path)
        .expect("open transcript")
        .set_modified(std::time::SystemTime::from(at))
        .expect("set modification time");
}

/// Write a transcript dated `date`, in its records and in its modification
/// time — the mtime being where a conversation's timestamp comes from, rather
/// than the records inside it.
fn write_transcript_at(path: &Path, needle: &str, date: &str) {
    write_transcript_recorded_in(path, "/tmp/agent-phase3-tests", needle, date);
}

/// Write a transcript dated `date` whose session ran in `cwd`.
fn write_transcript_recorded_in(path: &Path, cwd: &str, needle: &str, date: &str) {
    let user = serde_json::json!({
        "type": "user",
        "timestamp": format!("{date}T00:00:00Z"),
        "cwd": cwd,
        "message": {"role": "user", "content": needle}
    });
    let assistant = serde_json::json!({
        "type": "assistant",
        "timestamp": format!("{date}T00:00:01Z"),
        "message": {"role": "assistant", "content": [{"type": "text", "text": "answer"}]}
    });
    std::fs::write(path, format!("{user}\n{assistant}\n")).expect("write transcript");
    set_modified(path, date);
}

fn first_ref(output: &str) -> String {
    output
        .split_whitespace()
        .find_map(|field| field.strip_prefix("ref="))
        .expect("search ref")
        .trim_end_matches(|character: char| !character.is_ascii_hexdigit())
        .to_string()
}

/// The command's stdout. A run that failed is reported as its stderr, which
/// carries the diagnostic the CLI printed.
#[track_caller]
fn stdout_of(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Skips the `protocol agent-progress` records that precede the error record
/// on stderr when the command runs long enough for one to fall due.
#[track_caller]
fn assert_fails_with_error_record(output: &Output, record_start: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "the command fails; stderr:\n{stderr}"
    );
    let first_record_after_progress = stderr
        .lines()
        .find(|line| !line.starts_with("protocol agent-progress "))
        .unwrap_or_default();
    assert!(
        first_record_after_progress.starts_with(record_start),
        "the first record after the progress records starts with {record_start:?} ({}); stderr:\n{stderr}",
        output.status
    );
}

/// A missing or leaked needle prints the output that was searched;
/// `assert!(text.contains(needle))` alone prints neither.
#[track_caller]
fn assert_shows(output: &str, needle: &str) {
    assert!(
        output.contains(needle),
        "{needle:?} missing from:\n{output}"
    );
}

#[track_caller]
fn assert_hides(output: &str, needle: &str) {
    assert!(
        !output.contains(needle),
        "{needle:?} leaked into:\n{output}"
    );
}

/// `output`'s stderr holds only the progress records a command prints once
/// it has run for a while.
#[track_caller]
fn assert_stderr_shows_only_progress(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .all(|line| line.starts_with("protocol agent-progress ")),
        "stderr holds more than progress records:\n{stderr}"
    );
}

#[test]
fn pi_sessions_support_agent_search_read_and_outline_without_claude_storage() {
    let config = tempfile::tempdir().expect("config");
    let sessions = tempfile::tempdir().expect("sessions");
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/v3-branched.jsonl"),
        sessions.path().join("pi.jsonl"),
    )
    .expect("copy Pi fixture");

    let search_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "search", "--lexical", "active root question"],
    ));
    assert_shows(&search_text, "uuid=01912345-6789-7abc-8def-0123456789ab");
    assert_hides(&search_text, "ABANDONED_BRANCH_SENTINEL");
    let reference = first_ref(&search_text);

    let read_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "read", &reference],
    ));
    assert_shows(&read_text, "active root question");
    assert_hides(&read_text, "compaction summary searchable");
    assert_hides(&read_text, "branch summary searchable");
    assert_hides(&read_text, "ABANDONED_BRANCH_SENTINEL");

    let outline_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "outline", &reference],
    ));
    assert_shows(&outline_text, "active root question");
}

#[test]
fn omp_sessions_support_agent_search_and_direct_render() {
    let config = tempfile::tempdir().expect("config");
    let sessions = tempfile::tempdir().expect("sessions");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omp/v3.jsonl");
    std::fs::copy(&fixture, sessions.path().join("omp.jsonl")).expect("copy OMP fixture");

    let search_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "search", "--lexical", "OMP active question"],
    ));
    assert_shows(&search_text, "uuid=omp_session_custom_id");
    assert_hides(&search_text, "OMP_ABANDONED_SENTINEL");
    let reference = first_ref(&search_text);

    let read_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "read", &reference],
    ));
    assert_shows(&read_text, "OMP active answer");

    let rendered = stdout_of(
        &rearview_in(config.path())
            .args(["--no-color", "--render"])
            .arg(fixture)
            .output()
            .expect("render OMP fixture"),
    );
    assert_shows(&rendered, "OMP");
    assert_shows(&rendered, "OMP active question");
    assert_hides(&rendered, "OMP_ABANDONED_SENTINEL");
    assert_hides(&rendered, "Mode change");
}

/// The OMP session fixture as `omp.jsonl` in `sessions`, with one sub-agent
/// transcript and its report in the artifacts directory beside it. Returns
/// the session's path.
fn write_omp_session_with_a_subagent(sessions: &Path) -> PathBuf {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omp");
    let transcript = sessions.join("omp.jsonl");
    std::fs::copy(fixtures.join("v3.jsonl"), &transcript).expect("copy OMP fixture");
    let artifacts = sessions.join("omp");
    std::fs::create_dir_all(&artifacts).expect("create the artifacts directory");
    std::fs::copy(
        fixtures.join("subagent.jsonl"),
        artifacts.join("worker.jsonl"),
    )
    .expect("copy the OMP sub-agent fixture");
    std::fs::write(artifacts.join("worker.md"), "# report\n").expect("write the report");
    transcript
}

/// An OMP sub-agent transcript sits in the session's artifacts directory
/// and has no row of its own: its text hits through the session that ran
/// it, and `agent read --subagents` splices it in.
#[test]
fn omp_subagent_transcripts_are_searchable_through_their_session() {
    let config = tempfile::tempdir().expect("config");
    let sessions = tempfile::tempdir().expect("sessions");
    write_omp_session_with_a_subagent(sessions.path());

    let search_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "OMP sub-agent answer searchable",
        ],
    ));
    assert_shows(&search_text, "uuid=omp_session_custom_id");
    assert_hides(&search_text, "uuid=omp_subagent_id");
    let reference = first_ref(&search_text);

    let read_text = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "read", &reference],
    ));
    assert_hides(&read_text, "OMP sub-agent answer searchable");
    let read_with_subagents = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &["agent", "read", &reference, "--subagents"],
    ));
    assert_shows(&read_with_subagents, "OMP sub-agent answer searchable");
}

/// Spliced sub-agent turns show only with `--show-thinking`.
#[test]
fn omp_session_file_rendered_directly_shows_its_subagent() {
    let config = tempfile::tempdir().expect("config");
    let sessions = tempfile::tempdir().expect("sessions");
    let transcript = write_omp_session_with_a_subagent(sessions.path());

    let rendered = stdout_of(&run_pi(
        config.path(),
        sessions.path(),
        &[
            "--no-color",
            "--show-thinking",
            "--render",
            transcript.to_str().expect("the session path is UTF-8"),
        ],
    ));

    assert_shows(&rendered, "OMP sub-agent answer searchable");
}

/// `PI_CODING_AGENT_SESSION_DIR` points Pi and OMP at one directory, where the
/// list shows an OMP session once. A delete by its id has to find it once too,
/// and delete the artifacts directory OMP keeps beside it.
#[test]
fn deleting_omp_session_in_shared_session_directory_removes_its_artifacts() {
    let config = tempfile::tempdir().expect("config");
    let sessions = tempfile::tempdir().expect("sessions");
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/omp");
    let transcript = sessions.path().join("omp.jsonl");
    std::fs::copy(fixtures.join("v3.jsonl"), &transcript).expect("copy OMP fixture");
    let artifacts = sessions.path().join("omp");
    std::fs::create_dir_all(&artifacts).expect("create the artifacts directory");
    std::fs::copy(
        fixtures.join("subagent.jsonl"),
        artifacts.join("worker.jsonl"),
    )
    .expect("copy the OMP sub-agent fixture");

    let delete = run_pi(
        config.path(),
        sessions.path(),
        &["--delete", "omp_session_custom_id"],
    );

    let delete_stderr = String::from_utf8_lossy(&delete.stderr);
    assert!(delete.status.success(), "{delete_stderr}");
    assert!(
        delete_stderr.contains("Deleted OMP session omp_session_custom_id (1 sub-agent session)"),
        "{delete_stderr}"
    );
    assert!(!transcript.exists());
    assert!(
        !artifacts.exists(),
        "the artifacts directory is deleted with the transcript"
    );
}

#[test]
fn codex_sessions_support_agent_search_read_and_direct_render() {
    let config = tempfile::tempdir().expect("config");
    let codex_home = tempfile::tempdir().expect("codex home");
    let day = codex_sessions_day(codex_home.path());
    let transcript = copy_codex_fixture(&day, "rollout.jsonl");
    copy_codex_fixture(&day, "subagent.jsonl");

    let search_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "active codex question"],
    ));
    assert_shows(&search_text, &format!("uuid={CODEX_THREAD}"));
    assert_hides(&search_text, "ENV_CONTEXT_SENTINEL");
    assert!(
        !search_text.contains("kind=skipped"),
        "a folded sub-agent thread is reachable through its parent, not skipped: {search_text}"
    );
    let reference = first_ref(&search_text);

    // The sub-agent thread has no row and no key of its own; its text hits
    // through the session that spawned it, anchored to the spliced entries.
    let folded_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "child answer searchable"],
    ));
    assert_shows(&folded_text, &format!("uuid={CODEX_THREAD}"));
    assert_hides(&folded_text, &format!("uuid={CODEX_SUBAGENT_THREAD}"));

    let read_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "read", &reference],
    ));
    assert_shows(&read_text, "codex answer searchable");

    // Without any cache — the searches above populated it under the config
    // directory — a read must still resolve the ref by parsing, the cost the
    // first load pays anyway.
    std::fs::remove_dir_all(config.path().join("cache")).expect("drop cache");
    let cold_read_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "read", &reference],
    ));
    assert_shows(&cold_read_text, "codex answer searchable");

    let rendered = stdout_of(
        &rearview_in(config.path())
            .args(["--no-color", "--render"])
            .arg(&transcript)
            .output()
            .expect("render Codex fixture"),
    );
    assert_shows(&rendered, "active codex question");
    assert_shows(&rendered, "codex answer searchable");
    assert_hides(&rendered, "ENV_CONTEXT_SENTINEL");
    assert_hides(&rendered, "DEVELOPER_SENTINEL");
    assert!(
        !rendered.contains("child answer searchable"),
        "spliced sub-agent turns hide behind the thinking toggle, as for Claude: {rendered}"
    );
}

/// Codex's legacy-to-paginated migration marks a sub-agent rollout's whole
/// file as inherited context; the thread's text still hits through its parent.
#[test]
fn migrated_codex_subagent_thread_is_searchable_through_its_parent() {
    let config = tempfile::tempdir().expect("config");
    let codex_home = tempfile::tempdir().expect("codex home");
    let day = codex_sessions_day(codex_home.path());
    copy_codex_fixture(&day, "rollout.jsonl");
    copy_codex_fixture(&day, "subagent-migrated.jsonl");

    let search_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "migrated answer searchable"],
    ));

    assert_shows(&search_text, &format!("uuid={CODEX_THREAD}"));
    assert_hides(
        &search_text,
        &format!("uuid={CODEX_MIGRATED_SUBAGENT_THREAD}"),
    );
    assert_hides(&search_text, "kind=skipped");
}

/// A Codex sub-agent thread is a rollout of its own. Left behind, it would
/// list as a session the user never started.
#[test]
fn deleting_codex_thread_removes_its_subagent_threads() {
    let config = tempfile::tempdir().expect("config");
    let codex_home = tempfile::tempdir().expect("codex home");
    let day = codex_sessions_day(codex_home.path());
    let parent = copy_codex_fixture(&day, "rollout.jsonl");
    let subagent = copy_codex_fixture(&day, "subagent.jsonl");

    let delete = run_codex(
        config.path(),
        codex_home.path(),
        &["--delete", CODEX_THREAD],
    );
    let delete_stderr = String::from_utf8_lossy(&delete.stderr);
    assert!(delete.status.success(), "{delete_stderr}");
    assert!(
        delete_stderr.contains(&format!(
            "Deleted Codex session {CODEX_THREAD} (1 sub-agent session)"
        )),
        "{delete_stderr}"
    );
    assert!(!parent.exists());
    assert!(
        !subagent.exists(),
        "the sub-agent thread's rollout is deleted with its parent"
    );

    // The delete emptied the sessions tree, so this run exits with "no
    // history storage is available"; only its stdout carries the claim.
    let search = run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "child answer searchable"],
    );
    let search_text = String::from_utf8_lossy(&search.stdout);
    assert!(
        !search_text.contains("uuid="),
        "the sub-agent thread must not come back as a session of its own: {search_text}"
    );
}

const CLAUDE_SESSION_WITH_SUBAGENTS: &str = "7b2f3c1e-4a5d-4e6f-8a9b-0c1d2e3f4a5b";

/// Copies the fixture project that holds a Claude session with two
/// sub-agent transcripts, one of them nested, into `config`'s projects.
/// Returns the session's transcript.
fn copy_claude_subagent_fixture(config: &Path) -> PathBuf {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude/-tmp-claude-subagent-fixture");
    let project = config.join("projects").join("-tmp-claude-subagent-fixture");
    copy_dir(&source, &project);
    project.join(format!("{CLAUDE_SESSION_WITH_SUBAGENTS}.jsonl"))
}

fn copy_dir(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).expect("create the directory");
    for entry in std::fs::read_dir(source).expect("read the fixture directory") {
        let entry = entry.expect("read the fixture entry");
        let target = destination.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy the fixture file");
        }
    }
}

/// A Claude sub-agent transcript has no row of its own; its text hits
/// through the session that ran it, and `--render` splices it in behind
/// the thinking toggle.
#[test]
fn claude_subagent_transcripts_are_searchable_through_their_session() {
    let config = tempfile::tempdir().expect("config");
    let transcript = copy_claude_subagent_fixture(config.path());

    for sentinel in ["EXPLORE_SUBAGENT_SENTINEL", "NESTED_SUBAGENT_SENTINEL"] {
        let search_text = stdout_of(&run(
            config.path(),
            &["agent", "search", "--lexical", sentinel],
        ));
        assert_shows(
            &search_text,
            &format!("uuid={CLAUDE_SESSION_WITH_SUBAGENTS}"),
        );
        assert_hides(&search_text, "kind=skipped");
    }

    let rendered = stdout_of(
        &rearview_in(config.path())
            .args(["--no-color", "--render"])
            .arg(&transcript)
            .output()
            .expect("render the Claude fixture"),
    );
    assert_shows(&rendered, "PARENT_ANSWER_SENTINEL");
    assert!(
        !rendered.contains("EXPLORE_SUBAGENT_SENTINEL"),
        "spliced sub-agent turns hide behind the thinking toggle: {rendered}"
    );

    let rendered_with_thinking = stdout_of(
        &rearview_in(config.path())
            .args(["--no-color", "--show-thinking", "--render"])
            .arg(&transcript)
            .output()
            .expect("render the Claude fixture with thinking"),
    );
    assert_shows(&rendered_with_thinking, "EXPLORE_SUBAGENT_SENTINEL");
    assert_shows(&rendered_with_thinking, "NESTED_SUBAGENT_SENTINEL");
}

/// The session directory holds the sub-agent transcripts, so they are
/// deleted with the session, and the delete reports them.
#[test]
fn deleting_claude_session_removes_its_subagent_transcripts() {
    let config = tempfile::tempdir().expect("config");
    let transcript = copy_claude_subagent_fixture(config.path());
    let session_dir = transcript.with_extension("");
    assert!(session_dir.join("subagents").is_dir());

    let delete = run(config.path(), &["--delete", CLAUDE_SESSION_WITH_SUBAGENTS]);
    let delete_stderr = String::from_utf8_lossy(&delete.stderr);
    assert!(delete.status.success(), "{delete_stderr}");
    assert!(
        delete_stderr.contains(&format!(
            "Deleted Claude session {CLAUDE_SESSION_WITH_SUBAGENTS} (3 sub-agent sessions)"
        )),
        "{delete_stderr}"
    );
    assert!(!transcript.exists());
    assert!(
        !session_dir.exists(),
        "the session directory is deleted with the transcript"
    );
}

/// A Guardian review is a thread Codex runs on a session for itself, and its
/// rollout restates the session's conversation. Reading it would index the
/// session twice.
#[test]
fn codex_guardian_review_is_neither_listed_nor_searched() {
    let config = tempfile::tempdir().expect("config");
    let codex_home = tempfile::tempdir().expect("codex home");
    let day = codex_sessions_day(codex_home.path());
    copy_codex_fixture(&day, "rollout.jsonl");
    copy_codex_fixture(&day, "guardian.jsonl");

    let search_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "active codex question"],
    ));
    assert_shows(&search_text, &format!("uuid={CODEX_THREAD}"));
    assert_hides(&search_text, "uuid=019f0000-0000-7000-8000-000000000010");
    assert_hides(&search_text, "kind=ignored");

    let review_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "GUARDIAN_REVIEW_SENTINEL"],
    ));
    assert!(
        !review_text.contains("uuid="),
        "a Guardian review's text is reachable through no session: {review_text}"
    );
}

/// Codex's compression feature rewrites rollouts older than a week to
/// `.jsonl.zst`, which rearview ignores. The search reports it, or an agent
/// would read a history that stops a week back as complete.
#[test]
fn codex_search_reports_compressed_sessions_it_ignored() {
    let config = tempfile::tempdir().expect("config");
    let codex_home = tempfile::tempdir().expect("codex home");
    let day = codex_sessions_day(codex_home.path());
    copy_codex_fixture(&day, "rollout.jsonl");
    std::fs::write(
        day.join("rollout-2026-07-01T10-00-00-019f0000-0000-7000-8000-00000000000c.jsonl.zst"),
        "never decoded",
    )
    .expect("write a compressed rollout");

    let search_text = stdout_of(&run_codex(
        config.path(),
        codex_home.path(),
        &["agent", "search", "--lexical", "active codex question"],
    ));
    assert!(
        search_text.contains(&format!("uuid={CODEX_THREAD}")),
        "the plain rollout is still searched: {search_text}"
    );
    assert_shows(
        &search_text,
        "protocol agent-warning kind=ignored detail=Codex:%201%20ignored:%20compressed%20sessions%20unsupported",
    );
}

#[test]
fn kimi_sessions_support_agent_search_read_and_direct_render() {
    const SESSION: &str = "session_0f000000-0000-4000-8000-000000000001";
    let config = tempfile::tempdir().expect("config");
    let kimi_home = tempfile::tempdir().expect("kimi home");
    let session_dir = kimi_home
        .path()
        .join("sessions/wd_kimi-project_abc123")
        .join(SESSION);
    std::fs::create_dir_all(session_dir.join("agents/main")).expect("create session tree");
    std::fs::create_dir_all(session_dir.join("agents/agent-0")).expect("create sub-agent dir");
    std::fs::write(
        session_dir.join("state.json"),
        format!(
            concat!(
                "{{\"id\":\"{id}\",\"version\":2,\"cwd\":\"/tmp/kimi-project\",",
                "\"createdAt\":1786010400000,",
                "\"agents\":{{\"main\":{{\"type\":\"main\"}},",
                "\"agent-0\":{{\"type\":\"sub\",\"parentAgentId\":\"main\"}}}},",
                "\"title\":\"kimi e2e session\",\"isCustomTitle\":false}}",
            ),
            id = SESSION
        ),
    )
    .expect("write state.json");
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kimi");
    let transcript = session_dir.join("agents/main/wire.jsonl");
    std::fs::copy(fixtures.join("wire.jsonl"), &transcript).expect("copy Kimi fixture");
    std::fs::copy(
        fixtures.join("subagent-wire.jsonl"),
        session_dir.join("agents/agent-0/wire.jsonl"),
    )
    .expect("copy Kimi sub-agent fixture");

    let search_text = stdout_of(&run_kimi(
        config.path(),
        kimi_home.path(),
        &["agent", "search", "--lexical", "active kimi question"],
    ));
    assert_shows(&search_text, &format!("uuid={SESSION}"));
    assert_hides(&search_text, "SYSTEM_REMINDER_SENTINEL");
    assert!(
        !search_text.contains("kind=skipped"),
        "a folded sub-agent wire is reachable through its session, not skipped: {search_text}"
    );
    let reference = first_ref(&search_text);

    // The sub-agent wire has no row and no key of its own; its text hits
    // through the session that spawned it, anchored to the spliced entries.
    let folded_text = stdout_of(&run_kimi(
        config.path(),
        kimi_home.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "kimi child answer searchable",
        ],
    ));
    assert_shows(&folded_text, &format!("uuid={SESSION}"));
    assert_hides(
        &folded_text,
        "uuid=session_0f000000-0000-4000-8000-000000000001#agent-0",
    );

    let read_text = stdout_of(&run_kimi(
        config.path(),
        kimi_home.path(),
        &["agent", "read", &reference],
    ));
    assert_shows(&read_text, "kimi answer searchable");

    // Without any cache — the searches above populated it under the config
    // directory — a read must still resolve the ref by parsing, the cost the
    // first load pays anyway.
    std::fs::remove_dir_all(config.path().join("cache")).expect("drop cache");
    let cold_read_text = stdout_of(&run_kimi(
        config.path(),
        kimi_home.path(),
        &["agent", "read", &reference],
    ));
    assert_shows(&cold_read_text, "kimi answer searchable");

    let rendered = stdout_of(
        &rearview_in(config.path())
            .args(["--no-color", "--render"])
            .arg(&transcript)
            .output()
            .expect("render Kimi fixture"),
    );
    assert_shows(&rendered, "active kimi question");
    assert_shows(&rendered, "kimi answer searchable");
    assert_hides(&rendered, "SYSTEM_REMINDER_SENTINEL");
    assert_hides(&rendered, "NOTE_SENTINEL");
    assert!(
        !rendered.contains("kimi child answer searchable"),
        "spliced sub-agent turns hide behind the thinking toggle, as for Claude: {rendered}"
    );
}

const CLAUDE_MAIN_SESSION: &str = "11111111-1111-4111-8111-111111111111";
const CLAUDE_WORKTREE_SESSION: &str = "22222222-2222-4222-8222-222222222222";
const CLAUDE_TOOL_RESULT_SESSION: &str = "33333333-3333-4333-8333-333333333333";
const PI_SESSION: &str = "01912345-6789-7abc-8def-0123456789ab";
const KIMI_EXCLUSION_SESSION: &str = "session_0f000000-0000-4000-8000-000000000002";

/// One session for each of Claude Code (in `agent-phase3-tests` and its
/// `feature` worktree), Codex (`project`), Pi (`pi-v3`) and Kimi
/// (`kimi-project`), every one containing the word `active`. A transcript
/// of a tool result alone sits beside the main Claude Code session; `agent
/// search` reports it as skipped for lacking conversation metadata.
struct SessionsInFourAgents {
    home: tempfile::TempDir,
    claude_config: tempfile::TempDir,
    codex_home: tempfile::TempDir,
    pi_sessions: tempfile::TempDir,
    kimi_home: tempfile::TempDir,
}

impl SessionsInFourAgents {
    fn new() -> Self {
        let sessions = Self {
            home: tempfile::tempdir().expect("home"),
            claude_config: tempfile::tempdir().expect("claude config"),
            codex_home: tempfile::tempdir().expect("codex home"),
            pi_sessions: tempfile::tempdir().expect("pi sessions"),
            kimi_home: tempfile::tempdir().expect("kimi home"),
        };
        let today = today();
        write_transcript_at(
            &project(sessions.claude_config.path()).join(format!("{CLAUDE_MAIN_SESSION}.jsonl")),
            "active claude question",
            &today,
        );
        let tool_result = serde_json::json!({
            "type": "user",
            "timestamp": format!("{today}T00:00:00Z"),
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "tool output"}]
            }
        });
        std::fs::write(
            project(sessions.claude_config.path())
                .join(format!("{CLAUDE_TOOL_RESULT_SESSION}.jsonl")),
            format!("{tool_result}\n"),
        )
        .expect("write Claude transcript of a tool result alone");
        let worktree_project = sessions
            .claude_config
            .path()
            .join("projects")
            .join("-tmp-agent-phase3-tests--worktrees-feature");
        std::fs::create_dir_all(&worktree_project).expect("create worktree project");
        write_transcript_recorded_in(
            &worktree_project.join(format!("{CLAUDE_WORKTREE_SESSION}.jsonl")),
            "/tmp/agent-phase3-tests/.worktrees/feature",
            "active worktree question",
            &today,
        );
        copy_codex_fixture(
            &codex_sessions_day(sessions.codex_home.path()),
            "rollout.jsonl",
        );
        std::fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/v3-branched.jsonl"),
            sessions.pi_sessions.path().join("pi.jsonl"),
        )
        .expect("copy Pi fixture");
        let kimi_session = sessions
            .kimi_home
            .path()
            .join("sessions/wd_kimi-project_abc123")
            .join(KIMI_EXCLUSION_SESSION);
        std::fs::create_dir_all(kimi_session.join("agents/main")).expect("create Kimi session");
        std::fs::write(
            kimi_session.join("state.json"),
            format!(
                concat!(
                    "{{\"id\":\"{id}\",\"version\":2,\"cwd\":\"/tmp/kimi-project\",",
                    "\"createdAt\":1786010400000,",
                    "\"agents\":{{\"main\":{{\"type\":\"main\"}}}},",
                    "\"title\":\"kimi exclusion session\",\"isCustomTitle\":false}}",
                ),
                id = KIMI_EXCLUSION_SESSION
            ),
        )
        .expect("write state.json");
        std::fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/kimi/wire.jsonl"),
            kimi_session.join("agents/main/wire.jsonl"),
        )
        .expect("copy Kimi fixture");
        sessions
    }

    /// `agent search --lexical active` under a config holding `config_toml`.
    fn search(&self, config_toml: &str) -> String {
        self.run(config_toml, &["agent", "search", "--lexical", "active"])
    }

    /// `rearview` with `args`, under a config holding `config_toml`.
    fn run(&self, config_toml: &str, args: &[&str]) -> String {
        let config_dir = self.home.path().join(".config/rearview");
        std::fs::create_dir_all(&config_dir).expect("create config directory");
        std::fs::write(config_dir.join("config.toml"), config_toml).expect("write config");
        stdout_of(
            &rearview_in(self.claude_config.path())
                // config.toml is read from the home directory's `.config`.
                .env("HOME", self.home.path())
                .env("USERPROFILE", self.home.path())
                .env("CODEX_HOME", self.codex_home.path())
                .env("PI_CODING_AGENT_SESSION_DIR", self.pi_sessions.path())
                .env("KIMI_CODE_HOME", self.kimi_home.path())
                .args(args)
                .output()
                .expect("run rearview"),
        )
    }

    fn every_session(&self) -> [String; 5] {
        [
            format!("uuid={CLAUDE_MAIN_SESSION}"),
            format!("uuid={CLAUDE_WORKTREE_SESSION}"),
            format!("uuid={CODEX_THREAD}"),
            format!("uuid={PI_SESSION}"),
            format!("uuid={KIMI_EXCLUSION_SESSION}"),
        ]
    }
}

const EVERY_FIXTURE_PROJECT_EXCLUDED: &str = "[agent]\nexclude_projects = [\"agent-phase3-tests\", \"project\", \"pi-v3\", \"kimi-project\"]\n";

#[test]
fn agent_exclude_projects_hides_every_agents_sessions_by_project_name() {
    let sessions = SessionsInFourAgents::new();

    let unfiltered = sessions.search("");
    for session in &sessions.every_session() {
        assert_shows(&unfiltered, session);
    }
    assert_shows(&unfiltered, "kind=skipped");

    let filtered = sessions.search(EVERY_FIXTURE_PROJECT_EXCLUDED);
    for session in &sessions.every_session() {
        assert_hides(&filtered, session);
    }
    assert_hides(&filtered, "kind=skipped");
}

#[test]
fn agent_sessions_lists_every_agents_sessions_and_leaves_out_excluded_projects() {
    let sessions = SessionsInFourAgents::new();
    let list = ["agent", "sessions", "--no-budget"];

    let unfiltered = sessions.run("", &list);
    let header = unfiltered.lines().next().unwrap_or_default();
    assert!(
        header.starts_with("protocol agent-sessions cut=none chars=none tz="),
        "{unfiltered}"
    );
    assert!(header.contains(" warnings="), "{unfiltered}");
    for session in &sessions.every_session() {
        assert_shows(&unfiltered, session);
    }
    assert_shows(&unfiltered, "kind=skipped");

    let filtered = sessions.run(EVERY_FIXTURE_PROJECT_EXCLUDED, &list);
    for session in &sessions.every_session() {
        assert_hides(&filtered, session);
    }
    assert_hides(&filtered, "kind=skipped");
}

#[test]
fn agent_sessions_follows_configured_output_budget() {
    let sessions = SessionsInFourAgents::new();

    let output = sessions.run("[agent]\noutput_chars = 400\n", &["agent", "sessions"]);

    assert!(
        output.starts_with("protocol agent-sessions cut=tail chars=400 "),
        "{output}"
    );
    assert!(output.chars().count() <= 400, "{output}");
    assert_shows(&output, "continue sessions offset=");
}

#[test]
fn each_agent_command_prints_its_default_configured_or_given_budget() {
    let home = tempfile::tempdir().expect("home");
    let claude_config = tempfile::tempdir().expect("claude config");
    write_transcript(
        &project(claude_config.path()).join(format!("{CLAUDE_MAIN_SESSION}.jsonl")),
        "budget question",
    );
    let config_dir = home.path().join(".config/rearview");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    let header_chars = |config_toml: &str, args: &[&str]| {
        std::fs::write(config_dir.join("config.toml"), config_toml).expect("write config");
        let output = stdout_of(
            &rearview_in(claude_config.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .args(args)
                .output()
                .expect("run rearview"),
        );
        let header = output.lines().next().unwrap_or_default().to_owned();
        header
            .split_whitespace()
            .find_map(|atom| atom.strip_prefix("chars="))
            .unwrap_or_else(|| panic!("a header with chars=: {output}"))
            .to_owned()
    };
    let configured = "[agent]\noutput_chars = 9000\n";

    for (command, default) in [
        (vec!["agent", "read", CLAUDE_MAIN_SESSION], "20000"),
        (vec!["agent", "outline", CLAUDE_MAIN_SESSION], "20000"),
        (vec!["agent", "search", "--lexical", "budget"], "6000"),
        (
            vec![
                "agent",
                "within",
                CLAUDE_MAIN_SESSION,
                "budget",
                "--lexical",
            ],
            "6000",
        ),
        (vec!["agent", "sessions"], "6000"),
    ] {
        let with_flag = |flag: &[&'static str]| [&command[..], flag].concat();
        assert_eq!(
            header_chars("", &command),
            default,
            "the command's default budget: {command:?}"
        );
        assert_eq!(
            header_chars(configured, &command),
            "9000",
            "[agent].output_chars replaces the default: {command:?}"
        );
        assert_eq!(
            header_chars(configured, &with_flag(&["--budget", "7000"])),
            "7000",
            "--budget replaces [agent].output_chars: {command:?}"
        );
        assert_eq!(
            header_chars(configured, &with_flag(&["--no-budget"])),
            "none",
            "--no-budget prints without a budget: {command:?}"
        );
    }
}

/// Earlier releases matched the name of the folder holding a Claude Code
/// session. That name is not a project name.
#[test]
fn agent_exclude_projects_doesnt_match_encoded_claude_folder_name() {
    let sessions = SessionsInFourAgents::new();

    let output = sessions.search("[agent]\nexclude_projects = [\"-tmp-agent-phase3-tests\"]\n");

    assert_shows(&output, &format!("uuid={CLAUDE_MAIN_SESSION}"));
    assert_shows(&output, &format!("uuid={CLAUDE_WORKTREE_SESSION}"));
}

#[test]
fn opencode_sessions_support_agent_search_read_and_direct_render() {
    let config = tempfile::tempdir().expect("config");
    let store = tempfile::tempdir().expect("opencode data dir");
    let database = store.path().join("opencode.db");

    // A deliberate twin of the schema transcription in
    // src/history/format/opencode.rs's fixture module, which this
    // integration crate cannot reach; both transcribe ../opencode's
    // schema.gen.ts.
    let connection = rusqlite::Connection::open(&database).expect("create database");
    connection
        .execute_batch(
            r#"
            CREATE TABLE `project` (
              `id` text PRIMARY KEY, `worktree` text NOT NULL, `vcs` text,
              `name` text, `icon_url` text, `icon_url_override` text,
              `icon_color` text, `time_created` integer NOT NULL,
              `time_updated` integer NOT NULL, `time_initialized` integer,
              `sandboxes` text NOT NULL, `commands` text
            );
            CREATE TABLE `session` (
              `id` text PRIMARY KEY, `project_id` text NOT NULL,
              `workspace_id` text, `parent_id` text, `slug` text NOT NULL,
              `directory` text NOT NULL, `path` text, `title` text NOT NULL,
              `version` text NOT NULL, `share_url` text,
              `summary_additions` integer, `summary_deletions` integer,
              `summary_files` integer, `summary_diffs` text, `metadata` text,
              `cost` real DEFAULT 0 NOT NULL,
              `tokens_input` integer DEFAULT 0 NOT NULL,
              `tokens_output` integer DEFAULT 0 NOT NULL,
              `tokens_reasoning` integer DEFAULT 0 NOT NULL,
              `tokens_cache_read` integer DEFAULT 0 NOT NULL,
              `tokens_cache_write` integer DEFAULT 0 NOT NULL,
              `revert` text, `permission` text, `agent` text, `model` text,
              `time_created` integer NOT NULL, `time_updated` integer NOT NULL,
              `time_compacting` integer, `time_archived` integer
            );
            CREATE TABLE `message` (
              `id` text PRIMARY KEY, `session_id` text NOT NULL,
              `time_created` integer NOT NULL, `time_updated` integer NOT NULL,
              `data` text NOT NULL
            );
            CREATE TABLE `part` (
              `id` text PRIMARY KEY, `message_id` text NOT NULL,
              `session_id` text NOT NULL, `time_created` integer NOT NULL,
              `time_updated` integer NOT NULL, `data` text NOT NULL
            );
            INSERT INTO project (id, worktree, time_created, time_updated, sandboxes)
            VALUES ('proj_e2e', '/tmp/opencode-project', 1755000000000, 1755000000000, '[]');
            INSERT INTO session (id, project_id, parent_id, slug, directory, title, version, time_created, time_updated)
            VALUES ('ses_019b3a2f6c00E2eParentA00Xz', 'proj_e2e', NULL, 'e2e', '/tmp/opencode-project', 'opencode e2e session', '1.0.0', 1755000100000, 1755000400000),
                   ('ses_019b3a2f6c32E2eChildB000Yw', 'proj_e2e', 'ses_019b3a2f6c00E2eParentA00Xz', 'e2e-child', '/tmp/opencode-project', '', '1.0.0', 1755000150000, 1755000300000);
            INSERT INTO message (id, session_id, time_created, time_updated, data)
            VALUES ('msg_user', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000100000, 1755000100000,
                    '{"role":"user","time":{"created":1755000100000}}'),
                   ('msg_asst', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000200000, 1755000200000,
                    '{"role":"assistant","time":{"created":1755000200000},"modelID":"claude-opus-4-6","providerID":"anthropic"}'),
                   ('msg_child_user', 'ses_019b3a2f6c32E2eChildB000Yw', 1755000150000, 1755000150000,
                    '{"role":"user","time":{"created":1755000150000}}'),
                   ('msg_child_asst', 'ses_019b3a2f6c32E2eChildB000Yw', 1755000160000, 1755000160000,
                    '{"role":"assistant","time":{"created":1755000160000}}');
            INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
            VALUES ('prt_user', 'msg_user', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000100000, 1755000100000,
                    '{"type":"text","text":"active opencode question","time":{"start":1755000100000}}'),
                   ('prt_user_s1_call', 'msg_user', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000100000, 1755000100000,
                    '{"type":"text","synthetic":true,"text":"Called the Read tool with the following input: {\"filePath\":\"/tmp/opencode-project/README.md\"}"}'),
                   ('prt_user_s2_body', 'msg_user', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000100000, 1755000100000,
                    '{"type":"text","synthetic":true,"text":"SYNTHETIC_SENTINEL dumped file body"}'),
                   ('prt_framing', 'msg_asst', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000200000, 1755000200000,
                    '{"type":"step-start","snapshot":"SNAPSHOT_SENTINEL"}'),
                   ('prt_answer', 'msg_asst', 'ses_019b3a2f6c00E2eParentA00Xz', 1755000210000, 1755000210000,
                    '{"type":"text","text":"opencode answer searchable","time":{"start":1755000210000}}'),
                   ('prt_child_user', 'msg_child_user', 'ses_019b3a2f6c32E2eChildB000Yw', 1755000150000, 1755000150000,
                    '{"type":"text","text":"child prompt","time":{"start":1755000150000}}'),
                   ('prt_child_answer', 'msg_child_asst', 'ses_019b3a2f6c32E2eChildB000Yw', 1755000160000, 1755000160000,
                    '{"type":"text","text":"opencode child answer searchable","time":{"start":1755000160000}}');
            "#,
        )
        .expect("populate database");
    drop(connection);

    let search_text = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["agent", "search", "--lexical", "active opencode question"],
    ));
    assert_shows(&search_text, "uuid=ses_019b3a2f6c00E2eParentA00Xz");
    assert!(
        !search_text.contains("kind=skipped"),
        "a folded child session is reachable through its parent, not skipped: {search_text}"
    );
    let synthetic = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["agent", "search", "--lexical", "SYNTHETIC_SENTINEL"],
    ));
    assert!(
        synthetic.contains("uuid=ses_019b3a2f6c00E2eParentA00Xz"),
        "an @-file injection indexes as tool output, like a real read: {synthetic}"
    );
    let reference = first_ref(&search_text);

    // The child session has no row and no key of its own; its text hits
    // through the session that spawned it.
    let folded_text = stdout_of(&run_opencode(
        config.path(),
        &database,
        &[
            "agent",
            "search",
            "--lexical",
            "opencode child answer searchable",
        ],
    ));
    assert_shows(&folded_text, "uuid=ses_019b3a2f6c00E2eParentA00Xz");
    assert_hides(&folded_text, "uuid=ses_019b3a2f6c32E2eChildB000Yw");

    let read_text = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["agent", "read", &reference],
    ));
    assert_shows(&read_text, "opencode answer searchable");

    // Without any cache — the searches above populated it under the config
    // directory — a read must still resolve the ref by parsing.
    std::fs::remove_dir_all(config.path().join("cache")).expect("drop cache");
    let cold_read_text = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["agent", "read", &reference],
    ));
    assert_shows(&cold_read_text, "opencode answer searchable");

    // A locator is renderable like a file: the sniffed path decodes it
    // because its parent is the database file. The database must be the one
    // the provider lists, or the parent's sub-agents do not resolve.
    let locator = database.join("ses_019b3a2f6c00E2eParentA00Xz.jsonl");
    let locator = locator.to_str().expect("locator path is UTF-8");
    let rendered = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["--no-color", "--render", locator],
    ));
    assert_shows(&rendered, "active opencode question");
    assert_shows(&rendered, "opencode answer searchable");
    assert!(
        !rendered.contains("SYNTHETIC_SENTINEL"),
        "an @-file injection hides with the other tool output by default: {rendered}"
    );

    // With tools shown, the injection renders as the read it narrates.
    let rendered_tools = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["--no-color", "--show-tools", "--render", locator],
    ));
    assert_shows(&rendered_tools, "SYNTHETIC_SENTINEL");
    assert!(
        !rendered_tools.contains("Called the Read tool"),
        "the narration is the call, not the user's words: {rendered_tools}"
    );
    assert_hides(&rendered, "SNAPSHOT_SENTINEL");
    assert!(
        !rendered.contains("opencode child answer searchable"),
        "spliced child turns hide behind the thinking toggle, as for Claude: {rendered}"
    );

    // With thinking shown, the child's turns render spliced into the parent.
    let rendered_thinking = stdout_of(&run_opencode(
        config.path(),
        &database,
        &["--no-color", "--show-thinking", "--render", locator],
    ));
    assert_shows(&rendered_thinking, "opencode child answer searchable");
}

#[test]
fn agent_search_finds_session_in_opencode_2_database_beside_other_agents() {
    let config = tempfile::tempdir().expect("config");
    write_transcript(
        &project(config.path()).join("12345678-1234-4234-9234-123456789abc.jsonl"),
        "claude needle beside opencode 2",
    );
    let store = tempfile::tempdir().expect("opencode data dir");
    let database = store.path().join("opencode.db");
    let connection = rusqlite::Connection::open(&database).expect("create database");
    connection
        .execute_batch(include_str!("fixtures/opencode/v2-schema.sql"))
        .expect("create OpenCode 2's tables");
    connection
        .execute_batch(
            r#"
            INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated)
            VALUES ('ses_019b3a2f6c00OpenCode2Xz', 'proj_e2e', 'v2', '/tmp/opencode-project', 'opencode 2 session', '2.0.26', 1755000100000, 1755000100000);
            INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
            VALUES ('msg_v2', 'ses_019b3a2f6c00OpenCode2Xz', 'user', 0, 1755000100000, 1755000100000, '{"text":"claude needle beside opencode 2"}');
            "#,
        )
        .expect("populate database");
    drop(connection);

    let search_text = stdout_of(&run_opencode(
        config.path(),
        &database,
        &[
            "agent",
            "search",
            "--lexical",
            "claude needle beside opencode 2",
        ],
    ));

    assert_shows(&search_text, "uuid=12345678-1234-4234-9234-123456789abc");
    assert_shows(&search_text, "uuid=ses_019b3a2f6c00OpenCode2Xz");
    assert_hides(&search_text, "kind=ignored");
}

#[test]
fn direct_render_supports_pi_active_branch() {
    let config = tempfile::tempdir().expect("config");
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/v3-branched.jsonl");
    let rendered = stdout_of(
        &rearview_in(config.path())
            .args(["--no-color", "--render"])
            .arg(path)
            .output()
            .expect("render Pi fixture"),
    );

    assert_shows(&rendered, "Pi");
    assert_shows(&rendered, "active root question");
    for metadata in [
        "Branch summary",
        "Compaction",
        "Thinking level",
        "Model",
        "Label",
    ] {
        assert_hides(&rendered, metadata);
    }
    assert_hides(&rendered, "ABANDONED_BRANCH_SENTINEL");
}

#[test]
fn malformed_and_missing_refs_have_structured_stderr_and_nonzero_exit() {
    let config = tempfile::tempdir().expect("config");
    project(config.path());

    let invalid = run(config.path(), &["agent", "read", "ch_nothexxx"]);
    assert!(invalid.stdout.is_empty());
    assert_fails_with_error_record(
        &invalid,
        "protocol agent-error kind=invalid-ref ref=ch_nothexxx",
    );

    let missing = run(config.path(), &["agent", "read", "ch_12345678"]);
    assert_fails_with_error_record(
        &missing,
        "protocol agent-error kind=not-found ref=ch_12345678",
    );
}

/// A flag of another agent command exits 1 with its typed error; an
/// unknown flag, such as a misspelt one, exits 2 with the parser's usage
/// text.
#[test]
fn flag_of_another_agent_command_exits_with_typed_error() {
    let config = tempfile::tempdir().expect("config");

    let invalid = run(
        config.path(),
        &["agent", "read", "ch_0123456789ab", "--top", "3"],
    );
    assert_eq!(invalid.status.code(), Some(1), "the read exits 1");
    assert!(
        invalid.stdout.is_empty(),
        "the read prints nothing on stdout"
    );
    assert_eq!(
        String::from_utf8_lossy(&invalid.stderr),
        "protocol agent-error kind=invalid-flag flag=--top command=read \
         detail=--top%20is%20a%20flag%20of%20sessions%2C%20search%20and%20within\n"
    );

    let unknown = run(config.path(), &["agent", "read", "ch_0123456789ab", "--zz"]);
    assert_eq!(unknown.status.code(), Some(2), "the read exits 2");
    assert!(
        String::from_utf8_lossy(&unknown.stderr).starts_with("error: unexpected argument '--zz'"),
        "the read prints the parser's usage text"
    );
}

#[test]
fn target_transcript_and_range_failures_have_precise_kinds() {
    let config = tempfile::tempdir().expect("config");
    let transcript = project(config.path()).join("12345678-1234-4234-9234-123456789abc.jsonl");
    write_transcript(&transcript, "phase three needle");

    let search_text = stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "phase three needle"],
    ));
    let reference = first_ref(&search_text);

    let range = run(
        config.path(),
        &["agent", "read", &format!("{reference}:m99")],
    );
    assert_fails_with_error_record(
        &range,
        &format!("protocol agent-error kind=out-of-range ref={reference}"),
    );

    std::fs::write(&transcript, "{malformed\n").expect("malform transcript");
    let malformed = run(config.path(), &["agent", "read", &reference]);
    assert_fails_with_error_record(
        &malformed,
        &format!("protocol agent-error kind=malformed-transcript ref={reference}"),
    );
}

#[test]
fn search_reports_partial_warnings_and_preserves_compact_success_output() {
    let config = tempfile::tempdir().expect("config");
    let project = project(config.path());
    write_transcript(
        &project.join("12345678-1234-4234-9234-123456789abc.jsonl"),
        "warning contract needle",
    );
    std::fs::write(
        project.join("87654321-1234-4234-9234-123456789abc.jsonl"),
        "{malformed\n",
    )
    .expect("write malformed transcript");

    let output = run(
        config.path(),
        &["agent", "search", "--lexical", "warning contract needle"],
    );
    let stdout = stdout_of(&output);
    assert_stderr_shows_only_progress(&output);
    assert!(stdout.starts_with("protocol agent-search mode=lexical"));
    assert_shows(
        &stdout,
        "protocol agent-warning kind=malformed-transcript ref=ch_",
    );
    assert_shows(&stdout, "read ref=ch_");
}

/// Claude Code sets `CLAUDE_CODE_SESSION_ID` in the shells it runs. A
/// search launched from one of them leaves that session out, without
/// reporting it as skipped, unless `--include-current-session` is passed.
#[test]
fn search_launched_from_claude_session_leaves_that_session_out() {
    let config = tempfile::tempdir().expect("config");
    let project = project(config.path());
    let current = "12345678-1234-4234-9234-123456789abc";
    let other = "87654321-1234-4234-9234-123456789abc";
    write_transcript(
        &project.join(format!("{current}.jsonl")),
        "own session needle",
    );
    write_transcript(
        &project.join(format!("{other}.jsonl")),
        "own session needle",
    );
    let search = ["agent", "search", "--lexical", "own session needle"];

    let from_inside = stdout_of(
        &rearview_in(config.path())
            .env("CLAUDE_CODE_SESSION_ID", current.to_ascii_uppercase())
            .args(search)
            .output()
            .expect("run rearview from inside a Claude session"),
    );
    assert_hides(&from_inside, &format!("uuid={current}"));
    assert_shows(&from_inside, &format!("uuid={other}"));
    assert_hides(&from_inside, "kind=skipped");

    let included = stdout_of(
        &rearview_in(config.path())
            .env("CLAUDE_CODE_SESSION_ID", current)
            .args(search)
            .arg("--include-current-session")
            .output()
            .expect("run rearview from inside a Claude session"),
    );
    assert_shows(&included, &format!("uuid={current}"));
    assert_shows(&included, &format!("uuid={other}"));

    let from_outside = stdout_of(&run(config.path(), &search));
    assert_shows(&from_outside, &format!("uuid={current}"));
    assert_shows(&from_outside, &format!("uuid={other}"));
}

#[test]
fn agent_sessions_launched_from_claude_session_leaves_that_session_out() {
    let config = tempfile::tempdir().expect("config");
    let project = project(config.path());
    let current = "12345678-1234-4234-9234-123456789abc";
    let other = "87654321-1234-4234-9234-123456789abc";
    write_transcript(&project.join(format!("{current}.jsonl")), "a question");
    write_transcript(&project.join(format!("{other}.jsonl")), "a question");
    let list = |extra: &[&str]| {
        stdout_of(
            &rearview_in(config.path())
                .env("CLAUDE_CODE_SESSION_ID", current)
                .args(["agent", "sessions"])
                .args(extra)
                .output()
                .expect("run rearview from inside a Claude session"),
        )
    };

    let from_inside = list(&[]);
    assert_hides(&from_inside, &format!("uuid={current}"));
    assert_shows(&from_inside, &format!("uuid={other}"));

    let included = list(&["--include-current-session"]);
    assert_shows(&included, &format!("uuid={current}"));
    assert_shows(&included, &format!("uuid={other}"));
}

#[test]
fn agent_sessions_follows_configured_local_scope_unless_all_is_passed() {
    let home = tempfile::tempdir().expect("home");
    let config_dir = home.path().join(".config/rearview");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::write(
        config_dir.join("config.toml"),
        "[agent]\nscope = \"local\"\n",
    )
    .expect("write config");
    let claude_config = tempfile::tempdir().expect("claude config");
    let working_directory = tempfile::tempdir().expect("working directory");
    let here = "0a000000-0000-4000-8000-000000000001";
    let elsewhere = "0a000000-0000-4000-8000-000000000002";
    let today = today();
    write_transcript_recorded_in(
        &project(claude_config.path()).join(format!("{here}.jsonl")),
        working_directory.path().to_str().expect("a UTF-8 path"),
        "a question here",
        &today,
    );
    write_transcript_at(
        &project(claude_config.path()).join(format!("{elsewhere}.jsonl")),
        "a question elsewhere",
        &today,
    );
    let list = |extra: &[&str]| {
        stdout_of(
            &rearview_in(claude_config.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .current_dir(working_directory.path())
                .args(["agent", "sessions"])
                .args(extra)
                .output()
                .expect("run rearview"),
        )
    };

    let local = list(&[]);
    assert_shows(&local, &format!("uuid={here}"));
    assert_hides(&local, &format!("uuid={elsewhere}"));

    let all = list(&["--all"]);
    assert_shows(&all, &format!("uuid={here}"));
    assert_shows(&all, &format!("uuid={elsewhere}"));
}

/// Codex sets `CODEX_THREAD_ID` in the shells it runs, naming the rollout
/// the shell belongs to.
#[test]
fn search_launched_from_codex_session_leaves_that_session_out() {
    let config = tempfile::tempdir().expect("config");
    let codex_home = tempfile::tempdir().expect("codex home");
    let day = codex_sessions_day(codex_home.path());
    copy_codex_fixture(&day, "rollout.jsonl");

    let search = ["agent", "search", "--lexical", "active codex question"];

    let from_inside = stdout_of(
        &rearview_in(config.path())
            .env("CODEX_HOME", codex_home.path())
            .env("CODEX_THREAD_ID", CODEX_THREAD)
            .args(search)
            .output()
            .expect("run rearview from inside a Codex session"),
    );
    assert_hides(&from_inside, &format!("uuid={CODEX_THREAD}"));
    assert_hides(&from_inside, "kind=skipped");

    let from_outside = stdout_of(&run_codex(config.path(), codex_home.path(), &search));
    assert_shows(&from_outside, &format!("uuid={CODEX_THREAD}"));
}

#[test]
fn ref_only_commands_parse_only_selected_transcript() {
    let config = tempfile::tempdir().expect("config");
    let project = project(config.path());
    let selected = project.join("12345678-1234-4234-9234-123456789abc.jsonl");
    write_transcript(&selected, "selected transcript needle");

    let search_text = stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "selected transcript needle"],
    ));
    let reference = first_ref(&search_text);
    std::fs::write(
        project.join("87654321-1234-4234-9234-123456789abc.jsonl"),
        "{malformed\n",
    )
    .expect("write unrelated malformed transcript");

    let outline = run(config.path(), &["agent", "outline", &reference]);

    let stdout = stdout_of(&outline);
    assert_stderr_shows_only_progress(&outline);
    assert_shows_user_question_and_agent_answer(&stdout);
    assert_hides(&stdout, "malformed-transcript");
}

/// `output`, an outline of a transcript `write_transcript` wrote, shows its
/// question as the user's, m1, and its answer as the agent's own, m2: its
/// time follows its address, without a word between them.
#[track_caller]
fn assert_shows_user_question_and_agent_answer(output: &str) {
    assert_shows(output, "\nm1 user ");
    let answer = output
        .lines()
        .find(|line| line.starts_with("m2 "))
        .unwrap_or_else(|| panic!("no record of m2: {output}"));
    let after_address = answer.split_whitespace().nth(1).unwrap_or_default();
    assert!(
        chrono::NaiveTime::parse_from_str(after_address, "%H:%M:%S").is_ok(),
        "{output}"
    );
}

/// The session is the question `context needle`, m1, and its answer, m2.
#[test]
fn search_and_within_hit_recipe_covers_context_flags_messages() {
    let config = tempfile::tempdir().expect("config");
    write_transcript(
        &project(config.path()).join("12345678-1234-4234-9234-123456789abc.jsonl"),
        "context needle",
    );
    let recipe = |command: &[&str]| {
        let output = stdout_of(&run(config.path(), command));
        output
            .lines()
            .find(|line| line.starts_with("read ref="))
            .unwrap_or_else(|| panic!("a hit prints a recipe: {output}"))
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let search = |flags: &[&str]| {
        let mut command = vec!["agent", "search", "--lexical", "context needle"];
        command.extend_from_slice(flags);
        recipe(&command)
    };
    let reference = first_ref(&stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "context needle"],
    )));

    assert_eq!(
        search(&[]),
        format!("read ref={reference}:m1..m2 hit=m1"),
        "one message after the hit by default"
    );
    assert_eq!(
        search(&["-A", "0"]),
        format!("read ref={reference}:m1 hit=m1")
    );
    assert_eq!(
        recipe(&[
            "agent",
            "within",
            &reference,
            "context needle",
            "--lexical",
            "--before-context",
            "3",
            "--after-context",
            "0",
        ]),
        format!("read ref={reference}:m1 hit=m1"),
        "the session's first message ends the context before the hit"
    );
}

/// Writes a session under `config` and returns its ref. The transcript is
/// the question `partial transcript needle`, a malformed line, then the
/// answer.
fn partial_transcript_reference(config: &Path) -> String {
    let transcript = project(config).join("12345678-1234-4234-9234-123456789abc.jsonl");
    write_transcript(&transcript, "partial transcript needle");
    let search_text = stdout_of(&run(
        config,
        &["agent", "search", "--lexical", "partial transcript needle"],
    ));
    let reference = first_ref(&search_text);
    let content = std::fs::read_to_string(&transcript).expect("read transcript");
    let (first, second) = content.split_once('\n').expect("two records");
    std::fs::write(&transcript, format!("{first}\n{{malformed\n{second}"))
        .expect("write partial transcript");
    reference
}

#[test]
fn selected_partial_transcript_recovers_records_and_reports_warning() {
    let config = tempfile::tempdir().expect("config");
    let reference = partial_transcript_reference(config.path());

    let search_stdout = stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "partial transcript needle"],
    ));
    assert_shows(&search_stdout, "hit=m1 ");
    assert_shows(&search_stdout, "kind=malformed-transcript");

    let within_text = stdout_of(&run(
        config.path(),
        &[
            "agent",
            "within",
            &reference,
            "partial transcript needle",
            "--lexical",
        ],
    ));
    assert_shows(&within_text, "hit=m1 ");

    let read_text = stdout_of(&run(
        config.path(),
        &["agent", "read", &format!("{reference}:m1")],
    ));
    assert_shows(&read_text, "partial transcript needle");

    let stdout = stdout_of(&run(config.path(), &["agent", "outline", &reference]));

    assert_shows(&stdout, "warnings=1");
    assert_shows(&stdout, "kind=malformed-transcript");
    assert_shows_user_question_and_agent_answer(&stdout);

    // 240 characters hold the header and a continue record, without the
    // session's one message.
    let warning_record = stdout
        .lines()
        .find(|line| line.contains("kind=malformed-transcript"))
        .expect("the outline's warning record");
    let too_small = 240 + warning_record.chars().count() + 1;
    let failure = run(
        config.path(),
        &[
            "agent",
            "read",
            &reference,
            "--budget",
            &too_small.to_string(),
        ],
    );
    let stderr = String::from_utf8_lossy(&failure.stderr);
    let budget = stderr
        .split_whitespace()
        .find_map(|atom| atom.strip_prefix("minimum="))
        .and_then(|minimum| minimum.parse::<usize>().ok())
        .unwrap_or_else(|| panic!("a page without a message names a minimum budget:\n{stderr}"));
    let bounded_stdout = stdout_of(&run(
        config.path(),
        &["agent", "read", &reference, "--budget", &budget.to_string()],
    ));
    assert!(bounded_stdout.chars().count() <= budget);
    assert_shows(&bounded_stdout, "warnings=1");
    assert_shows(&bounded_stdout, "\nm1 ");
    assert!(bounded_stdout.ends_with(&format!("\n{warning_record}\n")));
}

/// The budget is shorter than the warning record alone.
#[test]
fn budget_too_small_for_outline_prints_its_warning_before_error() {
    let config = tempfile::tempdir().expect("config");
    let reference = partial_transcript_reference(config.path());

    let outline = run(
        config.path(),
        &["agent", "outline", &reference, "--budget", "100"],
    );

    assert!(!outline.status.success(), "the outline fails");
    assert!(
        outline.stdout.is_empty(),
        "the outline prints nothing on stdout"
    );
    let stderr = String::from_utf8_lossy(&outline.stderr);
    let records = stderr
        .lines()
        .filter(|line| !line.starts_with("protocol agent-progress "))
        .map(|line| {
            line.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>();
    assert_eq!(
        records,
        [
            "protocol agent-warning kind=malformed-transcript",
            "protocol agent-error kind=budget-too-small",
        ],
        "stderr is the warning record, then the error:\n{stderr}"
    );
    assert_shows(&stderr, &format!(" ref={reference} "));
}

#[test]
fn agent_filesystem_failures_use_io_envelope() {
    let config = tempfile::tempdir().expect("config");
    std::fs::write(config.path().join("projects"), "not a directory").expect("write projects file");

    let output = run(config.path(), &["agent", "search", "--lexical", "needle"]);
    assert_fails_with_error_record(&output, "protocol agent-error kind=io");
}

/// The passage store sits under `REARVIEW_CACHE_DIR` with the session
/// cache; the model sits in the Hugging Face cache `HF_HUB_CACHE` names.
#[test]
fn debug_semantic_search_prints_embedding_cache_and_model_cache_paths() {
    let config = tempfile::tempdir().expect("config");
    write_transcript(
        &project(config.path()).join("12345678-1234-4234-9234-123456789abc.jsonl"),
        "semantic cache needle",
    );

    // The transcript gives the load a history. `--local` from a directory
    // where no session ran selects nothing, so the command prints both cache
    // paths and stops before reading the passage store or loading the model.
    let output = rearview_with_semantic_caches_in(config.path())
        .args(["--local", "--debug-semantic-search", "needle"])
        .output()
        .expect("run rearview");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_shows(
        &stderr,
        &format!(
            "embedding cache: {}",
            semantic_cache_folder(config.path())
                .join("embeddings-v2.sqlite3")
                .display()
        ),
    );
    assert_shows(
        &stderr,
        &format!(
            "model cache: {}",
            hugging_face_cache(config.path()).display()
        ),
    );
}

/// The isolated binary with its home folder and working directory at
/// `config`, and the Hugging Face cache at `hugging_face_cache(config)`. The
/// search for `.git` starts at the home folder, outside any repository, and
/// reads no folder of the host.
fn rearview_with_semantic_caches_in(config: &Path) -> Command {
    let mut command = rearview_in(config);
    command
        .current_dir(config)
        .env("HOME", config)
        .env("USERPROFILE", config)
        .env_remove("FASTEMBED_CACHE_DIR")
        .env("HF_HUB_CACHE", hugging_face_cache(config));
    command
}

fn hugging_face_cache(config: &Path) -> PathBuf {
    config.join("hub")
}

fn semantic_cache_folder(config: &Path) -> PathBuf {
    config.join("cache").join("semantic")
}

/// The folder earlier releases downloaded the model into.
fn old_cache_folder(config: &Path) -> PathBuf {
    semantic_cache_folder(config).join("fastembed")
}

/// Places the semantic model's model folder in `folder`, containing a file of
/// `bytes` bytes, and returns the model folder.
fn place_semantic_model(folder: &Path, bytes: usize) -> PathBuf {
    let model = folder.join("models--Xenova--bge-small-en-v1.5");
    std::fs::create_dir_all(&model).expect("create model folder");
    std::fs::write(model.join("model.onnx"), vec![0; bytes]).expect("write model file");
    model
}

/// The output of `--clear-semantic-cache` run by
/// `rearview_with_semantic_caches_in(config)`.
fn clear_semantic_cache_in(config: &Path) -> String {
    let output = rearview_with_semantic_caches_in(config)
        .arg("--clear-semantic-cache")
        .output()
        .expect("run rearview");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "--clear-semantic-cache fails: {stderr}"
    );
    stderr
}

#[test]
fn clear_semantic_cache_reports_space_freed_and_model_kept() {
    let config = tempfile::tempdir().expect("config");
    std::fs::create_dir_all(semantic_cache_folder(config.path())).expect("create semantic cache");
    std::fs::write(
        semantic_cache_folder(config.path()).join("embeddings-v2.sqlite3"),
        vec![0; 1_600_000],
    )
    .expect("write the passage store");
    let model = place_semantic_model(&hugging_face_cache(config.path()), 600_000);

    let stderr = clear_semantic_cache_in(config.path());

    assert_eq!(
        stderr,
        format!(
            "Semantic cache cleared: 2 MB freed.\n\
             Semantic model kept on disk: 1 MB in {}\n",
            model.display()
        ),
        "--clear-semantic-cache output differs from the agreed text"
    );
    assert!(model.is_dir(), "--clear-semantic-cache deletes the model");
}

#[test]
fn clear_semantic_cache_moves_old_download_into_hugging_face_cache() {
    let config = tempfile::tempdir().expect("config");
    let old_model = place_semantic_model(&old_cache_folder(config.path()), 600_000);
    let moved_model = hugging_face_cache(config.path()).join("models--Xenova--bge-small-en-v1.5");

    let stderr = clear_semantic_cache_in(config.path());

    assert_eq!(
        stderr,
        format!(
            "Semantic cache is already empty.\n\
             Semantic model kept on disk: 1 MB in {}\n",
            moved_model.display()
        ),
        "--clear-semantic-cache does not report the old download in the Hugging Face cache"
    );
    assert!(
        moved_model.join("model.onnx").is_file() && !old_model.exists(),
        "--clear-semantic-cache does not move the old download into the Hugging Face cache"
    );
}

#[test]
fn clear_semantic_cache_reports_empty_cache_without_model() {
    let config = tempfile::tempdir().expect("config");

    let stderr = clear_semantic_cache_in(config.path());

    assert_eq!(
        stderr, "Semantic cache is already empty.\n",
        "--clear-semantic-cache output differs from the agreed text for an empty cache without a model"
    );
}

#[test]
fn search_time_range_narrows_corpus_without_reporting_skips() {
    let config = tempfile::tempdir().expect("config");
    let project = project(config.path());

    let recent = project.join("11111111-1111-4111-9111-111111111111.jsonl");
    let old = project.join("22222222-2222-4222-9222-222222222222.jsonl");
    write_transcript_at(&recent, "time filter needle", "2026-07-20");
    write_transcript_at(&old, "time filter needle", "2020-01-15");

    let unfiltered_stdout = stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "time filter needle"],
    ));
    assert_shows(&unfiltered_stdout, "uuid=11111111");
    assert_shows(&unfiltered_stdout, "uuid=22222222");

    let filtered_stdout = stdout_of(&run(
        config.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "time filter needle",
            "--since",
            "2026-01-01",
        ],
    ));
    assert_shows(&filtered_stdout, "uuid=11111111");
    assert!(
        !filtered_stdout.contains("uuid=22222222"),
        "out-of-window conversation still returned: {filtered_stdout}"
    );

    // Key discovery walks the projects directory independently of the time
    // filter, so an unfiltered key list would report every excluded
    // conversation as a skipped transcript and claim partial coverage.
    assert!(
        !filtered_stdout.contains("kind=skipped"),
        "filtered-out conversations were reported as skipped: {filtered_stdout}"
    );

    // The converse: narrowing the key list must not hide diagnostics for files
    // that are inside the window but failed to parse, or a filtered search would
    // claim full coverage it does not have.
    let unparseable = project.join("33333333-3333-4333-9333-333333333333.jsonl");
    std::fs::write(&unparseable, "{malformed\n").expect("write malformed transcript");
    set_modified(&unparseable, "2026-07-20");

    let with_malformed_stdout = stdout_of(&run(
        config.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "time filter needle",
            "--since",
            "2026-01-01",
        ],
    ));
    assert!(
        with_malformed_stdout.contains("kind=malformed-transcript"),
        "in-window malformed transcript was silently dropped: {with_malformed_stdout}"
    );
}

#[test]
fn search_rejects_inverted_time_range() {
    let config = tempfile::tempdir().expect("config");
    let transcript = project(config.path()).join("33333333-3333-4333-9333-333333333333.jsonl");
    write_transcript(&transcript, "inverted range needle");

    let output = run(
        config.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "inverted range needle",
            "--after",
            "2026-07-20",
            "--before",
            "2026-01-01",
        ],
    );

    assert_fails_with_error_record(&output, "protocol agent-error kind=out-of-range");
}

#[test]
fn pi_session_id_file_name_or_path_resolves_where_its_handle_does() {
    let config = tempfile::tempdir().expect("config");
    let sessions = tempfile::tempdir().expect("sessions");
    let uuid = "01912345-6789-7abc-8def-0123456789ab";
    let file_name = format!("2026-09-08T20-20-22-361Z_{uuid}.jsonl");
    let path = sessions.path().join(&file_name);
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/v3-branched.jsonl"),
        &path,
    )
    .expect("copy Pi fixture");
    let invoke = |args: &[&str]| stdout_of(&run_pi(config.path(), sessions.path(), args));

    for identity in [
        uuid.to_owned(),
        file_name.clone(),
        path.to_str().unwrap().to_owned(),
    ] {
        let outline = invoke(&["agent", "outline", &identity]);
        assert_shows(&outline, "active root question");

        let read = invoke(&[
            "agent",
            "read",
            &format!("{identity}:m1..m2"),
            "--hit",
            &format!("{uuid}:m1"),
        ]);
        assert_shows(&read, "active root question");
        assert_hides(&read, "ABANDONED_BRANCH_SENTINEL");

        let within = invoke(&[
            "agent",
            "within",
            &identity,
            "active root question",
            "--exact",
        ]);
        assert_eq!(invoke(&["agent", "outline", &first_ref(&within)]), outline);
        let anchor = within
            .split_whitespace()
            .find_map(|field| field.strip_prefix("anchors="))
            .and_then(|anchors| anchors.split(',').next())
            .expect("a hit with anchors");
        let anchored = invoke(&["agent", "read", &identity, "--anchor", anchor]);
        assert_shows(&anchored, "active root question");
    }
}

#[test]
fn session_id_two_sessions_carry_is_ambiguous_with_handles_to_retry() {
    let config = tempfile::tempdir().expect("config");
    let uuid = "12345678-1234-4234-9234-123456789abc";
    for name in ["-tmp-first", "-tmp-second"] {
        let dir = config.path().join("projects").join(name);
        std::fs::create_dir_all(&dir).expect("create project");
        write_transcript(&dir.join(format!("{uuid}.jsonl")), name);
    }

    for args in [
        vec!["agent", "outline", uuid],
        vec!["agent", "read", uuid],
        vec!["agent", "within", uuid, "answer"],
    ] {
        let output = run(config.path(), &args);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("kind=ambiguous-ref"), "{error}");
        assert!(error.contains("retry%20with"), "{error}");
        assert!(error.contains("-tmp-first"), "{error}");
        assert!(error.contains("-tmp-second"), "{error}");
    }

    let missing = run(
        config.path(),
        &["agent", "outline", "00000000-0000-0000-0000-000000000000"],
    );
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("kind=not-found"));
}

#[test]
fn session_id_hit_keeps_what_handle_hit_keeps_across_conversations() {
    let config = tempfile::tempdir().expect("config");
    let dir = project(config.path());
    let first = "12345678-1234-4234-9234-123456789abc";
    let second = "87654321-1234-4234-9234-123456789abc";
    for uuid in [first, second] {
        write_transcript(
            &dir.join(format!("{uuid}.jsonl")),
            &"bounded evidence ".repeat(100),
        );
    }
    let handle = first_ref(&stdout_of(&run(
        config.path(),
        &["agent", "outline", second],
    )));

    let reads = [format!("{second}:m1"), format!("{handle}:m1")].map(|hit| {
        stdout_of(&run(
            config.path(),
            &[
                "agent", "read", first, second, "--hit", &hit, "--budget", "1200",
            ],
        ))
    });
    let without_hit = stdout_of(&run(
        config.path(),
        &["agent", "read", first, second, "--budget", "1200"],
    ));

    assert_eq!(reads[0], reads[1]);
    assert_ne!(reads[0], without_hit);
}

/// Writes a Claude session dated today, recorded in `cwd`, under `config`:
/// the question `question`, its answer, then `records`, such as a summary or
/// a custom title.
fn write_session_recorded_in(
    config: &Path,
    cwd: &str,
    uuid: &str,
    question: &str,
    records: &[serde_json::Value],
) {
    let folder = config.join("projects").join(cwd.replace('/', "-"));
    std::fs::create_dir_all(&folder).expect("create project");
    let path = folder.join(format!("{uuid}.jsonl"));
    let today = today();
    write_transcript_recorded_in(&path, cwd, question, &today);
    let mut text = std::fs::read_to_string(&path).expect("read transcript");
    for record in records {
        text.push_str(&format!("{record}\n"));
    }
    std::fs::write(&path, text).expect("append records");
    set_modified(&path, &today);
}

/// The session IDs the session list ranks for `query`, best first, as
/// `--debug-search` prints them on stderr.
fn list_order(config: &Path, query: &str) -> Vec<String> {
    let output = run(config, &["--debug-search", query]);
    // Fails the test, with the diagnostic, when the search failed.
    stdout_of(&output);
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| {
            line.split(" | ")
                .nth(2)
                .unwrap_or_else(|| panic!("a result names its session: {line}"))
                .to_owned()
        })
        .collect()
}

/// A `conversation` record of `agent search`'s output, or a `title` record of
/// its flat output.
struct SessionRecord<'a> {
    /// The session ID, `uuid=`.
    uuid: String,
    record: &'a str,
    /// The line after the record: a hit, or the recipe of a session listed
    /// without hits.
    next: &'a str,
}

/// The `conversation` records of `agent search`'s output, in order.
fn conversation_records(output: &str) -> Vec<SessionRecord<'_>> {
    records_starting_with(output, "conversation rank=")
}

/// The `title` records of `agent search --flat`'s output, in order.
fn title_records(output: &str) -> Vec<SessionRecord<'_>> {
    records_starting_with(output, "title ")
}

fn records_starting_with<'a>(output: &'a str, prefix: &str) -> Vec<SessionRecord<'a>> {
    let lines = output.lines().collect::<Vec<_>>();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with(prefix))
        .map(|(index, line)| SessionRecord {
            uuid: line
                .split_whitespace()
                .find_map(|field| field.strip_prefix("uuid="))
                .unwrap_or_else(|| panic!("a session's record names its session: {line}"))
                .to_owned(),
            record: line,
            next: lines.get(index + 1).copied().unwrap_or_default(),
        })
        .collect()
}

/// The `agent read` command of `recipe`, a `read ref=…` record: `hit=m8` is
/// `--hit m8`, `tools=true` is `--tools`, and `tools=false` is left out.
fn recipe_command(recipe: &str) -> Vec<String> {
    let mut command = vec!["agent".to_owned(), "read".to_owned()];
    for atom in recipe
        .strip_prefix("read ")
        .unwrap_or_else(|| panic!("a recipe is a read record: {recipe}"))
        .split_whitespace()
    {
        let (name, value) = atom
            .split_once('=')
            .unwrap_or_else(|| panic!("a recipe's atom names its value: {atom}"));
        match (name, value) {
            ("ref", reference) => command.push(reference.to_owned()),
            (_, "false") => {}
            (flag, "true") => command.push(format!("--{flag}")),
            (flag, value) => command.extend([format!("--{flag}"), value.to_owned()]),
        }
    }
    command
}

/// The record of session `uuid` among `records`.
#[track_caller]
fn record_of<'a>(
    records: &'a [SessionRecord<'a>],
    uuid: &str,
    output: &str,
) -> &'a SessionRecord<'a> {
    records
        .iter()
        .find(|listed| listed.uuid == uuid)
        .unwrap_or_else(|| panic!("session {uuid} is listed:\n{output}"))
}

const SUMMARY_MATCH_SESSION: &str = "11111111-1111-4111-9111-111111111111";
const TITLE_MATCH_SESSION: &str = "22222222-2222-4222-9222-222222222222";
const PROJECT_MATCH_SESSION: &str = "33333333-3333-4333-9333-333333333333";
const MESSAGE_AND_TITLE_MATCH_SESSION: &str = "44444444-4444-4444-9444-444444444444";

#[test]
fn search_lists_session_matched_in_title_summary_or_project_at_its_rank() {
    let config = tempfile::tempdir().expect("config");
    write_session_recorded_in(
        config.path(),
        "/tmp/agent-phase3-tests",
        SUMMARY_MATCH_SESSION,
        "please check the parser build",
        &[serde_json::json!({"type": "summary", "summary": "Zebracorn migration plan"})],
    );
    write_session_recorded_in(
        config.path(),
        "/tmp/agent-phase3-tests",
        TITLE_MATCH_SESSION,
        "please check the lexer",
        &[serde_json::json!({
            "type": "custom-title",
            "customTitle": "Zebracorn rollout",
            "sessionId": TITLE_MATCH_SESSION,
        })],
    );
    write_session_recorded_in(
        config.path(),
        "/tmp/zebracorn-service",
        PROJECT_MATCH_SESSION,
        "please check the loader",
        &[],
    );
    write_session_recorded_in(
        config.path(),
        "/tmp/agent-phase3-tests",
        MESSAGE_AND_TITLE_MATCH_SESSION,
        "the zebracorn importer fails",
        &[serde_json::json!({
            "type": "custom-title",
            "customTitle": "Zebracorn importer",
            "sessionId": MESSAGE_AND_TITLE_MATCH_SESSION,
        })],
    );

    for (mode, query) in [("--lexical", "zebracorn"), ("--exact", "\"zebracorn\"")] {
        let output = stdout_of(&run(config.path(), &["agent", "search", mode, query]));
        let records = conversation_records(&output);

        assert_eq!(
            records
                .iter()
                .map(|listed| listed.uuid.clone())
                .collect::<Vec<_>>(),
            list_order(config.path(), query),
            "agent search {mode} lists the sessions in the session list's order:\n{output}"
        );
        for (uuid, field, question) in [
            (
                SUMMARY_MATCH_SESSION,
                "summary",
                "please check the parser build",
            ),
            (TITLE_MATCH_SESSION, "title", "please check the lexer"),
            (PROJECT_MATCH_SESSION, "project", "please check the loader"),
        ] {
            let listed = record_of(&records, uuid, &output);
            assert_shows(
                listed.record,
                &format!(" hits=0 total=0 matched-in={field} : "),
            );
            assert_eq!(
                listed.next,
                format!(
                    "read ref={}:m1..m2 tools=false tool-results=false thinking=false subagents=false",
                    first_ref(listed.record)
                ),
                "the recipe reads the session's first message and the one after it"
            );
            let range = listed
                .next
                .split_whitespace()
                .find_map(|field| field.strip_prefix("ref="))
                .expect("the recipe names its range");
            assert_shows(
                &stdout_of(&run(config.path(), &["agent", "read", range])),
                question,
            );
        }
        let listed = record_of(&records, MESSAGE_AND_TITLE_MATCH_SESSION, &output);
        assert_hides(listed.record, "matched-in=");
        assert!(
            listed.next.starts_with("hit ")
                && listed.next.ends_with("| the zebracorn importer fails"),
            "the session matched in a message prints its hit on that message's line:\n{output}"
        );

        let flat = stdout_of(&run(
            config.path(),
            &["agent", "search", mode, query, "--flat"],
        ));
        let titles = title_records(&flat);
        assert_eq!(
            titles
                .iter()
                .map(|listed| listed.uuid.clone())
                .collect::<Vec<_>>(),
            list_order(config.path(), query),
            "agent search {mode} --flat names the session with a hit and the three listed \
             without hits in the session list's order:\n{flat}"
        );
        for (uuid, field) in [
            (SUMMARY_MATCH_SESSION, "summary"),
            (TITLE_MATCH_SESSION, "title"),
            (PROJECT_MATCH_SESSION, "project"),
        ] {
            let titled = record_of(&titles, uuid, &flat);
            let grouped = record_of(&records, uuid, &output);
            assert_shows(titled.record, &format!(" matched-in={field} : "));
            assert_eq!(
                titled.next, grouped.next,
                "the flat output prints the grouped output's recipe for the session:\n{flat}"
            );
        }
        let titled = record_of(&titles, MESSAGE_AND_TITLE_MATCH_SESSION, &flat);
        assert_hides(titled.record, "matched-in=");
        assert!(
            titled.next.starts_with("hit "),
            "the session matched in a message prints its hit after its title:\n{flat}"
        );
        for recipe in flat.lines().filter(|line| line.starts_with("read ")) {
            stdout_of(&run(
                config.path(),
                &recipe_command(recipe)
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ));
        }
    }

    for (layout, records_of) in [
        (
            &[][..],
            conversation_records as fn(&str) -> Vec<SessionRecord<'_>>,
        ),
        (&["--flat"][..], title_records),
    ] {
        let mut command = vec![
            "agent",
            "search",
            "--lexical",
            "zebracorn",
            "--tool-results",
        ];
        command.extend_from_slice(layout);
        let with_tool_results = stdout_of(&run(config.path(), &command));
        let records = records_of(&with_tool_results);
        assert!(
            record_of(&records, SUMMARY_MATCH_SESSION, &with_tool_results)
                .next
                .contains(" tool-results=true "),
            "--tool-results sets tool-results=true in the recipe of a session listed without \
             hits:\n{with_tool_results}"
        );
    }
}

#[test]
fn search_lists_session_matched_in_cjk_title() {
    let config = tempfile::tempdir().expect("config");
    write_session_recorded_in(
        config.path(),
        "/tmp/agent-phase3-tests",
        TITLE_MATCH_SESSION,
        "please check the lexer",
        &[serde_json::json!({
            "type": "custom-title",
            "customTitle": "数据迁移计划",
            "sessionId": TITLE_MATCH_SESSION,
        })],
    );
    assert_eq!(
        list_order(config.path(), "计划"),
        [TITLE_MATCH_SESSION],
        "the list ranks the session for a term inside its title"
    );

    let output = stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "计划"],
    ));
    let records = conversation_records(&output);

    assert_eq!(
        records.len(),
        1,
        "agent search lists the one session:\n{output}"
    );
    assert_shows(records[0].record, " hits=0 total=0 matched-in=title : ");
}

#[test]
fn top_one_lists_session_matched_in_summary_when_it_ranks_first() {
    let config = tempfile::tempdir().expect("config");
    write_session_recorded_in(
        config.path(),
        "/tmp/agent-phase3-tests",
        SUMMARY_MATCH_SESSION,
        "please check the parser build",
        &[serde_json::json!({"type": "summary", "summary": "Zebracorn migration plan"})],
    );
    write_session_recorded_in(
        config.path(),
        "/tmp/agent-phase3-tests",
        MESSAGE_AND_TITLE_MATCH_SESSION,
        "the zebracorn importer fails",
        &[],
    );
    assert_eq!(
        list_order(config.path(), "zebracorn")
            .first()
            .map(String::as_str),
        Some(SUMMARY_MATCH_SESSION),
        "the summary ranks the session first"
    );

    let output = stdout_of(&run(
        config.path(),
        &["agent", "search", "--lexical", "zebracorn", "--top", "1"],
    ));
    let records = conversation_records(&output);

    assert_eq!(
        records
            .iter()
            .map(|listed| listed.uuid.as_str())
            .collect::<Vec<_>>(),
        [SUMMARY_MATCH_SESSION],
        "--top 1 lists the first-ranked session alone:\n{output}"
    );
    assert_shows(records[0].record, " hits=0 total=0 matched-in=summary : ");

    let flat = stdout_of(&run(
        config.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "zebracorn",
            "--top",
            "1",
            "--flat",
        ],
    ));
    let titles = title_records(&flat);
    assert_eq!(
        titles
            .iter()
            .map(|listed| listed.uuid.as_str())
            .collect::<Vec<_>>(),
        [SUMMARY_MATCH_SESSION],
        "--flat --top 1 lists the first-ranked session alone:\n{flat}"
    );
    assert_shows(titles[0].record, " matched-in=summary : ");
    assert_hides(&flat, "\nhit ");
}

#[test]
fn quoted_text_across_records_of_split_reply_doesnt_match() {
    let config = tempfile::tempdir().expect("config");
    let transcript = project(config.path()).join("12345678-1234-4234-9234-123456789abd.jsonl");
    let date = today();
    let record = |kind: &str, second: u32, message: serde_json::Value| {
        serde_json::json!({
            "type": kind,
            "timestamp": format!("{date}T00:00:{second:02}Z"),
            "cwd": "/tmp/agent-phase3-tests",
            "message": message,
        })
        .to_string()
    };
    let reply = |id: &str, text: &str| {
        serde_json::json!({
            "id": id,
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
        })
    };
    let records = [
        record(
            "user",
            0,
            serde_json::json!({"role": "user", "content": "question"}),
        ),
        record("assistant", 1, reply("msg_1", "first half")),
        record("assistant", 2, reply("msg_2", "other reply")),
        record("assistant", 3, reply("msg_1", "second half")),
    ];
    std::fs::write(&transcript, records.join("\n") + "\n").expect("write transcript");
    set_modified(&transcript, &date);

    let across = stdout_of(&run(config.path(), &["agent", "search", "\"half second\""]));
    let within = stdout_of(&run(config.path(), &["agent", "search", "\"first half\""]));

    assert_hides(&across, "hit project=");
    assert_shows(&within, "hit project=");
}

#[test]
fn lexical_and_exact_search_omit_similarity_and_word_match() {
    let config = tempfile::tempdir().expect("config");
    write_transcript(
        &project(config.path()).join("12345678-1234-4234-9234-123456789abc.jsonl"),
        "cache warming",
    );
    for mode in ["lexical", "exact"] {
        let output = run(
            config.path(),
            &["agent", "search", "--mode", mode, "cache warming"],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("hit project="));
        for atom in [" similarity=", " word-match="] {
            assert!(!text.contains(atom), "{text}");
        }
    }
}

/// The command's `perf` records on stderr, after checking it succeeded.
#[track_caller]
fn perf_records_of(output: &Output) -> String {
    stdout_of(output);
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("perf "))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// `records` holds each of `stages` in order, then each agent's discovery,
/// cache and refresh, then `transcripts` transcript records, a search's
/// reads and retrieval, peak memory, and the total last.
#[track_caller]
fn assert_perf_records_in_order(
    records: &str,
    stages: &[&str],
    transcripts: usize,
    search_reads: bool,
) {
    let names = records
        .lines()
        .map(|line| line.split(' ').nth(1).unwrap_or_default())
        .collect::<Vec<_>>();
    let agents = names.iter().filter(|name| **name == "discovery").count();
    assert!(agents > 0, "some agent's discovery is recorded: {records}");
    let mut expected = stages
        .iter()
        .map(|stage| format!("stage={stage}"))
        .collect::<Vec<_>>();
    let refresh_rounds = stages.iter().filter(|stage| **stage == "refresh").count();
    expected.extend(std::iter::repeat_n(
        "refresh-round".to_owned(),
        refresh_rounds,
    ));
    for _ in 0..agents {
        expected.extend(["discovery", "cache", "refresh"].map(str::to_owned));
    }
    expected.extend(std::iter::repeat_n("transcript".to_owned(), transcripts));
    if search_reads {
        expected.extend(["reads", "retrieval"].map(str::to_owned));
    }
    expected.extend(["memory", "total"].map(str::to_owned));
    assert_eq!(names, expected, "the perf records come in order: {records}");
}

/// The Claude Code record of `kind` (`discovery`, `cache` or `refresh`).
#[track_caller]
fn claude_record<'a>(records: &'a str, kind: &str) -> &'a str {
    let prefix = format!("perf {kind} source=claude ");
    records
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} record in:\n{records}"))
}

#[test]
fn every_agent_command_prints_its_perf_records_in_order() {
    let config = tempfile::tempdir().expect("config");
    let transcript = project(config.path()).join("12345678-1234-4234-9234-123456789abc.jsonl");
    write_transcript(&transcript, "perf stats needle");
    let transcript_bytes = std::fs::metadata(&transcript)
        .expect("the transcript's size")
        .len();

    let cold = perf_records_of(&run(config.path(), &["agent", "sessions", "--perf-stats"]));
    assert_perf_records_in_order(
        &cold,
        &["load", "discovery", "skipped-transcripts", "render"],
        0,
        false,
    );
    assert_shows(claude_record(&cold, "discovery"), " roots=1 sessions=1 ");
    assert_shows(
        claude_record(&cold, "refresh"),
        &format!(" parsed=1 bytes={transcript_bytes} "),
    );

    let search = run(
        config.path(),
        &[
            "agent",
            "search",
            "--lexical",
            "perf stats needle",
            "--perf-stats",
        ],
    );
    let reference = first_ref(&stdout_of(&search));
    let warm = perf_records_of(&search);
    assert_perf_records_in_order(
        &warm,
        &[
            "load",
            "discovery",
            "skipped-transcripts",
            "ranking",
            "transcript-search",
            "render",
        ],
        0,
        true,
    );
    assert_shows(claude_record(&warm, "cache"), " reads=1 ");
    assert_shows(claude_record(&warm, "cache"), " sessions=1");
    assert_shows(claude_record(&warm, "refresh"), " parsed=0 bytes=0 ");

    let transcript_record = format!(" bytes={transcript_bytes} messages=2\n");
    let reference = reference.as_str();
    for (args, stages) in [
        (
            vec!["agent", "within", reference, "needle", "--lexical"],
            &["keys", "transcript", "search", "render"][..],
        ),
        (
            vec!["agent", "read", reference],
            &["keys", "transcript", "render"][..],
        ),
        (
            vec!["agent", "outline", reference],
            &["keys", "transcript", "render"][..],
        ),
    ] {
        let records = perf_records_of(&run(
            config.path(),
            &[&args[..], &["--perf-stats"]].concat(),
        ));
        assert_perf_records_in_order(&records, stages, 1, false);
        assert_shows(&records, &transcript_record);
    }

    set_modified(&transcript, "2026-01-02");
    let older_copy = perf_records_of(&run(
        config.path(),
        &["agent", "read", reference, "--perf-stats"],
    ));
    assert_perf_records_in_order(
        &older_copy,
        &["keys", "refresh", "transcript", "render"],
        1,
        false,
    );
    assert_shows(&older_copy, "perf refresh-round sessions=1\n");
}
