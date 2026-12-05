mod common;

use std::path::Path;

#[test]
fn debug_search_reports_each_stage_and_evidence_row_count() {
    let config = tempfile::tempdir().expect("config");
    let home = tempfile::tempdir().expect("home");
    let project = config.path().join("projects").join("-tmp-debug-search");
    std::fs::create_dir_all(&project).expect("create project");
    // Each result gets the line containing the needle, whether or not its
    // preview, the last three messages, shows the needle.
    write_session(&project, "first", "needle question", "answer");
    write_session(&project, "second", "needle question", "answer");
    write_session(&project, "visible", "question", "needle answer");

    let output = common::isolated_rearview(config.path())
        .env("CLAUDE_CONFIG_DIR", config.path())
        // With the home directory here, the user's config.toml is not read.
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .args(["--debug-search", "needle"])
        .output()
        .expect("run rearview");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the search succeeds: {stderr}");
    let records = stderr
        .lines()
        .filter(|line| line.starts_with("perf "))
        .map(mask_milliseconds)
        .collect::<Vec<_>>();
    assert_eq!(
        records,
        [
            "perf stage=search-data ms=<n>",
            "perf stage=search ms=<n>",
            "perf stage=evidence ms=<n>",
            "perf stage=lines-after-results ms=<n>",
            "perf stage=first-result-counts ms=<n>",
            "perf evidence rows=3",
            "perf total ms=<n>",
        ],
        "one record per stage in the order they ran, then the three results with a \
         line, then the total:\n{stderr}"
    );
}

#[test]
fn debug_search_prints_body_score_of_each_origin_with_count() {
    let config = tempfile::tempdir().expect("config");
    let home = tempfile::tempdir().expect("home");
    let project = config.path().join("projects").join("-tmp-debug-search");
    std::fs::create_dir_all(&project).expect("create project");
    let at = |second: u32| format!("2026-07-20T00:00:{second:02}Z");
    let assistant = |second: u32, block: serde_json::Value| {
        serde_json::json!({"type": "assistant", "timestamp": at(second), "cwd": "/tmp/debug-search",
            "message": {"role": "assistant", "content": [block]}})
    };
    let result = |second: u32, id: &str, content: &str| {
        serde_json::json!({"type": "user", "timestamp": at(second), "cwd": "/tmp/debug-search",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": content}]}})
    };
    let records = [
        serde_json::json!({"type": "user", "timestamp": at(0), "cwd": "/tmp/debug-search",
            "message": {"role": "user", "content": "update the notes"}}),
        assistant(
            1,
            serde_json::json!({"type": "tool_use", "id": "toolu_edit", "name": "Edit",
                "input": {"file_path": "notes.md", "old_string": "pass",
                    "new_string": "quillwort marsh"}}),
        ),
        result(2, "toolu_edit", "The file notes.md has been updated."),
        assistant(
            3,
            serde_json::json!({"type": "tool_use", "id": "toolu_read", "name": "Read",
                "input": {"file_path": "notes.md"}}),
        ),
        result(4, "toolu_read", "a quillwort note"),
    ];
    let transcript = records
        .iter()
        .map(|record| format!("{record}\n"))
        .collect::<String>();
    std::fs::write(project.join("edited.jsonl"), transcript).expect("write transcript");

    let output = common::isolated_rearview(config.path())
        .env("CLAUDE_CONFIG_DIR", config.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .args(["--debug-search", "quillwort marsh"])
        .output()
        .expect("run rearview");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the search succeeds: {stderr}");
    let fields = stderr
        .lines()
        .skip_while(|line| !line.starts_with("# 1 "))
        .skip(1)
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(
        fields,
        [
            "     body: tf=5.89 adj=8.00 line=13.55",
            "       wrote (w=4.0): tf=5.55 adj=8.00 line=13.55",
            "         \"quillwort\" tf=1 ln=0.69",
            "         \"marsh\" tf=1 ln=0.69",
            "       read (w=0.5): tf=0.35 adj=0.00",
            "         \"quillwort\" tf=1 ln=0.69",
        ],
        "the body's total, then the edit's origin with the line bonus and the read's, each \
         with its terms; the origins without a count don't print:\n{stderr}"
    );
}

#[test]
fn debug_search_with_agent_ranks_that_agents_sessions_alone_in_unfiltered_order() {
    let config = tempfile::tempdir().expect("config");
    let home = tempfile::tempdir().expect("home");
    let pi_sessions = tempfile::tempdir().expect("Pi sessions");
    let project = config.path().join("projects").join("-tmp-debug-search");
    std::fs::create_dir_all(&project).expect("create project");
    write_session(&project, "first", "needle question", "answer");
    write_session(&project, "second", "question", "needle answer");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/v3-branched.jsonl"),
        pi_sessions.path().join("pi.jsonl"),
    )
    .expect("copy the Pi fixture");
    let ranked_sessions = |agent: &[&str]| {
        let output = common::isolated_rearview(config.path())
            .env("CLAUDE_CONFIG_DIR", config.path())
            .env("PI_CODING_AGENT_SESSION_DIR", pi_sessions.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .args(["--debug-search", "question"])
            .args(agent)
            .output()
            .expect("run rearview");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "the search succeeds: {stderr}");
        stderr
            .lines()
            .filter(|line| line.starts_with('#'))
            .map(|line| {
                line.split(" | ")
                    .nth(2)
                    .expect("a result names its session")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };

    let unfiltered = ranked_sessions(&[]);
    let claude = ranked_sessions(&["--agent", "claude"]);
    let pi = ranked_sessions(&["--agent", "pi"]);

    assert_eq!(
        unfiltered.len(),
        3,
        "both agents' sessions match: {unfiltered:?}"
    );
    let unfiltered_without_pi = unfiltered
        .iter()
        .filter(|session| *session != "pi")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        claude, unfiltered_without_pi,
        "`--agent claude` ranks the Claude sessions alone, in the unfiltered order"
    );
    assert_eq!(pi, ["pi"], "`--agent pi` ranks the Pi session alone");
}

/// `record` with a whole number of milliseconds after `ms=` replaced by
/// `<n>`. Any other value after `ms=` stays, so the comparison shows it.
fn mask_milliseconds(record: &str) -> String {
    match record.split_once(" ms=") {
        Some((head, milliseconds)) if milliseconds.parse::<u128>().is_ok() => {
            format!("{head} ms=<n>")
        }
        _ => record.to_string(),
    }
}

/// A session of two exchanges: `opening` asked first, `last_answer` replied
/// last.
fn write_session(project: &Path, name: &str, opening: &str, last_answer: &str) {
    let user = |second: u32, text: &str| {
        serde_json::json!({
            "type": "user",
            "timestamp": format!("2026-07-20T00:00:{second:02}Z"),
            "cwd": "/tmp/debug-search",
            "message": {"role": "user", "content": text}
        })
    };
    let assistant = |second: u32, text: &str| {
        serde_json::json!({
            "type": "assistant",
            "timestamp": format!("2026-07-20T00:00:{second:02}Z"),
            "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}
        })
    };
    let records = [
        user(0, opening),
        assistant(1, "answer"),
        user(2, "later question"),
        assistant(3, last_answer),
    ];
    let transcript = records
        .iter()
        .map(|record| format!("{record}\n"))
        .collect::<String>();
    std::fs::write(project.join(format!("{name}.jsonl")), transcript).expect("write transcript");
}
