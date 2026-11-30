use crate::cli::DebugLevel;
use crate::clock::Clock;
use crate::debug;
use crate::debug_log;
use crate::error::Result;
use crate::history::{DisplayEntries, MalformedLine};
use crate::pager;
use crate::tui::viewer::{
    ParsedConversation, RenderedLine, parse_unattributed_conversation_file, parsed_conversation,
    render_parsed_conversation,
};
use crate::tui::{ExportOptions, RenderOptions, ToolDisplayMode, plain_text};
use colored::{Colorize, CustomColor};
use crossterm::terminal;
use std::io::{self, Write};
use std::path::Path;

/// Configuration options for displaying conversations
#[derive(Debug, Clone, Default)]
pub struct DisplayOptions {
    /// Hide tool calls and results
    pub no_tools: bool,
    /// Show thinking/reasoning blocks
    pub show_thinking: bool,
    /// Debug level for error logging
    pub debug_level: Option<DebugLevel>,
    /// Use a pager for output (less/more)
    pub use_pager: bool,
    /// Disable colored output
    pub no_color: bool,
}

const NAME_WIDTH: usize = 9;
const SEPARATOR_WIDTH: usize = 3; // Display width of " │ "

/// The ledger's content width on this terminal: its width, defaulting to 80
/// when unavailable, less the name column and separator.
fn terminal_content_width() -> usize {
    let terminal_width = terminal::size().map(|(w, _)| w as usize).unwrap_or(80);
    terminal_width.saturating_sub(NAME_WIDTH + SEPARATOR_WIDTH)
}

pub(crate) enum DisplayFormat {
    Ledger { content_width: usize },
    Plain,
}

/// Print `session`, read from `file_path`, as the viewer's ledger.
pub fn display_conversation(
    file_path: &Path,
    session: DisplayEntries,
    options: &DisplayOptions,
    clock: &dyn Clock,
) -> Result<()> {
    let content_width = terminal_content_width();
    print_session(
        file_path,
        session,
        options,
        DisplayFormat::Ledger { content_width },
        clock,
    )
}

/// Print `session`, read from `file_path`, as the Plain export's text.
pub fn display_conversation_plain(
    file_path: &Path,
    session: DisplayEntries,
    options: &DisplayOptions,
    clock: &dyn Clock,
) -> Result<()> {
    print_session(file_path, session, options, DisplayFormat::Plain, clock)
}

fn print_session(
    file_path: &Path,
    session: DisplayEntries,
    options: &DisplayOptions,
    format: DisplayFormat,
    clock: &dyn Clock,
) -> Result<()> {
    report_malformed_lines(
        file_path,
        &session.malformed_lines,
        options.debug_level,
        clock,
    );
    let printed = Printout::of(session, options, format, clock);
    write_through_pager(options.use_pager, |writer| {
        printed.write(writer, options.no_color);
    });
    Ok(())
}

/// The terminal printout: the viewer's ledger rows, or the Plain export's text.
enum Printout {
    Ledger(Vec<RenderedLine>),
    Plain(String),
}

impl Printout {
    /// The printout of `session` in `format`, printed on `clock`'s local
    /// day.
    fn of(
        session: DisplayEntries,
        options: &DisplayOptions,
        format: DisplayFormat,
        clock: &dyn Clock,
    ) -> Self {
        match format {
            DisplayFormat::Ledger { content_width } => Self::Ledger(rendered_ledger_lines(
                &parsed_conversation(session),
                options,
                content_width,
                clock,
            )),
            DisplayFormat::Plain => Self::Plain(plain_text(
                session,
                ExportOptions {
                    show_tools: !options.no_tools,
                    show_thinking: options.show_thinking,
                },
            )),
        }
    }

    fn write(&self, writer: &mut dyn Write, no_color: bool) {
        match self {
            Self::Ledger(lines) => write_rendered_lines(lines, no_color, writer),
            Self::Plain(text) => {
                let _ = writer.write_all(text.as_bytes());
            }
        }
    }
}

