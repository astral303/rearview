//! The report of a finished background task. Claude Code records it as a user
//! message wrapping a `<task-notification>`: an agent's report with its usage
//! figures, or a background command's one-line summary.
//!
//! The Claude reader writes IDE diagnostics as a report in an
//! `<ide-diagnostics>` wrapper; the viewer, export, search and the agent CLI
//! show it as they show a task report, under its own label.

use crate::log_entry::{ContentBlock, UserContent};

/// The ledger label on a task report, for an agent and a background command
/// alike: the summary names which kind it is.
pub const TASK_LABEL: &str = "Task";

/// The ledger label on IDE and language-server diagnostics. `Diagnostics` is
/// wider than the label column.
pub const DIAGNOSTICS_LABEL: &str = "Issues";

/// The row a report renders as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportKind {
    /// A background task's or a sub-agent's report.
    Task,
    /// IDE and language-server diagnostics.
    Diagnostics,
}

impl ReportKind {
    pub fn label(self) -> &'static str {
        match self {
            ReportKind::Task => TASK_LABEL,
            ReportKind::Diagnostics => DIAGNOSTICS_LABEL,
        }
    }

    fn open_tag(self) -> &'static str {
        match self {
            ReportKind::Task => "<task-notification>",
            ReportKind::Diagnostics => "<ide-diagnostics>",
        }
    }

    fn close_tag(self) -> &'static str {
        match self {
            ReportKind::Task => "</task-notification>",
            ReportKind::Diagnostics => "</ide-diagnostics>",
        }
    }
}

/// The opening of the `<result>` Claude Code writes in place of the report
/// when the sub-agent handed its report back as a message. Drop this result:
/// the report shows from that message.
const REPORT_DELIVERED_AS_MESSAGE: &str =
    "This agent's report was delivered to you as a message from";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskReport {
    pub kind: ReportKind,
    /// The `<summary>`, unescaped: `Agent "…" finished`, `Background command
    /// "…" completed (exit code 0)`.
    pub summary: String,
    /// The `<usage>` figures, which an agent's report carries and a
    /// background command's does not.
    pub usage: Option<TaskUsage>,
    /// The `<result>`: the agent's report as Markdown.
    pub body: Option<String>,
    /// The report's sender, when the record names it.
    pub sender: ReportSender,
}

/// The agent or command a report names as its sender.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportSender {
    /// The `<task-id>`: the id of the agent or command that reported. A Codex
    /// sub-agent's report names its agent path.
    pub task_id: Option<String>,
    /// The `<tool-use-id>`: the call that launched it.
    pub launch_call: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskUsage {
    pub tokens: u64,
    pub tool_calls: u64,
    pub duration_ms: u64,
}

impl TaskReport {
    /// A sub-agent's report handed back to the agent that launched it.
    /// `agent` names the sub-agent as its launch row does: a Claude `Agent`
    /// call's description, a Codex task name.
    pub(crate) fn handed_back(agent: Option<&str>, report: &str) -> Self {
        let summary = match agent {
            Some(agent) => format!("Agent \"{agent}\" handed back its report"),
            None => "Agent handed back its report".to_owned(),
        };
        let report = report.trim();
        Self {
            kind: ReportKind::Task,
            summary,
            usage: None,
            body: (!report.is_empty()).then(|| report.to_owned()),
            sender: ReportSender::default(),
        }
    }

    pub(crate) fn sent_by(self, sender: ReportSender) -> Self {
        Self { sender, ..self }
    }