/// The terminal printout of `session` in `format`, uncolored and without a
/// pager, printed on the test clock's day.
#[cfg(test)]
pub(crate) fn printout(
    session: DisplayEntries,
    options: &DisplayOptions,
    format: DisplayFormat,
) -> String {
    let mut printed = Vec::new();
    Printout::of(
        session,
        options,
        format,
        &crate::clock::TestClock::default(),
    )
    .write(&mut printed, true);
    String::from_utf8_lossy(&printed).into_owned()
}

/// Report each line of `file_path` that did not parse, on stderr and in the
/// debug log, when `--debug` is set.
fn report_malformed_lines(
    file_path: &Path,
    malformed_lines: &[MalformedLine],
    debug_level: Option<DebugLevel>,
    clock: &dyn Clock,
) {
    for line in malformed_lines {
        let Some(detail) = &line.detail else {
            continue;
        };
        debug::error(
            debug_level,
            &format!(
                "Failed to parse line {}: {}",
                line.line_number, detail.error_message
            ),
        );
        if debug_level.is_some() {
            let _ = debug_log::log_display_error(
                file_path,
                line.line_number,
                &detail.error_message,
                &detail.line_content,
                clock,
            );
        }
    }
}

/// The viewer's ledger rows for `conversation`, as `--render` and the
/// terminal printout print them on `clock`'s local day: tools whole or
/// summarised, and every task report and sub-agent reply whole, because
/// nothing here can expand one.
fn rendered_ledger_lines(
    conversation: &ParsedConversation,
    options: &DisplayOptions,
    content_width: usize,
    clock: &dyn Clock,
) -> Vec<RenderedLine> {
    let render_options = RenderOptions {
        tool_display: if options.no_tools {
            ToolDisplayMode::Hidden
        } else {
            ToolDisplayMode::Full
        },
        show_thinking: options.show_thinking,
        show_timing: false, // Non-TUI render doesn't support timing toggle
        content_width,
        revealed_blocks: Default::default(),
        expanded_tool_outputs: std::collections::BTreeSet::new(),
        can_expand: false,
        today: clock.today(),
        zone: clock.zone(),
    };
    render_parsed_conversation(conversation, &render_options).lines
}

/// Render a conversation in TUI ledger format to terminal (for debugging)
pub fn render_to_terminal(
    file_path: &Path,
    options: &DisplayOptions,
    clock: &dyn Clock,
    environment: &crate::history::provider::RootEnvironment,
) -> Result<()> {
    let rendered = RenderedFile(());
    let conversation = parse_unattributed_conversation_file(
        crate::history::ParsePermit::rendered_file(&rendered),
        file_path,
        environment,
    )?;
    let lines = rendered_ledger_lines(&conversation, options, terminal_content_width(), clock);
    write_through_pager(options.use_pager, |writer| {
        write_rendered_lines(&lines, options.no_color, writer);
    });
    Ok(())
}

/// The file `--render` names, for the printout to parse. Only
/// [`render_to_terminal`] makes one.
pub(crate) struct RenderedFile(());

/// Run `write` against a pager's input when `use_pager` is set and the pager
/// starts, and against stdout otherwise; then wait for the pager to exit.
fn write_through_pager(use_pager: bool, write: impl FnOnce(&mut dyn Write)) {
    let mut pager_child = if use_pager {
        pager::spawn_pager().ok()
    } else {
        None
    };
    let mut stdout_handle = io::stdout().lock();
    let writer: &mut dyn Write = if let Some(ref mut child) = pager_child {
        child.stdin.as_mut().unwrap()
    } else {
        &mut stdout_handle
    };
    write(writer);

    drop(stdout_handle);
    if let Some(mut child) = pager_child {
        let _ = child.wait();
    }
}

/// Write the viewer's ledger rows as terminal text, colored unless
/// `no_color`. Stops when the output closes (the pager quit).
fn write_rendered_lines(lines: &[RenderedLine], no_color: bool, writer: &mut dyn Write) {
    'outer: for line in lines {
        for (text, style) in &line.spans {
            let output: Box<dyn std::fmt::Display> = if no_color {
                Box::new(text.as_str())
            } else {
                let mut styled = text.as_str().normal();

                if let Some((r, g, b)) = style.fg {
                    styled = styled.custom_color(CustomColor { r, g, b });
                }
                if style.bold {
                    styled = styled.bold();
                }
                if style.dimmed {
                    styled = styled.dimmed();
                }
                if style.italic {
                    styled = styled.italic();
                }

                Box::new(styled)
            };

            if write!(writer, "{}", output).is_err() {
                break 'outer;
            }
        }
        if writeln!(writer).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The printout after the TUI of a session whose transcript changed
    /// since it was cached refreshes the session's copy first, then prints
    /// the newest messages from the cache.
    #[test]
    fn printout_of_changed_session_refreshes_its_cached_copy_first() {
        let home = crate::tui::claude_home::ClaudeHome::new();
        let a = home.write("a", 5, &["first question"]);
        let environment = home.environment();
        let rows = home.rows(&environment);
        let row = rows.iter().find(|row| row.path == a).unwrap();
        home.append(&a, 6, "newest question");

        let printed = crate::history::printed_log_entries(
            &environment,
            row.source,
            &a,
            false,
            &mut std::io::sink(),
        )
        .unwrap();

        assert!(
            serde_json::to_string(&printed.entries)
                .unwrap()
                .contains("newest question"),
            "the printout shows the newest message"
        );
        let currency = crate::history::sqlite_cache::read_copy_waiting(
            environment.cache_base(),
            row.cache_address.as_ref().unwrap(),
            |held| {
                held.currency(&crate::history::sqlite_cache::Publication::Unpublished {
                    discovered: row.subagents.clone(),
                })
            },
        )
        .expect("the cache holds the session");
        assert!(
            matches!(
                currency,
                crate::history::sqlite_cache::Currency::Adopt { .. }
            ),
            "the printout refreshes the session's cached copy: {currency:?}"
        );
    }

    /// A copy below the generation the command published is older.
    #[test]
    fn copy_at_the_published_generation_is_current_though_its_transcript_changed() {
        use crate::history::sqlite_cache::{Currency, Publication};
        let home = crate::tui::claude_home::ClaudeHome::new();
        let a = home.write("a", 5, &["first question"]);
        let environment = home.environment();
        let rows = home.rows(&environment);
        let row = rows.iter().find(|row| row.path == a).unwrap();
        let read_copy = |read: &dyn Fn(
            &crate::history::sqlite_cache::HeldCopy<'_>,
        ) -> crate::error::Result<Currency>| {
            crate::history::sqlite_cache::read_copy_waiting(
                environment.cache_base(),
                row.cache_address.as_ref().unwrap(),
                read,
            )
            .expect("the cache holds the session")
        };
        let generation = crate::history::sqlite_cache::read_copy_waiting(
            environment.cache_base(),
            row.cache_address.as_ref().unwrap(),
            |held| Ok(held.generation()),
        )
        .expect("the cache holds the session");
        home.append(&a, 6, "written after the copy");
        let published = Publication::Published { generation };
        let published_later = Publication::Published {
            generation: generation + 1,
        };

        assert_eq!(
            read_copy(&|held| held.currency_for_publisher(&published)),
            Currency::Current
        );
        assert_eq!(
            read_copy(&|held| held.currency_for_publisher(&published_later)),
            Currency::Older
        );
        assert_eq!(
            read_copy(&|held| held.currency(&published)),
            Currency::Older,
            "a check of the transcripts finds the copy out of date"
        );
    }

    /// A Claude Code session cached in its own session cache before it
    /// started a sub-agent.
    struct SessionWithNewSubAgent {
        home: crate::tui::claude_home::ClaudeHome,
        cache: crate::cache_file::test_support::TemporaryCacheDirectory,
        transcript: std::path::PathBuf,
        /// The sub-agent transcript started after the session was cached.
        subagent: std::path::PathBuf,
    }

    impl SessionWithNewSubAgent {
        fn new() -> Self {
            let home = crate::tui::claude_home::ClaudeHome::new();
            let transcript = home.write("a", 5, &["first question"]);
            let mut session = Self {
                home,
                cache: crate::tui::claude_home::admitted_cache(),
                transcript,
                subagent: std::path::PathBuf::new(),
            };
            session.home.rows(&session.environment());
            session.subagent = session.home.write_subagent(
                &session.transcript,
                "explore",
                6,
                &["sub-agent question"],
            );
            session
        }

        fn environment(&self) -> crate::history::Environment {
            self.home.environment_with_cache(
                self.cache.path(),
                crate::history::ProcessIdentity::default(),
                std::sync::Arc::new(crate::clock::TestClock::default()),
            )
        }

        /// The printout of the session, its entries as JSON, and the notices
        /// it wrote.
        fn printed(&self) -> crate::error::Result<(String, String)> {
            let mut notices = Vec::new();
            let printed = crate::history::printed_log_entries(
                &self.environment(),
                crate::history::Source::Claude,
                &self.transcript,
                false,
                &mut notices,
            )?;
            Ok((
                serde_json::to_string(&printed.entries).unwrap(),
                String::from_utf8(notices).unwrap(),
            ))
        }

        /// `read`'s result while another rearview owns the cache's refresh.
        fn beside_another_refresh<T>(&self, read: impl FnOnce() -> T) -> T {
            let other_refresh =
                crate::history::sqlite_cache::refresh::RefreshOwnership::acquire_for_test(
                    &crate::tui::claude_home::another_rearview(
                        self.cache.path(),
                        std::sync::Arc::new(crate::clock::TestClock::default()),
                    ),
                )
                .unwrap();
            let result = read();
            drop(other_refresh);
            result
        }

        /// The notice of the printout of an older copy, for `reason`.
        fn older_copy_notice(&self, reason: &str) -> String {
            format!(
                "Showing an older cached copy of {}: {reason}\n",
                self.transcript.display()
            )
        }
    }

    #[test]
    fn printout_of_session_with_new_sub_agent_prints_it() {
        let session = SessionWithNewSubAgent::new();

        let (entries, notices) = session.printed().unwrap();

        assert!(
            entries.contains("sub-agent question"),
            "the printout shows the new sub-agent: {entries}"
        );
        assert_eq!(notices, "");
    }

    /// The printout of a session that started a sub-agent since it was
    /// cached, whose refresh reads on from the copy and fails to write,
    /// prints the older copy and names it on one line.
    #[test]
    fn printout_whose_resumed_refresh_write_fails_prints_older_copy_with_notice() {
        let session = SessionWithNewSubAgent::new();
        let _failing =
            crate::history::sqlite_cache::connection::test_hooks::fail_the_first_data_commit(
                session.cache.path(),
                || {},
            );

        let (entries, notices) = session.printed().unwrap();

        assert!(
            entries.contains("first question") && !entries.contains("sub-agent question"),
            "the printout shows the older copy, without the sub-agent: {entries}"
        );
        assert_eq!(
            notices,
            session.older_copy_notice("rearview could not update it in the session cache")
        );
    }

    /// The printout of a session whose transcript changes once its refresh
    /// has written the copy prints that copy, without a notice and without
    /// reading the transcript again: the refresh published it.
    #[test]
    fn printout_prints_copy_its_refresh_published_when_transcript_changes_after_the_write() {
        use crate::history::sqlite_cache::admitted_reads;
        let session = SessionWithNewSubAgent::new();
        let transcript = session.transcript.clone();
        let _appending =
            crate::history::sqlite_cache::connection::test_hooks::run_at_the_first_data_commit(
                session.cache.path(),
                move || {
                    let mut file = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&transcript)
                        .unwrap();
                    std::io::Write::write_all(&mut file, b"{}\n").unwrap();
                },
            );
        let reads_of = |transcript: &std::path::Path| admitted_reads::count(transcript);
        let before = (reads_of(&session.transcript), reads_of(&session.subagent));

        let (entries, notices) = session.printed().unwrap();

        assert!(
            entries.contains("sub-agent question"),
            "the printout shows the copy the refresh published: {entries}"
        );
        assert_eq!(notices, "");
        assert_eq!(
            (
                reads_of(&session.transcript) - before.0,
                reads_of(&session.subagent) - before.1
            ),
            (0, 1),
            "the refresh reads on from the copy, reading the new sub-agent once"
        );
    }

    /// The printout of an uncached session, whose refresh fails to write,
    /// prints the session the refresh parsed, without a notice.
    #[test]
    fn printout_of_uncached_session_whose_write_fails_prints_its_parse() {
        let session = SessionWithNewSubAgent::new();
        let uncached = SessionWithNewSubAgent {
            transcript: session.home.write("b", 7, &["unseen question"]),
            ..session
        };
        let _failing =
            crate::history::sqlite_cache::connection::test_hooks::fail_the_first_data_commit(
                uncached.cache.path(),
                || {},
            );

        let (entries, notices) = uncached.printed().unwrap();

        assert!(
            entries.contains("unseen question"),
            "the printout shows the session the refresh parsed: {entries}"
        );
        assert_eq!(notices, "");
    }

    /// Beside another rearview's refresh, the printout of a session that
    /// started a sub-agent since it was cached prints the older copy and
    /// names it on one line.
    #[test]
    fn printout_beside_another_refresh_prints_older_copy_with_notice() {
        let session = SessionWithNewSubAgent::new();

        let (entries, notices) = session.beside_another_refresh(|| session.printed().unwrap());

        assert!(
            entries.contains("first question") && !entries.contains("sub-agent question"),
            "the printout shows the older copy, without the sub-agent: {entries}"
        );
        assert_eq!(
            notices,
            session.older_copy_notice("another rearview is refreshing the session cache")
        );
    }

    /// Beside another rearview's refresh, the printout of a session whose
    /// copy another rearview refreshed after it started a sub-agent prints
    /// that copy as current.
    #[test]
    fn printout_beside_another_refresh_prints_copy_another_rearview_published() {
        let session = SessionWithNewSubAgent::new();
        session.home.rows(&session.environment());

        let (entries, notices) = session.beside_another_refresh(|| session.printed().unwrap());

        assert!(
            entries.contains("sub-agent question"),
            "the printout shows the copy another rearview published: {entries}"
        );
        assert_eq!(notices, "");
    }

    /// Beside another rearview's refresh, the printout of an uncached
    /// session fails: the session is not in the session cache, and the
    /// printout may not parse it.
    #[test]
    fn printout_beside_another_refresh_fails_for_uncached_session() {
        let session = SessionWithNewSubAgent::new();
        let uncached = SessionWithNewSubAgent {
            transcript: session.home.write("b", 7, &["unseen question"]),
            ..session
        };

        let printed = uncached.beside_another_refresh(|| uncached.printed());

        assert!(
            printed.is_err(),
            "the printout of the uncached session fails: {printed:?}"
        );
    }

    /// `--render` has no expand gesture, so a task report prints whole with
    /// tools hidden and with tools shown alike.
    #[test]
    fn render_prints_task_report_whole_under_task_label() {
        use crate::history::task_notification::test_support::*;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.jsonl");
        let notification = serde_json::json!({
            "type": "user",
            "timestamp": "2024-01-01T00:00:02Z",
            "message": {"role": "user", "content": AGENT_REPORT}
        })
        .to_string();
        std::fs::write(&path, format!("{notification}\n")).unwrap();
        let conversation = parse_unattributed_conversation_file(
            crate::history::FOR_FIXTURES,
            &path,
            &crate::history::provider::RootEnvironment::of_process(),
        )
        .unwrap();

        for no_tools in [true, false] {
            let options = DisplayOptions {
                no_tools,
                ..DisplayOptions::default()
            };
            let clock = crate::clock::TestClock::default();
            let text = rendered_ledger_lines(&conversation, &options, 80, &clock)
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|(text, _)| text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");

            assert!(
                text.starts_with(&format!(
                    "     Task │ {AGENT_SUMMARY}\n          │ {AGENT_USAGE_LINE}"
                )),
                "no_tools={no_tools}:\n{text}"
            );
            assert!(
                text.contains(AGENT_REPORT_LAST_LINE),
                "no_tools={no_tools}:\n{text}"
            );
            assert!(!text.contains("more lines"), "no_tools={no_tools}:\n{text}");
            assert!(!text.contains("task-id"), "no_tools={no_tools}:\n{text}");
        }
    }

    #[test]
    fn terminal_printout_shows_background_launch_as_running_in_background() {
        use crate::history::format::claude::subagent_launch::{
            BACKGROUND_LAUNCH_RESULT, test_support::write_launch_session,
        };
        let project = tempfile::tempdir().unwrap();
        let (transcript, _) = write_launch_session(project.path());
        let session = crate::history::sniffed_display_log_entries(
            crate::history::FOR_FIXTURES,
            &transcript,
            &crate::history::provider::RootEnvironment::of_process(),
        )
        .unwrap();

        let printed = printout(session, &DisplayOptions::default(), DisplayFormat::Plain);

        assert!(printed.contains(BACKGROUND_LAUNCH_RESULT), "{printed}");
        assert!(!printed.contains("Async agent launched"), "{printed}");
    }

    /// A Pi row prints as Pi, not as an empty Claude transcript.
    #[test]
    fn terminal_printout_reads_row_by_its_agents_format() {
        use crate::history::environment::test_support::{cache_session, environment_reading};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("v3-branched.jsonl");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pi/v3-branched.jsonl"),
            &path,
        )
        .unwrap();
        let row = cache_session(crate::history::Source::Pi, &path, &[]);

        let session = crate::history::printed_log_entries(
            &environment_reading(std::slice::from_ref(&row)),
            row.source,
            &row.path,
            false,
            &mut std::io::sink(),
        )
        .unwrap();
        let printed = printout(session, &DisplayOptions::default(), DisplayFormat::Plain);

        assert!(printed.contains("active root question"), "{printed}");
        assert!(printed.contains("root answer"), "{printed}");
    }

    #[test]
    fn terminal_printout_shows_skill_load_once() {
        use crate::history::skill_text::test_support::{SKILL_CALL_LOAD, SLASH_COMMAND_LOAD};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(
            &path,
            [&SKILL_CALL_LOAD[..], &SLASH_COMMAND_LOAD]
                .concat()
                .join("\n"),
        )
        .unwrap();
        let session = crate::history::sniffed_display_log_entries(
            crate::history::FOR_FIXTURES,
            &path,
            &crate::history::provider::RootEnvironment::of_process(),
        )
        .unwrap();

        let text = printout(session, &DisplayOptions::default(), DisplayFormat::Plain);

        assert!(
            text.contains("You: /frontend-design:frontend-design"),
            "{text}"
        );
        assert!(
            text.contains("Tool: Skill: write-commit-messages"),
            "{text}"
        );
        assert!(!text.contains("*Skill:"), "{text}");
    }

    #[test]
    fn terminal_printout_shows_handed_back_report_as_task_row() {
        use crate::history::format::claude::subagent_report::test_support::{
            DELIVERED_NOTE, DESCRIPTION, FRAME_OPENING, REPORT_FIRST_LINE, write_handback_session,
        };
        let project = tempfile::tempdir().unwrap();
        let (transcript, subagents) = write_handback_session(project.path(), true);
        let session: DisplayEntries = crate::history::normalized_session(
            crate::history::FOR_FIXTURES,
            crate::history::Source::Claude,
            &transcript,
            &subagents,
        )
        .unwrap()
        .into();
        let with_thinking = DisplayOptions {
            show_thinking: true,
            ..DisplayOptions::default()
        };

        let printed = printout(session, &with_thinking, DisplayFormat::Plain);

        assert!(
            printed.contains(&format!(
                "{}: Agent \"{DESCRIPTION}\" handed back its report",
                crate::history::task_notification::TASK_LABEL
            )),
            "{printed}"
        );
        assert_eq!(printed.matches(REPORT_FIRST_LINE).count(), 1, "{printed}");
        assert!(
            printed.contains("SubagentHandback: report delivered"),
            "{printed}"
        );
        assert!(!printed.contains(FRAME_OPENING), "{printed}");
        assert!(!printed.contains(DELIVERED_NOTE), "{printed}");
    }
}