    /// The report as a `<task-notification>`, or as `<ide-diagnostics>`: the
    /// text every reader turns back into this report with
    /// [`parse_task_report`].
    pub(crate) fn notification_text(&self) -> String {
        let mut text = format!("{}\n", self.kind.open_tag());
        if let Some(task_id) = &self.sender.task_id {
            text.push_str(&format!("<task-id>{task_id}</task-id>\n"));
        }
        if let Some(launch_call) = &self.sender.launch_call {
            text.push_str(&format!("<tool-use-id>{launch_call}</tool-use-id>\n"));
        }
        text.push_str(&format!(
            "<summary>{}</summary>\n",
            escape_markup(&self.summary)
        ));
        if let Some(body) = &self.body {
            text.push_str(&format!("<result>{}</result>\n", escape_markup(body)));
        }
        if let Some(usage) = &self.usage {
            text.push_str(&format!(
                "<usage><subagent_tokens>{}</subagent_tokens><tool_uses>{}</tool_uses><duration_ms>{}</duration_ms></usage>\n",
                usage.tokens, usage.tool_calls, usage.duration_ms
            ));
        }
        text.push_str(self.kind.close_tag());
        text
    }

    /// The summary, the usage line, then the body: the text `--render`,
    /// export and a sub-agent's dimmed report print.
    pub fn display_text(&self) -> String {
        let mut text = self.summary.clone();
        if let Some(usage) = &self.usage {
            text.push('\n');
            text.push_str(&usage.line());
        }
        if let Some(body) = &self.body {
            text.push_str("\n\n");
            text.push_str(body);
        }
        text
    }

    /// The summary and the body, without the usage line: the text search
    /// indexes and the agent CLI reads.
    pub fn search_text(&self) -> String {
        match &self.body {
            Some(body) => format!("{}\n\n{body}", self.summary),
            None => self.summary.clone(),
        }
    }
}

impl TaskUsage {
    /// `107k tokens · 32 tool calls · 3m 5s`, in the units the session
    /// header uses.
    pub fn line(&self) -> String {
        let tool_calls = match self.tool_calls {
            1 => "1 tool call".to_owned(),
            count => format!("{count} tool calls"),
        };
        format!(
            "{} tokens · {tool_calls} · {}",
            crate::tui::format_tokens(self.tokens),
            format_largest_unit_and_next(self.duration_ms)
        )
    }
}

/// `1h 4m`, `3m 5s`, `2m 0s` or `12s`: the largest unit that is not zero
/// and the unit after it, in whole seconds.
fn format_largest_unit_and_next(duration_ms: u64) -> String {
    let seconds = duration_ms / 1_000;
    let (hours, minutes, seconds) = (seconds / 3_600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// The task report of a user message, from the first text block that holds
/// one.
pub fn user_task_report(content: &UserContent) -> Option<TaskReport> {
    match content {
        UserContent::String(text) => parse_task_report(text),
        UserContent::Blocks(blocks) => blocks_task_report(blocks),
    }
}

/// The task report of a message's content blocks, from the first text block
/// that holds one.
pub fn blocks_task_report(blocks: &[ContentBlock]) -> Option<TaskReport> {
    blocks.iter().find_map(|block| match block {
        ContentBlock::Text { text } => parse_task_report(text),
        _ => None,
    })
}

/// The report a `<task-notification>` or an `<ide-diagnostics>` wraps, or
/// `None` when `text` does not open with one or names no summary. A field
/// whose closing tag is missing, as in a transcript written mid-line, is
/// treated as absent; every field other than the sender's ids, the summary,
/// the result and the usage is ignored. A result that only points at the
/// hand-back message holding the report is dropped. The summary and the
/// result are unescaped.
pub fn parse_task_report(text: &str) -> Option<TaskReport> {
    let text = text.trim();
    let (kind, fields) = [ReportKind::Task, ReportKind::Diagnostics]
        .into_iter()
        .find_map(|kind| Some((kind, text.strip_prefix(kind.open_tag())?)))?;
    let summary = unescape_markup(tagged_text(fields, "summary")?.trim());
    let body = result_text(fields)
        .map(str::trim)
        .filter(|body| !body.is_empty() && !body.starts_with(REPORT_DELIVERED_AS_MESSAGE))
        .map(unescape_markup);
    let usage = tagged_text(fields, "usage").and_then(|usage| {
        Some(TaskUsage {
            tokens: tagged_number(usage, "subagent_tokens")?,
            tool_calls: tagged_number(usage, "tool_uses")?,
            duration_ms: tagged_number(usage, "duration_ms")?,
        })
    });
    // The sender's ids precede the summary; a result may quote their tags.
    let head = fields.split("<summary>").next().unwrap_or_default();
    let field = |tag| tagged_text(head, tag).map(|text| text.trim().to_owned());
    Some(TaskReport {
        kind,
        summary,
        usage,
        body,
        sender: ReportSender {
            task_id: field("task-id"),
            launch_call: field("tool-use-id"),
        },
    })
}

/// The text between `<tag>` and the first `</tag>` after it.
fn tagged_text<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (rest, close) = after_open_tag(text, tag)?;
    Some(&rest[..rest.find(&close)?])
}

/// The text between `<result>` and the last `</result>`: a body may quote
/// its own closing tag, and nothing follows the result but the usage and the
/// notification's end.
fn result_text(text: &str) -> Option<&str> {
    let (rest, close) = after_open_tag(text, "result")?;
    Some(&rest[..rest.rfind(&close)?])
}

fn after_open_tag<'a>(text: &'a str, tag: &str) -> Option<(&'a str, String)> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    Some((&text[start..], format!("</{tag}>")))
}

fn tagged_number(text: &str, tag: &str) -> Option<u64> {
    tagged_text(text, tag)?.trim().parse().ok()
}

/// `text` with `&`, `<` and `>` written as Claude Code writes them in a
/// notification's summary and result. It leaves quotes as written.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The reverse of [`escape_markup`]. `&amp;` is replaced last, so `&amp;lt;`
/// reads as `&lt;`; any other entity stays as written.
fn unescape_markup(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Notifications for the tests of every surface a task report reaches.
/// `AGENT_REPORT` and `BACKGROUND_COMMAND` are trimmed from real transcripts.
#[cfg(test)]
pub(crate) mod test_support {
    /// An agent's report: eight lines, so the truncated body omits its end.
    pub(crate) const AGENT_REPORT: &str = "<task-notification>\n<task-id>adf46fa9b7c515f5b</task-id>\n<tool-use-id>toolu_01K7Pa6D8S5xq2t3NKwsRX9q</tool-use-id>\n<output-file>C:\\Temp\\tasks\\adf46fa9b7c515f5b.output</output-file>\n<status>completed</status>\n<summary>Agent \"Verify session-action claims\" finished</summary>\n<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>\n<result>Verified against source. Verdicts:\n\n1. **VERIFIED** — Resume passes the recorded cwd as `current_dir`.\n2. **VERIFIED** — The list opens in lexical search.\n3. **PARTLY** — `t` cycles the three tool modes.\n4. **REFUTED** — Nothing reads the output file.\n\nNothing else to report.</result>\n<usage><subagent_tokens>107559</subagent_tokens><tool_uses>32</tool_uses><duration_ms>185278</duration_ms></usage>\n</task-notification>";

    pub(crate) const AGENT_SUMMARY: &str = "Agent \"Verify session-action claims\" finished";
    pub(crate) const AGENT_USAGE_LINE: &str = "107k tokens · 32 tool calls · 3m 5s";
    /// The body's last line, past the truncated body's four.
    pub(crate) const AGENT_REPORT_LAST_LINE: &str = "Nothing else to report.";

    pub(crate) const BACKGROUND_COMMAND: &str = "<task-notification>\n<task-id>bi4ksxex0</task-id>\n<tool-use-id>toolu_016sRjyKoA2xzXyQquth9v1K</tool-use-id>\n<output-file>C:\\Temp\\tasks\\bi4ksxex0.output</output-file>\n<status>completed</status>\n<summary>Background command \"Run full check suite\" completed (exit code 0)</summary>\n</task-notification>";

    pub(crate) const BACKGROUND_COMMAND_SUMMARY: &str =
        "Background command \"Run full check suite\" completed (exit code 0)";

    /// An agent's report with `&`, `<` and `>` in its summary and result,
    /// escaped as Claude Code writes them.
    pub(crate) const ESCAPED_AGENT_REPORT: &str = "<task-notification>\n<task-id>a5555555555555555</task-id>\n<status>completed</status>\n<summary>Agent \"Trace Result&lt;()&gt; &amp; keymaps\" finished</summary>\n<result>`let keymaps = config::resolve_keymaps(&amp;user_config)?;` in `main() -&gt; anyhow::Result&lt;()&gt;`</result>\n</task-notification>";

    pub(crate) const UNESCAPED_AGENT_SUMMARY: &str =
        "Agent \"Trace Result<()> & keymaps\" finished";
    pub(crate) const UNESCAPED_AGENT_BODY: &str =
        "`let keymaps = config::resolve_keymaps(&user_config)?;` in `main() -> anyhow::Result<()>`";
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn agent_usage() -> TaskUsage {
        TaskUsage {
            tokens: 107_559,
            tool_calls: 32,
            duration_ms: 185_278,
        }
    }

    #[test]
    fn agent_report_yields_its_summary_usage_and_body() {
        let report = parse_task_report(AGENT_REPORT).unwrap();

        assert_eq!(report.summary, AGENT_SUMMARY);
        assert_eq!(report.usage, Some(agent_usage()));
        let body = report.body.as_deref().unwrap();
        assert!(body.starts_with("Verified against source. Verdicts:\n\n1. **VERIFIED**"));
        assert!(body.ends_with(AGENT_REPORT_LAST_LINE));
    }

    #[test]
    fn background_command_yields_its_summary_alone() {
        let report = parse_task_report(BACKGROUND_COMMAND).unwrap();

        assert_eq!(
            report,
            TaskReport {
                kind: ReportKind::Task,
                summary: BACKGROUND_COMMAND_SUMMARY.to_owned(),
                usage: None,
                body: None,
                sender: ReportSender {
                    task_id: Some("bi4ksxex0".to_owned()),
                    launch_call: Some("toolu_016sRjyKoA2xzXyQquth9v1K".to_owned()),
                },
            }
        );
    }

    /// The corpus holds notifications without a tool-use id, without a note,
    /// without usage figures, and with a worktree; each reads the same, less
    /// the launching call a notification without a tool-use id does not name.
    #[test]
    fn every_field_combination_corpus_holds_reads_same_fields() {
        let without_tool_use_id = AGENT_REPORT.replace(
            "<tool-use-id>toolu_01K7Pa6D8S5xq2t3NKwsRX9q</tool-use-id>\n",
            "",
        );
        let without_note = AGENT_REPORT.replace(
            "<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>\n",
            "",
        );
        let with_worktree = AGENT_REPORT.replace(
            "</usage>\n",
            "</usage>\n<worktree>C:\\work\\lane-1</worktree>\n",
        );
        let expected = parse_task_report(AGENT_REPORT).unwrap();
        for text in [without_note, with_worktree] {
            assert_eq!(parse_task_report(&text).unwrap(), expected, "{text}");
        }
        let mut without_launch_call = expected.clone();
        without_launch_call.sender.launch_call = None;
        assert_eq!(
            parse_task_report(&without_tool_use_id).unwrap(),
            without_launch_call
        );

        let without_usage = AGENT_REPORT.replace(
            "<usage><subagent_tokens>107559</subagent_tokens><tool_uses>32</tool_uses><duration_ms>185278</duration_ms></usage>\n",
            "",
        );
        let report = parse_task_report(&without_usage).unwrap();
        assert_eq!(report.usage, None);
        assert_eq!(report.body, expected.body);
    }

    #[test]
    fn notification_ending_before_its_closing_tags_yields_fields_that_closed() {
        let ending_inside_usage = &AGENT_REPORT
            [..AGENT_REPORT.find("<usage>").unwrap() + "<usage><subagent_tokens>1075".len()];

        let report = parse_task_report(ending_inside_usage).unwrap();

        assert_eq!(report.summary, AGENT_SUMMARY);
        assert!(report.body.is_some());
        assert_eq!(report.usage, None);

        let ending_inside_result = &AGENT_REPORT[..AGENT_REPORT.find("Verdicts").unwrap()];
        let report = parse_task_report(ending_inside_result).unwrap();
        assert_eq!(report.body, None);
    }

    #[test]
    fn message_that_mentions_notification_is_not_report() {
        assert_eq!(
            parse_task_report("Why does rearview print <task-notification> under You?"),
            None
        );
        assert_eq!(
            parse_task_report("<task-notification>\n<task-id>x</task-id>\n</task-notification>"),
            None,
            "a notification without a summary has no row to render"
        );
    }

    /// The result runs to its last closing tag; the summary stops at its
    /// first, so a body quoting `</summary>` does not extend the summary.
    #[test]
    fn body_quoting_closing_tags_reads_whole_and_leaves_summary_intact() {
        let text = AGENT_REPORT.replace(
            "Verdicts:",
            "Verdicts (the notification closes the summary with `</summary>` and the body with `</result>`):",
        );

        let report = parse_task_report(&text).unwrap();

        assert_eq!(report.summary, AGENT_SUMMARY);
        let body = report.body.as_deref().unwrap();
        assert!(body.contains("`</summary>`"), "{body}");
        assert!(body.contains("`</result>`"), "{body}");
        assert!(body.ends_with(AGENT_REPORT_LAST_LINE), "{body}");
        assert_eq!(report.usage, Some(agent_usage()));
    }

    #[test]
    fn report_reads_back_from_its_notification_text() {
        let report = parse_task_report(AGENT_REPORT).unwrap();
        assert_eq!(parse_task_report(&report.notification_text()), Some(report));

        let handed_back = TaskReport::handed_back(Some("Check the CLI"), "\nThe CLI runs.\n");
        assert_eq!(
            handed_back.summary,
            "Agent \"Check the CLI\" handed back its report"
        );
        assert_eq!(handed_back.body.as_deref(), Some("The CLI runs."));
        assert_eq!(
            parse_task_report(&handed_back.notification_text()),
            Some(handed_back)
        );
        assert_eq!(
            TaskReport::handed_back(None, "The CLI runs.").summary,
            "Agent handed back its report"
        );
    }

    #[test]
    fn handed_back_reports_sender_reads_back_from_its_notification_text() {
        let report =
            TaskReport::handed_back(Some("scout"), "The CLI runs.").sent_by(ReportSender {
                task_id: Some("/root/scout".to_owned()),
                launch_call: Some("call_spawn".to_owned()),
            });

        assert_eq!(parse_task_report(&report.notification_text()), Some(report));
    }

    #[test]
    fn ide_diagnostics_read_back_from_their_text_as_diagnostics() {
        let report = TaskReport {
            kind: ReportKind::Diagnostics,
            summary: "Found 1 new diagnostic issue in 1 file".to_owned(),
            usage: None,
            body: Some("src/main.rs:\n[Line 3:5] unused variable `x`".to_owned()),
            sender: ReportSender::default(),
        };

        assert_eq!(parse_task_report(&report.notification_text()), Some(report));
    }

    #[test]
    fn result_pointing_at_handback_message_is_dropped() {
        let result_start = AGENT_REPORT.find("<result>").unwrap();
        let result_end = AGENT_REPORT.find("</result>").unwrap() + "</result>".len();
        let text = format!(
            "{}<result>This agent's report was delivered to you as a message from \"a4444444444444444\" (its SubagentHandback call). Read it there; it is not repeated here.\n</result>{}",
            &AGENT_REPORT[..result_start],
            &AGENT_REPORT[result_end..]
        );

        let report = parse_task_report(&text).unwrap();

        assert_eq!(report.summary, AGENT_SUMMARY);
        assert_eq!(report.usage, Some(agent_usage()));
        assert_eq!(report.body, None);
    }

    #[test]
    fn usage_line_uses_header_units() {
        assert_eq!(agent_usage().line(), "107k tokens · 32 tool calls · 3m 5s");
        assert_eq!(
            TaskUsage {
                tokens: 950,
                tool_calls: 1,
                duration_ms: 12_400
            }
            .line(),
            "950 tokens · 1 tool call · 12s"
        );
        assert_eq!(format_largest_unit_and_next(3_840_000), "1h 4m");
        assert_eq!(format_largest_unit_and_next(0), "0s");
    }

    #[test]
    fn display_text_carries_usage_line_and_search_text_does_not() {
        let report = parse_task_report(AGENT_REPORT).unwrap();

        let display = report.display_text();
        assert!(
            display.starts_with(&format!("{AGENT_SUMMARY}\n{AGENT_USAGE_LINE}\n\nVerified")),
            "{display}"
        );
        assert_eq!(
            report.search_text(),
            format!("{}\n\n{}", report.summary, report.body.as_deref().unwrap())
        );
        let command = parse_task_report(BACKGROUND_COMMAND).unwrap();
        assert_eq!(command.display_text(), command.summary);
        assert_eq!(command.search_text(), command.summary);
    }

    #[test]
    fn escaped_summary_and_result_show_and_match_unescaped_characters() {
        let report = parse_task_report(ESCAPED_AGENT_REPORT).unwrap();

        let unescaped_text = format!("{UNESCAPED_AGENT_SUMMARY}\n\n{UNESCAPED_AGENT_BODY}");
        assert_eq!(report.display_text(), unescaped_text);
        assert_eq!(report.search_text(), unescaped_text);
    }

    #[test]
    fn notification_text_escapes_summary_and_result_as_claude_code_writes_them() {
        let report = parse_task_report(ESCAPED_AGENT_REPORT).unwrap();

        let text = report.notification_text();

        let escaped_lines = ESCAPED_AGENT_REPORT
            .lines()
            .filter(|line| line.starts_with("<summary>") || line.starts_with("<result>"));
        for escaped_line in escaped_lines {
            assert!(
                text.contains(escaped_line),
                "the notification text contains {escaped_line}: {text}"
            );
        }
    }

    #[test]
    fn doubly_escaped_entity_unescapes_one_level() {
        let text = BACKGROUND_COMMAND.replace(
            "\"Run full check suite\"",
            "\"Print &amp;lt;, &amp;gt; and &amp;amp;\"",
        );

        assert_eq!(
            parse_task_report(&text).unwrap().summary,
            "Background command \"Print &lt;, &gt; and &amp;\" completed (exit code 0)"
        );
    }

    /// Claude Code doesn't escape quotes; other entities are text the agent
    /// wrote.
    #[test]
    fn quotes_and_other_entities_read_as_written() {
        let as_written = "\"Done\", it's `&quot;` and `&#39;` here";
        let text = AGENT_REPORT.replace("Nothing else to report.", as_written);

        let body = parse_task_report(&text).unwrap().body.unwrap();

        assert!(
            body.ends_with(as_written),
            "the body ends as written: {body}"
        );
    }

    #[test]
    fn report_with_markup_characters_reads_back_from_its_notification_text() {
        let report = TaskReport::handed_back(
            Some("Trace Result<()>"),
            "`&lt;` prints `<`, and `a && b -> c` stays.",
        );

        assert_eq!(parse_task_report(&report.notification_text()), Some(report));
    }

    #[test]
    fn report_of_agent_named_with_result_tag_reads_back_from_its_notification_text() {
        let report = TaskReport::handed_back(Some("Check <result> tags"), "The tags close.");

        assert_eq!(parse_task_report(&report.notification_text()), Some(report));
    }

    #[test]
    fn user_message_holds_report_in_either_content_shape() {
        let as_string = UserContent::String(BACKGROUND_COMMAND.to_owned());
        let as_blocks = UserContent::Blocks(vec![ContentBlock::Text {
            text: BACKGROUND_COMMAND.to_owned(),
        }]);
        let plain = UserContent::String("hello".to_owned());

        assert!(user_task_report(&as_string).is_some());
        assert!(user_task_report(&as_blocks).is_some());
        assert!(user_task_report(&plain).is_none());
    }
}
