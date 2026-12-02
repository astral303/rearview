use super::connectors::lane_color;
use super::markdown::render_markdown_to_lines;
use super::tools::{
    TASK_REPORT_RAW_ID, ToolCallRenderSpec, ToolOutputKind, make_reply_output_id,
    make_tool_output_id, render_tool_call,
};
use super::*;
use crate::log_entry::Tool;
use std::path::PathBuf;

mod extension;
mod rerender;
mod tail;

/// The names of `conversation`'s fields that differ from `whole`'s, the
/// conversation of a whole read: empty when the two are equal in every
/// field.
pub(crate) fn fields_differing(
    conversation: &ParsedConversation,
    whole: &ParsedConversation,
) -> Vec<&'static str> {
    // Without `..`: a new field doesn't compile until it is compared.
    let ParsedConversation {
        entries,
        origins,
        subagent_identities,
        links,
        lanes,
        activity_span,
    } = conversation;
    let fields = [
        (
            "entries",
            format!("{entries:?}") == format!("{:?}", whole.entries),
        ),
        ("origins", origins == &whole.origins),
        (
            "sub-agent identities",
            subagent_identities == &whole.subagent_identities,
        ),
        ("links", links == &whole.links),
        ("lanes", lanes == &whole.lanes),
        (
            "activity span",
            format!("{activity_span:?}") == format!("{:?}", whole.activity_span),
        ),
    ];
    fields
        .into_iter()
        .filter_map(|(field, is_equal)| (!is_equal).then_some(field))
        .collect()
}

/// The session at `file_path` with the sub-agent transcripts `subagents`, as
/// the viewer reads it once a load cached it.
fn read_as_viewer(
    source: crate::history::Source,
    file_path: &Path,
    subagents: &[PathBuf],
) -> ParsedConversation {
    viewed_copy_of(source, file_path, subagents).conversation
}

/// [`read_as_viewer`] with the copy's entry hashes and row.
fn viewed_copy_of(
    source: crate::history::Source,
    file_path: &Path,
    subagents: &[PathBuf],
) -> ViewedConversation {
    use crate::history::environment::test_support::{cache_session, current_copy, test_cache_base};

    let row = cache_session(source, file_path, subagents);
    current_copy(parse_conversation_file_interactively(
        &crate::history::InteractiveCache::at(test_cache_base()),
        row.cache_address
            .as_ref()
            .expect("the load lists the row at its address"),
        &row.publication,
        None,
    ))
}

#[test]
fn viewers_read_returns_one_entry_hash_per_entry_for_every_agent() {
    use crate::history::provider::contract_tests::every_record_sessions;
    for session in every_record_sessions() {
        let row = &session.row;
        let viewed = viewed_copy_of(row.source, &row.path, &row.subagents);
        assert_eq!(
            viewed.entry_hashes.len(),
            viewed.conversation.origins.len(),
            "{:?}: the read returns one hash per entry",
            row.source
        );
    }
}

/// The transcript at `file_path`, outside every agent's session roots, as
/// `--render` reads it.
fn read_bare_file(file_path: &Path) -> ParsedConversation {
    parse_unattributed_conversation_file(
        crate::history::FOR_FIXTURES,
        file_path,
        &crate::history::provider::RootEnvironment::of_process(),
    )
    .unwrap()
}

/// Entries rendered with empty links keep their ID labels.
fn render_parsed_entries(
    entries: &[RenderableEntry],
    options: &RenderOptions,
) -> RenderedConversation {
    render_to_end(entries, &ConversationLinks::default(), options)
}

/// `entries` rendered with `links` and `options`, without a stop.
fn render_to_end(
    entries: &[RenderableEntry],
    links: &ConversationLinks,
    options: &RenderOptions,
) -> RenderedConversation {
    let lanes = Lanes::of(top_level_tool_blocks(entries), links);
    render_entries(entries, links, &lanes, options, &|| true)
        .expect("a render that keeps going finishes")
}

/// A render of `entries` user messages whose `keep_going` returns each of
/// `answers` in turn and then true: the count of `keep_going` calls, and
/// whether the render finished.
fn render_stop_checks(entries: usize, answers: &[bool]) -> (usize, bool) {
    let entries: Vec<RenderableEntry> = (0..entries)
        .map(|entry_index| RenderableEntry {
            entry_index,
            entry: claude_entry(&format!(
                r#"{{"type":"user","message":{{"role":"user","content":"message {entry_index}"}}}}"#
            )),
        })
        .collect();
    let calls = std::cell::Cell::new(0);
    let finished = render_entries(
        &entries,
        &ConversationLinks::default(),
        &Lanes::default(),
        &test_render_options(ToolDisplayMode::Full),
        &|| {
            let call = calls.get();
            calls.set(call + 1);
            answers.get(call).copied().unwrap_or(true)
        },
    )
    .is_some();
    (calls.get(), finished)
}

#[test]
fn render_checks_whether_to_keep_going_per_interval_of_entries_and_before_connectors() {
    assert_eq!(
        [
            render_stop_checks(ENTRIES_BETWEEN_STOP_CHECKS, &[]),
            render_stop_checks(ENTRIES_BETWEEN_STOP_CHECKS + 1, &[]),
        ],
        [(2, true), (3, true)],
        "one check before each interval of entries, then one before the connectors"
    );
}

#[test]
fn stopped_render_doesnt_render_past_the_check_that_answers_false() {
    assert_eq!(
        render_stop_checks(2 * ENTRIES_BETWEEN_STOP_CHECKS + 1, &[true, false]),
        (2, false),
        "the render ends at the check inside its entries that answers false"
    );
    assert_eq!(
        render_stop_checks(1, &[true, false]),
        (2, false),
        "a check that answers false before the connectors ends the render"
    );
}

/// Helper to render markdown and extract just the content text (without styling)
fn render_to_text(input: &str, width: usize) -> String {
    let lines = render_markdown_to_lines(input, width);
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn test_plain_text() {
    let result = render_to_text("Hello world", 80);
    assert_eq!(result.trim(), "Hello world");
}

#[test]
fn test_heading() {
    let result = render_to_text("# Heading 1", 80);
    assert!(result.contains("Heading 1"));
}

#[test]
fn test_heading_with_paragraph() {
    let result = render_to_text("# Heading\n\nSome text", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Should have: heading, blank, text
    assert_eq!(lines.len(), 3, "Expected 3 lines, got:\n{}", result);
    assert!(lines[0].contains("Heading"));
    assert_eq!(lines[1], "");
    assert_eq!(lines[2], "Some text");
}

#[test]
fn test_paragraph_with_list() {
    let result = render_to_text("Some intro:\n\n- Item 1\n- Item 2", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Should have: para, blank, item1, item2
    assert_eq!(lines.len(), 4, "Expected 4 lines, got:\n{}", result);
    assert_eq!(lines[0], "Some intro:");
    assert_eq!(lines[1], "");
    assert!(lines[2].contains("- Item 1"));
    assert!(lines[3].contains("- Item 2"));
}

#[test]
fn test_numbered_list_with_bold() {
    // This is the bug case: numbered list item starting with bold text
    let result = render_to_text("1. **Task 10:** description\n2. **Task 11:** more", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Should have: item1, item2 (NO blank lines between number and content)
    assert_eq!(lines.len(), 2, "Expected 2 lines, got:\n{}", result);
    assert!(
        lines[0].starts_with("1. "),
        "Line should start with '1. ': {:?}",
        lines[0]
    );
    assert!(
        lines[0].contains("Task 10"),
        "Line should contain 'Task 10': {:?}",
        lines[0]
    );
    assert!(
        lines[1].starts_with("2. "),
        "Line should start with '2. ': {:?}",
        lines[1]
    );
    assert!(
        lines[1].contains("Task 11"),
        "Line should contain 'Task 11': {:?}",
        lines[1]
    );
}

#[test]
fn test_numbered_list_no_extra_blank_lines() {
    let input = "## Changes\n\n1. **First change:**\n   - details\n2. **Second change:**\n   - more details";
    let result = render_to_text(input, 80);
    let lines: Vec<&str> = result.lines().collect();

    // Verify no blank lines between "1." and "First change"
    let line1_idx = lines
        .iter()
        .position(|l| l.starts_with("1. "))
        .expect("Should find '1. '");
    assert!(
        lines[line1_idx].contains("First change"),
        "First item should be on same line as '1. '"
    );

    // Verify no blank lines between "2." and "Second change"
    let line2_idx = lines
        .iter()
        .position(|l| l.starts_with("2. "))
        .expect("Should find '2. '");
    assert!(
        lines[line2_idx].contains("Second change"),
        "Second item should be on same line as '2. '"
    );
}

#[test]
fn test_consecutive_list_items_no_blanks() {
    let result = render_to_text("- First\n- Second\n- Third", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Should be exactly 3 lines, no blanks between items
    assert_eq!(
        lines.len(),
        3,
        "Expected 3 lines with no blanks, got:\n{}",
        result
    );
    assert!(lines[0].contains("- First"));
    assert!(lines[1].contains("- Second"));
    assert!(lines[2].contains("- Third"));
}

#[test]
fn test_nested_list() {
    let result = render_to_text("- Item 1\n  - Nested 1\n  - Nested 2\n- Item 2", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Should have: item1, nested1, nested2, item2 (no extra blanks)
    assert_eq!(lines.len(), 4, "Expected 4 lines, got:\n{}", result);
    assert!(lines[0].contains("- Item 1"));
    assert!(lines[1].contains("- Nested 1"));
    assert!(lines[2].contains("- Nested 2"));
    assert!(lines[3].contains("- Item 2"));
}

#[test]
fn test_code_block() {
    let result = render_to_text("Text\n\n```rust\nlet x = 1;\n```\n\nMore text", 80);
    let lines: Vec<&str> = result.lines().collect();
    // TUI strips fence markers (signaled via color instead).
    assert!(!result.contains("```"));
    assert!(result.contains("let x = 1;"));

    // Check for proper spacing
    let text_idx = lines.iter().position(|l| l == &"Text").unwrap();
    let more_idx = lines.iter().position(|l| l == &"More text").unwrap();
    assert_eq!(lines[text_idx + 1], "", "Should have blank line after Text");
    assert_eq!(
        lines[more_idx - 1],
        "",
        "Should have blank line before More text"
    );
}

#[test]
fn test_block_quote() {
    let result = render_to_text("Text\n\n> Quote here", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Block quote renders with quote prefix on one line, blank, then content
    // This is due to how the markdown parser handles block quotes
    assert_eq!(lines[0], "Text");
    assert_eq!(lines[1], ""); // blank before quote
    assert!(lines[2].starts_with("> "), "Should have quote prefix");
    // Content may be on same line or next line depending on parser
    let has_content =
        lines[2].contains("Quote here") || (lines.len() > 4 && lines[4].contains("Quote here"));
    assert!(has_content, "Should contain quote content");
}

#[test]
fn test_horizontal_rule() {
    let result = render_to_text("Before\n\n---\n\nAfter", 80);
    let lines: Vec<&str> = result.lines().collect();
    // Should have proper spacing around rule
    let before_idx = lines.iter().position(|l| l == &"Before").unwrap();
    let after_idx = lines.iter().position(|l| l == &"After").unwrap();
    // Rule should be on its own with blanks around it
    assert_eq!(
        lines[before_idx + 1],
        "",
        "Should have blank line after Before"
    );
    assert!(lines[before_idx + 2].contains("─"), "Should have rule");
    assert_eq!(
        lines[after_idx - 1],
        "",
        "Should have blank line before After"
    );
}

#[test]
fn test_multiple_paragraphs() {
    let result = render_to_text(
        "First paragraph.\n\nSecond paragraph.\n\nThird paragraph.",
        80,
    );
    let lines: Vec<&str> = result.lines().collect();
    // Should have: p1, blank, p2, blank, p3
    assert_eq!(lines.len(), 5, "Expected 5 lines, got:\n{}", result);
    assert_eq!(lines[0], "First paragraph.");
    assert_eq!(lines[1], "");
    assert_eq!(lines[2], "Second paragraph.");
    assert_eq!(lines[3], "");
    assert_eq!(lines[4], "Third paragraph.");
}

#[test]
fn test_list_with_multiline_items() {
    let input = "1. First item\n   with continuation\n2. Second item\n   also continued";
    let result = render_to_text(input, 80);
    let lines: Vec<&str> = result.lines().collect();

    // First item should start with "1. "
    assert!(lines[0].starts_with("1. "), "First line: {:?}", lines[0]);
    // Soft breaks join continuation to the same paragraph, so all first-item
    // text may appear on a single line at wide widths
    let first_item_text = lines.join(" ");
    assert!(
        first_item_text.contains("First item"),
        "Should contain first item text"
    );
    assert!(
        first_item_text.contains("with continuation"),
        "Should contain continuation"
    );

    // Second item should start with "2. "
    let line2_idx = lines
        .iter()
        .position(|l| l.starts_with("2. "))
        .expect("Should find '2. '");
    assert!(line2_idx >= 1, "Second item should appear after first");
}

#[test]
fn test_no_trailing_blank_lines() {
    let result = render_to_text("Text\n\n## Heading\n\nParagraph", 80);
    // Should not end with blank lines
    assert!(
        !result.ends_with("\n\n"),
        "Should not have trailing blank lines: {:?}",
        result
    );
}

#[test]
fn test_inline_code() {
    let result = render_to_text("Use `code` here", 80);
    assert!(result.contains("code"));
}

#[test]
fn test_bold_and_italic() {
    let result = render_to_text("**bold** and *italic* text", 80);
    // Just verify it renders without panicking and contains the text
    assert!(result.contains("bold"));
    assert!(result.contains("italic"));
}

#[test]
fn test_table_basic() {
    let input = "| A | B |\n|---|---|\n| 1 | 2 |";
    let result = render_to_text(input, 80);
    eprintln!("Table output:\n{}", result);
    assert!(result.contains('┌'), "Expected top-left corner");
    assert!(result.contains('│'), "Expected vertical border");
    assert!(result.contains('└'), "Expected bottom-left corner");
    assert!(result.contains(" A "), "Expected cell A");
    assert!(result.contains(" B "), "Expected cell B");
    assert!(result.contains(" 1 "), "Expected cell 1");
    assert!(result.contains(" 2 "), "Expected cell 2");
}

#[test]
fn test_table_column_widths() {
    let input = "| Short | Longer text |\n|---|---|\n| A | B |";
    let result = render_to_text(input, 80);
    eprintln!("Table output:\n{}", result);
    assert!(result.contains("Short"), "Expected Short");
    assert!(result.contains("Longer text"), "Expected Longer text");
    // Columns should be sized to fit longest content
    let lines: Vec<&str> = result.lines().collect();
    // All border lines should be same width
    let border_widths: Vec<usize> = lines
        .iter()
        .filter(|l| l.starts_with('┌') || l.starts_with('├') || l.starts_with('└'))
        .map(|l| l.chars().count())
        .collect();
    assert!(
        border_widths.windows(2).all(|w| w[0] == w[1]),
        "Border lines should be same width: {:?}",
        border_widths
    );
}

#[test]
fn test_table_multiple_rows() {
    let input = "| H1 | H2 | H3 |\n|----|----|----|\n| A | B | C |\n| D | E | F |";
    let result = render_to_text(input, 80);
    eprintln!("Table output:\n{}", result);
    assert!(result.contains('├'), "Expected row separators");
    assert!(result.contains('┼'), "Expected cross junctions");
}

fn line_text(line: &RenderedLine) -> String {
    line.spans.iter().map(|(text, _)| text.as_str()).collect()
}

fn rendered_text(conversation: &RenderedConversation) -> String {
    conversation
        .lines
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn test_render_options(tool_display: ToolDisplayMode) -> RenderOptions {
    RenderOptions {
        tool_display,
        show_thinking: false,
        show_timing: false,
        content_width: 80,
        revealed_blocks: Default::default(),
        expanded_tool_outputs: BTreeSet::new(),
        can_expand: true,
        today: today(),
        zone: Zone::System,
    }
}

/// The local date the test renders name days relative to: the test clock's.
fn today() -> chrono::NaiveDate {
    use crate::clock::Clock;
    crate::clock::TestClock::default().today()
}

/// A Claude record as the viewer receives it: deserialized, then with the
/// canonical tool of each call assigned by the Claude provider.
fn claude_entry(json: &str) -> LogEntry {
    let mut entry = serde_json::from_str(json).unwrap();
    crate::history::format::claude::assign_canonical_tools(&mut entry);
    entry
}

fn tool_summary_entries() -> Vec<RenderableEntry> {
    vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Grep","input":{"pattern":"one"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"grep result"}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 2,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"src/main.rs"}},{"type":"tool_use","id":"toolu_3","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 3,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_3","content":"bash result"}]}}"#,
            )
            .unwrap(),
        },
    ]
}

#[test]
fn hidden_tool_mode_renders_activity_summary() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Grep","input":{"pattern":"one"}},{"type":"tool_use","id":"toolu_2","name":"Grep","input":{"pattern":"two"}},{"type":"tool_use","id":"toolu_3","name":"Read","input":{"file_path":"src/main.rs"}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(text.contains("Searched for 2 patterns"));
    assert!(text.contains("read 1 file"));
    assert!(!text.contains("Grep:"));
    assert!(!text.contains("Read:"));
}

#[test]
fn summary_names_what_claude_current_tools_did() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"PowerShell","input":{"command":"git status"}},{"type":"tool_use","id":"toolu_2","name":"TaskUpdate","input":{"taskId":"1","status":"completed"}},{"type":"tool_use","id":"toolu_3","name":"Agent","input":{"description":"Scout the tree","prompt":"List the modules."}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Ran 1 shell command, started 1 agent, updated the task list 1 time"),
        "{text}"
    );
}

#[test]
fn summary_counts_web_searches_as_searched_web_n_times() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"WebSearch","input":{"query":"rust bincode"}},{"type":"tool_use","id":"toolu_2","name":"WebSearch","input":{"query":"ratatui wrap"}},{"type":"tool_use","id":"toolu_3","name":"WebFetch","input":{"url":"https://docs.rs","prompt":"Summarise."}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Fetched 1 URL, searched the web 2 times"),
        "{text}"
    );
}

#[test]
fn summary_counts_agent_messages_and_waits() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"SendMessage","input":{"to":"scout","message":"status?"}},{"type":"tool_use","id":"toolu_2","name":"TaskOutput","input":{"task_id":"t1"}},{"type":"tool_use","id":"toolu_3","name":"TaskOutput","input":{"task_id":"t2"}},{"type":"tool_use","id":"toolu_4","name":"ExitPlanMode","input":{"plan":"- step"}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Messaged 1 agent, waited 2 times, called 1 tool"),
        "{text}"
    );
}

#[test]
fn summary_counts_skill_loads_between_writes_and_agents() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Agent","input":{"description":"Scout the tree","prompt":"List the modules."}},{"type":"tool_use","id":"toolu_2","name":"Skill","input":{"skill":"write-commit-messages"}},{"type":"tool_use","id":"toolu_3","name":"Write","input":{"file_path":"NOTES.md","content":"x"}},{"type":"tool_use","id":"toolu_4","name":"Skill","input":{"skill":"claude-api"}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Wrote 1 file, loaded 2 skills, started 1 agent"),
        "{text}"
    );
}

#[test]
fn one_skill_load_shows_as_loaded_1_skill() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Skill","input":{"skill":"write-commit-messages"}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(text.contains("Loaded 1 skill"), "{text}");
    assert!(!text.contains("Called 1 tool"), "{text}");
}

fn summary_of_claude_calls(tool_uses: &str) -> String {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(&format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{tool_uses}]}}}}"#
        )),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Hidden));
    rendered_text(&rendered)
}

#[test]
fn summary_counts_directory_listings_after_file_pattern_searches() {
    let one = summary_of_claude_calls(
        r#"{"type":"tool_use","id":"toolu_1","name":"LS","input":{"path":"/repo"}}"#,
    );
    assert!(one.contains("Listed 1 directory"), "{one}");

    let several = summary_of_claude_calls(concat!(
        r#"{"type":"tool_use","id":"toolu_1","name":"LS","input":{"path":"/repo"}},"#,
        r#"{"type":"tool_use","id":"toolu_2","name":"Glob","input":{"pattern":"*.rs"}},"#,
        r#"{"type":"tool_use","id":"toolu_3","name":"LS","input":{"path":"/repo/src"}}"#,
    ));
    assert!(
        several.contains("Searched for 1 file pattern, listed 2 directories"),
        "{several}"
    );
}

fn codex_tool_run_entries() -> Vec<RenderableEntry> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollout.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"timestamp":"2026-08-01T10:00:00.000Z","type":"session_meta","payload":{"id":"019f0000-0000-7000-8000-00000000000c","timestamp":"2026-08-01T10:00:00.000Z","cwd":"/tmp/project"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:01.000Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call_1","name":"exec","input":"await tools.shell_command({\"command\":\"cargo test\"})"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:02.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_1","output":"ok"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:03.000Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call_2","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n*** End Patch"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:04.000Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_2","output":"Done!"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:05.000Z","type":"response_item","payload":{"type":"function_call","call_id":"call_3","name":"spawn_agent","arguments":"{\"task_name\":\"scout\",\"message\":\"List the modules.\"}"}}"#,
            "\n",
            r#"{"timestamp":"2026-08-01T10:00:06.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_3","output":"spawned"}}"#,
            "\n",
        ),
    )
    .unwrap();
    read_bare_file(&path).entries
}

const SUB_AGENT_THREAD: &str = "019f0000-0000-7000-8000-0000000000b2";
const SUB_AGENT_LABEL: &str = "↳019f000";

/// A Codex rollout line at `seconds` past 10:00:00.
fn codex_record(seconds: u32, record_type: &str, payload: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-08-01T10:00:{seconds:02}.000Z","type":"{record_type}","payload":{payload}}}"#
    )
}

/// The call and output lines of a shell command run at `seconds`.
fn codex_shell_command(seconds: u32, call_id: &str, command: &str) -> String {
    let call = codex_record(
        seconds,
        "response_item",
        &format!(
            r#"{{"type":"custom_tool_call","call_id":"{call_id}","name":"exec","input":"await tools.shell_command({{\"command\":\"{command}\"}})"}}"#
        ),
    );
    let output = codex_record(
        seconds,
        "response_item",
        &format!(r#"{{"type":"custom_tool_call_output","call_id":"{call_id}","output":"ok"}}"#),
    );
    format!("{call}\n{output}")
}

/// The user's closing prompt, sent at the end of the minute. The list lists
/// a session holding it, and a load caches that session.
fn codex_closing_prompt() -> String {
    codex_record(
        59,
        "response_item",
        r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Thanks."}]}"#,
    )
}

fn codex_reply(seconds: u32, text: &str) -> String {
    codex_record(
        seconds,
        "response_item",
        &format!(
            r#"{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"{text}"}}]}}"#
        ),
    )
}

/// A Codex session that starts one sub-agent, with `parent_lines` after the
/// `spawn_agent` call and `sub_agent_lines` in the sub-agent's own rollout, spliced as
/// the viewer opens it.
fn codex_session_with_sub_agent(
    parent_lines: &[String],
    sub_agent_lines: &[String],
) -> Vec<RenderableEntry> {
    let parent_thread = "019f0000-0000-7000-8000-0000000000a1";
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("rollout-parent.jsonl");
    let mut parent_rollout = vec![
        codex_record(
            0,
            "session_meta",
            &format!(
                r#"{{"id":"{parent_thread}","timestamp":"2026-08-01T10:00:00.000Z","cwd":"/tmp/project"}}"#
            ),
        ),
        codex_record(
            1,
            "response_item",
            r#"{"type":"function_call","call_id":"call_spawn","name":"spawn_agent","arguments":"{\"task_name\":\"scout\",\"message\":\"List the modules.\"}"}"#,
        ),
        codex_record(
            1,
            "response_item",
            r#"{"type":"function_call_output","call_id":"call_spawn","output":"spawned"}"#,
        ),
    ];
    parent_rollout.extend_from_slice(parent_lines);
    parent_rollout.push(codex_closing_prompt());
    std::fs::write(&parent, parent_rollout.join("\n") + "\n").unwrap();

    let sub_agent = dir.path().join("rollout-sub-agent.jsonl");
    let mut sub_agent_rollout = vec![codex_record(
        2,
        "session_meta",
        &format!(
            r#"{{"id":"{SUB_AGENT_THREAD}","timestamp":"2026-08-01T10:00:02.000Z","cwd":"/tmp/project","parent_thread_id":"{parent_thread}"}}"#
        ),
    )];
    sub_agent_rollout.extend_from_slice(sub_agent_lines);
    std::fs::write(&sub_agent, sub_agent_rollout.join("\n") + "\n").unwrap();

    read_as_viewer(crate::history::Source::Codex, &parent, &[sub_agent]).entries
}

/// A sub-agent's two shell commands, one after the other.
fn sub_agent_run_of_two_commands() -> Vec<RenderableEntry> {
    codex_session_with_sub_agent(
        &[],
        &[
            codex_shell_command(3, "call_1", "cargo test"),
            codex_shell_command(5, "call_2", "cargo build"),
        ],
    )
}

/// A sub-agent's two shell commands with its thinking between them.
fn subagent_commands_around_thinking() -> Vec<RenderableEntry> {
    codex_session_with_sub_agent(
        &[],
        &[
            codex_shell_command(3, "call_1", "cargo test"),
            codex_record(
                4,
                "response_item",
                r#"{"type":"reasoning","summary":[{"type":"summary_text","text":"Checking the build"}]}"#,
            ),
            codex_shell_command(5, "call_2", "cargo build"),
        ],
    )
}

fn sub_agent_summary_options() -> RenderOptions {
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    options
}

/// A Codex sub-agent its parent started with `spawn_agent`, its header
/// carrying the nickname, role and task path Codex records.
struct NamedSubAgent {
    thread: &'static str,
    nickname: &'static str,
    role: &'static str,
    task: &'static str,
    lines: Vec<String>,
}

/// A Codex session whose parent starts each of `sub_agents` at second 1,
/// each `spawn_agent` call answered by the task path Codex returns, opened the way the
/// viewer opens it.
fn codex_session_with_named_sub_agents(sub_agents: &[NamedSubAgent]) -> ParsedConversation {
    let parent_thread = "019f0000-0000-7000-8000-0000000000a1";
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("rollout-parent.jsonl");
    let mut parent_rollout = vec![codex_record(
        0,
        "session_meta",
        &format!(
            r#"{{"id":"{parent_thread}","timestamp":"2026-08-01T10:00:00.000Z","cwd":"/tmp/project"}}"#
        ),
    )];
    let mut sub_agent_paths = Vec::new();
    for sub_agent in sub_agents {
        let NamedSubAgent {
            thread,
            nickname,
            role,
            task,
            lines,
        } = sub_agent;
        parent_rollout.push(codex_record(
            1,
            "response_item",
            &format!(
                r#"{{"type":"function_call","call_id":"call_{task}","name":"spawn_agent","arguments":"{{\"task_name\":\"{task}\",\"agent_type\":\"{role}\",\"fork_turns\":\"all\",\"message\":\"gAAAAABqty3Zrroq3Hbl9fZU8LOihuAG\"}}"}}"#
            ),
        ));
        parent_rollout.push(codex_record(
            1,
            "response_item",
            &format!(
                r#"{{"type":"function_call_output","call_id":"call_{task}","output":"{{\"task_name\":\"/root/{task}\"}}"}}"#
            ),
        ));
        let path = dir.path().join(format!("rollout-{task}.jsonl"));
        let mut rollout = vec![codex_record(
            2,
            "session_meta",
            &format!(
                r#"{{"id":"{thread}","timestamp":"2026-08-01T10:00:02.000Z","cwd":"/tmp/project","parent_thread_id":"{parent_thread}","agent_nickname":"{nickname}","agent_role":"{role}","agent_path":"/root/{task}"}}"#
            ),
        )];
        rollout.extend_from_slice(lines);
        std::fs::write(&path, rollout.join("\n") + "\n").unwrap();
        sub_agent_paths.push(path);
    }
    parent_rollout.push(codex_closing_prompt());
    std::fs::write(&parent, parent_rollout.join("\n") + "\n").unwrap();
    read_as_viewer(crate::history::Source::Codex, &parent, &sub_agent_paths)
}

/// A Codex session of `lines` after its header, parsed for the viewer.
fn codex_session_of(lines: &[String]) -> ParsedConversation {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollout.jsonl");
    let mut rollout = vec![codex_record(
        0,
        "session_meta",
        r#"{"id":"019f0000-0000-7000-8000-0000000000a1","timestamp":"2026-08-01T10:00:00.000Z","cwd":"/tmp/project"}"#,
    )];
    rollout.extend_from_slice(lines);
    std::fs::write(&path, rollout.join("\n") + "\n").unwrap();
    read_bare_file(&path)
}

#[test]
fn codex_goal_and_interrupted_turn_show_as_labelled_rows() {
    let conversation = codex_session_of(&[
        codex_record(
            1,
            "event_msg",
            r#"{"type":"thread_goal_updated","threadId":"t","goal":{"threadId":"t","objective":"Ship the parser","status":"active","tokensUsed":0,"timeUsedSeconds":0,"createdAt":1,"updatedAt":1}}"#,
        ),
        codex_reply(2, "Starting on the parser."),
        codex_record(
            3,
            "event_msg",
            r#"{"type":"turn_aborted","turn_id":"turn","reason":"interrupted"}"#,
        ),
    ]);

    let text = rendered_text(&render_parsed_conversation(
        &conversation,
        &test_render_options(ToolDisplayMode::Hidden),
    ));

    assert!(text.contains("Goal │ Ship the parser"), "{text}");
    assert!(text.contains("Notice │ Conversation interrupted"), "{text}");
}

/// A Codex function call at `seconds` and its output.
fn codex_function_call(
    seconds: u32,
    call_id: &str,
    name: &str,
    arguments: &str,
    output: &str,
) -> String {
    let call = codex_record(
        seconds,
        "response_item",
        &serde_json::json!({"type": "function_call", "call_id": call_id, "name": name, "arguments": arguments})
            .to_string(),
    );
    let output = codex_record(
        seconds,
        "response_item",
        &serde_json::json!({"type": "function_call_output", "call_id": call_id, "output": output})
            .to_string(),
    );
    format!("{call}\n{output}")
}

#[test]
fn empty_result_of_message_to_agent_doesnt_show_a_row_and_other_results_keep_theirs() {
    let conversation = codex_session_of(&[
        codex_function_call(
            1,
            "call_send",
            "send_message",
            r#"{"target":"/root/scout","message":"Add the dates."}"#,
            "",
        ),
        codex_function_call(
            2,
            "call_followup",
            "followup_task",
            r#"{"target":"/root/scout","message":"One more."}"#,
            "collab tool failed: agent thread limit reached",
        ),
        codex_function_call(
            3,
            "call_shell",
            "shell_command",
            r#"{"command":"cat notes.txt"}"#,
            "",
        ),
    ]);
    let mut expanded_run = test_render_options(ToolDisplayMode::Hidden);
    expanded_run
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));

    for options in [test_render_options(ToolDisplayMode::Full), expanded_run] {
        let rendered = render_parsed_conversation(&conversation, &options);
        let text = rendered_text(&rendered);

        let result_rows: Vec<&str> = text
            .lines()
            .filter(|line| line.trim_start().starts_with("Result"))
            .collect();

        assert!(text.contains("send_message: /root/scout"), "{text}");
        assert!(
            result_rows
                .iter()
                .any(|row| row.ends_with("collab tool failed: agent thread limit reached")),
            "an error result keeps its row: {text}"
        );
        assert_eq!(
            result_rows.len(),
            2,
            "the shell command's empty result keeps its row, the message's doesn't show one: {text}"
        );
        assert!(
            rendered
                .calls
                .iter()
                .all(|call| call.result.is_some() || call.input.id.0.ends_with("id:call_send")),
            "only the message's call is without a result block: {:?}",
            rendered.calls
        );
    }
}

/// A message to an agent and a shell command open at once, the shell
/// command opened first when `shell_first`: their calls, then the message's
/// empty result and the shell command's output.
fn message_and_shell_command_open_together(shell_first: bool) -> ParsedConversation {
    let call = |call_id: &str, name: &str, arguments: &str| {
        codex_record(
            1,
            "response_item",
            &serde_json::json!({"type": "function_call", "call_id": call_id, "name": name, "arguments": arguments})
                .to_string(),
        )
    };
    let output = |call_id: &str, output: &str| {
        codex_record(
            2,
            "response_item",
            &serde_json::json!({"type": "function_call_output", "call_id": call_id, "output": output})
                .to_string(),
        )
    };
    let send = call(
        "call_send",
        "send_message",
        r#"{"target":"/root/scout","message":"Add the dates."}"#,
    );
    let shell = call(
        "call_shell",
        "shell_command",
        r#"{"command":"cat notes.txt"}"#,
    );
    let calls = if shell_first {
        [shell, send]
    } else {
        [send, shell]
    };
    let mut lines = Vec::from(calls);
    lines.extend([output("call_send", ""), output("call_shell", "notes")]);
    codex_session_of(&lines)
}

#[test]
fn call_whose_result_is_hidden_doesnt_take_a_lane() {
    let mut expanded_run = test_render_options(ToolDisplayMode::Hidden);
    expanded_run
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));

    for shell_first in [false, true] {
        let conversation = message_and_shell_command_open_together(shell_first);

        let detail =
            render_parsed_conversation(&conversation, &test_render_options(ToolDisplayMode::Full));
        let detail_lanes: Vec<_> = detail
            .detail_calls
            .iter()
            .map(|call| call.rows.lane)
            .collect();
        assert_eq!(
            detail_lanes,
            [None, None],
            "neither call opens beside another in a detail mode, shell first: {shell_first}"
        );

        let run = render_parsed_conversation(&conversation, &expanded_run);
        assert_eq!(
            lanes_of(&run),
            [None, None],
            "neither call opens beside another in an expanded run, shell first: {shell_first}"
        );
    }
}

/// A Codex question call at `seconds` asking `questions`, and its result.
fn codex_question_call(seconds: u32, questions: serde_json::Value) -> String {
    codex_function_call(
        seconds,
        "call_question",
        "request_user_input_async",
        &serde_json::json!({ "questions": questions }).to_string(),
        r#"{"accepted":true}"#,
    )
}

/// The user's message at `seconds` answering question `index` of the
/// question call, quoting `question`.
fn codex_answer(seconds: u32, index: usize, question: &str, answer: &str) -> String {
    let item_id = serde_json::json!(["request_user_input_async", "call_question", index]);
    let replies = serde_json::json!([
        {"answer": answer, "question": question, "questionItemId": item_id.to_string()}
    ]);
    codex_record(
        seconds,
        "response_item",
        &serde_json::json!({"type": "message", "role": "user", "content": [
            {"type": "input_text", "text": format!(
                "<send_user_message_question_reply>\n{replies}\n</send_user_message_question_reply>"
            )},
        ]})
        .to_string(),
    )
}

/// The rows from the question call's `Answer` row to the end of its block,
/// in a detail mode and in an expanded run.
fn answer_rows(conversation: &ParsedConversation) -> [Vec<String>; 2] {
    let mut expanded_run = test_render_options(ToolDisplayMode::Hidden);
    expanded_run
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    [test_render_options(ToolDisplayMode::Full), expanded_run].map(|options| {
        rendered_text(&render_parsed_conversation(conversation, &options))
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("Answer"))
            .take_while(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect()
    })
}

#[test]
fn answer_to_question_shows_under_its_result_with_its_delay() {
    let conversation = codex_session_of(&[
        codex_question_call(
            1,
            serde_json::json!([{"title": "Is it still running?", "options": ["Yes", "No"]}]),
        ),
        codex_answer(50, 0, "Is it still running?", "Yes"),
    ]);

    for rows in answer_rows(&conversation) {
        assert_eq!(rows, ["   Answer │ Yes · 49s later"]);
    }
}

#[test]
fn answers_to_two_questions_arriving_apart_show_numbered_by_their_title() {
    let conversation = codex_session_of(&[
        codex_question_call(
            1,
            serde_json::json!([
                {"title": "Which profile?", "options": ["warm idle", "cold start"]},
                {"title": "Keep recording\nonce warm?"},
            ]),
        ),
        codex_answer(
            40,
            1,
            "Keep recording once warm?",
            "Yes, until I stop it.\nThen save the log.",
        ),
        codex_answer(36, 0, "Which profile?", "warm idle"),
        codex_answer(59, 2, "Something else?", "no title matches"),
    ]);

    for rows in answer_rows(&conversation) {
        assert_eq!(
            rows,
            [
                "   Answer │ 1. warm idle · 35s later",
                "          │ 2. Yes, until I stop it.",
                "          │    Then save the log. · 39s later",
                "          │ no title matches · 58s later",
            ]
        );
    }
}

#[test]
fn wrapped_rows_of_numbered_answer_hang_under_its_text() {
    let conversation = codex_session_of(&[
        codex_question_call(
            1,
            serde_json::json!([{"title": "Which profile?"}, {"title": "Keep recording?"}]),
        ),
        codex_answer(10, 0, "Which profile?", &"idle ".repeat(40)),
    ]);

    for rows in answer_rows(&conversation) {
        assert!(rows[0].starts_with("   Answer │ 1. idle"), "{rows:?}");
        assert!(rows.len() > 1, "the answer wraps: {rows:?}");
        assert!(
            rows[1..].iter().all(|row| {
                let text = row.strip_prefix("          │    ").unwrap_or_default();
                !text.is_empty() && !text.starts_with(' ')
            }),
            "each wrapped row starts under the text: {rows:?}"
        );
    }
}

#[test]
fn answer_is_numbered_by_title_equal_to_its_quote() {
    let conversation = codex_session_of(&[
        codex_question_call(
            1,
            serde_json::json!([
                {"title": "Ship it? Even with the failing test?"},
                {"title": "Ship it?"},
            ]),
        ),
        codex_answer(10, 1, "Ship it?", "No"),
    ]);

    for rows in answer_rows(&conversation) {
        assert_eq!(rows, ["   Answer │ 2. No · 9s later"]);
    }
}

#[test]
fn answer_to_title_over_512_bytes_is_numbered_by_its_truncated_quote() {
    let long_title = format!("Keep recording\nonce warm? {}", "x".repeat(600));
    let codex_quote = format!("Keep recording once warm? {}", "x".repeat(486));
    let conversation = codex_session_of(&[
        codex_question_call(
            1,
            serde_json::json!([{"title": "Ship it?"}, {"title": long_title}]),
        ),
        codex_answer(10, 1, &codex_quote, "Yes"),
    ]);

    for rows in answer_rows(&conversation) {
        assert_eq!(rows, ["   Answer │ 2. Yes · 9s later"]);
    }
}

#[test]
fn unanswered_question_doesnt_show_an_answer_row() {
    let conversation = codex_session_of(&[codex_question_call(
        1,
        serde_json::json!([{"title": "Ship it?"}]),
    )]);

    for rows in answer_rows(&conversation) {
        assert!(rows.is_empty(), "{rows:?}");
    }
}

fn sub_agent_named(nickname: &'static str, lines: Vec<String>) -> NamedSubAgent {
    NamedSubAgent {
        thread: SUB_AGENT_THREAD,
        nickname,
        role: "suite_runner",
        task: "scout",
        lines,
    }
}

#[test]
fn codex_sub_agents_rows_carry_its_nickname() {
    let conversation = codex_session_with_named_sub_agents(&[sub_agent_named(
        "Lorentz the 2nd",
        vec![codex_shell_command(3, "call_1", "cargo test")],
    )]);
    let mut details = test_render_options(ToolDisplayMode::Truncated);
    details.show_thinking = true;

    let summary = rendered_text(&render_parsed_conversation(
        &conversation,
        &sub_agent_summary_options(),
    ));
    let detail = rendered_text(&render_parsed_conversation(&conversation, &details));

    assert!(
        summary.contains("↳Lorentz² │ Ran 1 shell command"),
        "{summary}"
    );
    assert!(detail.contains("↳Lorentz² │ exec: cargo test"), "{detail}");
    assert!(!detail.contains(SUB_AGENT_LABEL), "{detail}");
}

#[test]
fn concurrent_codex_sub_agents_show_distinct_labels() {
    let conversation = codex_session_with_named_sub_agents(&[
        NamedSubAgent {
            thread: "019f0000-0000-7000-8000-0000000000b2",
            nickname: "Lorentz",
            role: "suite_runner",
            task: "ecm",
            lines: vec![
                codex_shell_command(3, "call_1", "cargo test"),
                codex_shell_command(5, "call_3", "cargo build"),
            ],
        },
        NamedSubAgent {
            thread: "019f0000-0000-7000-8000-0000000000b3",
            nickname: "Galileo",
            role: "suite_runner",
            task: "vdc",
            lines: vec![
                codex_shell_command(4, "call_2", "cargo test"),
                codex_shell_command(6, "call_4", "cargo build"),
            ],
        },
    ]);

    let text = rendered_text(&render_parsed_conversation(
        &conversation,
        &sub_agent_summary_options(),
    ));

    assert_eq!(
        text.matches("↳Lorentz │ Ran 1 shell command").count(),
        2,
        "{text}"
    );
    assert_eq!(
        text.matches("↳Galileo │ Ran 1 shell command").count(),
        2,
        "{text}"
    );
}

#[test]
fn spawn_agent_call_shows_its_launch_settings_and_sub_agent_it_started() {
    let conversation = codex_session_with_named_sub_agents(&[sub_agent_named(
        "Lorentz the 2nd",
        vec![codex_shell_command(3, "call_1", "cargo test")],
    )]);
    let mut options = test_render_options(ToolDisplayMode::Full);
    options.show_thinking = true;

    let text = rendered_text(&render_parsed_conversation(&conversation, &options));

    assert!(
        text.contains("spawn_agent: scout (suite_runner) · fork"),
        "{text}"
    );
    assert!(
        text.contains("Lorentz² (suite_runner) · /root/scout"),
        "{text}"
    );
    assert!(!text.contains("gAAAAA"), "{text}");
    assert!(!text.contains("task_name"), "{text}");
}

/// An agent call with `launch` settings, answered by `output`, the text
/// Codex returns for a `spawn_agent` call.
fn agent_call_answered_by(
    entry_index: usize,
    call_id: &str,
    launch: serde_json::Value,
    output: &str,
) -> [RenderableEntry; 2] {
    [
        tool_use_entry(
            entry_index,
            call_id,
            "Task",
            &serde_json::json!({"description": "scout", "launch": launch}).to_string(),
        ),
        RenderableEntry {
            entry_index: entry_index + 1,
            entry: serde_json::from_value(serde_json::json!({
                "type": "user",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": call_id, "content": output}
                ]},
            }))
            .unwrap(),
        },
    ]
}

/// Links holding the calls and answers of `entries` and no sub-agent
/// identity.
fn links_of(entries: &[RenderableEntry]) -> ConversationLinks {
    let mut links = ConversationLinks::default();
    for parsed in entries {
        links.record_entry(&parsed.entry);
    }
    links
}

fn render_with_links(entries: &[RenderableEntry], links: &ConversationLinks) -> String {
    rendered_text(&render_to_end(
        entries,
        links,
        &test_render_options(ToolDisplayMode::Full),
    ))
}

#[test]
fn spawn_agent_result_shows_its_path_alone_without_nicknamed_matching_sub_agent() {
    let entries: Vec<RenderableEntry> = agent_call_answered_by(
        0,
        "call_ghost",
        serde_json::json!({"agent_type": "grunt"}),
        r#"{"task_name":"/root/ghost"}"#,
    )
    .into_iter()
    .chain(agent_call_answered_by(
        2,
        "call_unnamed",
        serde_json::json!({"agent_type": "grunt"}),
        r#"{"task_name":"/root/unnamed"}"#,
    ))
    .collect();
    let mut links = links_of(&entries);
    links.record_identity(
        SUB_AGENT_THREAD,
        &crate::log_entry::SubagentIdentity {
            nickname: None,
            role: Some("grunt".to_owned()),
            agent_path: Some("/root/unnamed".to_owned()),
            agent_id: None,
        },
    );

    let text = render_with_links(&entries, &links);

    assert!(text.contains("/root/ghost"), "{text}");
    assert!(text.contains("/root/unnamed"), "{text}");
    assert!(!text.contains("· /root/"), "{text}");
    assert!(!text.contains("task_name"), "{text}");
}

#[test]
fn spawn_agent_result_with_other_output_shows_whole() {
    let entries = agent_call_answered_by(
        0,
        "call_extra",
        serde_json::json!({"fork_turns": "none"}),
        r#"{"task_name":"/root/extra","note":"queued"}"#,
    );

    let text = render_with_links(&entries, &links_of(&entries));

    assert!(text.contains(r#""note":"queued""#), "{text}");
}

#[test]
fn spawn_agent_result_takes_calls_agent_type_when_sub_agent_records_no_role() {
    let entries = agent_call_answered_by(
        0,
        "call_scout",
        serde_json::json!({"agent_type": "grunt"}),
        r#"{"task_name":"/root/scout"}"#,
    );
    let mut links = links_of(&entries);
    links.record_identity(
        SUB_AGENT_THREAD,
        &crate::log_entry::SubagentIdentity {
            nickname: Some("Lorentz".to_owned()),
            role: None,
            agent_path: Some("/root/scout".to_owned()),
            agent_id: None,
        },
    );

    let text = render_with_links(&entries, &links);

    assert!(text.contains("Lorentz (grunt) · /root/scout"), "{text}");
}

/// The rows of a Codex session whose launches without a task name are each
/// answered by one of `outputs`, as `ToolDisplayMode::Full` shows them.
fn launches_without_task_name_answered_by(outputs: &[serde_json::Value]) -> String {
    let lines: Vec<String> = outputs
        .iter()
        .enumerate()
        .flat_map(|(index, output)| {
            let call = serde_json::json!({
                "type": "function_call",
                "call_id": format!("call_{index}"),
                "name": "spawn_agent",
                "arguments": r#"{"message":"Map the cache."}"#,
            });
            let result = serde_json::json!({
                "type": "function_call_output",
                "call_id": format!("call_{index}"),
                "output": output.to_string(),
            });
            [
                codex_record(1, "response_item", &call.to_string()),
                codex_record(1, "response_item", &result.to_string()),
            ]
        })
        .collect();
    rendered_text(&render_parsed_conversation(
        &codex_session_of(&lines),
        &test_render_options(ToolDisplayMode::Full),
    ))
}

#[test]
fn spawn_agent_result_without_task_name_shows_its_nickname() {
    let text = launches_without_task_name_answered_by(&[
        serde_json::json!({"agent_id": "019f0000-0000-7000-8000-0000000000e1", "nickname": "Hubble"}),
        serde_json::json!({"agent_id": "019f0000-0000-7000-8000-0000000000e2", "nickname": "Hubble the 2nd"}),
    ]);

    assert!(text.contains("Result ┐ Hubble\n"), "{text}");
    assert!(text.contains("Result ┐ Hubble²\n"), "{text}");
    assert!(!text.contains("agent_id"), "{text}");
}

#[test]
fn spawn_agent_result_without_nickname_shows_its_agent_id() {
    let text = launches_without_task_name_answered_by(&[
        serde_json::json!({"agent_id": "019f0000-0000-7000-8000-0000000000e1", "nickname": null}),
        serde_json::json!({"agent_id": "019f0000-0000-7000-8000-0000000000e2"}),
    ]);

    assert!(
        text.contains("Result ┐ 019f0000-0000-7000-8000-0000000000e1\n"),
        "{text}"
    );
    assert!(
        text.contains("Result ┐ 019f0000-0000-7000-8000-0000000000e2\n"),
        "{text}"
    );
}

#[test]
fn spawn_agent_result_with_agent_id_and_other_output_shows_whole() {
    let text = launches_without_task_name_answered_by(&[serde_json::json!({
        "agent_id": "019f0000-0000-7000-8000-0000000000e1",
        "nickname": "Hubble",
        "note": "queued",
    })]);

    assert!(
        text.contains(r#"Result ┐ {"agent_id":"019f0000-0000-7000-8000-0000000000e1""#),
        "{text}"
    );
}

#[test]
fn sub_agents_consecutive_calls_collapse_into_one_expandable_run_row() {
    let entries = sub_agent_run_of_two_commands();
    let rendered = render_parsed_entries(&entries, &sub_agent_summary_options());

    let text = rendered_text(&rendered);
    assert_eq!(text.matches("Ran ").count(), 1, "{text}");
    let row = row_containing(
        &rendered,
        &format!("{SUB_AGENT_LABEL} │ Ran 2 shell commands"),
    );
    let line = &rendered.lines[row];
    assert!(line.tool_output_id.is_some() && line.clickable, "{text}");
}

#[test]
fn subagents_thinking_between_calls_shows_between_two_run_rows() {
    let entries = subagent_commands_around_thinking();
    let rendered = render_parsed_entries(&entries, &sub_agent_summary_options());

    let text = rendered_text(&rendered);
    let run_row = format!("{SUB_AGENT_LABEL} │ Ran 1 shell command");
    assert_eq!(text.matches(&run_row).count(), 2, "{text}");
    let thinking = row_containing(&rendered, "↳Thinking │ Checking the build");
    let first_run = row_containing(&rendered, &run_row);
    let second_run = rendered
        .lines
        .iter()
        .rposition(|line| line_text(line).contains(&run_row))
        .unwrap();
    assert!(
        first_run < thinking && thinking < second_run,
        "the thinking shows between the runs of the calls before and after it:\n{text}"
    );
}

#[test]
fn expanded_sub_agent_run_lists_its_calls() {
    let entries = sub_agent_run_of_two_commands();
    let collapsed = render_parsed_entries(&entries, &sub_agent_summary_options());
    let row = row_containing(&collapsed, "Ran 2 shell commands");
    let run_id = collapsed.lines[row].tool_output_id.clone().unwrap();

    let mut options = sub_agent_summary_options();
    options.expanded_tool_outputs.insert(run_id);
    let expanded = render_parsed_entries(&entries, &options);

    let text = rendered_text(&expanded);
    assert!(text.contains("exec: cargo test"), "{text}");
    assert!(text.contains("exec: cargo build"), "{text}");
    assert_eq!(expanded.calls.len(), 2, "{text}");
}

#[test]
fn sub_agents_run_ends_at_its_reply_and_at_another_agents_entry() {
    let entries = codex_session_with_sub_agent(
        &[codex_reply(8, "parent note")],
        &[
            codex_shell_command(3, "call_1", "cargo test"),
            codex_reply(4, "sub-agent reply"),
            codex_shell_command(5, "call_2", "cargo build"),
            codex_shell_command(6, "call_3", "cargo clippy"),
            codex_shell_command(9, "call_4", "cargo doc"),
        ],
    );
    let rendered = render_parsed_entries(&entries, &sub_agent_summary_options());

    let text = rendered_text(&rendered);
    let run_row = |sentence: &str| format!("{SUB_AGENT_LABEL} │ {sentence}");
    let first_run = row_containing(&rendered, &run_row("Ran 1 shell command"));
    let reply = row_containing(&rendered, "sub-agent reply");
    let second_run = row_containing(&rendered, &run_row("Ran 2 shell commands"));
    let note = row_containing(&rendered, "parent note");
    assert_eq!(text.matches(&run_row("Ran ")).count(), 3, "{text}");
    assert!(first_run < reply && reply < second_run, "{text}");
    assert!(second_run < note, "{text}");
    let third_run = rendered
        .lines
        .iter()
        .rposition(|line| line_text(line).contains(&run_row("Ran 1 shell command")))
        .unwrap();
    assert!(note < third_run, "{text}");
}

#[test]
fn sub_agents_run_row_carries_its_start_time() {
    let entries = sub_agent_run_of_two_commands();
    let mut options = sub_agent_summary_options();
    options.show_timing = true;
    let rendered = render_parsed_entries(&entries, &options);

    let row = row_containing(&rendered, "Ran 2 shell commands");
    let stamp = format_timestamp("2026-08-01T10:00:03.000Z", Zone::System).unwrap();
    assert_eq!(
        rendered.lines[row].spans[0].0.trim(),
        stamp,
        "{}",
        rendered_text(&rendered)
    );
}

/// A Claude session file where sub-agents `a` and `b` run at once: `a`'s
/// call, `b`'s call, `a`'s result, `b`'s result.
fn interleaved_sub_agents_file(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let call = |seconds: u32, agent: &str, command: &str| {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-08-01T10:00:{seconds:02}.000Z","parent_tool_use_id":"toolu_{agent}","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"call_{agent}","name":"Bash","input":{{"command":"{command}"}}}}]}}}}"#
        )
    };
    let result = |seconds: u32, agent: &str| {
        format!(
            r#"{{"type":"user","timestamp":"2026-08-01T10:00:{seconds:02}.000Z","parent_tool_use_id":"toolu_{agent}","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"call_{agent}","content":"{agent} output"}}]}}}}"#
        )
    };
    let path = dir.path().join("interleaved.jsonl");
    let lines = [
        call(1, "a", "cargo test"),
        call(2, "b", "cargo build"),
        result(3, "a"),
        result(4, "b"),
    ];
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    path
}

/// `entries` in `tools·sum` with every run expanded.
fn render_with_every_run_expanded(entries: &[RenderableEntry]) -> RenderedConversation {
    let collapsed = render_parsed_entries(entries, &sub_agent_summary_options());
    let mut options = sub_agent_summary_options();
    options.expanded_tool_outputs.extend(
        collapsed
            .lines
            .iter()
            .filter(|line| line_text(line).contains("Ran 1 shell command"))
            .filter_map(|line| line.tool_output_id.clone()),
    );
    render_parsed_entries(entries, &options)
}

#[test]
fn slash_command_from_system_records_renders_as_from_user_records() {
    use crate::history::format::claude::test_support::{
        SLASH_COMMAND_AS_SYSTEM_RECORDS, SLASH_COMMAND_AS_USER_RECORDS,
    };
    let dir = tempfile::tempdir().unwrap();
    let rendered = |name: &str, records: &[&str]| {
        let path = dir.path().join(name);
        std::fs::write(&path, records.join("\n")).unwrap();
        let entries = read_bare_file(&path).entries;
        rendered_text(&render_parsed_entries(
            &entries,
            &test_render_options(ToolDisplayMode::Full),
        ))
    };

    let from_user_records = rendered("user.jsonl", &SLASH_COMMAND_AS_USER_RECORDS);
    let from_system_records = rendered("system.jsonl", &SLASH_COMMAND_AS_SYSTEM_RECORDS);

    assert_eq!(from_system_records, from_user_records);
    assert!(
        from_system_records.contains("/model"),
        "{from_system_records}"
    );
    assert!(
        from_system_records.contains("Set model to Opus 5"),
        "{from_system_records}"
    );
}

#[test]
fn queued_prompt_renders_as_user_record_holding_its_text() {
    use crate::history::format::claude::test_support::{
        QUEUED_PROMPTS_AS_ATTACHMENTS, QUEUED_PROMPTS_AS_USER_RECORDS,
    };
    let dir = tempfile::tempdir().unwrap();
    let rendered = |name: &str, records: &[&str]| {
        let path = dir.path().join(name);
        std::fs::write(&path, records.join("\n")).unwrap();
        let entries = read_bare_file(&path).entries;
        rendered_text(&render_parsed_entries(
            &entries,
            &test_render_options(ToolDisplayMode::Full),
        ))
    };

    let from_user_records = rendered("user.jsonl", &QUEUED_PROMPTS_AS_USER_RECORDS);
    let from_attachments = rendered("queued.jsonl", &QUEUED_PROMPTS_AS_ATTACHMENTS);

    assert_eq!(from_attachments, from_user_records);
    assert!(
        from_attachments.contains("and run the tests"),
        "{from_attachments}"
    );
}

fn claude_entries(dir: &tempfile::TempDir, records: &[&str]) -> Vec<RenderableEntry> {
    let path = dir.path().join("session.jsonl");
    std::fs::write(&path, records.join("\n")).unwrap();
    read_bare_file(&path).entries
}

#[test]
fn hook_message_naming_no_call_renders_as_hook_row() {
    use crate::history::format::claude::test_support::HOOK_MESSAGE_WITHOUT_A_CALL;
    let dir = tempfile::tempdir().unwrap();
    let entries = claude_entries(&dir, &HOOK_MESSAGE_WITHOUT_A_CALL);

    let text = rendered_text(&render_parsed_entries(
        &entries,
        &test_render_options(ToolDisplayMode::Hidden),
    ));

    assert!(
        text.contains("Hook │ UserPromptSubmit: Run the tests before you finish."),
        "{text}"
    );
}

#[test]
fn ide_diagnostics_render_as_issues_row_with_truncated_expandable_list() {
    use crate::history::format::claude::test_support::{IDE_DIAGNOSTICS, IDE_DIAGNOSTICS_SUMMARY};
    let dir = tempfile::tempdir().unwrap();
    let entries = claude_entries(&dir, &[IDE_DIAGNOSTICS]);
    let mut expanded = test_render_options(ToolDisplayMode::Hidden);
    expanded.expanded_tool_outputs.insert(make_tool_output_id(
        0,
        None,
        0,
        ToolOutputKind::ToolResult,
        Some("task-report"),
    ));

    let truncated = rendered_text(&render_parsed_entries(
        &entries,
        &test_render_options(ToolDisplayMode::Hidden),
    ));
    let expanded = rendered_text(&render_parsed_entries(&entries, &expanded));

    assert!(
        truncated.starts_with(&format!("   Issues │ {IDE_DIAGNOSTICS_SUMMARY}")),
        "{truncated}"
    );
    assert!(truncated.contains("(3 more lines...)"), "{truncated}");
    assert!(!truncated.contains("mismatched types"), "{truncated}");
    assert!(expanded.contains("mismatched types"), "{expanded}");
    assert!(!expanded.contains("more lines"), "{expanded}");
}

#[test]
fn recap_shows_behind_thinking_toggle_for_claude_and_grok() {
    use crate::history::format::claude::test_support::{RECAP_AND_REFUSALS, RECAP_TEXT};
    use crate::history::format::grok::fixture::{envelope, summary, user, write_session};
    const GROK_SESSION: &str = "019a0000-0000-7000-8000-000000000001";
    let dir = tempfile::tempdir().unwrap();
    let claude = claude_entries(&dir, &RECAP_AND_REFUSALS);
    let grok_locator = write_session(
        dir.path(),
        "grok-cwd",
        GROK_SESSION,
        &summary(GROK_SESSION, "/repo", serde_json::json!({})),
        &[
            user(1_000, "fix the parser", 0),
            envelope(
                2_000,
                serde_json::json!({"sessionUpdate": "session_recap", "summary": RECAP_TEXT}),
                serde_json::json!({}),
            ),
        ],
    );
    let grok = read_bare_file(&grok_locator).entries;

    for entries in [claude, grok] {
        let mut options = test_render_options(ToolDisplayMode::Hidden);
        let hidden = rendered_text(&render_parsed_entries(&entries, &options));
        options.show_thinking = true;
        let shown = rendered_text(&render_parsed_entries(&entries, &options));

        assert!(!hidden.contains(RECAP_TEXT), "{hidden}");
        assert!(shown.contains(&format!("Recap │ {RECAP_TEXT}")), "{shown}");
    }
}

#[test]
fn refusal_warning_renders_as_one_notice_row() {
    use crate::history::format::claude::test_support::{RECAP_AND_REFUSALS, REFUSAL_NOTICE_TEXT};
    let dir = tempfile::tempdir().unwrap();
    let entries = claude_entries(&dir, &RECAP_AND_REFUSALS);

    let text = rendered_text(&render_parsed_entries(
        &entries,
        &test_render_options(ToolDisplayMode::Hidden),
    ));

    assert!(
        text.contains(&format!("Notice │ {REFUSAL_NOTICE_TEXT}")),
        "{text}"
    );
    assert_eq!(text.matches("Notice │").count(), 1, "{text}");
}

#[test]
fn expanded_sub_agent_run_shows_its_result_when_another_agents_call_came_between() {
    let dir = tempfile::tempdir().unwrap();
    let path = interleaved_sub_agents_file(&dir);
    let entries = read_bare_file(&path).entries;
    let rendered = render_with_every_run_expanded(&entries);

    let text = rendered_text(&rendered);
    let a_call = row_containing(&rendered, "cargo test");
    let a_result = row_containing(&rendered, "a output");
    let b_run = row_containing(&rendered, "↳b │ Ran 1 shell command");
    let b_result = row_containing(&rendered, "b output");
    assert!(a_call < a_result && a_result < b_run, "{text}");
    assert!(b_run < b_result, "{text}");
    assert_eq!(text.matches("a output").count(), 1, "{text}");
    assert_eq!(text.matches("b output").count(), 1, "{text}");
}

#[test]
fn yanking_interleaved_sub_agent_call_copies_its_own_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = interleaved_sub_agents_file(&dir);
    let conversation = read_bare_file(&path);
    let rendered = render_with_every_run_expanded(&conversation.entries);
    let a_call = rendered
        .calls
        .iter()
        .find(|call| call.input.location.entry_index == 0)
        .expect("a's call is in its expanded run");

    let copied = crate::tui::export::extract_call_text(
        |entry_index| conversation.entry(entry_index),
        a_call.input.location,
        a_call.result.as_ref().map(|result| result.location),
    )
    .unwrap();
    assert!(copied.contains("a output"), "{copied}");
    assert!(!copied.contains("b output"), "{copied}");
}

/// The fork's copy of the parent's `Agent` call and the fork instructions
/// answering it do not show under `↳fork`; the parent's call is the launch's
/// one row.
#[test]
fn fork_launch_doesnt_show_second_started_agent_row_in_summary_mode() {
    use crate::history::format::claude::subagent_launch::test_support::{
        FORK_BOILERPLATE, FORK_TURN, write_launch_session,
    };
    let project = tempfile::tempdir().unwrap();
    let (transcript, subagents) = write_launch_session(project.path());
    let conversation = read_as_viewer(crate::history::Source::Claude, &transcript, &subagents);

    let text = rendered_text(&render_parsed_conversation(
        &conversation,
        &sub_agent_summary_options(),
    ));

    assert!(text.contains(FORK_TURN), "{text}");
    assert!(!text.contains("↳fork │ Started"), "{text}");
    assert!(!text.contains(FORK_BOILERPLATE), "{text}");
}

/// The hand-back shows once, as a `Task` row naming the agent; the
/// sub-agent's call counts as a handed-back report in its run, and neither
/// the reminder nor the later notification's note shows.
#[test]
fn handed_back_report_shows_as_task_row_and_its_call_as_handed_back_report() {
    use crate::history::format::claude::subagent_report::test_support::{
        DELIVERED_NOTE, DESCRIPTION, FRAME_OPENING, REMINDER_TEXT, REPORT_FIRST_LINE,
        write_handback_session,
    };
    let project = tempfile::tempdir().unwrap();
    let (transcript, subagents) = write_handback_session(project.path(), true);
    let conversation = read_as_viewer(crate::history::Source::Claude, &transcript, &subagents);

    let text = rendered_text(&render_parsed_conversation(
        &conversation,
        &sub_agent_summary_options(),
    ));

    assert!(
        text.contains(&format!(
            "Task │ Agent \"{DESCRIPTION}\" handed back its report"
        )),
        "{text}"
    );
    assert!(text.contains(REPORT_FIRST_LINE), "{text}");
    assert!(text.contains("Handed back 1 report"), "{text}");
    for hidden in [FRAME_OPENING, REMINDER_TEXT, DELIVERED_NOTE] {
        assert!(!text.contains(hidden), "{hidden:?} shows:\n{text}");
    }
}

/// With every call shown in full, a delivered hand-back's call is one row and
/// its report shows once, in the `Task` row.
#[test]
fn delivered_handback_call_shows_as_one_row_and_its_report_once() {
    use crate::history::format::claude::subagent_report::test_support::{
        DELIVERED_RESULT, REPORT_FIRST_LINE, write_handback_session,
    };
    let project = tempfile::tempdir().unwrap();
    let (transcript, subagents) = write_handback_session(project.path(), true);
    let conversation = read_as_viewer(crate::history::Source::Claude, &transcript, &subagents);
    let mut options = test_render_options(ToolDisplayMode::Full);
    options.show_thinking = true;

    let text = rendered_text(&render_parsed_conversation(&conversation, &options));

    assert!(
        text.contains("SubagentHandback: report delivered"),
        "{text}"
    );
    assert_eq!(text.matches(REPORT_FIRST_LINE).count(), 1, "{text}");
    assert!(!text.contains(DELIVERED_RESULT), "{text}");
}

#[test]
fn summary_names_what_codex_run_did() {
    let entries = codex_tool_run_entries();
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Ran 1 shell command, edited 1 file, started 1 agent"),
        "{text}"
    );
    assert_eq!(text.matches("Codex").count(), 1);
}

#[test]
fn codex_tool_headers_print_codex_name() {
    let entries = codex_tool_run_entries();
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));
    let text = rendered_text(&rendered);

    for header in [
        "exec: cargo test",
        "apply_patch: src/lib.rs",
        "spawn_agent: scout",
    ] {
        assert!(text.contains(header), "missing {header:?} in:\n{text}");
    }
    assert_eq!(style_of_span(&rendered, "-old").fg, Some(th().diff_remove));
    assert_eq!(style_of_span(&rendered, "+new").fg, Some(th().diff_add));
}

fn kimi_tool_run_entries() -> Vec<RenderableEntry> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wire.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"metadata","protocol_version":"1.5","created_at":1786010400000}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"tool.call","uuid":"6f000000-0000-4000-8000-000000000001","toolCallId":"Bash_0","name":"Bash","args":{"command":"cargo test"}},"time":1786010401000}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"Bash_0","result":{"output":"ok"}},"time":1786010402000}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"tool.call","uuid":"6f000000-0000-4000-8000-000000000002","toolCallId":"Edit_0","name":"Edit","args":{"path":"src/lib.rs","old_string":"old","new_string":"new"}},"time":1786010403000}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"Edit_0","result":{"output":"edited"}},"time":1786010404000}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"tool.call","uuid":"6f000000-0000-4000-8000-000000000003","toolCallId":"Agent_0","name":"Agent","args":{"description":"scout","prompt":"List the modules."}},"time":1786010405000}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"Agent_0","result":{"output":"done"}},"time":1786010406000}"#,
            "\n",
        ),
    )
    .unwrap();
    read_bare_file(&path).entries
}

#[test]
fn summary_names_what_kimi_run_did() {
    let entries = kimi_tool_run_entries();
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Ran 1 shell command, edited 1 file, started 1 agent"),
        "{text}"
    );
    assert_eq!(text.matches("Kimi").count(), 1);
}

#[test]
fn kimi_tool_headers_print_kimi_name() {
    let entries = kimi_tool_run_entries();
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));
    let text = rendered_text(&rendered);

    for header in ["Bash: cargo test", "Edit: src/lib.rs", "Agent: scout"] {
        assert!(text.contains(header), "missing {header:?} in:\n{text}");
    }
    assert_eq!(style_of_span(&rendered, "-old").fg, Some(th().diff_remove));
    assert_eq!(style_of_span(&rendered, "+new").fg, Some(th().diff_add));
}

#[test]
fn kimi_system_text_renders_as_task_hook_and_scheduled_rows_and_shell_call() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wire.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"metadata","protocol_version":"1.5","created_at":1786010400000}"#,
            "\n",
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"<notification id=\"task:bash-1:completed\" category=\"task\" type=\"task.completed\" source_kind=\"background_task\" source_id=\"bash-1\">\nTitle: Background process completed\nSeverity: info\nHeadless trace completed.\n</notification>"}],"origin":{"kind":"task","taskId":"bash-1","status":"completed"}},"time":1786010401000}"#,
            "\n",
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"<hook_result hook_event=\"UserPromptSubmit\">\nPrompt quality: C.\n</hook_result>"}],"origin":{"kind":"hook_result","event":"UserPromptSubmit"}},"time":1786010402000}"#,
            "\n",
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"<cron-fire jobId=\"job-1\" cron=\"0 9 * * *\" recurring=\"true\" coalescedCount=\"1\" stale=\"false\">\n<prompt>\nCheck the build.\n</prompt>\n</cron-fire>"}],"origin":{"kind":"cron_job","jobId":"job-1","cron":"0 9 * * *","recurring":true}},"time":1786010403000}"#,
            "\n",
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"<bash-input>\ngit status\n</bash-input>"}],"origin":{"kind":"shell_command","phase":"input"}},"time":1786010404000}"#,
            "\n",
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"<bash-stdout>nothing to commit</bash-stdout><bash-stderr></bash-stderr>"}],"origin":{"kind":"shell_command","phase":"output"}},"time":1786010405000}"#,
            "\n",
        ),
    )
    .unwrap();
    let entries = read_bare_file(&path).entries;

    let summary = rendered_text(&render_parsed_entries(
        &entries,
        &test_render_options(ToolDisplayMode::Hidden),
    ));
    for row in [
        "Task │ Headless trace completed.",
        "Hook │ UserPromptSubmit: Prompt quality: C.",
        "Scheduled │ Check the build.",
        "You │ Ran 1 shell command",
    ] {
        assert!(summary.contains(row), "missing {row:?} in:\n{summary}");
    }
    for raw in [
        "<notification",
        "Severity:",
        "<hook_result",
        "<cron-fire",
        "<bash-input>",
    ] {
        assert!(!summary.contains(raw), "{raw:?} shows in:\n{summary}");
    }

    let full = rendered_text(&render_parsed_entries(
        &entries,
        &test_render_options(ToolDisplayMode::Full),
    ));
    assert!(full.contains("git status"), "{full}");
    assert!(full.contains("nothing to commit"), "{full}");
}

fn pi_tool_run_entries() -> Vec<RenderableEntry> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"session","version":3,"id":"pi-tools","timestamp":"2026-08-01T10:00:00.000Z","cwd":"/tmp/project"}"#,
            "\n",
            r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-08-01T10:00:01.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
            "\n",
            r#"{"type":"message","id":"t1","parentId":"a1","timestamp":"2026-08-01T10:00:02.000Z","message":{"role":"toolResult","toolCallId":"call_1","toolName":"bash","content":[{"type":"text","text":"ok"}]}}"#,
            "\n",
            r#"{"type":"message","id":"a2","parentId":"t1","timestamp":"2026-08-01T10:00:03.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_2","name":"edit","arguments":{"path":"src/lib.rs","edits":[{"oldText":"old","newText":"new"}]}}]}}"#,
            "\n",
            r#"{"type":"message","id":"t2","parentId":"a2","timestamp":"2026-08-01T10:00:04.000Z","message":{"role":"toolResult","toolCallId":"call_2","toolName":"edit","content":[{"type":"text","text":"edited"}]}}"#,
            "\n",
            r#"{"type":"message","id":"a3","parentId":"t2","timestamp":"2026-08-01T10:00:05.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_3","name":"read","arguments":{"path":"README.md"}}]}}"#,
            "\n",
            r#"{"type":"message","id":"t3","parentId":"a3","timestamp":"2026-08-01T10:00:06.000Z","message":{"role":"toolResult","toolCallId":"call_3","toolName":"read","content":[{"type":"text","text":"readme contents"}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    read_bare_file(&path).entries
}

#[test]
fn summary_names_what_pi_run_did() {
    let entries = pi_tool_run_entries();
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Read 1 file, ran 1 shell command, edited 1 file"),
        "{text}"
    );
    assert_eq!(text.matches("Pi").count(), 1);
}

#[test]
fn pi_tool_headers_print_pi_name() {
    let entries = pi_tool_run_entries();
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));
    let text = rendered_text(&rendered);

    for header in ["bash: cargo test", "edit: src/lib.rs", "read: README.md"] {
        assert!(text.contains(header), "missing {header:?} in:\n{text}");
    }
    assert_eq!(style_of_span(&rendered, "-old").fg, Some(th().diff_remove));
    assert_eq!(style_of_span(&rendered, "+new").fg, Some(th().diff_add));
}

fn omp_tool_run_entries() -> Vec<RenderableEntry> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"title","v":1,"title":"tools fixture","source":"user","updatedAt":"2026-08-01T10:00:00.000Z","pad":""}"#,
            "\n",
            r#"{"type":"session","version":3,"id":"omp-tools","timestamp":"2026-08-01T10:00:00.000Z","cwd":"/tmp/project"}"#,
            "\n",
            r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-08-01T10:00:01.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"bash","arguments":{"command":"cargo test","i":"run the tests"}}]}}"#,
            "\n",
            r#"{"type":"message","id":"t1","parentId":"a1","timestamp":"2026-08-01T10:00:02.000Z","message":{"role":"toolResult","toolCallId":"call_1","toolName":"bash","content":[{"type":"text","text":"ok"}]}}"#,
            "\n",
            r#"{"type":"message","id":"a2","parentId":"t1","timestamp":"2026-08-01T10:00:03.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_2","name":"edit","arguments":{"input":"[src/lib.rs#A1B2]\nINS.POST 3:\n+added\n[README.md#C3D4]\nDEL 1","i":"update regex"}}]}}"#,
            "\n",
            r#"{"type":"message","id":"t2","parentId":"a2","timestamp":"2026-08-01T10:00:04.000Z","message":{"role":"toolResult","toolCallId":"call_2","toolName":"edit","content":[{"type":"text","text":"edited"}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    read_bare_file(&path).entries
}

#[test]
fn summary_names_what_omp_run_did() {
    let entries = omp_tool_run_entries();
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Ran 1 shell command, edited 2 files"),
        "{text}"
    );
    assert_eq!(text.matches("OMP").count(), 1);
}

#[test]
fn omp_edit_shows_one_header_per_file_with_its_rows_coloured() {
    let entries = omp_tool_run_entries();
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));
    let text = rendered_text(&rendered);

    for header in ["bash: cargo test", "edit: src/lib.rs", "edit: README.md"] {
        assert!(text.contains(header), "missing {header:?} in:\n{text}");
    }
    assert!(text.contains("INS.POST 3:"), "{text}");
    assert!(text.contains("DEL 1"), "{text}");
    assert_eq!(style_of_span(&rendered, "+added").fg, Some(th().diff_add));
}

fn opencode_tool_run_entries() -> Vec<RenderableEntry> {
    use crate::history::format::opencode::{fixture, session_ref};

    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("opencode.db");
    let connection = fixture::create_database(&database);
    fixture::insert_session(
        &connection,
        &fixture::SessionSpec {
            id: "ses_tools",
            parent_id: None,
            directory: "/tmp/project",
            title: "fixture generated title",
            created_ms: 1755000100000i64,
            updated_ms: 1755000400000i64,
            archived_ms: None,
        },
    );
    fixture::insert_message(
        &connection,
        "msg_asst",
        "ses_tools",
        1755000200000i64,
        &serde_json::json!({ "role": "assistant", "time": { "created": 1755000200000i64 } }),
    );
    for (part, time_ms, tool, input) in [
        (
            "prt_0001",
            1755000210000i64,
            "bash",
            serde_json::json!({ "command": "cargo test" }),
        ),
        (
            "prt_0002",
            1755000220000i64,
            "edit",
            serde_json::json!({ "filePath": "src/lib.rs", "oldString": "old", "newString": "new" }),
        ),
        (
            "prt_0003",
            1755000230000i64,
            "task",
            serde_json::json!({ "description": "scout", "prompt": "List the modules.", "subagent_type": "explore" }),
        ),
    ] {
        fixture::insert_part(
            &connection,
            part,
            "msg_asst",
            "ses_tools",
            time_ms,
            &serde_json::json!({
                "type": "tool",
                "tool": tool,
                "callID": format!("call_{part}"),
                "state": { "status": "completed", "input": input, "output": "ok" },
            }),
        );
    }
    drop(connection);
    read_bare_file(&session_ref(&database, "ses_tools")).entries
}

#[test]
fn summary_names_what_opencode_run_did() {
    let entries = opencode_tool_run_entries();
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(
        text.contains("Ran 1 shell command, edited 1 file, started 1 agent"),
        "{text}"
    );
    assert_eq!(text.matches("OpenCode").count(), 1);
}

#[test]
fn opencode_tool_headers_print_opencode_name() {
    let entries = opencode_tool_run_entries();
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));
    let text = rendered_text(&rendered);

    for header in [
        "bash: cargo test",
        "edit: src/lib.rs",
        "task (explore): scout",
    ] {
        assert!(text.contains(header), "missing {header:?} in:\n{text}");
    }
    assert_eq!(style_of_span(&rendered, "-old").fg, Some(th().diff_remove));
    assert_eq!(style_of_span(&rendered, "+new").fg, Some(th().diff_add));
}

fn style_of_span<'a>(rendered: &'a RenderedConversation, text: &str) -> &'a LineStyle {
    rendered
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|(span, _)| span == text)
        .map(|(_, style)| style)
        .unwrap_or_else(|| panic!("no span {text:?} in:\n{}", rendered_text(rendered)))
}

#[test]
fn diff_bodies_are_coloured_and_plain_bodies_are_not() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Edit","input":{"file_path":"src/lib.rs","old_string":"old line","new_string":"new line"}},{"type":"tool_use","id":"toolu_2","name":"Agent","input":{"description":"Review","prompt":"- a markdown bullet\n+ not an addition"}}]}}"#,
        ),
    };
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Full));

    assert_eq!(
        style_of_span(&rendered, "-old line").fg,
        Some(th().diff_remove)
    );
    assert_eq!(
        style_of_span(&rendered, "+new line").fg,
        Some(th().diff_add)
    );
    assert_eq!(style_of_span(&rendered, "- a markdown bullet").fg, None);
    assert_eq!(style_of_span(&rendered, "+ not an addition").fg, None);
}

/// A dimmed span draws in `text_muted` whatever its `fg`, so `.fg` alone
/// cannot show that a diff is colored on screen; `dimmed` has to be off too.
fn assert_signed_lines_colored_and_plain_rows_dimmed(rendered: &RenderedConversation) {
    let removed = style_of_span(rendered, "-old line");
    assert_eq!(removed.fg, Some(th().diff_remove));
    assert!(!removed.dimmed);
    let added = style_of_span(rendered, "+new line");
    assert_eq!(added.fg, Some(th().diff_add));
    assert!(!added.dimmed);

    // Inside a batch the header's tool word is split off in colour; the rest
    // of the header stays dimmed either way.
    let header = rendered
        .lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .find(|(span, _)| span.ends_with("src/lib.rs"))
        .map(|(_, style)| style)
        .expect("the Edit header");
    assert!(header.dimmed);
    let plain = style_of_span(rendered, "- a markdown bullet");
    assert_eq!(plain.fg, None);
    assert!(plain.dimmed);
}

#[test]
fn diff_keeps_its_colors_inside_expanded_run_in_summary_mode() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Edit","input":{"file_path":"src/lib.rs","old_string":"old line","new_string":"new line"}},{"type":"tool_use","id":"toolu_2","name":"Agent","input":{"description":"Review","prompt":"- a markdown bullet"}}]}}"#,
        ),
    };
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));

    let rendered = render_parsed_entries(&[entry], &options);

    assert_signed_lines_colored_and_plain_rows_dimmed(&rendered);
}

#[test]
fn subagent_diff_keeps_its_colors() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","parent_tool_use_id":"toolu_parent","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Edit","input":{"file_path":"src/lib.rs","old_string":"old line","new_string":"new line"}},{"type":"tool_use","id":"toolu_2","name":"Agent","input":{"description":"Review","prompt":"- a markdown bullet"}}]}}"#,
        ),
    };
    let mut options = test_render_options(ToolDisplayMode::Full);
    options.show_thinking = true;

    let rendered = render_parsed_entries(&[entry], &options);

    assert_signed_lines_colored_and_plain_rows_dimmed(&rendered);
}

#[test]
fn hidden_tool_mode_coalesces_tool_only_entries_across_results() {
    let entries = tool_summary_entries();
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);

    assert!(text.contains("Searched for 1 pattern, read 1 file, ran 1 shell command"));
    assert_eq!(text.matches("Claude").count(), 1);
    assert!(!text.contains("Result"));
}

#[test]
fn tool_summary_uses_source_agent_label() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Pi","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"bash","input":{"command":"pwd"}}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"result"}]}}"#,
            )
            .unwrap(),
        },
    ];
    let summary_id = make_tool_summary_output_id(0, None);

    let collapsed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let collapsed_text = rendered_text(&collapsed);
    assert!(collapsed_text.contains("Pi"));
    assert!(!collapsed_text.contains("Claude"));

    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.expanded_tool_outputs.insert(summary_id);
    let expanded = render_parsed_entries(&entries, &options);
    let expanded_text = rendered_text(&expanded);
    assert!(expanded_text.contains("Pi"));
    assert!(!expanded_text.contains("Claude"));
}

/// A command the user ran carries their label and completes the sentence it
/// opens, rather than borrowing the agent's `bash:` header.
#[test]
fn user_run_command_reads_as_you_ran_command() {
    let entries = vec![user_shell_entry(0, "call_1", "wc -l .gitignore")];

    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let text = rendered_text(&rendered);
    assert!(text.contains("You"), "{text}");
    assert!(text.contains("ran wc -l .gitignore"), "{text}");
    assert!(!text.contains("bash:"), "{text}");
    assert!(
        text.contains('↓'),
        "the result answers the call above it: {text}"
    );
}

/// Summary mode showed nothing for a user-run command, which owns no run of
/// its own until it opens one.
#[test]
fn user_run_command_collapses_to_run_of_its_own() {
    let entries = vec![user_shell_entry(0, "call_1", "wc -l .gitignore")];

    let collapsed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&collapsed);
    assert!(text.contains("You"), "{text}");
    assert!(text.contains("Ran 1 shell command"), "{text}");
}

/// A run's stamp comes from the entry that opened it, so a user's own run
/// fills the timing column like the agent's.
#[test]
fn user_run_carries_stamp_of_command_that_opened_it() {
    const RAN_AT: &str = "2026-08-31T19:09:19.694Z";
    let mut entry = user_shell_entry(0, "call_1", "wc -l .gitignore");
    let LogEntry::User { timestamp, .. } = &mut entry.entry else {
        panic!("the helper builds a user entry");
    };
    *timestamp = Some(RAN_AT.to_owned());
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;

    let collapsed = render_parsed_entries(&[entry], &options);

    let rendered = rendered_text(&collapsed);
    let summary_row = rendered
        .lines()
        .find(|line| line.contains("Ran 1 shell command"))
        .expect("the run collapses to a summary row");
    let stamp =
        format_timestamp(RAN_AT, Zone::System).expect("the stamp renders in the reader's own zone");
    assert!(
        summary_row.contains(&stamp),
        "the run's row has no stamp: {summary_row:?}"
    );
}

/// The user's own commands and the agent's calls collapse under their own
/// labels, however they interleave.
#[test]
fn user_run_command_does_not_join_agents_run() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Pi","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"bash","tool":"shell","input":{"command":"pwd"}}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"/tmp"}]}}"#,
            )
            .unwrap(),
        },
        user_shell_entry(2, "call_1", "wc -l .gitignore"),
    ];

    let collapsed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&collapsed);
    assert_eq!(
        text.matches("Ran 1 shell command").count(),
        2,
        "one run each, not one run of two commands: {text}"
    );
    assert!(text.contains("Pi"), "{text}");
    assert!(text.contains("You"), "{text}");
}

/// A standalone result names its tool, so the row heads the result with it.
#[test]
fn received_tool_result_names_its_tool() {
    let entries = vec![received_result_entry(0, "send_message_to_thread")];

    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let text = rendered_text(&rendered);
    let rows = text
        .lines()
        .skip_while(|line| !line.contains("send_message_to_thread"))
        .take(2)
        .collect::<Vec<_>>();

    assert_eq!(
        rows.len(),
        2,
        "the tool heads the result on a row of its own: {text}"
    );
    assert!(rows[0].contains("Result"), "{text}");
    assert!(
        rows[1].contains("delegated task"),
        "the body keeps its own rows: {text}"
    );
}

/// Summary mode showed nothing for a standalone result: with no call above
/// it, it joined no run.
#[test]
fn received_tool_result_collapses_under_session_agent() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Codex","message":{"role":"assistant","content":[{"type":"text","text":"working"}]}}"#,
            )
            .unwrap(),
        },
        received_result_entry(1, "send_message_to_thread"),
    ];

    let collapsed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let row = rendered_text(&collapsed);
    let summary_row = row
        .lines()
        .find(|line| line.contains("Received 1 tool result"))
        .expect("the result collapses to a run of its own");
    assert!(
        summary_row.contains("Codex"),
        "a run of received results carries the session's agent, not Claude: {summary_row:?}"
    );
}

/// A run mixing the agent's calls with a result it received names both.
#[test]
fn run_names_calls_it_made_and_results_it_received() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Codex","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"bash","tool":"shell","input":{"command":"pwd"}}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"/tmp"}]}}"#,
            )
            .unwrap(),
        },
        received_result_entry(2, "send_message_to_thread"),
    ];

    let collapsed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&collapsed);
    assert!(
        text.contains("Ran 1 shell command, received 1 tool result"),
        "{text}"
    );
}

/// A user entry holding one standalone result, as the Codex reader builds it.
fn received_result_entry(entry_index: usize, name: &str) -> RenderableEntry {
    RenderableEntry {
        entry_index,
        entry: serde_json::from_str(&format!(
            r#"{{"type":"user","message":{{"role":"user","content":[
                {{"type":"tool_result","tool_use_id":"fco_1","standalone_tool_name":"{name}","content":"delegated task"}}
            ]}}}}"#
        ))
        .unwrap(),
    }
}

/// A user entry holding the command the user ran and what it printed, as the
/// Pi reader builds it.
fn user_shell_entry(entry_index: usize, call_id: &str, command: &str) -> RenderableEntry {
    RenderableEntry {
        entry_index,
        entry: serde_json::from_str(&format!(
            r#"{{"type":"user","message":{{"role":"user","content":[
                {{"type":"tool_use","id":"{call_id}","name":"bash","tool":"user_shell","input":{{"command":"{command}"}}}},
                {{"type":"tool_result","tool_use_id":"{call_id}","content":"4 .gitignore"}}
            ]}}}}"#
        ))
        .unwrap(),
    }
}

#[test]
fn hidden_pi_thinking_allows_clickable_grouped_tool_summary() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Pi","message":{"role":"assistant","content":[{"type":"thinking","thinking":"inspect files","signature":""},{"type":"tool_use","id":"call_1","name":"bash","input":{"command":"pwd"}}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"/tmp/project"}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 2,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Pi","message":{"role":"assistant","content":[{"type":"thinking","thinking":"inspect status","signature":""},{"type":"tool_use","id":"call_2","name":"bash","input":{"command":"git status"}}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 3,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_2","content":"clean"}]}}"#,
            )
            .unwrap(),
        },
    ];
    let summary_id = make_tool_summary_output_id(0, None);

    let collapsed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let collapsed_text = rendered_text(&collapsed);
    assert_eq!(collapsed_text.matches("Pi").count(), 1);
    assert!(
        collapsed
            .lines
            .iter()
            .any(|line| { line.clickable && line.tool_output_id.as_ref() == Some(&summary_id) })
    );

    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.expanded_tool_outputs.insert(summary_id);
    let expanded = render_parsed_entries(&entries, &options);
    let expanded_text = rendered_text(&expanded);
    assert!(expanded_text.contains("pwd"));
    assert!(expanded_text.contains("git status"));
    assert!(expanded_text.contains("/tmp/project"));
    assert!(expanded_text.contains("clean"));
}

#[test]
fn expanded_tool_summary_renders_truncated_details() {
    let entries = tool_summary_entries();
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);

    assert_eq!(
        text.matches("Searched for 1 pattern, read 1 file, ran 1 shell command (expanded):")
            .count(),
        1,
        "{text}"
    );
    assert!(text.contains("Grep: \"one\" in ."));
    assert!(text.contains("Read: src/main.rs"));
    assert!(text.contains("Bash: cargo test"));
    assert!(text.contains("Result"));
    assert!(text.contains("bash result"));
    assert!(rendered.lines.iter().any(|line| {
        line.clickable
            && line.tool_output_id.as_ref() == Some(&make_tool_summary_output_id(0, None))
    }));
}

#[test]
fn expanded_run_heading_is_only_row_with_run_id() {
    let entries = tool_summary_entries();
    let run_id = make_tool_summary_output_id(0, None);
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.expanded_tool_outputs.insert(run_id.clone());
    let rendered = render_parsed_entries(&entries, &options);

    let heading = &rendered.lines[0];
    assert!(
        line_text(heading).ends_with("(expanded):"),
        "{}",
        line_text(heading)
    );
    assert!(heading.clickable);
    assert_eq!(heading.tool_output_id.as_ref(), Some(&run_id));
    assert_eq!(lines_tagged_with(&rendered, &run_id), 1);

    // The first call follows the heading directly and keeps its own id.
    let first_call = &rendered.lines[1];
    assert!(line_text(first_call).contains("Grep: \"one\" in ."));
    assert_eq!(
        first_call.tool_output_id.as_ref(),
        Some(&make_tool_output_id(
            0,
            None,
            0,
            ToolOutputKind::ToolCall,
            Some("toolu_1")
        ))
    );

    assert_eq!(rendered.messages.len(), 1);
    assert_eq!(rendered.messages[0].entry_index, 0);
    assert_eq!(rendered.messages[0].start_line, 0);
}

#[test]
fn expanded_run_records_rows_of_each_call_and_its_result() {
    let entries = tool_summary_entries();
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    let rendered = render_parsed_entries(&entries, &options);

    let ids: Vec<_> = rendered
        .calls
        .iter()
        .map(|call| {
            (
                call.input.id.clone(),
                call.result.as_ref().map(|result| result.id.clone()),
            )
        })
        .collect();
    let call_id = |entry, block, raw| {
        make_tool_output_id(entry, None, block, ToolOutputKind::ToolCall, Some(raw))
    };
    let result_id = |entry, block, raw| {
        make_tool_output_id(entry, None, block, ToolOutputKind::ToolResult, Some(raw))
    };
    assert_eq!(
        ids,
        vec![
            (call_id(0, 0, "toolu_1"), Some(result_id(1, 0, "toolu_1"))),
            (call_id(2, 0, "toolu_2"), None),
            (call_id(2, 1, "toolu_3"), Some(result_id(3, 0, "toolu_3"))),
        ]
    );
    for call in &rendered.calls {
        assert_eq!(
            rendered.lines[call.input.start_line]
                .tool_output_id
                .as_ref(),
            Some(&call.input.id)
        );
    }
    for area in rendered
        .calls
        .iter()
        .flat_map(|call| std::iter::once(&call.input).chain(call.result.as_ref()))
    {
        assert!(area.start_line < area.end_line);
    }
    let bash_result = rendered.calls[2].result.as_ref().unwrap();
    let first_result_row = line_text(&rendered.lines[bash_result.start_line]);
    assert!(first_result_row.contains("Result"), "{first_result_row}");
    assert!(first_result_row.contains("bash result"));
}

#[test]
fn collapsed_run_and_detail_modes_record_no_call_ranges() {
    let entries = tool_summary_entries();
    for mode in [
        ToolDisplayMode::Hidden,
        ToolDisplayMode::Truncated,
        ToolDisplayMode::Full,
    ] {
        let rendered = render_parsed_entries(&entries, &test_render_options(mode));
        assert!(rendered.calls.is_empty(), "{mode:?}");
    }
}

/// A Claude Code batch of interleaved calls as the file holds it: one block
/// per entry, both calls before either result.
fn interleaved_batch_entries() -> Vec<RenderableEntry> {
    vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_a","name":"Edit","input":{"file_path":"a.rs","old_string":"x","new_string":"y"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_b","name":"Edit","input":{"file_path":"b.rs","old_string":"p","new_string":"q"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 2,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_a","content":"done a"}]}}"#,
            )
            .unwrap(),
        },
        RenderableEntry {
            entry_index: 3,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_b","content":"done b"}]}}"#,
            )
            .unwrap(),
        },
    ]
}

fn render_expanded_run(entries: &[RenderableEntry], show_timing: bool) -> RenderedConversation {
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = show_timing;
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    render_parsed_entries(entries, &options)
}

/// The nine cells of the label column, `offset` cells in: 0 with timing
/// off, `TIMESTAMP_WIDTH` with it on.
fn label_column(line: &RenderedLine, offset: usize) -> String {
    cells(line, offset, NAME_WIDTH)
}

/// The three cells of the rule after a label column at `offset`.
fn rule(line: &RenderedLine, offset: usize) -> String {
    cells(line, offset + NAME_WIDTH, 3)
}

fn cells(line: &RenderedLine, from: usize, count: usize) -> String {
    line_text(line).chars().skip(from).take(count).collect()
}

/// A one-row `Read` call.
fn read_call_entry(entry_index: usize, tool_use_id: &str) -> RenderableEntry {
    RenderableEntry {
        entry_index,
        entry: claude_entry(&format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"{tool_use_id}","name":"Read","input":{{"file_path":"src/{tool_use_id}.rs"}}}}]}}}}"#
        )),
    }
}

fn lanes_of(rendered: &RenderedConversation) -> Vec<Option<usize>> {
    rendered.calls.iter().map(|call| call.lane).collect()
}

#[test]
fn interleaved_calls_take_lanes_in_call_order() {
    let batch = render_expanded_run(&interleaved_batch_entries(), false);
    assert_eq!(lanes_of(&batch), vec![Some(0), Some(1)]);
}

#[test]
fn call_never_answered_opens_no_lane() {
    // toolu_1 answered alone; toolu_2 never answered, so toolu_3 is alone too.
    let unanswered_between = render_expanded_run(&tool_summary_entries(), false);
    assert_eq!(lanes_of(&unanswered_between), vec![None, None, None]);

    let unanswered_first = render_expanded_run(
        &[
            read_call_entry(0, "toolu_a"),
            read_call_entry(1, "toolu_b"),
            read_call_entry(2, "toolu_c"),
            tool_result_entry(3, "toolu_b"),
            tool_result_entry(4, "toolu_c"),
        ],
        false,
    );
    assert_eq!(lanes_of(&unanswered_first), vec![None, Some(0), Some(1)]);
}

#[test]
fn connector_joins_each_call_of_batch_to_its_result() {
    let rendered = render_expanded_run(&interleaved_batch_entries(), false);
    let [a, b] = rendered.calls.as_slice() else {
        panic!("two calls expected, got {}", rendered.calls.len());
    };
    let (a_result, b_result) = (a.result.as_ref().unwrap(), b.result.as_ref().unwrap());
    let lines = &rendered.lines;

    let a_anchor = a.input.end_line - 1;
    assert_eq!(label_column(&lines[a_anchor], 0), "   ┌─────");
    assert_eq!(rule(&lines[a_anchor], 0), "─┘ ");
    assert!(
        lines[a_anchor]
            .spans
            .iter()
            .any(|(text, style)| text == "┌─────" && style.fg == lane_color(Some(0))),
        "{:?}",
        lines[a_anchor].spans
    );

    // A's lane crosses B's rows in cell 3, hidden where B's label sits.
    assert_eq!(label_column(&lines[b.input.start_line], 0), "   Claude");
    assert_eq!(label_column(&lines[b.input.start_line + 1], 0), "   │     ");
    let b_anchor = b.input.end_line - 1;
    assert_eq!(label_column(&lines[b_anchor], 0), "   │┌────");
    assert_eq!(rule(&lines[b_anchor], 0), "─┘ ");

    // The blank row above A's result carries A's tip beside B's lane.
    assert_eq!(
        label_column(&lines[a_result.start_line - 1], 0),
        "   ↓│    "
    );
    assert_eq!(label_column(&lines[a_result.start_line], 0), "   Result");
    assert_eq!(rule(&lines[a_result.start_line], 0), " ┐ ");

    assert_eq!(
        label_column(&lines[b_result.start_line - 1], 0),
        "    ↓    "
    );
    assert_eq!(rule(&lines[b_result.start_line], 0), " ┐ ");
}

#[test]
fn one_row_input_anchors_its_connector_on_rule_alone() {
    let rendered = render_expanded_run(&tool_summary_entries(), false);
    let grep = &rendered.calls[0];
    assert_eq!(grep.lane, None);
    assert_eq!(grep.input.end_line - grep.input.start_line, 1);
    let lines = &rendered.lines;

    assert_eq!(label_column(&lines[grep.input.start_line], 0), "   Claude");
    assert_eq!(rule(&lines[grep.input.start_line], 0), " ┤ ");
    let result = grep.result.as_ref().unwrap();
    assert_eq!(label_column(&lines[result.start_line - 1], 0), "   ↓     ");
    assert_eq!(rule(&lines[result.start_line], 0), " ┐ ");
}

#[test]
fn call_without_result_draws_no_connector() {
    let rendered = render_expanded_run(&tool_summary_entries(), false);
    let read = &rendered.calls[1];
    assert!(read.result.is_none());
    assert_eq!(rule(&rendered.lines[read.input.end_line - 1], 0), " │ ");

    let entering = rendered
        .lines
        .iter()
        .filter(|line| rule(line, 0) == " ┐ ")
        .count();
    assert_eq!(entering, 2, "one per call with a result");
}

#[test]
fn call_without_result_has_no_gap() {
    let rendered = render_expanded_run(&tool_summary_entries(), false);
    let read = &rendered.calls[1];
    assert!(read.result.is_none());
    assert!(read.input_to_result_gap().is_empty());
}

#[test]
fn connectors_sit_after_timing_column_when_timing_is_on() {
    let rendered = render_expanded_run(&interleaved_batch_entries(), true);
    let a = &rendered.calls[0];
    let lines = &rendered.lines;

    let a_anchor = a.input.end_line - 1;
    assert_eq!(label_column(&lines[a_anchor], TIMESTAMP_WIDTH), "   ┌─────");
    assert_eq!(rule(&lines[a_anchor], TIMESTAMP_WIDTH), "─┘ ");
    let tip = a.result.as_ref().unwrap().start_line - 1;
    assert_eq!(
        cells(&lines[tip], 0, TIMESTAMP_WIDTH + NAME_WIDTH),
        "          ↓│    "
    );
}

#[test]
fn result_is_labelled_result_without_arrow_in_every_mode() {
    let expanded = render_expanded_run(&interleaved_batch_entries(), false);
    assert!(!rendered_text(&expanded).contains('↳'));
    let result_row = expanded.calls[0].result.as_ref().unwrap().start_line;
    assert_eq!(label_column(&expanded.lines[result_row], 0), "   Result");

    for mode in [ToolDisplayMode::Truncated, ToolDisplayMode::Full] {
        let detail =
            render_parsed_entries(&interleaved_batch_entries(), &test_render_options(mode));
        let text = rendered_text(&detail);
        assert!(text.contains("Result ┐ done a"), "{mode:?}:\n{text}");
        assert!(!text.contains('↳'), "{mode:?}:\n{text}");
    }
}

/// One call with a body, answered before the next call: no batch.
fn sequential_edit_entries() -> Vec<RenderableEntry> {
    vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_a","name":"Edit","input":{"file_path":"a.rs","old_string":"x","new_string":"y"}}]}}"#,
            ),
        },
        tool_result_entry(1, "toolu_a"),
    ]
}

/// `count` interleaved one-row `Read` calls, then their results in call
/// order.
fn batch_of(count: usize) -> Vec<RenderableEntry> {
    let calls = (0..count).map(|i| read_call_entry(i, &format!("toolu_{i}")));
    let results = (0..count).map(|i| tool_result_entry(count + i, &format!("toolu_{i}")));
    calls.chain(results).collect()
}

/// The style of the span covering `cell`, counted from the row's first cell.
fn style_at(line: &RenderedLine, cell: usize) -> &LineStyle {
    let mut next_cell = 0;
    line.spans
        .iter()
        .find_map(|(text, style)| {
            let start = next_cell;
            next_cell += text.chars().count();
            (start <= cell && cell < next_cell).then_some(style)
        })
        .unwrap_or_else(|| panic!("no span covers cell {cell} of {:?}", line_text(line)))
}

/// The style of the rule after a label column at `offset`, whatever glyph a
/// connector left in it.
fn rule_style(line: &RenderedLine, offset: usize) -> &LineStyle {
    style_at(line, offset + NAME_WIDTH)
}

#[test]
fn interleaved_calls_colour_their_rules_and_connectors_by_lane() {
    let rendered = render_expanded_run(&interleaved_batch_entries(), false);
    let palette = th().batch_call_colors;
    let lines = &rendered.lines;
    for (call, expected) in rendered.calls.iter().zip(palette) {
        for area in call.areas() {
            for line in &lines[area.start_line..area.end_line] {
                assert_eq!(
                    rule_style(line, 0).fg,
                    Some(expected),
                    "{}",
                    line_text(line)
                );
            }
        }
        let anchor = &lines[call.input.end_line - 1];
        assert!(
            anchor
                .spans
                .iter()
                .any(|(text, style)| text.starts_with('┌') && style.fg == Some(expected)),
            "{:?}",
            anchor.spans
        );
    }
}

#[test]
fn call_open_alone_draws_its_rule_and_connector_in_rule_grey() {
    let rendered = render_expanded_run(&sequential_edit_entries(), false);
    let call = &rendered.calls[0];
    assert_eq!(call.lane, None);
    let lines = &rendered.lines;
    let rule_grey = LineStyle::colored(th().border);

    // The run's dimmed rule would render lighter than the result's.
    assert_eq!(rule_style(&lines[call.input.start_line], 0), &rule_grey);
    let anchor = &lines[call.input.end_line - 1];
    assert_eq!(rule(anchor, 0), "─┘ ");
    assert_eq!(rule_style(anchor, 0), &rule_grey);
    let result = call.result.as_ref().unwrap();
    assert_eq!(rule(&lines[result.start_line], 0), " ┐ ");
    assert_eq!(rule_style(&lines[result.start_line], 0), &rule_grey);
}

#[test]
fn interleaved_call_colours_its_tool_word() {
    let rendered = render_expanded_run(&interleaved_batch_entries(), false);
    let header = &rendered.lines[rendered.calls[0].input.start_line];
    let (_, word) = header
        .spans
        .iter()
        .find(|(text, _)| text == "Edit:")
        .expect("the tool word in its own span");
    assert_eq!(word.fg, Some(th().batch_call_colors[0]));

    let alone = render_expanded_run(&sequential_edit_entries(), false);
    let header = &alone.lines[alone.calls[0].input.start_line];
    assert!(header.spans.iter().any(|(text, _)| text == "Edit: a.rs"));
}

#[test]
fn palette_repeats_past_its_end() {
    let palette = th().batch_call_colors;
    assert_eq!(lane_color(Some(palette.len())), Some(palette[0]));
}

#[test]
fn seventh_interleaved_call_keeps_its_colour_and_draws_no_connector() {
    let rendered = render_expanded_run(&batch_of(7), false);
    let seventh = &rendered.calls[6];
    assert_eq!(seventh.lane, Some(6));
    let lines = &rendered.lines;
    let palette = th().batch_call_colors;
    let expected = palette[6 % palette.len()];

    assert_eq!(
        rule_style(&lines[seventh.input.start_line], 0).fg,
        Some(expected)
    );
    let result = seventh.result.as_ref().unwrap();
    assert_eq!(rule(&lines[result.start_line], 0), " │ ");
    assert_eq!(rule_style(&lines[result.start_line], 0).fg, Some(expected));

    // The sixth call still fits under the label's last letter.
    let sixth_result = rendered.calls[5].result.as_ref().unwrap();
    assert_eq!(rule(&lines[sixth_result.start_line], 0), " ┐ ");
}

/// The first row whose text holds `text`.
fn row_containing(rendered: &RenderedConversation, text: &str) -> usize {
    rendered
        .lines
        .iter()
        .position(|line| line_text(line).contains(text))
        .unwrap_or_else(|| panic!("no row contains {text:?} in:\n{}", rendered_text(rendered)))
}

#[test]
fn detail_modes_join_each_call_to_its_result() {
    for mode in [ToolDisplayMode::Truncated, ToolDisplayMode::Full] {
        let rendered =
            render_parsed_entries(&interleaved_batch_entries(), &test_render_options(mode));
        let lines = &rendered.lines;

        // Each input ends at its diff's last row.
        let a_anchor = row_containing(&rendered, "+y");
        assert_eq!(label_column(&lines[a_anchor], 0), "   ┌─────", "{mode:?}");
        assert_eq!(rule(&lines[a_anchor], 0), "─┘ ", "{mode:?}");
        let b_anchor = row_containing(&rendered, "+q");
        assert_eq!(label_column(&lines[b_anchor], 0), "   │┌────", "{mode:?}");

        let a_result = row_containing(&rendered, "done a");
        assert_eq!(
            label_column(&lines[a_result - 1], 0),
            "   ↓│    ",
            "{mode:?}"
        );
        assert_eq!(label_column(&lines[a_result], 0), "   Result", "{mode:?}");
        assert_eq!(rule(&lines[a_result], 0), " ┐ ", "{mode:?}");
        let b_result = row_containing(&rendered, "done b");
        assert_eq!(
            label_column(&lines[b_result - 1], 0),
            "    ↓    ",
            "{mode:?}"
        );
        assert_eq!(rule(&lines[b_result], 0), " ┐ ", "{mode:?}");
    }
}

#[test]
fn detail_modes_keep_each_calls_rows_blocks_and_lane() {
    let block = |entry_index| BlockLocation {
        entry_index,
        block_index: 0,
    };
    let rendered = render_parsed_entries(
        &interleaved_batch_entries(),
        &test_render_options(ToolDisplayMode::Truncated),
    );

    let kept: Vec<_> = rendered
        .detail_calls
        .iter()
        .map(|call| (call.input, call.result, call.rows.lane))
        .collect();
    assert_eq!(
        kept,
        [
            (block(0), Some(block(2)), Some(0)),
            (block(1), Some(block(3)), Some(1))
        ],
        "each call keeps its blocks and lane, in the order they were issued"
    );
    let a = &rendered.detail_calls[0].rows;
    assert_eq!(a.input.end - 1, row_containing(&rendered, "+y"));
    assert_eq!(
        a.result.as_ref().map(|result| result.start),
        Some(row_containing(&rendered, "done a"))
    );

    let summary = render_parsed_entries(
        &interleaved_batch_entries(),
        &test_render_options(ToolDisplayMode::Hidden),
    );
    assert!(summary.detail_calls.is_empty(), "summary mode keeps none");
}

#[test]
fn interleaved_calls_in_detail_modes_take_their_lane_colours() {
    for mode in [ToolDisplayMode::Truncated, ToolDisplayMode::Full] {
        let rendered =
            render_parsed_entries(&interleaved_batch_entries(), &test_render_options(mode));
        let lines = &rendered.lines;
        let palette = th().batch_call_colors;

        for (call, expected) in [("+y", "done a"), ("+q", "done b")]
            .into_iter()
            .zip(palette)
        {
            let (anchor, result) = call;
            assert_eq!(
                rule_style(&lines[row_containing(&rendered, anchor)], 0).fg,
                Some(expected),
                "{mode:?}"
            );
            assert_eq!(
                rule_style(&lines[row_containing(&rendered, result)], 0).fg,
                Some(expected),
                "{mode:?}"
            );
        }

        let header = &lines[row_containing(&rendered, "Edit: b.rs")];
        let (_, word) = header
            .spans
            .iter()
            .find(|(text, _)| text == "Edit:")
            .expect("the tool word in its own span");
        assert_eq!(word.fg, Some(palette[1]), "{mode:?}");
    }
}

#[test]
fn call_alone_in_detail_modes_draws_its_connector_in_rule_grey() {
    let rendered = render_parsed_entries(
        &tool_summary_entries(),
        &test_render_options(ToolDisplayMode::Truncated),
    );
    let lines = &rendered.lines;
    let rule_grey = LineStyle::colored(th().border);

    // Grep is answered before the next call; its one-row input anchors on
    // the rule.
    let grep = row_containing(&rendered, "Grep:");
    assert_eq!(rule(&lines[grep], 0), " ┤ ");
    assert_eq!(rule_style(&lines[grep], 0), &rule_grey);
    let grep_result = row_containing(&rendered, "grep result");
    assert_eq!(label_column(&lines[grep_result - 1], 0), "   ↓     ");
    assert_eq!(label_column(&lines[grep_result], 0), "   Result");
    assert_eq!(rule(&lines[grep_result], 0), " ┐ ");
    assert_eq!(rule_style(&lines[grep_result], 0), &rule_grey);
}

#[test]
fn call_never_answered_draws_no_connector_in_detail_modes() {
    let rendered = render_parsed_entries(
        &tool_summary_entries(),
        &test_render_options(ToolDisplayMode::Truncated),
    );
    let lines = &rendered.lines;

    // Read is never answered, so Bash after it is alone.
    let read = row_containing(&rendered, "Read:");
    assert_eq!(rule(&lines[read], 0), " │ ");
    let bash = row_containing(&rendered, "Bash:");
    assert_eq!(rule(&lines[bash], 0), " ┤ ");
    assert_eq!(
        rule_style(&lines[bash], 0),
        &LineStyle::colored(th().border)
    );
}

/// A batch issued while calls of an earlier batch still await their
/// results, as a fork's calls interleave with the parent's: A, B, C; result
/// A; D (with a body), E; result B; result D; result C; result E.
fn later_batch_beside_open_calls() -> Vec<RenderableEntry> {
    vec![
        read_call_entry(0, "toolu_a"),
        read_call_entry(1, "toolu_b"),
        read_call_entry(2, "toolu_c"),
        tool_result_entry_holding(3, "toolu_a", "done a"),
        RenderableEntry {
            entry_index: 4,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_d","name":"Edit","input":{"file_path":"d.rs","old_string":"x","new_string":"dee"}}]}}"#,
            ),
        },
        read_call_entry(5, "toolu_e"),
        tool_result_entry_holding(6, "toolu_b", "done b"),
        tool_result_entry_holding(7, "toolu_d", "done d"),
        tool_result_entry_holding(8, "toolu_c", "done c"),
        tool_result_entry_holding(9, "toolu_e", "done e"),
    ]
}

/// An expanded run and truncated mode over the same entries, named for
/// assertion messages.
fn expanded_run_and_truncated_mode(
    entries: &[RenderableEntry],
) -> [(&'static str, RenderedConversation); 2] {
    [
        ("expanded run", render_expanded_run(entries, false)),
        (
            "truncated",
            render_parsed_entries(entries, &test_render_options(ToolDisplayMode::Truncated)),
        ),
    ]
}

#[test]
fn later_batch_takes_lanes_right_of_open_calls() {
    let entries = later_batch_beside_open_calls();
    assert_eq!(
        lanes_of(&render_expanded_run(&entries, false)),
        vec![Some(0), Some(1), Some(2), Some(3), Some(4)]
    );

    for (mode, rendered) in expanded_run_and_truncated_mode(&entries) {
        let lines = &rendered.lines;
        let tip_above = |text| row_containing(&rendered, text) - 1;

        // B and C stay open past A's result, so D's `┌─────` starts right
        // of their lanes and E's lane sits right of D's.
        assert_eq!(
            label_column(&lines[tip_above("done a")], 0),
            "   ↓││   ",
            "{mode}"
        );
        let d_anchor = row_containing(&rendered, "+dee");
        assert_eq!(label_column(&lines[d_anchor], 0), "    ││┌──", "{mode}");
        assert_eq!(rule(&lines[d_anchor], 0), "─┘ ", "{mode}");
        assert_eq!(
            label_column(&lines[tip_above("done b")], 0),
            "    ↓│││ ",
            "{mode}"
        );
        assert_eq!(
            label_column(&lines[tip_above("done d")], 0),
            "     │↓│ ",
            "{mode}"
        );
        assert_eq!(
            label_column(&lines[tip_above("done c")], 0),
            "     ↓ │ ",
            "{mode}"
        );
        assert_eq!(
            label_column(&lines[tip_above("done e")], 0),
            "       ↓ ",
            "{mode}"
        );

        let palette = th().batch_call_colors;
        for (result, expected) in ["done a", "done b", "done c", "done d", "done e"]
            .into_iter()
            .zip(palette)
        {
            assert_eq!(
                rule_style(&lines[row_containing(&rendered, result)], 0).fg,
                Some(expected),
                "{mode}: {result}"
            );
        }
    }
}

#[test]
fn call_issued_beside_open_call_takes_next_lane_and_colour() {
    // B still awaits its result when C is issued, so C's lane sits right of
    // B's and C takes that lane's colour.
    let entries = vec![
        read_call_entry(0, "toolu_a"),
        read_call_entry(1, "toolu_b"),
        tool_result_entry_holding(2, "toolu_a", "done a"),
        read_call_entry(3, "toolu_c"),
        tool_result_entry_holding(4, "toolu_b", "done b"),
        tool_result_entry_holding(5, "toolu_c", "done c"),
    ];
    assert_eq!(
        lanes_of(&render_expanded_run(&entries, false)),
        vec![Some(0), Some(1), Some(2)]
    );

    for (mode, rendered) in expanded_run_and_truncated_mode(&entries) {
        let lines = &rendered.lines;
        let palette = th().batch_call_colors;

        let c = row_containing(&rendered, "Read: src/toolu_c.rs");
        assert_eq!(rule(&lines[c], 0), " ┤ ", "{mode}");
        assert_eq!(rule_style(&lines[c], 0).fg, Some(palette[2]), "{mode}");
        let b_result = row_containing(&rendered, "done b");
        assert_eq!(label_column(&lines[b_result - 1], 0), "    ↓│   ", "{mode}");
        let c_result = row_containing(&rendered, "done c");
        assert_eq!(label_column(&lines[c_result - 1], 0), "     ↓   ", "{mode}");
        assert_eq!(
            rule_style(&lines[c_result], 0).fg,
            Some(palette[2]),
            "{mode}"
        );
    }
}

/// Two one-row calls in one entry, answered in one entry: the shape of a
/// source that holds several blocks per entry.
fn two_calls_per_entry() -> Vec<RenderableEntry> {
    vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_a","name":"Read","input":{"file_path":"a.rs"}},{"type":"tool_use","id":"toolu_b","name":"Read","input":{"file_path":"b.rs"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_a","content":"done a"},{"type":"tool_result","tool_use_id":"toolu_b","content":"done b"}]}}"#,
            )
            .unwrap(),
        },
    ]
}

#[test]
fn consecutive_tool_blocks_of_one_entry_are_separated_by_blank_row() {
    let rendered = render_parsed_entries(
        &two_calls_per_entry(),
        &test_render_options(ToolDisplayMode::Truncated),
    );
    let lines = &rendered.lines;
    let a = row_containing(&rendered, "Read: a.rs");
    let b = row_containing(&rendered, "Read: b.rs");
    let a_result = row_containing(&rendered, "done a");
    let b_result = row_containing(&rendered, "done b");
    assert_eq!(b, a + 2, "{}", rendered_text(&rendered));
    assert_eq!(b_result, a_result + 2, "{}", rendered_text(&rendered));

    // The blank rows carry the connectors: A's lane past B's row, and each
    // call's `↓` above its result.
    assert_eq!(rule(&lines[a], 0), " ┤ ");
    assert_eq!(label_column(&lines[a + 1], 0), "   │     ");
    assert_eq!(rule(&lines[b], 0), " ┤ ");
    assert_eq!(label_column(&lines[a_result - 1], 0), "   ↓│    ");
    assert_eq!(rule(&lines[a_result], 0), " ┐ ");
    assert_eq!(label_column(&lines[b_result - 1], 0), "    ↓    ");
    assert_eq!(rule(&lines[b_result], 0), " ┐ ");
}

#[test]
fn subagents_calls_draw_no_connector_in_detail_modes() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","parent_tool_use_id":"toolu_parent","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"a.rs"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","parent_tool_use_id":"toolu_parent","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"done"}]}}"#,
            )
            .unwrap(),
        },
    ];
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&entries, &options);

    let text = rendered_text(&rendered);
    assert!(text.contains("Result │ done"), "{text}");
    for glyph in ['┤', '┘', '┐', '↓'] {
        assert!(!text.contains(glyph), "{text}");
    }
}

#[test]
fn detail_mode_connectors_sit_after_timing_column() {
    let entries = stamped_call(0, "toolu_1", Some(RUN_START), Some("2026-02-04T12:30:05Z"));
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_timing = true;
    let rendered = render_parsed_entries(&entries, &options);
    let lines = &rendered.lines;

    let call = row_containing(&rendered, "Bash: cargo test");
    assert_eq!(rule(&lines[call], TIMESTAMP_WIDTH), " ┤ ");
    let result = row_containing(&rendered, "Result");
    assert_eq!(
        cells(&lines[result - 1], 0, TIMESTAMP_WIDTH + NAME_WIDTH),
        "          ↓     "
    );
    assert_eq!(rule(&lines[result], TIMESTAMP_WIDTH), " ┐ ");
}

#[test]
fn expanded_run_heading_carries_timestamp_and_detail_rows_pad() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","timestamp":"2026-02-04T12:34:56Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            ),
        },
        tool_result_entry(1, "toolu_1"),
    ];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    let rendered = render_parsed_entries(&entries, &options);

    let stamp = &rendered.lines[0].spans[0].0;
    assert_eq!(stamp.len(), TIMESTAMP_WIDTH);
    assert!(stamp.contains(':'), "{stamp:?}");

    let detail_rows: Vec<_> = rendered
        .lines
        .iter()
        .skip(1)
        .filter(|line| !line.spans.is_empty())
        .collect();
    assert!(detail_rows.len() >= 2, "{}", rendered_text(&rendered));
    assert!(detail_rows.iter().all(|line| {
        let first = &line.spans[0].0;
        first.len() == TIMESTAMP_WIDTH && first.trim().is_empty()
    }));
}

/// The widest row in columns. The screen draws the gutter in front of every
/// row, so a row fits a frame when this plus `GUTTER_WIDTH` does.
fn widest_row(rendered: &RenderedConversation) -> usize {
    rendered
        .lines
        .iter()
        .map(|line| line_text(line).chars().count())
        .max()
        .unwrap_or(0)
}

#[test]
fn rows_fill_frame_exactly_with_timestamp_column_shown_and_hidden() {
    const FRAME_WIDTH: usize = 60;
    let long_result = "x".repeat(200);
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","timestamp":"2026-02-04T12:34:56Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(&format!(
                r#"{{"type":"user","timestamp":"2026-02-04T12:35:00Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"{long_result}"}}]}}}}"#
            ))
            .unwrap(),
        },
    ];

    // Both entries carry a timestamp: a block without one renders without
    // the timing column and stops seven columns short of the frame.
    for show_timing in [false, true] {
        let options = RenderOptions {
            tool_display: ToolDisplayMode::Full,
            show_thinking: false,
            show_timing,
            content_width: content_width(FRAME_WIDTH, show_timing),
            revealed_blocks: Default::default(),
            expanded_tool_outputs: BTreeSet::new(),
            can_expand: true,
            today: today(),
            zone: Zone::System,
        };
        let rendered = render_parsed_entries(&entries, &options);

        assert_eq!(
            widest_row(&rendered) + GUTTER_WIDTH,
            FRAME_WIDTH,
            "timing {show_timing}:\n{}",
            rendered_text(&rendered)
        );
    }
}

/// A row's text after the rule, whichever ledger columns precede it; a
/// blank row between blocks has none.
fn row_content(line: &RenderedLine) -> String {
    if line.spans.is_empty() {
        return String::new();
    }
    let rule = line
        .spans
        .iter()
        .position(|(text, _)| text == " │ ")
        .unwrap_or_else(|| panic!("no rule in {:?}", line_text(line)));
    line.spans[rule + 1..]
        .iter()
        .map(|(text, _)| text.as_str())
        .collect()
}

/// The style of a row's text, the span after the ledger columns; `None` for
/// a blank row between blocks.
fn content_style(line: &RenderedLine) -> Option<&LineStyle> {
    line.spans.last().map(|(_, style)| style)
}

/// The rows of text after `indent`, with the indent removed; blank rows are
/// skipped.
fn rows_after_indent(rendered: &RenderedConversation, indent: usize) -> Vec<String> {
    rendered
        .lines
        .iter()
        .map(row_content)
        .filter(|row| !row.is_empty())
        .map(|row| row[indent..].to_string())
        .collect()
}

fn assert_rows_fit(rendered: &RenderedConversation, content_width: usize) {
    for line in &rendered.lines {
        assert!(
            row_content(line).chars().count() <= content_width,
            "wider than {content_width}: {:?}",
            line_text(line)
        );
    }
}

fn words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

#[test]
fn long_diff_line_wraps_in_its_colour_with_its_text_one_column_in() {
    let old = "old ".repeat(50);
    let new = "new ".repeat(50);
    let entry = tool_use_entry(
        0,
        "toolu_1",
        "Edit",
        &format!(r#"{{"file_path":"src/lib.rs","old_string":"{old}","new_string":"{new}"}}"#),
    );
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Full));
    assert_rows_fit(&rendered, 80);

    for (color, sign, word) in [(th().diff_remove, "-", "old"), (th().diff_add, "+", "new")] {
        let rows: Vec<(String, &LineStyle)> = rendered
            .lines
            .iter()
            .filter_map(|line| content_style(line).map(|style| (row_content(line), style)))
            .filter(|(_, style)| style.fg == Some(color))
            .collect();
        assert!(rows.len() >= 3, "{word}: {rows:?}");
        for (_, style) in &rows {
            assert!(!style.dimmed, "{rows:?}");
        }
        let (first, later) = rows.split_first().unwrap();
        assert!(first.0.starts_with(sign), "{rows:?}");
        for (row, _) in later {
            assert!(row.starts_with(&format!(" {word}")), "{rows:?}");
        }
        let text: String = rows.iter().map(|(row, _)| row.as_str()).collect();
        assert_eq!(words(text.strip_prefix(sign).unwrap()), vec![word; 50]);
    }
}

#[test]
fn header_wraps_under_its_value_column_and_shows_whole_when_truncated() {
    let path = format!("/{}", "x".repeat(149));
    let entry = tool_use_entry(
        0,
        "toolu_1",
        "Read",
        &format!(r#"{{"file_path":"{path}"}}"#),
    );
    let rendered =
        render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Truncated));
    assert_rows_fit(&rendered, 80);

    let call_id = make_tool_output_id(0, None, 0, ToolOutputKind::ToolCall, Some("toolu_1"));
    let header_rows: Vec<&RenderedLine> = rendered
        .lines
        .iter()
        .filter(|line| line.tool_output_id.as_ref() == Some(&call_id))
        .collect();
    for line in &header_rows {
        assert!(!line.clickable, "{}", line_text(line));
    }
    let rows: Vec<String> = header_rows.iter().map(|line| row_content(line)).collect();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].starts_with("Read: /"), "{rows:?}");
    let value_column = "Read: ".len();
    for row in &rows[1..] {
        assert!(row.starts_with(&" ".repeat(value_column)), "{rows:?}");
        assert!(!row[value_column..].starts_with(' '), "{rows:?}");
    }
    let joined: String = rows.iter().map(|row| &row[value_column..]).collect();
    assert_eq!(joined, path);
    assert!(!rendered_text(&rendered).contains("more lines"));
}

#[test]
fn shell_command_continues_under_its_first_row() {
    let command = "cargo test --all --locked ".repeat(20);
    let entry = || {
        tool_use_entry(
            0,
            "toolu_1",
            "Bash",
            &format!(r#"{{"command":"{command}"}}"#),
        )
    };
    let value_column = "Bash: ".len();

    let truncated =
        render_parsed_entries(&[entry()], &test_render_options(ToolDisplayMode::Truncated));
    assert_rows_fit(&truncated, 80);
    let rows: Vec<String> = truncated.lines.iter().map(row_content).collect();
    assert!(rows[0].starts_with("Bash: cargo test"), "{rows:?}");
    for row in &rows[1..=TRUNCATED_BODY_LINES] {
        assert!(row.starts_with("      "), "no blank row: {rows:?}");
        assert!(!row[value_column..].starts_with(' '), "{rows:?}");
    }
    let indicator = TRUNCATED_BODY_LINES + 1;
    assert!(rows[indicator].starts_with("      ("), "{rows:?}");
    assert!(rows[indicator].ends_with(" more lines...)"), "{rows:?}");
    assert!(truncated.lines[indicator].clickable);

    let full = render_parsed_entries(&[entry()], &test_render_options(ToolDisplayMode::Full));
    let text = rows_after_indent(&full, value_column).join(" ");
    assert_eq!(words(&text), words(&command));
    assert!(!rendered_text(&full).contains("more lines"));
}

#[test]
fn long_summary_row_wraps_and_every_row_carries_runs_id() {
    let entries = tool_summary_entries();
    let run_id = make_tool_summary_output_id(0, None);
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.content_width = 40;
    let rendered = render_parsed_entries(&entries, &options);
    assert_rows_fit(&rendered, 40);

    let heading: Vec<&RenderedLine> = rendered
        .lines
        .iter()
        .filter(|line| line.tool_output_id.as_ref() == Some(&run_id))
        .collect();
    assert_eq!(heading.len(), 2, "{}", rendered_text(&rendered));
    assert!(heading.iter().all(|line| line.clickable));
    assert!(line_text(heading[1]).starts_with(&" ".repeat(NAME_WIDTH)));
    let text: String = heading.iter().map(|line| row_content(line) + " ").collect();
    assert_eq!(
        words(&text),
        words("Searched for 1 pattern, read 1 file, ran 1 shell command")
    );
}

#[test]
fn long_agent_prompt_wraps_uncoloured_after_blank_row() {
    let prompt = "word ".repeat(40);
    let entry = tool_use_entry(
        0,
        "toolu_1",
        "Agent",
        &format!(r#"{{"description":"Review","prompt":"{prompt}"}}"#),
    );
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Full));
    assert_rows_fit(&rendered, 80);

    let rows: Vec<String> = rendered.lines.iter().map(row_content).collect();
    assert_eq!(rows[0], "Agent: Review");
    assert_eq!(rows[1], "");
    let body: Vec<&RenderedLine> = rendered.lines[2..]
        .iter()
        .filter(|line| !row_content(line).is_empty())
        .collect();
    assert!(body.len() >= 3, "{rows:?}");
    for line in &body {
        let style = content_style(line).unwrap();
        assert_eq!(style.fg, None);
        assert!(style.dimmed);
        assert!(!row_content(line).starts_with(' '), "flush left: {rows:?}");
    }
}

#[test]
fn truncation_counts_rows_and_click_reveals_rest() {
    // Two source lines: 200 characters wrap to three rows, 100 to two.
    let prompt = format!("{}\\n{}", "word ".repeat(40), "word ".repeat(20));
    let entry = || {
        tool_use_entry(
            0,
            "toolu_1",
            "Agent",
            &format!(r#"{{"description":"Review","prompt":"{prompt}"}}"#),
        )
    };
    let call_id = make_tool_output_id(0, None, 0, ToolOutputKind::ToolCall, Some("toolu_1"));
    let clickable_rows = |rendered: &RenderedConversation| -> Vec<String> {
        let clickable: Vec<&RenderedLine> = rendered
            .lines
            .iter()
            .filter(|line| line.clickable)
            .collect();
        for line in &clickable {
            assert_eq!(line.tool_output_id.as_ref(), Some(&call_id));
        }
        clickable.iter().map(|line| row_content(line)).collect()
    };

    let truncated =
        render_parsed_entries(&[entry()], &test_render_options(ToolDisplayMode::Truncated));
    let rows = clickable_rows(&truncated);
    assert_eq!(rows.len(), TRUNCATED_BODY_LINES + 1, "{rows:?}");
    assert_eq!(rows[TRUNCATED_BODY_LINES], "(2 more lines...)");

    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.expanded_tool_outputs.insert(call_id.clone());
    let expanded = render_parsed_entries(&[entry()], &options);
    let rows = clickable_rows(&expanded);
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert!(!rendered_text(&expanded).contains("more lines"));
}

/// A Claude Code call writing `content` to `notes/plan.md`.
fn write_call_entry(content: &str) -> RenderableEntry {
    let input = serde_json::json!({"file_path": "notes/plan.md", "content": content});
    tool_use_entry(0, "toolu_1", "Write", &input.to_string())
}

/// The rows of `entry` rendered in `tool_display`, without trailing blank rows.
fn call_rows_in(entry: RenderableEntry, tool_display: ToolDisplayMode) -> Vec<String> {
    let rendered = render_parsed_entries(&[entry], &test_render_options(tool_display));
    let mut rows: Vec<String> = rendered.lines.iter().map(row_content).collect();
    while rows.last().is_some_and(String::is_empty) {
        rows.pop();
    }
    rows
}

#[test]
fn write_call_shows_the_content_it_wrote_as_plain_lines_below_its_header() {
    let entry = write_call_entry("# Plan\n- drop the old step\n+ keep the new one\n");
    let rendered = render_parsed_entries(&[entry], &test_render_options(ToolDisplayMode::Full));

    let rows: Vec<String> = rendered.lines.iter().map(row_content).collect();
    assert_eq!(
        rows[..5],
        [
            "Write: notes/plan.md",
            "",
            "# Plan",
            "- drop the old step",
            "+ keep the new one"
        ],
        "the content shows as written, without `+` markers"
    );
    for line in &rendered.lines[2..5] {
        assert_eq!(
            content_style(line).unwrap().fg,
            None,
            "a written line isn't coloured as a diff line: {:?}",
            row_content(line)
        );
    }
}

#[test]
fn long_written_file_is_truncated_whole_or_collapsed_by_tools_mode() {
    let lines: Vec<String> = (1..=TRUNCATED_BODY_LINES + 4)
        .map(|n| format!("line {n}"))
        .collect();
    let content = lines.join("\n") + "\n";

    let truncated = call_rows_in(write_call_entry(&content), ToolDisplayMode::Truncated);
    assert_eq!(
        truncated[2..],
        lines[..TRUNCATED_BODY_LINES]
            .iter()
            .cloned()
            .chain(["(4 more lines...)".to_owned()])
            .collect::<Vec<_>>(),
        "truncated mode shows the first lines and the notice"
    );

    let full = call_rows_in(write_call_entry(&content), ToolDisplayMode::Full);
    assert_eq!(full[2..], lines, "full mode shows every line");

    let summary = rendered_text(&render_parsed_entries(
        &[write_call_entry(&content)],
        &test_render_options(ToolDisplayMode::Hidden),
    ));
    assert!(
        summary.contains("Wrote 1 file") && !summary.contains("line 1"),
        "summary mode collapses the call into its run's row:\n{summary}"
    );
}

#[test]
fn write_of_empty_file_shows_its_header_alone() {
    let rendered = render_parsed_entries(
        &[write_call_entry("")],
        &test_render_options(ToolDisplayMode::Full),
    );
    let rows: Vec<String> = rendered.lines.iter().map(row_content).collect();
    assert_eq!(
        rows,
        ["Write: notes/plan.md", ""],
        "the header, then the blank row after the message"
    );
}

#[test]
fn result_one_line_over_its_limit_renders_every_line_without_indicator() {
    let content = (1..=TRUNCATED_RESULT_LINES + 1)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\\n");
    let entries = vec![
        tool_use_entry(0, "toolu_1", "Bash", r#"{"command":"ls"}"#),
        tool_result_entry_holding(1, "toolu_1", &content),
    ];
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let text = rendered_text(&rendered);
    for n in 1..=TRUNCATED_RESULT_LINES + 1 {
        assert!(text.contains(&format!("line {n}")), "{text}");
    }
    assert!(!text.contains("more lines"), "{text}");
    assert!(rendered.lines.iter().all(|line| !line.clickable), "{text}");
}

#[test]
fn result_ending_in_newline_one_line_over_its_limit_shows_whole() {
    let content = (1..=TRUNCATED_RESULT_LINES + 1)
        .map(|n| format!("line {n}\\n"))
        .collect::<String>();
    let entries = vec![
        tool_use_entry(0, "toolu_1", "Bash", r#"{"command":"ls"}"#),
        tool_result_entry_holding(1, "toolu_1", &content),
    ];
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let text = rendered_text(&rendered);
    assert!(
        text.contains(&format!("line {}", TRUNCATED_RESULT_LINES + 1)),
        "{text}"
    );
    assert!(!text.contains("more lines"), "{text}");
}

#[test]
fn result_blank_lines_are_trimmed_only_at_ends() {
    let entries = vec![tool_result_entry_holding(
        0,
        "toolu_1",
        "\\n  \\nfirst\\n\\nlast\\n\\n",
    )];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Full));

    let first = row_containing(&rendered, "Result │ first");
    let result_rows: Vec<String> = rendered.lines[first..]
        .iter()
        .filter(|line| !line.spans.is_empty())
        .map(row_content)
        .collect();
    assert_eq!(
        result_rows,
        ["first", "", "last"],
        "{}",
        rendered_text(&rendered)
    );
}

#[test]
fn wrapped_header_inside_batch_keeps_its_coloured_tool_word() {
    let path = format!("src/{}.rs", "x".repeat(100));
    let mut entries = interleaved_batch_entries();
    entries[0] = tool_use_entry(
        0,
        "toolu_a",
        "Edit",
        &format!(r#"{{"file_path":"{path}","old_string":"x","new_string":"y"}}"#),
    );
    let rendered = render_expanded_run(&entries, false);

    let start = rendered.calls[0].input.start_line;
    let (_, word) = rendered.lines[start]
        .spans
        .iter()
        .find(|(text, _)| text == "Edit:")
        .expect("the tool word in its own span");
    assert_eq!(word.fg, Some(th().batch_call_colors[0]));
    assert!(
        row_content(&rendered.lines[start + 1]).starts_with("      "),
        "{}",
        rendered_text(&rendered)
    );
}

#[test]
fn subagent_result_wraps_at_content_width() {
    let value = "x".repeat(400);
    let entry = RenderableEntry {
        entry_index: 0,
        entry: serde_json::from_str(&format!(
            r#"{{"type":"user","parent_tool_use_id":"toolu_parent","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":{{"text":"{value}"}}}}]}}}}"#
        ))
        .unwrap(),
    };
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&[entry], &options);
    assert_rows_fit(&rendered, 80);

    let text = rendered_text(&rendered);
    assert!(text.contains("Result │ {"), "{text}");
    assert!(text.contains(" more lines...)"), "{text}");
    let result_id = make_tool_output_id(
        0,
        Some("toolu_parent"),
        0,
        ToolOutputKind::ToolResult,
        Some("toolu_1"),
    );
    assert_eq!(
        lines_tagged_with(&rendered, &result_id),
        TRUNCATED_RESULT_LINES + 1
    );
}

#[test]
fn subagent_string_result_shows_its_lines_dimmed_beside_result() {
    let entry = RenderableEntry {
        entry_index: 0,
        entry: serde_json::from_str(
            r#"{"type":"user","parent_tool_use_id":"toolu_parent","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"Script completed\nOutput: \"ok\""}]}}"#,
        )
        .unwrap(),
    };
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&[entry], &options);

    let first = row_containing(&rendered, "Result │ Script completed");
    assert_eq!(row_content(&rendered.lines[first + 1]), r#"Output: "ok""#);
    for row in [first, first + 1] {
        for (text, style) in &rendered.lines[row].spans {
            assert!(
                text.trim().is_empty() || style.dimmed,
                "{text:?} is not dimmed"
            );
        }
    }
}

#[test]
fn content_width_of_zero_leaves_every_line_whole() {
    let new = "new ".repeat(50);
    let entry = tool_use_entry(
        0,
        "toolu_1",
        "Edit",
        &format!(r#"{{"file_path":"src/lib.rs","old_string":"old","new_string":"{new}"}}"#),
    );
    let mut options = test_render_options(ToolDisplayMode::Full);
    options.content_width = 0;
    let rendered = render_parsed_entries(&[entry], &options);

    assert!(
        rendered
            .lines
            .iter()
            .any(|line| row_content(line) == format!("+{new}")),
        "{}",
        rendered_text(&rendered)
    );
}

/// A tool call and the result answering it, the pair summary mode folds into
/// one run. A `None` timestamp leaves that entry unstamped.
fn stamped_call(
    first_entry_index: usize,
    tool_use_id: &str,
    called_at: Option<&str>,
    answered_at: Option<&str>,
) -> Vec<RenderableEntry> {
    let stamp = |timestamp: Option<&str>| {
        timestamp.map_or(String::new(), |timestamp| {
            format!(r#""timestamp":"{timestamp}","#)
        })
    };
    let call = format!(
        r#"{{"type":"assistant",{}"message":{{"role":"assistant","content":[{{"type":"tool_use","id":"{tool_use_id}","name":"Bash","input":{{"command":"cargo test"}}}}]}}}}"#,
        stamp(called_at)
    );
    let result = format!(
        r#"{{"type":"user",{}"message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{tool_use_id}","content":"ok"}}]}}}}"#,
        stamp(answered_at)
    );
    vec![
        RenderableEntry {
            entry_index: first_entry_index,
            entry: claude_entry(&call),
        },
        RenderableEntry {
            entry_index: first_entry_index + 1,
            entry: serde_json::from_str(&result).unwrap(),
        },
    ]
}

const RUN_START: &str = "2026-02-04T12:30:00Z";

fn render_run_with_timing(entries: &[RenderableEntry]) -> RenderedConversation {
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;
    render_parsed_entries(entries, &options)
}

#[test]
fn runs_row_ends_with_its_duration_when_timing_is_on() {
    let entries = stamped_call(0, "toolu_1", Some(RUN_START), Some("2026-02-04T12:32:10Z"));
    let rendered = render_run_with_timing(&entries);

    let row = line_text(&rendered.lines[0]);
    assert!(row.ends_with("Ran 1 shell command · 2m"), "{row}");
}

#[test]
fn expanded_runs_heading_carries_duration_before_its_marker() {
    let entries = stamped_call(0, "toolu_1", Some(RUN_START), Some("2026-02-04T12:32:10Z"));
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    let rendered = render_parsed_entries(&entries, &options);

    let heading = line_text(&rendered.lines[0]);
    assert!(
        heading.ends_with("Ran 1 shell command · 2m (expanded):"),
        "{heading}"
    );
    let rows_with_a_duration = rendered
        .lines
        .iter()
        .filter(|line| line_text(line).contains(" · "))
        .count();
    assert_eq!(rows_with_a_duration, 1, "{}", rendered_text(&rendered));
}

#[test]
fn run_shows_no_duration_when_timing_is_off() {
    let entries = stamped_call(0, "toolu_1", Some(RUN_START), Some("2026-02-04T12:32:10Z"));
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&rendered);
    assert!(text.contains("Ran 1 shell command"), "{text}");
    assert!(!text.contains(" · "), "{text}");
}

#[test]
fn short_run_reads_in_seconds_and_long_one_in_hours() {
    for (answered_at, expected) in [
        ("2026-02-04T12:30:40Z", "Ran 1 shell command · 40s"),
        ("2026-02-04T13:35:00Z", "Ran 1 shell command · 1h 5m"),
    ] {
        let entries = stamped_call(0, "toolu_1", Some(RUN_START), Some(answered_at));
        let rendered = render_run_with_timing(&entries);

        let row = line_text(&rendered.lines[0]);
        assert!(row.ends_with(expected), "{row}");
    }
}

#[test]
fn run_ends_at_last_absorbed_entry_that_is_stamped() {
    let mut entries = stamped_call(0, "toolu_1", Some(RUN_START), None);
    entries.extend(stamped_call(
        2,
        "toolu_2",
        Some("2026-02-04T12:31:00Z"),
        None,
    ));
    let rendered = render_run_with_timing(&entries);

    let row = line_text(&rendered.lines[0]);
    assert!(row.ends_with("Ran 2 shell commands · 1m"), "{row}");
}

#[test]
fn run_whose_first_entry_is_unstamped_shows_no_duration() {
    let entries = stamped_call(0, "toolu_1", None, Some("2026-02-04T12:32:10Z"));
    let rendered = render_run_with_timing(&entries);

    let text = rendered_text(&rendered);
    assert!(text.contains("Ran 1 shell command"), "{text}");
    assert!(!text.contains(" · "), "{text}");
}

#[test]
fn subagent_summary_label_parity() {
    // Subagent tool-only assistant followed by its tool-result. The
    // collapsed summary uses the nested ↳ label; the expanded detail
    // rows must use the same nested label, not the literal "Claude".
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","parent_tool_use_id":"toolu_parent_abc","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Grep","input":{"pattern":"one"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","parent_tool_use_id":"toolu_parent_abc","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"grep result"}]}}"#,
            )
            .unwrap(),
        },
    ];
    let expected_label = "↳parent_";
    let summary_id = make_tool_summary_output_id(0, Some("toolu_parent_abc"));

    // Collapsed: subagent label appears, no literal "Claude".
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    let collapsed = render_parsed_entries(&entries, &options);
    let collapsed_text = rendered_text(&collapsed);
    assert!(
        collapsed_text.contains(expected_label),
        "collapsed summary should use nested label: {}",
        collapsed_text
    );
    assert!(
        !collapsed_text.contains("Claude"),
        "collapsed subagent summary should not use literal Claude label: {}",
        collapsed_text
    );

    // Expanded: detail rows must use the same nested label, not "Claude".
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    options.expanded_tool_outputs.insert(summary_id);
    let expanded = render_parsed_entries(&entries, &options);
    let expanded_text = rendered_text(&expanded);
    assert!(
        expanded_text.contains("Grep: \"one\" in ."),
        "expanded detail row should render tool call: {}",
        expanded_text
    );
    assert!(
        expanded_text.contains(expected_label),
        "expanded detail row should use nested label: {}",
        expanded_text
    );
    assert!(
        !expanded_text.contains("Claude"),
        "expanded subagent detail rows must not use literal Claude label: {}",
        expanded_text
    );
}

#[test]
fn hidden_tool_mode_status_label_is_summary() {
    assert_eq!(ToolDisplayMode::Hidden.status_label(), "sum");
}

#[test]
fn tool_output_ids_use_stable_literal_format() {
    assert_eq!(
        make_tool_output_id(0, None, 0, ToolOutputKind::ToolCall, Some("toolu_1")).0,
        "entry:0:parent:top:block:0:kind:call:id:toolu_1"
    );
    assert_eq!(
        make_tool_output_id(
            1,
            Some("toolu_parent"),
            2,
            ToolOutputKind::ToolResult,
            Some("toolu_2"),
        )
        .0,
        "entry:1:parent:toolu_parent:block:2:kind:result:id:toolu_2"
    );
    assert_eq!(
        make_tool_summary_output_id(3, Some("toolu_parent")).0,
        "entry:3:parent:toolu_parent:kind:summary"
    );
}

#[test]
fn parse_conversation_file_preserves_entry_indices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conversation.jsonl");
    std::fs::write(
        &path,
        concat!(
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"first"}}"#,
            "\n",
            "not json\n",
            r#"{"type":"file-history-snapshot","messageId":"m1","snapshot":{},"isSnapshotUpdate":false}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"second"}]}}"#,
            "\n",
        ),
    )
    .unwrap();

    let entries = parse_unattributed_conversation_file(
        crate::history::FOR_FIXTURES,
        &path,
        &crate::history::provider::RootEnvironment::of_process(),
    )
    .unwrap()
    .entries;

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].entry_index, 0);
    assert_eq!(entries[1].entry_index, 2);
}

#[test]
fn show_thinking_controls_subagent_entries() {
    let entries = parsed_conversation(vec![
        (
            0,
            serde_json::from_str(
                r#"{"type":"assistant","parent_tool_use_id":"toolu_parent","message":{"role":"assistant","content":[{"type":"text","text":"subagent text"}]}}"#,
            )
            .unwrap(),
        ),
        (
            1,
            serde_json::from_str(
                r#"{"type":"progress","data":{"type":"agent_progress","agentId":"agent-abcdef123456","message":{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"agent progress text"}]}}}}"#,
            )
            .unwrap(),
        ),
    ].into())
    .entries;
    let hidden = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    assert!(!rendered_text(&hidden).contains("subagent text"));
    assert!(!rendered_text(&hidden).contains("agent progress text"));

    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    let shown = render_parsed_entries(&entries, &options);
    let text = rendered_text(&shown);
    assert!(text.contains("subagent text"));
    assert!(text.contains("agent progress text"));
}

/// An assistant entry containing a call, a text block and a thinking block
/// `THINK_BLOCK`: a sub-agent's when `parent` names the call that launched it.
fn reply_with_call_and_thinking(parent: Option<&str>) -> Vec<RenderableEntry> {
    let mut entry = serde_json::json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "THINK_BLOCK", "signature": "sig"},
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "echo hi"}},
            {"type": "text", "text": "TEXT_BLOCK"}
        ]}
    });
    if let Some(parent) = parent {
        entry["parent_tool_use_id"] = serde_json::json!(parent);
    }
    vec![RenderableEntry {
        entry_index: 0,
        entry: claude_entry(&entry.to_string()),
    }]
}

/// The rows showing `THINK_BLOCK`, each as its spans.
fn thinking_rows(rendered: &RenderedConversation) -> Vec<Vec<(String, LineStyle)>> {
    rendered
        .lines
        .iter()
        .filter(|line| line_text(line).contains("THINK_BLOCK"))
        .map(|line| line.spans.clone())
        .collect()
}

/// `spans`, each dimmed.
fn dimmed_spans(spans: &[(String, LineStyle)]) -> Vec<(String, LineStyle)> {
    spans
        .iter()
        .map(|(text, style)| {
            (
                text.clone(),
                LineStyle {
                    dimmed: true,
                    ..style.clone()
                },
            )
        })
        .collect()
}

#[test]
fn subagents_thinking_row_is_labelled_and_dimmed_with_main_agents_text_style() {
    for tool_display in [
        ToolDisplayMode::Hidden,
        ToolDisplayMode::Truncated,
        ToolDisplayMode::Full,
    ] {
        let mut options = test_render_options(tool_display);
        options.show_thinking = true;
        let main = render_parsed_entries(&reply_with_call_and_thinking(None), &options);
        let sub_agent = render_parsed_entries(
            &reply_with_call_and_thinking(Some("toolu_parent_abc")),
            &options,
        );

        let (main_rows, sub_agent_rows) = (thinking_rows(&main), thinking_rows(&sub_agent));
        let ([main_row], [sub_agent_row]) = (main_rows.as_slice(), sub_agent_rows.as_slice())
        else {
            panic!("{tool_display:?}: each agent's thinking shows in one row");
        };
        assert_eq!(
            sub_agent_row[0],
            (
                "↳Thinking".to_owned(),
                LineStyle {
                    fg: Some(th().accent_dim),
                    dimmed: true,
                    ..LineStyle::default()
                }
            ),
            "{tool_display:?}: a sub-agent's thinking row fills the label column with a \
             dimmed `↳Thinking`"
        );
        assert!(
            sub_agent_row[1].1.dimmed,
            "{tool_display:?}: the row's separator is dimmed"
        );
        assert_eq!(
            sub_agent_row[2..],
            dimmed_spans(&main_row[2..]),
            "{tool_display:?}: the text has the main agent's thinking style, dimmed"
        );
        let text = rendered_text(&sub_agent);
        let text_position = text.find("TEXT_BLOCK").expect("the sub-agent's text shows");
        let thinking_position = text
            .find("THINK_BLOCK")
            .expect("the sub-agent's thinking shows");
        assert!(
            text_position < thinking_position,
            "{tool_display:?}: the thinking row follows the sub-agent's text, as the main \
             agent's does:\n{text}"
        );
        assert_timing_column_unchanged_by_subagents_thinking(tool_display);
    }
}

/// A sub-agent's assistant entry containing a call and a thinking block
/// `thinking`, sent at second 1.
fn subagent_call_and_thinking(thinking: &str) -> Vec<RenderableEntry> {
    let entry = serde_json::json!({
        "type": "assistant",
        "timestamp": "2026-08-01T10:00:01.000Z",
        "parent_tool_use_id": "toolu_parent_abc",
        "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "echo hi"}},
            {"type": "thinking", "thinking": thinking, "signature": "sig"}
        ]}
    });
    vec![RenderableEntry {
        entry_index: 0,
        entry: claude_entry(&entry.to_string()),
    }]
}

/// With the time column shown, the `↳Thinking` row's time column is blank,
/// and the message's other rows are those it shows when its thinking is
/// empty, its time included.
fn assert_timing_column_unchanged_by_subagents_thinking(tool_display: ToolDisplayMode) {
    let mut options = test_render_options(tool_display);
    options.show_thinking = true;
    options.show_timing = true;
    let with_thinking = render_parsed_entries(&subagent_call_and_thinking("THINK_BLOCK"), &options);
    let empty_thinking = render_parsed_entries(&subagent_call_and_thinking(""), &options);

    let thinking_row = row_containing(&with_thinking, "THINK_BLOCK");
    let text = rendered_text(&with_thinking);
    assert!(
        with_thinking.lines[thinking_row].spans[0]
            .0
            .trim()
            .is_empty(),
        "{tool_display:?}: the `↳Thinking` row's time column is blank:\n{text}"
    );
    let other_rows: Vec<String> = with_thinking
        .lines
        .iter()
        .enumerate()
        .filter(|(row, _)| *row != thinking_row)
        .map(|(_, line)| line_text(line))
        .collect();
    let rows_without_thinking: Vec<String> = empty_thinking.lines.iter().map(line_text).collect();
    assert_eq!(
        other_rows, rows_without_thinking,
        "{tool_display:?}: the message's other rows, their times included, don't change"
    );
    if tool_display.is_summary() {
        let stamp = format_timestamp("2026-08-01T10:00:01.000Z", Zone::System).unwrap();
        assert!(
            rows_without_thinking
                .iter()
                .any(|row| row.trim_start().starts_with(&stamp)),
            "the summary row shows the message's time:\n{text}"
        );
    }
}

/// A thinking-only assistant entry at `entry_index`, sent at `second`: a
/// sub-agent's when `parent` names the call that launched it.
fn thinking_entry(
    entry_index: usize,
    second: u32,
    parent: Option<&str>,
    thinking: &str,
) -> RenderableEntry {
    let mut entry = serde_json::json!({
        "type": "assistant",
        "timestamp": format!("2026-08-01T10:00:{second:02}.000Z"),
        "message": {"role": "assistant", "content": [
            {"type": "thinking", "thinking": thinking, "signature": "sig"}
        ]}
    });
    if let Some(parent) = parent {
        entry["parent_tool_use_id"] = serde_json::json!(parent);
    }
    RenderableEntry {
        entry_index,
        entry: claude_entry(&entry.to_string()),
    }
}

#[test]
fn subagents_thinking_above_main_agents_differs_from_it_in_label_and_dimming() {
    let entries = vec![
        thinking_entry(0, 1, Some("toolu_parent_abc"), "SUB_AGENT_THINKING"),
        thinking_entry(1, 2, None, "MAIN_AGENT_THINKING"),
    ];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&entries, &options);

    let row_of = |thinking: &str| &rendered.lines[row_containing(&rendered, thinking)].spans;
    let (sub_agent, main) = (row_of("SUB_AGENT_THINKING"), row_of("MAIN_AGENT_THINKING"));
    let text = rendered_text(&rendered);
    assert_eq!(
        (sub_agent[0].0.as_str(), sub_agent[0].1.dimmed),
        ("↳Thinking", true),
        "{text}"
    );
    assert_eq!(
        (main[0].0.as_str(), main[0].1.dimmed),
        (" Thinking", false),
        "{text}"
    );
    assert!(
        sub_agent[2].1.dimmed && !main[2].1.dimmed,
        "the sub-agent's text is dimmed and the main agent's isn't: {text}"
    );
}

#[test]
fn subagents_thinking_doesnt_show_with_thinking_hidden_in_any_tools_mode() {
    for tool_display in [
        ToolDisplayMode::Hidden,
        ToolDisplayMode::Truncated,
        ToolDisplayMode::Full,
    ] {
        let rendered = render_parsed_entries(
            &reply_with_call_and_thinking(Some("toolu_parent_abc")),
            &test_render_options(tool_display),
        );

        assert!(
            thinking_rows(&rendered).is_empty(),
            "{tool_display:?}: thinking hidden doesn't show the sub-agent's thinking:\n{}",
            rendered_text(&rendered)
        );
    }
}

#[test]
fn sub_agents_skill_load_shows_as_one_skill_row() {
    let entries = parsed_conversation(vec![(
        0,
        serde_json::from_str(
            r#"{"type":"progress","data":{"type":"agent_progress","agentId":"agent-abcdef123456","message":{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Base directory for this skill: /x\n\nReview the diff\n\nRead every changed file."}]}}}}"#,
        )
        .unwrap(),
    )].into())
    .entries;
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&entries, &options);

    let text = rendered_text(&rendered);
    assert!(text.contains("Skill: x"), "{text}");
    assert!(!text.contains("Base directory"), "{text}");
    assert!(!text.contains("Review the diff"), "{text}");
    assert!(!text.contains("Read every changed file."), "{text}");
}

#[test]
fn skill_load_through_skill_call_keeps_its_summary_run_whole() {
    use crate::history::skill_text::test_support::SKILL_CALL_LOAD;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let glob = [
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_glob","name":"Glob","input":{"pattern":"**/*.md"}}]}}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_glob","content":"README.md"}]}}"#,
    ];
    std::fs::write(&path, [&SKILL_CALL_LOAD[..], &glob].concat().join("\n")).unwrap();
    let conversation = parse_unattributed_conversation_file(
        crate::history::FOR_FIXTURES,
        &path,
        &crate::history::provider::RootEnvironment::of_process(),
    )
    .unwrap();

    let rendered =
        render_parsed_conversation(&conversation, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&rendered);
    assert_eq!(rendered.messages.len(), 1, "{text}");
    assert!(
        text.contains("Searched for 1 file pattern, loaded 1 skill"),
        "{text}"
    );
}

#[test]
fn skill_text_with_no_call_or_command_shows_skill_name() {
    use crate::history::skill_text::test_support::SLASH_COMMAND_LOAD;

    let [_, skill_text] = SLASH_COMMAND_LOAD;
    let conversation = parsed_conversation(vec![(0, claude_entry(skill_text))].into());

    let text = rendered_text(&render_parsed_conversation(
        &conversation,
        &test_render_options(ToolDisplayMode::Hidden),
    ));

    assert!(text.contains("Skill: frontend-design"), "{text}");
    assert!(!text.contains("# Frontend Design"), "{text}");
}

#[test]
fn tool_call_metadata_tracks_truncated_and_expanded_state() {
    let input = serde_json::json!({"command":"one\ntwo\nthree\nfour\nfive\nsix"});
    let output_id = make_tool_output_id(0, None, 0, ToolOutputKind::ToolCall, Some("toolu_1"));
    let mut lines = Vec::new();
    render_tool_call(
        &mut lines,
        &ToolCallRenderSpec {
            name: "Bash",
            tool: Tool::Shell,
            input: &input,
            label: "Claude",
            label_color: th().accent_dim,
            dimmed: false,
            tool_word_color: None,
            content_width: 80,
            timing: timing::TimingSlot::Disabled,
            tool_display: ToolDisplayMode::Truncated,
            tool_output_id: &output_id,
            expanded: false,
        },
    );
    assert!(
        lines
            .iter()
            .any(|line| line_text(line).contains("more lines"))
    );
    assert!(
        lines
            .iter()
            .any(|line| line.clickable && line.tool_output_id.as_ref() == Some(&output_id))
    );
    assert!(!lines.iter().any(|line| line_text(line).contains("five")));

    let mut expanded = Vec::new();
    render_tool_call(
        &mut expanded,
        &ToolCallRenderSpec {
            name: "Bash",
            tool: Tool::Shell,
            input: &input,
            label: "Claude",
            label_color: th().accent_dim,
            dimmed: false,
            tool_word_color: None,
            content_width: 80,
            timing: timing::TimingSlot::Disabled,
            tool_display: ToolDisplayMode::Truncated,
            tool_output_id: &output_id,
            expanded: true,
        },
    );
    assert!(
        !expanded
            .iter()
            .any(|line| line_text(line).contains("more lines"))
    );
    assert!(expanded.iter().any(|line| line_text(line).contains("five")));
}

const SEVERAL_COMMANDS_ID: &str = "call_several";

/// The rows of a Codex `exec` call that runs `commands`.
fn several_commands_rows(
    commands: &[&str],
    tool_display: ToolDisplayMode,
    content_width: usize,
    expanded: bool,
) -> Vec<RenderedLine> {
    let input = serde_json::json!({ "commands": commands });
    let output_id = several_commands_output_id();
    let mut lines = Vec::new();
    render_tool_call(
        &mut lines,
        &ToolCallRenderSpec {
            name: "exec",
            tool: Tool::Shell,
            input: &input,
            label: "Codex",
            label_color: th().accent_dim,
            dimmed: false,
            tool_word_color: None,
            content_width,
            timing: timing::TimingSlot::Disabled,
            tool_display,
            tool_output_id: &output_id,
            expanded,
        },
    );
    lines
}

fn several_commands_output_id() -> ToolOutputId {
    make_tool_output_id(
        0,
        None,
        0,
        ToolOutputKind::ToolCall,
        Some(SEVERAL_COMMANDS_ID),
    )
}

fn texts(lines: &[RenderedLine]) -> Vec<String> {
    lines.iter().map(line_text).collect()
}

#[test]
fn shell_call_of_several_commands_shows_each_on_exec_row_under_one_label() {
    let rows = several_commands_rows(
        &[
            "git status --short",
            "cd src\ncargo test",
            "rg -n TODO src --glob '*.rs' --glob '!target'",
        ],
        ToolDisplayMode::Full,
        30,
        false,
    );

    assert_eq!(
        texts(&rows),
        [
            "    Codex │ exec: git status --short",
            "          │ exec: cd src",
            "          │       cargo test",
            "          │ exec: rg -n TODO src --glob",
            "          │       '*.rs' --glob '!target'",
        ]
    );
}

#[test]
fn several_commands_truncate_each_long_command_alone_and_one_click_toggles_all() {
    let long = "one\ntwo\nthree\nfour\nfive\nsix";
    let commands = ["cd src\ncargo test", long, "git log -1"];

    let truncated = several_commands_rows(&commands, ToolDisplayMode::Truncated, 80, false);

    let text = texts(&truncated).join("\n");
    assert!(
        text.contains("exec: cd src"),
        "the short command shows: {text}"
    );
    assert!(
        text.contains("exec: one"),
        "the long command's first row shows: {text}"
    );
    assert!(
        text.contains("four"),
        "the long command's third later row shows: {text}"
    );
    assert!(
        !text.contains("five"),
        "the long command shows 3 later rows: {text}"
    );
    assert!(
        text.contains("exec: git log -1"),
        "the command after the long one shows: {text}"
    );
    let indicator = truncated
        .iter()
        .position(|line| line_text(line).contains("(2 more lines...)"))
        .unwrap_or_else(|| panic!("the long command shows its hidden rows' count: {text}"));
    assert!(
        line_text(&truncated[indicator + 1]).contains("exec: git log -1"),
        "the count sits under the long command, before the next: {text}"
    );
    let id = several_commands_output_id();
    let short_command_row = truncated
        .iter()
        .find(|line| line_text(line).ends_with("cargo test"))
        .unwrap();
    assert!(
        short_command_row.clickable && short_command_row.tool_output_id.as_ref() == Some(&id),
        "a click on a command shown whole also toggles the call: {text}"
    );
    assert!(
        truncated
            .iter()
            .filter(|line| line.clickable)
            .all(|line| line.tool_output_id.as_ref() == Some(&id)),
        "every clickable row toggles the one call"
    );

    let expanded = several_commands_rows(&commands, ToolDisplayMode::Truncated, 80, true);

    let text = texts(&expanded).join("\n");
    assert!(
        text.contains("six"),
        "the expanded call shows the long command's last row: {text}"
    );
    assert!(
        !text.contains("more lines"),
        "the expanded call truncates no command: {text}"
    );
}

#[test]
fn several_commands_each_longer_than_limit_truncate_under_their_own_command() {
    let commands = ["a1\na2\na3\na4\na5\na6", "b1\nb2\nb3\nb4\nb5\nb6\nb7"];

    let rows = several_commands_rows(&commands, ToolDisplayMode::Truncated, 80, false);

    assert_eq!(
        texts(&rows),
        [
            "    Codex │ exec: a1",
            "          │       a2",
            "          │       a3",
            "          │       a4",
            "          │       (2 more lines...)",
            "          │ exec: b1",
            "          │       b2",
            "          │       b3",
            "          │       b4",
            "          │       (3 more lines...)",
        ]
    );
}

#[test]
fn command_one_row_over_limit_shows_whole_after_truncated_command() {
    let commands = ["a1\na2\na3\na4\na5\na6", "b1\nb2\nb3\nb4\nb5"];

    let rows = several_commands_rows(&commands, ToolDisplayMode::Truncated, 80, false);

    assert_eq!(
        texts(&rows),
        [
            "    Codex │ exec: a1",
            "          │       a2",
            "          │       a3",
            "          │       a4",
            "          │       (2 more lines...)",
            "          │ exec: b1",
            "          │       b2",
            "          │       b3",
            "          │       b4",
            "          │       b5",
        ]
    );
}

#[test]
fn summary_row_counts_each_command_of_shell_call_that_runs_several() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Codex","message":{"role":"assistant","content":[{"type":"tool_use","id":"call_1","name":"exec","tool":"shell","input":{"commands":["git status","git log -1","rg -n TODO src"]}}]}}"#,
            )
            .unwrap(),
        },
        tool_result_entry(1, "call_1"),
        RenderableEntry {
            entry_index: 2,
            entry: serde_json::from_str(
                r#"{"type":"assistant","agent":"Codex","message":{"role":"assistant","content":[{"type":"tool_use","id":"call_2","name":"exec","tool":"shell","input":{"command":"cargo test"}}]}}"#,
            )
            .unwrap(),
        },
        tool_result_entry(3, "call_2"),
    ];

    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&rendered);
    assert!(
        text.contains("Ran 4 shell commands"),
        "the three commands of one call and the single command count 4: {text}"
    );
}

#[test]
fn test_format_timestamp() {
    // UTC timestamp with Z suffix
    let ts = "2026-02-04T19:46:38.440Z";
    let result = format_timestamp(ts, Zone::System);
    assert!(result.is_some(), "Should parse UTC timestamp");
    let formatted = result.unwrap();
    // Should be HH:MM format (local time)
    assert_eq!(formatted.len(), 5, "Should be HH:MM format: {}", formatted);
    assert!(
        formatted.contains(':'),
        "Should contain colon: {}",
        formatted
    );

    // Timestamp with timezone offset
    let ts2 = "2026-02-04T14:46:38-05:00";
    let result2 = format_timestamp(ts2, Zone::System);
    assert!(result2.is_some(), "Should parse timestamp with offset");
}

// -----------------------------------------------------------------
// Render regression harness
//
// These tests pin the observable behavior of the rendering pipeline
// (text, span styles, clickability, tool output IDs, message ranges)
// so subsequent refactors of the viewer can detect drift.
// -----------------------------------------------------------------

fn line_style_at<'a>(line: &'a RenderedLine, text: &str) -> &'a LineStyle {
    &line
        .spans
        .iter()
        .find(|(t, _)| t == text)
        .unwrap_or_else(|| panic!("span {:?} not found in line {:?}", text, line_text(line)))
        .1
}

fn user_entry(entry_index: usize, text: &str, timestamp: Option<&str>) -> RenderableEntry {
    let ts_field = match timestamp {
        Some(t) => format!(r#","timestamp":"{}""#, t),
        None => String::new(),
    };
    let json = format!(
        r#"{{"type":"user","message":{{"role":"user","content":"{}"}}{}}}"#,
        text, ts_field
    );
    RenderableEntry {
        entry_index,
        entry: serde_json::from_str(&json).unwrap(),
    }
}

fn assistant_text_entry(
    entry_index: usize,
    text: &str,
    timestamp: Option<&str>,
) -> RenderableEntry {
    let ts_field = match timestamp {
        Some(t) => format!(r#","timestamp":"{}""#, t),
        None => String::new(),
    };
    let json = format!(
        r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}{}}}"#,
        text, ts_field
    );
    RenderableEntry {
        entry_index,
        entry: serde_json::from_str(&json).unwrap(),
    }
}

#[test]
fn message_ranges_track_user_and_assistant_entries() {
    let entries = vec![
        user_entry(0, "Hello", None),
        assistant_text_entry(1, "Hi there", None),
    ];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    // Two messages, each with one content line and one trailing blank.
    assert_eq!(rendered.messages.len(), 2);

    let user = &rendered.messages[0];
    assert_eq!(user.entry_index, 0);
    assert_eq!(user.start_line, 0);
    assert_eq!(user.end_line, 1, "user range excludes trailing blank");

    let assistant = &rendered.messages[1];
    assert_eq!(assistant.entry_index, 1);
    assert_eq!(assistant.start_line, 2);
    assert_eq!(assistant.end_line, 3);

    // Lines: [user, blank, assistant, blank]
    assert_eq!(rendered.lines.len(), 4);
    assert!(rendered.lines[1].spans.is_empty());
    assert!(rendered.lines[3].spans.is_empty());
}

#[test]
fn message_ranges_skip_non_message_entries() {
    // A summary-only entry produces no rendered output and no MessageRange.
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(r#"{"type":"summary","summary":"ignored"}"#).unwrap(),
        },
        user_entry(1, "Hello", None),
    ];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    assert_eq!(rendered.messages.len(), 1);
    assert_eq!(rendered.messages[0].entry_index, 1);
    assert_eq!(rendered.messages[0].start_line, 0);
}

#[test]
fn timing_enabled_renders_timestamp_prefix_span() {
    let entries = vec![user_entry(0, "Hello", Some("2026-02-04T12:34:56Z"))];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;

    let rendered = render_parsed_entries(&entries, &options);
    let first = &rendered.lines[0];
    let ts_span = &first.spans[0].0;

    assert_eq!(
        ts_span.len(),
        TIMESTAMP_WIDTH,
        "timestamp prefix span width: {:?}",
        ts_span
    );
    assert!(
        ts_span.starts_with(' ') && ts_span.ends_with(' ') && ts_span.contains(':'),
        "timestamp prefix should be ' HH:MM ', got {:?}",
        ts_span
    );
}

#[test]
fn timing_disabled_omits_timestamp_prefix_span() {
    let entries = vec![user_entry(0, "Hello", Some("2026-02-04T12:34:56Z"))];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let first = &rendered.lines[0];

    // First span is the right-aligned name column, not a timestamp.
    assert_eq!(first.spans[0].0.trim(), "You");
}

#[test]
fn invalid_timestamp_skips_timestamp_prefix() {
    // Even with show_timing=true, a non-RFC3339 timestamp produces no time prefix.
    let entries = vec![user_entry(0, "Hello", Some("not-a-timestamp"))];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;

    let rendered = render_parsed_entries(&entries, &options);
    let first = &rendered.lines[0];
    assert_eq!(
        first.spans[0].0.trim(),
        "You",
        "first span should be name column, not timestamp"
    );
}

#[test]
fn assistant_continuation_line_aligns_under_timestamp() {
    // Multi-line assistant text should pad continuation lines to the
    // timestamp width so the name column stays aligned.
    let entries = vec![assistant_text_entry(
        0,
        "line one\\n\\nline two",
        Some("2026-02-04T12:34:56Z"),
    )];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_timing = true;

    let rendered = render_parsed_entries(&entries, &options);
    // Expect at least: header line + blank-paragraph + content line.
    let timestamp_span = &rendered.lines[0].spans[0].0;
    assert_eq!(timestamp_span.len(), TIMESTAMP_WIDTH);

    // Find a continuation line (one whose first span is whitespace of TIMESTAMP_WIDTH).
    let has_padded_continuation = rendered.lines.iter().skip(1).any(|line| {
        line.spans
            .first()
            .is_some_and(|(t, _)| t.len() == TIMESTAMP_WIDTH && t.trim().is_empty())
    });
    assert!(
        has_padded_continuation,
        "expected a continuation line padded to TIMESTAMP_WIDTH"
    );
}

#[test]
fn user_label_uses_text_primary_bold() {
    let entries = vec![user_entry(0, "Hello", None)];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let line = &rendered.lines[0];
    let name_text = format!("{:>width$}", "You", width = NAME_WIDTH);
    let style = line_style_at(line, &name_text);

    assert_eq!(style.fg, Some(th().text_primary));
    assert!(style.bold);
    assert!(!style.dimmed);
}

#[test]
fn assistant_label_uses_accent_bold() {
    let entries = vec![assistant_text_entry(0, "Hi", None)];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let line = &rendered.lines[0];
    let name_text = format!("{:>width$}", "Claude", width = NAME_WIDTH);
    let style = line_style_at(line, &name_text);

    assert_eq!(style.fg, Some(th().accent));
    assert!(style.bold);
}

#[test]
fn subagent_assistant_uses_nested_label_when_thinking_shown() {
    let entries = vec![RenderableEntry {
        entry_index: 0,
        entry: serde_json::from_str(
            r#"{"type":"assistant","parent_tool_use_id":"toolu_parent_abc","message":{"role":"assistant","content":[{"type":"text","text":"sub text"}]}}"#,
        )
        .unwrap(),
    }];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;

    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);
    assert!(text.contains("sub text"));
    assert!(
        text.contains('↳'),
        "subagent rows should use the nested-label arrow: {}",
        text
    );
}

#[test]
fn truncated_tool_call_header_carries_expected_tool_output_id() {
    let entries = vec![RenderableEntry {
        entry_index: 7,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_xyz","name":"Bash","input":{"command":"ls"}}]}}"#,
        ),
    }];
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let expected = make_tool_output_id(7, None, 0, ToolOutputKind::ToolCall, Some("toolu_xyz"));
    assert_eq!(
        expected.0,
        "entry:7:parent:top:block:0:kind:call:id:toolu_xyz"
    );
    assert!(
        rendered
            .lines
            .iter()
            .any(|line| line.tool_output_id.as_ref() == Some(&expected)),
        "expected at least one rendered line tagged with the tool output id"
    );
}

#[test]
fn full_tool_mode_lines_are_not_clickable() {
    // The last line wraps, so the rows outnumber the source lines.
    let entries = vec![tool_use_entry(
        0,
        "toolu_1",
        "Bash",
        &format!(
            r#"{{"command":"one\ntwo\nthree\nfour\n{}five"}}"#,
            "word ".repeat(40)
        ),
    )];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Full));

    assert!(
        rendered.lines.iter().all(|line| !line.clickable),
        "Full tool display mode should not produce clickable lines"
    );
    // Body should be fully visible — no truncation indicator.
    let text = rendered_text(&rendered);
    assert!(text.contains("five"));
    assert!(!text.contains("more lines"));
}

#[test]
fn tool_result_string_content_renders_as_text() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"echo hi"}}]}}"#,
            ),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"hello-world-output"}]}}"#,
            )
            .unwrap(),
        },
    ];
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let text = rendered_text(&rendered);
    assert!(
        text.contains("hello-world-output"),
        "tool result string content should render verbatim: {}",
        text
    );
}

fn assistant_with_reordered_blocks_entry() -> RenderableEntry {
    // Source order is intentionally the reverse of the rendered
    // ordering contract (thinking → tool_use → text). The renderer
    // must reorder to text → tool/summary → thinking.
    RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"THINK_BLOCK","signature":"sig"},
                {"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"echo hi"}},
                {"type":"text","text":"TEXT_BLOCK"}
            ]}}"#,
        ),
    }
}

/// Message navigation steps through the blocks of a message's text alone:
/// a tool call and thinking aren't the message's text.
#[test]
fn only_rows_of_message_text_carry_text_block() {
    let entries = vec![assistant_with_reordered_blocks_entry()];
    let mut options = test_render_options(ToolDisplayMode::Full);
    options.show_thinking = true;

    let rendered = render_parsed_entries(&entries, &options);

    let in_text_block: Vec<String> = rendered
        .lines
        .iter()
        .filter(|line| line.text_block_row.is_some())
        .map(RenderedLine::text)
        .collect();
    assert_eq!(
        in_text_block.len(),
        1,
        "one row carries a text block: {in_text_block:?}"
    );
    assert!(in_text_block[0].contains("TEXT_BLOCK"), "{in_text_block:?}");
}

#[test]
fn assistant_block_order_hidden_mode_text_then_summary_then_thinking() {
    let entries = vec![assistant_with_reordered_blocks_entry()];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;

    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);

    let pos_text = text.find("TEXT_BLOCK").expect("text block rendered");
    let pos_thinking = text.find("THINK_BLOCK").expect("thinking block rendered");
    // Hidden mode emits a tool-activity summary row instead of tool calls.
    let pos_summary = text
        .find("shell command")
        .or_else(|| text.find("ran 1"))
        .expect("tool summary row rendered");

    assert!(
        pos_text < pos_summary,
        "text must precede tool summary in Hidden mode: {}",
        text
    );
    assert!(
        pos_summary < pos_thinking,
        "thinking must follow tool summary in Hidden mode: {}",
        text
    );
}

#[test]
fn assistant_block_order_truncated_mode_text_then_tools_then_thinking() {
    let entries = vec![assistant_with_reordered_blocks_entry()];
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_thinking = true;

    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);

    let pos_text = text.find("TEXT_BLOCK").expect("text block rendered");
    let pos_tool = text.find("Bash").expect("tool call rendered");
    let pos_thinking = text.find("THINK_BLOCK").expect("thinking block rendered");

    assert!(
        pos_text < pos_tool,
        "text must precede tool call in Truncated mode: {}",
        text
    );
    assert!(
        pos_tool < pos_thinking,
        "thinking must follow tool call in Truncated mode: {}",
        text
    );
}

#[test]
fn assistant_block_order_full_mode_text_then_tools_then_thinking() {
    let entries = vec![assistant_with_reordered_blocks_entry()];
    let mut options = test_render_options(ToolDisplayMode::Full);
    options.show_thinking = true;

    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);

    let pos_text = text.find("TEXT_BLOCK").expect("text block rendered");
    let pos_tool = text.find("Bash").expect("tool call rendered");
    let pos_thinking = text.find("THINK_BLOCK").expect("thinking block rendered");

    assert!(pos_text < pos_tool, "text must precede tool: {}", text);
    assert!(
        pos_tool < pos_thinking,
        "thinking must follow tool: {}",
        text
    );
}

#[test]
fn fixture_file_round_trip_renders_user_and_assistant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.jsonl");
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"user","message":{"role":"user","content":"hello"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"world"}]}}"#,
            "\n",
        ),
    )
    .unwrap();

    let conversation = parse_unattributed_conversation_file(
        crate::history::FOR_FIXTURES,
        &path,
        &crate::history::provider::RootEnvironment::of_process(),
    )
    .unwrap();
    let rendered =
        render_parsed_conversation(&conversation, &test_render_options(ToolDisplayMode::Hidden));
    let text = rendered_text(&rendered);
    assert!(text.contains("hello"));
    assert!(text.contains("world"));
    assert_eq!(rendered.messages.len(), 2);
}

fn nonblank_line(text: &str) -> RenderedLine {
    RenderedLine::new(vec![(text.to_string(), LineStyle::default())])
}
fn blank_line() -> RenderedLine {
    RenderedLine::new(vec![])
}

#[test]
fn message_range_helper_excludes_trailing_blank() {
    let lines = vec![nonblank_line("hi"), blank_line()];
    let r = message_range_excluding_trailing_blank(&lines, 0, 2, 7).unwrap();
    assert_eq!(r.entry_index, 7);
    assert_eq!(r.start_line, 0);
    assert_eq!(r.end_line, 1);
}

#[test]
fn message_range_helper_returns_none_for_empty_slice() {
    let lines = vec![nonblank_line("hi")];
    assert!(message_range_excluding_trailing_blank(&lines, 1, 1, 0).is_none());
}

#[test]
fn message_range_helper_returns_none_when_only_trailing_blank() {
    let lines = vec![blank_line()];
    assert!(message_range_excluding_trailing_blank(&lines, 0, 1, 0).is_none());
}

// -----------------------------------------------------------------
// Pipeline tests for pending summary flush boundaries
// -----------------------------------------------------------------

#[test]
fn pending_summary_flushes_at_eof() {
    // A trailing tool-only assistant entry with no following user
    // result still flushes at EOF and produces a message range.
    let entries = vec![RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Grep","input":{"pattern":"x"}}]}}"#,
        ),
    }];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&rendered);
    assert!(text.contains("Searched for 1 pattern"));
    assert_eq!(rendered.messages.len(), 1);
    assert_eq!(rendered.messages[0].entry_index, 0);
}

#[test]
fn pending_summary_flushes_before_non_tool_message() {
    // Tool-only assistant followed by a user text message: the
    // pending summary must flush before the user message renders,
    // and both must produce distinct, non-overlapping ranges.
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Grep","input":{"pattern":"x"}}]}}"#,
            ),
        },
        user_entry(1, "follow up", None),
    ];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    assert_eq!(rendered.messages.len(), 2);
    assert_eq!(rendered.messages[0].entry_index, 0);
    assert_eq!(rendered.messages[1].entry_index, 1);
    assert!(rendered.messages[0].end_line <= rendered.messages[1].start_line);
    let text = rendered_text(&rendered);
    assert!(text.contains("Searched for 1 pattern"));
    assert!(text.contains("follow up"));
}

fn tool_use_entry(
    entry_index: usize,
    tool_use_id: &str,
    name: &str,
    input: &str,
) -> RenderableEntry {
    let json = format!(
        r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"tool_use","id":"{tool_use_id}","name":"{name}","input":{input}}}]}}}}"#
    );
    RenderableEntry {
        entry_index,
        entry: claude_entry(&json),
    }
}

fn tool_result_entry(entry_index: usize, tool_use_id: &str) -> RenderableEntry {
    tool_result_entry_holding(entry_index, tool_use_id, "ok")
}

/// A result whose `content` a test finds its rows by.
fn tool_result_entry_holding(
    entry_index: usize,
    tool_use_id: &str,
    content: &str,
) -> RenderableEntry {
    let json = format!(
        r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{tool_use_id}","content":"{content}"}}]}}}}"#
    );
    RenderableEntry {
        entry_index,
        entry: serde_json::from_str(&json).unwrap(),
    }
}

fn lines_tagged_with(rendered: &RenderedConversation, id: &ToolOutputId) -> usize {
    rendered
        .lines
        .iter()
        .filter(|line| line.tool_output_id.as_ref() == Some(id))
        .count()
}

#[test]
fn pending_summary_survives_entry_that_renders_nothing() {
    // Codex writes a usage entry after every tool result. It renders no
    // lines, so it must not end the run of tool calls around it.
    let entries = vec![
        tool_use_entry(0, "call_1", "exec", r#"{"command":"git status"}"#),
        tool_result_entry(1, "call_1"),
        RenderableEntry {
            entry_index: 2,
            entry: serde_json::from_str(
                r#"{"type":"pi-metadata","label":"Usage","text":"","searchable":false,"usage":{"input_tokens":12,"output_tokens":3}}"#,
            )
            .unwrap(),
        },
        tool_use_entry(3, "call_2", "exec", r#"{"command":"git diff"}"#),
        tool_result_entry(4, "call_2"),
    ];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    let text = rendered_text(&rendered);
    assert!(text.contains("Called 2 tools"), "{text}");
    assert_eq!(
        lines_tagged_with(&rendered, &make_tool_summary_output_id(0, None)),
        1
    );
    assert_eq!(
        lines_tagged_with(&rendered, &make_tool_summary_output_id(3, None)),
        0
    );
    assert_eq!(rendered.messages.len(), 1);
    assert_eq!(rendered.messages[0].entry_index, 0);
}

#[test]
fn thinking_only_entry_splits_tool_run_only_when_thinking_is_shown() {
    let entries = vec![
        tool_use_entry(0, "toolu_1", "Grep", r#"{"pattern":"one"}"#),
        tool_result_entry(1, "toolu_1"),
        RenderableEntry {
            entry_index: 2,
            entry: serde_json::from_str(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"next step","signature":""}]}}"#,
            )
            .unwrap(),
        },
        tool_use_entry(3, "toolu_2", "Read", r#"{"file_path":"src/main.rs"}"#),
        tool_result_entry(4, "toolu_2"),
    ];

    let hidden = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let hidden_text = rendered_text(&hidden);
    assert!(
        hidden_text.contains("Searched for 1 pattern, read 1 file"),
        "{hidden_text}"
    );
    assert!(!hidden_text.contains("next step"));
    assert_eq!(hidden.messages.len(), 1);

    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options.show_thinking = true;
    let shown = render_parsed_entries(&entries, &options);
    let shown_text = rendered_text(&shown);
    assert!(!shown_text.contains("Searched for 1 pattern, read 1 file"));
    assert!(
        shown_text.contains("Searched for 1 pattern"),
        "{shown_text}"
    );
    assert!(shown_text.contains("next step"), "{shown_text}");
    assert!(shown_text.contains("Read 1 file"), "{shown_text}");
    assert_eq!(
        lines_tagged_with(&shown, &make_tool_summary_output_id(0, None)),
        1
    );
    assert_eq!(
        lines_tagged_with(&shown, &make_tool_summary_output_id(3, None)),
        1
    );
    assert_eq!(shown.messages.len(), 3);
}

#[test]
fn adjacent_messages_leave_one_blank_row_between_them() {
    let entries = vec![user_entry(0, "first", None), user_entry(1, "second", None)];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));

    for pair in rendered.lines.windows(2) {
        assert!(
            !(pair[0].spans.is_empty() && pair[1].spans.is_empty()),
            "one blank row separates the messages"
        );
    }

    assert_eq!(rendered.messages.len(), 2);
    assert!(rendered.messages[0].end_line <= rendered.messages[1].start_line);
    assert!(rendered.messages[0].start_line < rendered.messages[0].end_line);
    assert!(rendered.messages[1].start_line < rendered.messages[1].end_line);
}

/// A result without rows: a lone code fence opens an empty code block.
const RESULT_WITHOUT_ROWS: &str = "```";

/// A user entry of one result per item of `contents`, sent at `timestamp`
/// when there is one.
fn results_entry(
    entry_index: usize,
    timestamp: Option<&str>,
    contents: &[&str],
) -> RenderableEntry {
    let results: Vec<String> = contents
        .iter()
        .enumerate()
        .map(|(index, content)| {
            format!(
                r#"{{"type":"tool_result","tool_use_id":"toolu_{index}","content":"{content}"}}"#
            )
        })
        .collect();
    let timestamp = timestamp.map_or(String::new(), |timestamp| {
        format!(r#""timestamp":"{timestamp}","#)
    });
    RenderableEntry {
        entry_index,
        entry: claude_entry(&format!(
            r#"{{"type":"user",{timestamp}"message":{{"role":"user","content":[{}]}}}}"#,
            results.join(",")
        )),
    }
}

#[test]
fn entry_whose_first_block_has_no_rows_starts_with_its_next_block() {
    let entries = vec![results_entry(0, None, &[RESULT_WITHOUT_ROWS, "second"])];
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let first_row = line_text(&rendered.lines[0]);
    assert!(
        first_row.contains("second"),
        "the entry's first row is its second result's, without a blank row above: {first_row:?}"
    );
}

#[test]
fn entry_whose_first_block_has_no_rows_starts_right_after_day_label() {
    let entries = vec![
        stamped_message(0, "user", &day_one(), "first question"),
        results_entry(1, Some(&day_three()), &[RESULT_WITHOUT_ROWS, "second"]),
    ];
    let rendered = render_parsed_entries(&entries, &timed_options(ToolDisplayMode::Truncated));

    let label = day_label_rows(&rendered)[0];
    let row_after_label = line_text(&rendered.lines[label + 1]);
    assert!(
        row_after_label.contains("second"),
        "the row after the day label is the second result's, without a blank row between: {row_after_label:?}"
    );
}

#[test]
fn message_whose_last_block_has_no_rows_ends_before_its_blank_row() {
    let entries = vec![results_entry(0, None, &["first", RESULT_WITHOUT_ROWS])];
    let rendered =
        render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));

    let message = &rendered.messages[0];
    assert_eq!(
        rendered.lines.len(),
        message.end_line + 1,
        "one blank row follows the message"
    );
    assert!(rendered.lines[message.end_line].spans.is_empty());
    assert!(
        line_text(&rendered.lines[message.end_line - 1]).contains("first"),
        "the message ends at the first result's last row"
    );
}

#[test]
fn expanded_run_whose_last_block_has_no_rows_ends_at_its_last_row_with_text() {
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: claude_entry(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_0","name":"Grep","input":{"pattern":"one"}},{"type":"tool_use","id":"toolu_1","name":"Grep","input":{"pattern":"two"}}]}}"#,
            ),
        },
        results_entry(1, None, &["first", RESULT_WITHOUT_ROWS]),
    ];
    let mut options = test_render_options(ToolDisplayMode::Hidden);
    options
        .expanded_tool_outputs
        .insert(make_tool_summary_output_id(0, None));
    let rendered = render_parsed_entries(&entries, &options);

    let run = &rendered.messages[0];
    assert_eq!(
        rendered.lines.len(),
        run.end_line + 1,
        "one row, blank but for the connector to the result without rows, follows the run: {}",
        rendered_text(&rendered)
    );
    assert!(
        line_text(&rendered.lines[run.end_line - 1]).contains("first"),
        "the run ends at the first result's last row"
    );
}

// -----------------------------------------------------------------
// Message renderer template ordering
//
// Pin the template-order contract: regardless of raw JSON block
// order, assistant messages render text first, then tool activity,
// then thinking. Skill-marker user messages render dimmed but
// remain top-level (not nested with the ↳ arrow).
// -----------------------------------------------------------------

fn first_index(text: &str, needle: &str) -> Option<usize> {
    text.find(needle)
}

#[test]
fn assistant_template_order_is_text_then_tool_then_thinking() {
    // Raw JSON order: thinking, tool_use, text. Template ordering
    // (text → tool → thinking) must override that.
    let entries = vec![RenderableEntry {
        entry_index: 0,
        entry: claude_entry(
            r#"{"type":"assistant","message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"deep thought","signature":"sig"},
                {"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}},
                {"type":"text","text":"text reply"}
            ]}}"#,
        ),
    }];
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);

    let i_text = first_index(&text, "text reply").expect("text block rendered");
    let i_tool = first_index(&text, "Bash").expect("tool call rendered");
    let i_think = first_index(&text, "deep thought").expect("thinking rendered");

    assert!(i_text < i_tool, "text must precede tool call: {}", text);
    assert!(
        i_tool < i_think,
        "tool call must precede thinking: {}",
        text
    );
}

#[test]
fn skill_marker_user_message_renders_dimmed_but_top_level() {
    let entries = vec![RenderableEntry {
        entry_index: 0,
        entry: serde_json::from_str(
            r#"{"type":"user","message":{"role":"user","content":"Base directory for this skill: /tmp/x"}}"#,
        )
        .unwrap(),
    }];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    let line = &rendered.lines[0];
    let name_text = format!("{:>width$}", "You", width = NAME_WIDTH);
    let style = line_style_at(line, &name_text);

    // Skill messages keep the "You" label (not ↳…), but render
    // dimmed without bold.
    assert!(style.dimmed);
    assert!(!style.bold);
}

#[test]
fn agent_progress_user_with_text_and_result_keeps_template_order() {
    let entries = parsed_conversation(vec![(
        0,
        serde_json::from_str(
            r#"{"type":"progress","data":{"type":"agent_progress","agentId":"agent-abc1234","message":{"type":"user","message":{"role":"user","content":[
                {"type":"text","text":"agent says hi"},
                {"type":"tool_result","tool_use_id":"toolu_1","content":"result body"}
            ]}}}}"#,
        )
        .unwrap(),
    )].into())
    .entries;
    let mut options = test_render_options(ToolDisplayMode::Truncated);
    options.show_thinking = true;
    let rendered = render_parsed_entries(&entries, &options);
    let text = rendered_text(&rendered);

    let i_text = first_index(&text, "agent says hi").expect("text rendered");
    let i_result = first_index(&text, "result body").expect("result rendered");
    assert!(i_text < i_result, "text must precede result: {}", text);
}

#[test]
fn excluded_entry_kinds_produce_no_lines() {
    // Summary, system, custom-title, file-history, agent-name
    // entries are inert — they render nothing and do not produce
    // message ranges.
    let entries = vec![
        RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_str(r#"{"type":"summary","summary":"x"}"#).unwrap(),
        },
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_str(r#"{"type":"system","subtype":"info","message":"sys"}"#)
                .unwrap(),
        },
    ];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    assert!(rendered.lines.is_empty());
    assert!(rendered.messages.is_empty());
}

mod task_reports {
    use super::*;
    use crate::history::task_notification::test_support::*;

    /// A user entry as Claude Code writes a task notification: string content
    /// holding the notification.
    fn task_report_entry(entry_index: usize, text: &str) -> RenderableEntry {
        let json = serde_json::json!({
            "type": "user",
            "timestamp": "2024-01-01T00:00:02Z",
            "message": {"role": "user", "content": text}
        });
        RenderableEntry {
            entry_index,
            entry: serde_json::from_value(json).unwrap(),
        }
    }

    fn report_body_id() -> ToolOutputId {
        make_tool_output_id(0, None, 0, ToolOutputKind::ToolResult, Some("task-report"))
    }

    /// A sub-agent that ran a command in the background receives the same
    /// notification; it renders as the sub-agent's dimmed text, whole, with
    /// nothing to toggle, not as a `Task` row.
    #[test]
    fn sub_agents_task_report_keeps_dimmed_path() {
        let json = serde_json::json!({
            "type": "user",
            "parent_tool_use_id": "toolu_parent",
            "message": {"role": "user", "content": AGENT_REPORT}
        });
        let entries = vec![RenderableEntry {
            entry_index: 0,
            entry: serde_json::from_value(json).unwrap(),
        }];
        let mut options = test_render_options(ToolDisplayMode::Truncated);
        options.show_thinking = true;

        let rendered = render_parsed_entries(&entries, &options);

        let text = rendered_text(&rendered);
        let (label, label_style) = &rendered.lines[0].spans[0];
        assert_eq!(
            label.trim(),
            style::subagent_label("toolu_parent"),
            "{text}"
        );
        assert!(label_style.dimmed, "{text}");
        assert!(text.contains(AGENT_SUMMARY), "{text}");
        assert!(text.contains(AGENT_REPORT_LAST_LINE), "{text}");
        assert!(!text.contains("more lines"), "{text}");
        assert_no_wrapper_text(&text);
        assert!(rendered.lines.iter().all(|line| {
            line.tool_output_id.is_none()
                && line.spans.iter().skip(1).all(|(_, style)| style.dimmed)
        }));
    }

    const WRAPPER_FIELDS: [&str; 4] = ["<task-notification>", "task-id", "output-file", "<status>"];

    fn assert_no_wrapper_text(text: &str) {
        for field in WRAPPER_FIELDS {
            assert!(!text.contains(field), "{field} leaked into:\n{text}");
        }
    }

    #[test]
    fn background_command_renders_as_its_summary_alone() {
        let entries = vec![task_report_entry(0, BACKGROUND_COMMAND)];

        for mode in [
            ToolDisplayMode::Hidden,
            ToolDisplayMode::Truncated,
            ToolDisplayMode::Full,
        ] {
            let rendered = render_parsed_entries(&entries, &test_render_options(mode));
            let text = rendered_text(&rendered);
            assert!(
                text.starts_with(&format!("     Task │ {BACKGROUND_COMMAND_SUMMARY}")),
                "{mode:?}:\n{text}"
            );
            assert!(!text.contains("more lines"), "{mode:?}:\n{text}");
            assert_no_wrapper_text(&text);
            assert_eq!(rendered.messages.len(), 1);
            assert!(
                !rendered.lines[0].clickable,
                "nothing to expand in {mode:?}"
            );
        }
    }

    #[test]
    fn agent_report_renders_its_summary_usage_and_truncated_body() {
        let entries = vec![task_report_entry(0, AGENT_REPORT)];

        for mode in [ToolDisplayMode::Hidden, ToolDisplayMode::Truncated] {
            let rendered = render_parsed_entries(&entries, &test_render_options(mode));
            let text = rendered_text(&rendered);
            assert_eq!(
                line_text(&rendered.lines[0]),
                format!("     Task │ {AGENT_SUMMARY}")
            );
            assert_eq!(
                line_text(&rendered.lines[1]),
                format!("          │ {AGENT_USAGE_LINE}")
            );
            assert!(
                text.contains("Verified against source"),
                "{mode:?}:\n{text}"
            );
            assert!(!text.contains(AGENT_REPORT_LAST_LINE), "{mode:?}:\n{text}");
            assert!(text.contains("more lines...)"), "{mode:?}:\n{text}");
            assert_no_wrapper_text(&text);
            assert!(rendered.lines[0].clickable);
            assert_eq!(
                rendered.lines[0].tool_output_id.as_ref(),
                Some(&report_body_id())
            );
        }
    }

    #[test]
    fn agent_report_renders_whole_under_full_display_and_once_expanded() {
        let entries = vec![task_report_entry(0, AGENT_REPORT)];
        let mut expanded = test_render_options(ToolDisplayMode::Hidden);
        expanded.expanded_tool_outputs.insert(report_body_id());

        for (name, options) in [
            ("full", test_render_options(ToolDisplayMode::Full)),
            ("expanded", expanded),
        ] {
            let rendered = render_parsed_entries(&entries, &options);
            let text = rendered_text(&rendered);
            assert!(text.contains(AGENT_USAGE_LINE), "{name}:\n{text}");
            assert!(text.contains(AGENT_REPORT_LAST_LINE), "{name}:\n{text}");
            assert!(!text.contains("more lines"), "{name}:\n{text}");
        }
        let full = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Full));
        assert!(
            full.lines.iter().all(|line| line.tool_output_id.is_none()),
            "full display has nothing to toggle"
        );
    }

    /// The rule beside every row of the report, the usage line and the
    /// `(N more lines...)` row included, is the rule beside a user's row;
    /// the label and the summary render undimmed.
    #[test]
    fn task_report_carries_plain_user_rows_rule_on_every_row() {
        let entries = vec![
            user_entry(0, "hello", None),
            task_report_entry(1, AGENT_REPORT),
        ];
        let rendered =
            render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Truncated));
        let rule_of = |line: &RenderedLine| {
            line.spans
                .iter()
                .find(|(text, _)| text == " │ ")
                .map(|(_, style)| style.clone())
                .unwrap_or_else(|| panic!("no rule on {:?}", line_text(line)))
        };
        let user_rule = rule_of(&rendered.lines[rendered.messages[0].start_line]);
        assert_eq!(
            user_rule,
            LineStyle {
                fg: Some(th().border),
                ..Default::default()
            }
        );

        let block = &rendered.lines[rendered.messages[1].rows()];
        assert!(block.len() > 6, "{}", rendered_text(&rendered));
        for line in block {
            assert_eq!(rule_of(line), user_rule, "{:?}", line_text(line));
        }
        let (label, label_style) = &block[0].spans[0];
        assert_eq!(label.trim(), "Task");
        assert!(label_style.bold && !label_style.dimmed);
        let (summary, summary_style) = &block[0].spans[2];
        assert_eq!(summary, AGENT_SUMMARY);
        assert!(!summary_style.dimmed);
    }
}

mod subagent_replies {
    use super::*;

    const AGENT: &str = "agent-suite-runner";
    const REPLY_START: &str = r#"{"agent":"suite_runner","#;
    const REPLY_END: &str = r#""overflow":null}"#;
    const OTHER_REPLY_END: &str = r#""overflow":"none"}"#;
    /// Five list rows: one line over `TRUNCATED_RESULT_LINES`.
    const REPLY_ONE_LINE_OVER_THE_LIMIT: &str = "- one\n- two\n- three\n- four\n- five";

    /// A sub-agent's final reply as a Codex sub-agent writes it: one JSON
    /// line, many rows once wrapped.
    fn long_json_reply() -> String {
        long_json_reply_ending_with(REPLY_END)
    }

    fn long_json_reply_ending_with(end: &str) -> String {
        let artifacts: Vec<String> = (1..=12)
            .map(|run| format!(r#"{{"kind":"result", "path":"test-runs/run-{run}/receipt.json"}}"#))
            .collect();
        format!(
            r#"{REPLY_START} "status":"PASS", "artifacts":[{}], {end}"#,
            artifacts.join(", ")
        )
    }

    fn reply_entry(entry_index: usize, parent: Option<&str>, text: &str) -> RenderableEntry {
        reply_entry_with_blocks(entry_index, parent, &[text])
    }

    fn reply_entry_with_blocks(
        entry_index: usize,
        parent: Option<&str>,
        texts: &[&str],
    ) -> RenderableEntry {
        let content: Vec<_> = texts
            .iter()
            .map(|text| serde_json::json!({"type": "text", "text": text}))
            .collect();
        let json = serde_json::json!({
            "type": "assistant",
            "parent_tool_use_id": parent,
            "message": {"role": "assistant", "content": content}
        });
        RenderableEntry {
            entry_index,
            entry: serde_json::from_value(json).unwrap(),
        }
    }

    fn reply_id(entry_index: usize) -> ToolOutputId {
        block_reply_id(entry_index, 0)
    }

    fn block_reply_id(entry_index: usize, block_index: usize) -> ToolOutputId {
        make_reply_output_id(entry_index, Some(AGENT), block_index)
    }

    fn options(tool_display: ToolDisplayMode) -> RenderOptions {
        RenderOptions {
            show_thinking: true,
            ..test_render_options(tool_display)
        }
    }

    #[test]
    fn long_subagent_reply_is_truncated_in_sum_and_trn_and_whole_in_all() {
        let entries = vec![reply_entry(0, Some(AGENT), &long_json_reply())];

        for (mode, is_truncated) in [
            (ToolDisplayMode::Hidden, true),
            (ToolDisplayMode::Truncated, true),
            (ToolDisplayMode::Full, false),
        ] {
            let rendered = render_parsed_entries(&entries, &options(mode));
            let text = rendered_text(&rendered);
            assert!(text.contains(REPLY_START), "{mode:?}:\n{text}");
            assert_eq!(text.contains(REPLY_END), !is_truncated, "{mode:?}:\n{text}");
            assert_eq!(
                text.contains("more lines...)"),
                is_truncated,
                "{mode:?}:\n{text}"
            );
            let tagged_rows = if is_truncated {
                TRUNCATED_RESULT_LINES + 1
            } else {
                0
            };
            assert_eq!(
                lines_tagged_with(&rendered, &reply_id(0)),
                tagged_rows,
                "{mode:?}:\n{text}"
            );
        }
    }

    #[test]
    fn long_subagent_reply_renders_whole_once_expanded_or_where_nothing_can_expand() {
        let entries = vec![reply_entry(0, Some(AGENT), &long_json_reply())];
        let truncated = render_parsed_entries(&entries, &options(ToolDisplayMode::Truncated));
        assert!(!rendered_text(&truncated).contains(REPLY_END));

        let mut expanded = options(ToolDisplayMode::Truncated);
        expanded.expanded_tool_outputs.insert(reply_id(0));
        let static_render = RenderOptions {
            can_expand: false,
            ..options(ToolDisplayMode::Truncated)
        };
        for (name, render_options, expected_clickable) in [
            ("expanded", expanded, true),
            ("static", static_render, false),
        ] {
            let rendered = render_parsed_entries(&entries, &render_options);
            let text = rendered_text(&rendered);
            assert!(text.contains(REPLY_END), "{name}:\n{text}");
            assert!(!text.contains("more lines"), "{name}:\n{text}");
            assert!(
                rendered
                    .lines
                    .iter()
                    .filter(|line| !line.spans.is_empty())
                    .all(|line| line.clickable == expected_clickable),
                "{name}:\n{text}"
            );
        }
    }

    #[test]
    fn subagent_reply_one_line_over_limit_or_top_level_reply_doesnt_truncate() {
        let entries = vec![
            reply_entry(0, None, &long_json_reply()),
            reply_entry(1, Some(AGENT), REPLY_ONE_LINE_OVER_THE_LIMIT),
            reply_entry(2, Some(AGENT), &long_json_reply()),
        ];

        let rendered = render_parsed_entries(&entries, &options(ToolDisplayMode::Truncated));

        let text = rendered_text(&rendered);
        assert_eq!(text.matches(REPLY_END).count(), 1, "{text}");
        assert_eq!(text.matches("more lines...)").count(), 1, "{text}");
        let one_over = &rendered.lines[rendered.messages[1].rows()];
        assert_eq!(one_over.len(), TRUNCATED_RESULT_LINES + 1, "{text}");
        assert!(text.contains("five"), "{text}");
        assert_eq!(lines_tagged_with(&rendered, &reply_id(1)), 0, "{text}");
        assert_eq!(
            lines_tagged_with(&rendered, &reply_id(2)),
            TRUNCATED_RESULT_LINES + 1,
            "{text}"
        );
        assert!(
            rendered.lines[rendered.messages[0].rows()]
                .iter()
                .all(|line| line.tool_output_id.is_none()),
            "{text}"
        );
    }

    #[test]
    fn expanding_one_text_block_of_subagent_reply_leaves_other_truncated() {
        let first = long_json_reply();
        let second = long_json_reply_ending_with(OTHER_REPLY_END);
        let entries = vec![reply_entry_with_blocks(0, Some(AGENT), &[&first, &second])];
        let mut render_options = options(ToolDisplayMode::Truncated);
        render_options
            .expanded_tool_outputs
            .insert(block_reply_id(0, 0));

        let rendered = render_parsed_entries(&entries, &render_options);

        let text = rendered_text(&rendered);
        assert!(text.contains(REPLY_END), "{text}");
        assert!(!text.contains(OTHER_REPLY_END), "{text}");
        assert_eq!(
            lines_tagged_with(&rendered, &block_reply_id(0, 1)),
            TRUNCATED_RESULT_LINES + 1,
            "{text}"
        );
    }
}

/// A timestamp in `today`'s year, so a day label doesn't show a year.
fn this_year(rest: &str) -> String {
    use chrono::Datelike;
    format!("{}-{rest}", today().year())
}

/// Two times a minute apart, which share a local day in every time zone.
fn day_one() -> String {
    this_year("09-26T12:00:00Z")
}

fn day_one_later() -> String {
    this_year("09-26T12:01:00Z")
}

/// Two days after `day_one`: another local day in every time zone.
fn day_three() -> String {
    this_year("09-28T12:00:00Z")
}

fn day_three_later() -> String {
    this_year("09-28T12:01:00Z")
}

fn stamped_message(entry_index: usize, role: &str, timestamp: &str, text: &str) -> RenderableEntry {
    RenderableEntry {
        entry_index,
        entry: claude_entry(&format!(
            r#"{{"type":"{role}","timestamp":"{timestamp}","message":{{"role":"{role}","content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )),
    }
}

fn messages_across_two_days() -> Vec<RenderableEntry> {
    vec![
        stamped_message(0, "user", &day_one(), "first question"),
        stamped_message(1, "assistant", &day_one_later(), "first answer"),
        stamped_message(2, "user", &day_three(), "next question"),
    ]
}

fn timed_options(tool_display: ToolDisplayMode) -> RenderOptions {
    let mut options = test_render_options(tool_display);
    options.show_timing = true;
    options
}

/// Rows holding nothing but a date ruled to the separator: a Markdown table's
/// rules end in `┤` too, after content.
fn day_label_rows(rendered: &RenderedConversation) -> Vec<usize> {
    let label_width = TIMESTAMP_WIDTH + NAME_WIDTH + 2;
    rendered
        .lines
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            let text = line_text(line);
            text.ends_with('┤') && text.chars().count() == label_width
        })
        .map(|(row, _)| row)
        .collect()
}

fn expected_day_label(timestamp: &str) -> String {
    let day = days::day_in(timestamp, &Zone::System).unwrap();
    line_text(&days::day_label_row(day, today(), th()))
}

#[test]
fn day_label_marks_where_local_day_changes() {
    let rendered = render_parsed_entries(
        &messages_across_two_days(),
        &timed_options(ToolDisplayMode::Truncated),
    );

    let labels = day_label_rows(&rendered);
    assert_eq!(labels.len(), 1, "{}", rendered_text(&rendered));
    let label = labels[0];
    assert_eq!(
        line_text(&rendered.lines[label]),
        expected_day_label(&day_three())
    );
    assert!(label > row_containing(&rendered, "first answer"));
    assert_eq!(label + 1, row_containing(&rendered, "next question"));
}

#[test]
fn messages_within_one_day_dont_show_day_label() {
    let entries = &messages_across_two_days()[..2];

    let rendered = render_parsed_entries(entries, &timed_options(ToolDisplayMode::Truncated));

    assert_eq!(
        day_label_rows(&rendered),
        [] as [usize; 0],
        "{}",
        rendered_text(&rendered)
    );
}

#[test]
fn day_change_doesnt_show_day_label_without_timing_column() {
    let rendered = render_parsed_entries(
        &messages_across_two_days(),
        &test_render_options(ToolDisplayMode::Truncated),
    );

    assert_eq!(
        day_label_rows(&rendered),
        [] as [usize; 0],
        "{}",
        rendered_text(&rendered)
    );
}

#[test]
fn day_label_is_neither_message_stop_nor_clickable() {
    let rendered = render_parsed_entries(
        &messages_across_two_days(),
        &timed_options(ToolDisplayMode::Truncated),
    );

    let label = day_label_rows(&rendered)[0];
    assert!(
        rendered
            .messages
            .iter()
            .all(|message| !message.rows().contains(&label))
    );
    let line = &rendered.lines[label];
    assert!(!line.clickable);
    assert!(line.tool_output_id.is_none());
}

#[test]
fn run_that_crosses_midnight_splits_at_day_label() {
    let mut entries = stamped_call(
        0,
        "toolu_1",
        Some(day_one().as_str()),
        Some(day_one_later().as_str()),
    );
    entries.extend(stamped_call(
        2,
        "toolu_2",
        Some(day_three().as_str()),
        Some(day_three_later().as_str()),
    ));

    let rendered = render_parsed_entries(&entries, &timed_options(ToolDisplayMode::Hidden));

    let runs: Vec<usize> = rendered
        .lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line_text(line).contains("Ran 1 shell command"))
        .map(|(row, _)| row)
        .collect();
    assert_eq!(runs.len(), 2, "{}", rendered_text(&rendered));
    assert_eq!(day_label_rows(&rendered), [runs[1] - 1]);

    let untimed = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    assert!(
        rendered_text(&untimed).contains("Ran 2 shell commands"),
        "{}",
        rendered_text(&untimed)
    );
}

#[test]
fn connector_crosses_day_label() {
    let entries = stamped_call(
        0,
        "toolu_1",
        Some(day_one().as_str()),
        Some(day_three().as_str()),
    );

    let rendered = render_parsed_entries(&entries, &timed_options(ToolDisplayMode::Truncated));

    let label = day_label_rows(&rendered)[0];
    assert_eq!(label + 1, row_containing(&rendered, "Result"));
    let first_lane = TIMESTAMP_WIDTH + 3;
    assert_eq!(cells(&rendered.lines[label], first_lane, 1), "↓");
}

#[test]
fn past_years_date_hides_connector_crossing_its_day_label() {
    use chrono::Datelike;
    let last_year = today().year() - 1;
    let called = format!("{last_year}-09-26T12:00:00Z");
    let answered = format!("{last_year}-09-28T12:00:00Z");
    let entries = stamped_call(0, "toolu_1", Some(called.as_str()), Some(answered.as_str()));

    let rendered = render_parsed_entries(&entries, &timed_options(ToolDisplayMode::Truncated));

    let label = day_label_rows(&rendered)[0];
    assert_eq!(
        line_text(&rendered.lines[label]),
        expected_day_label(&answered)
    );
}

fn stamped_subagent_message(entry_index: usize, timestamp: &str, text: &str) -> RenderableEntry {
    RenderableEntry {
        entry_index,
        entry: claude_entry(&format!(
            r#"{{"type":"assistant","timestamp":"{timestamp}","parent_tool_use_id":"toolu_parent","message":{{"role":"assistant","content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )),
    }
}

/// A sub-agent's turn renders nothing while thinking is hidden.
#[test]
fn day_label_sits_above_first_row_shown_on_its_day() {
    let day_two = this_year("09-27T12:00:00Z");
    let hidden_day_change = vec![
        stamped_message(0, "user", &day_one(), "first question"),
        stamped_subagent_message(1, &day_two, "sub-agent work"),
        stamped_message(2, "user", &day_three(), "next question"),
    ];
    let hidden_turn_on_the_new_day = vec![
        stamped_message(0, "user", &day_one(), "first question"),
        stamped_subagent_message(1, &day_three(), "sub-agent work"),
        stamped_message(2, "user", &day_three_later(), "next question"),
    ];

    for entries in [hidden_day_change, hidden_turn_on_the_new_day] {
        let rendered = render_parsed_entries(&entries, &timed_options(ToolDisplayMode::Truncated));

        let labels = day_label_rows(&rendered);
        assert_eq!(labels.len(), 1, "{}", rendered_text(&rendered));
        assert_eq!(
            line_text(&rendered.lines[labels[0]]),
            expected_day_label(&day_three())
        );
        assert_eq!(labels[0] + 1, row_containing(&rendered, "next question"));
    }
}

#[test]
fn new_day_with_no_row_shown_doesnt_leave_day_label() {
    let entries = vec![
        stamped_message(0, "user", &day_one(), "first question"),
        stamped_subagent_message(1, &day_three(), "sub-agent work"),
    ];

    let rendered = render_parsed_entries(&entries, &timed_options(ToolDisplayMode::Truncated));

    assert_eq!(
        day_label_rows(&rendered),
        [] as [usize; 0],
        "{}",
        rendered_text(&rendered)
    );
}

#[test]
fn day_at_line_is_day_of_first_message_shown_there() {
    let entries = messages_across_two_days()
        .into_iter()
        .map(|parsed| (parsed.entry_index, parsed.entry))
        .collect::<Vec<_>>();
    let conversation = parsed_conversation(entries.into());
    let rendered =
        render_parsed_conversation(&conversation, &timed_options(ToolDisplayMode::Truncated));

    let label = day_label_rows(&rendered)[0];
    let day = |line| day_at_line(&conversation, &rendered.messages, line, Zone::System);
    let local_day = |timestamp: &str| days::day_in(timestamp, &Zone::System);
    assert_eq!(day(0), local_day(&day_one()));
    assert_eq!(day(label - 1), local_day(&day_three()));
    assert_eq!(day(label), local_day(&day_three()));
}

const COUNTED_WORDS: &str =
    "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";

/// The parts of the rows that the terms of `query` colour, each as its text,
/// in row order: a term broken across rows gives a part on each row.
fn coloured_parts(lines: &[RenderedLine], query: &str, show_timing: bool) -> Vec<String> {
    let query = crate::search::lexical::stops::StopQuery::parse(query);
    term_highlights(
        lines,
        0..lines.len(),
        row_content_column(show_timing),
        &query.finder(),
    )
    .into_iter()
    .map(|range| lines[range.row].text()[range.bytes].to_string())
    .collect()
}

/// Render `entries` at every content width in `widths` and require the
/// quoted `phrase` to be coloured once at each, wherever the width breaks
/// it, and across two rows at one width at least.
fn assert_phrase_found_once_at_every_width(
    entries: &[RenderableEntry],
    options: impl Fn() -> RenderOptions,
    phrase: &str,
    widths: std::ops::Range<usize>,
) {
    let mut crossed_rows = false;
    for content_width in widths {
        let options = RenderOptions {
            content_width,
            ..options()
        };
        let rendered = render_parsed_entries(entries, &options);
        let parts = coloured_parts(
            &rendered.lines,
            &format!("\"{phrase}\""),
            options.show_timing,
        );
        assert_eq!(
            parts.concat().replace(' ', ""),
            phrase.replace(' ', ""),
            "the phrase is coloured once at width {content_width}:\n{}",
            rendered_text(&rendered)
        );
        crossed_rows |= parts.len() > 1;
    }
    assert!(crossed_rows, "{phrase:?} never crossed a row break");
}

#[test]
fn search_finds_phrase_wherever_paragraph_wraps() {
    let entries = [assistant_text_entry(0, COUNTED_WORDS, None)];
    let options = || test_render_options(ToolDisplayMode::Hidden);
    assert_phrase_found_once_at_every_width(&entries, options, "seven eight", 8..60);
}

#[test]
fn search_finds_phrase_wherever_list_item_or_quote_wraps() {
    for text in [format!("- {COUNTED_WORDS}"), format!("> {COUNTED_WORDS}")] {
        let entries = [assistant_text_entry(0, &text, None)];
        let options = || test_render_options(ToolDisplayMode::Hidden);
        assert_phrase_found_once_at_every_width(&entries, options, "seven eight", 10..60);
    }
}

#[test]
fn search_finds_phrase_wherever_code_line_is_cut() {
    let code = "```\\nabcdefghijklmnopqrstuvwxyz0123456789\\n```";
    let entries = [assistant_text_entry(0, code, None)];
    let options = || test_render_options(ToolDisplayMode::Hidden);
    assert_phrase_found_once_at_every_width(&entries, options, "klmnopqrst", 4..40);
}

#[test]
fn search_finds_phrase_wherever_shell_command_wraps_under_its_prefix() {
    let entries = [tool_use_entry(
        0,
        "toolu_1",
        "Bash",
        &format!(r#"{{"command":"echo {COUNTED_WORDS}"}}"#),
    )];
    let options = || test_render_options(ToolDisplayMode::Full);
    assert_phrase_found_once_at_every_width(&entries, options, "seven eight", 20..80);
}

#[test]
fn search_finds_phrase_wherever_tool_result_wraps() {
    let entries = [tool_result_entry_holding(0, "toolu_1", COUNTED_WORDS)];
    let options = || test_render_options(ToolDisplayMode::Full);
    assert_phrase_found_once_at_every_width(&entries, options, "seven eight", 8..60);
}

#[test]
fn search_finds_wrapped_phrase_beside_timing_column() {
    let entries = [assistant_text_entry(
        0,
        COUNTED_WORDS,
        Some("2026-02-04T12:34:56Z"),
    )];
    let options = || RenderOptions {
        show_timing: true,
        ..test_render_options(ToolDisplayMode::Hidden)
    };
    assert_phrase_found_once_at_every_width(&entries, options, "seven eight", 8..60);
}

#[test]
fn search_doesnt_find_phrase_across_line_break() {
    let entries = [assistant_text_entry(0, "the cache\\nrebuild ran", None)];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Hidden));
    assert!(coloured_parts(&rendered.lines, "\"cache rebuild\"", false).is_empty());
    assert_eq!(coloured_parts(&rendered.lines, "cache", false), ["cache"]);
}

#[test]
fn search_finds_placeholders_in_their_result_and_doesnt_find_its_json() {
    let result = serde_json::json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
            {"type": "text", "text": "the window"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
            {"type": "tool_reference", "tool_name": "Monitor"},
        ]},
    ]}});
    let entries = [
        tool_use_entry(0, "toolu_1", "Read", r#"{"file_path":"window.png"}"#),
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_value(result).unwrap(),
        },
    ];
    let rendered = render_parsed_entries(&entries, &test_render_options(ToolDisplayMode::Full));
    let row_text = |row: usize| {
        rendered.lines[row]
            .spans
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<String>()
    };
    let result_row = (0..rendered.lines.len())
        .find(|&row| row_text(row).contains("Result"))
        .expect("the result has a row");

    for placeholder in ["[Image: image/png]", "[Tool: Monitor]"] {
        let query = crate::search::lexical::stops::StopQuery::parse(&format!("\"{placeholder}\""));
        let found = term_highlights(
            &rendered.lines,
            0..rendered.lines.len(),
            row_content_column(false),
            &query.finder(),
        );
        assert!(
            found.len() == 1 && found[0].row >= result_row,
            "the search colours {placeholder:?} once, in the result:\n{}",
            rendered_text(&rendered)
        );
    }
    for raw in ["tool_reference", "source", "iVBORw0KGgo="] {
        assert!(
            coloured_parts(&rendered.lines, raw, false).is_empty(),
            "the search doesn't colour {raw:?}:\n{}",
            rendered_text(&rendered)
        );
    }
}

#[test]
fn four_tool_references_show_whole_in_truncated_mode() {
    let references: Vec<_> = ["Monitor", "Read", "Grep", "Glob"]
        .map(|name| serde_json::json!({"type": "tool_reference", "tool_name": name}))
        .into();
    let result = serde_json::json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": references},
    ]}});
    let entries = [
        tool_use_entry(0, "toolu_1", "ToolSearch", r#"{"query":"select:Monitor"}"#),
        RenderableEntry {
            entry_index: 1,
            entry: serde_json::from_value(result).unwrap(),
        },
    ];

    let text = rendered_text(&render_parsed_entries(
        &entries,
        &test_render_options(ToolDisplayMode::Truncated),
    ));

    let rows: Vec<&str> = text.lines().collect();
    let first = rows
        .iter()
        .position(|row| row.contains("[Tool: Monitor]"))
        .unwrap_or_else(|| panic!("the first reference shows:\n{text}"));
    assert!(
        rows.len() > first + 3
            && ["Read", "Grep", "Glob"]
                .iter()
                .zip(&rows[first + 1..])
                .all(|(name, row)| row.contains(&format!("[Tool: {name}]")))
            && !text.contains("more lines"),
        "the four references show on four consecutive rows:\n{text}"
    );
}

#[test]
fn search_colours_each_term_once_over_wrapped_interleaved_output() {
    use super::output::RowContinuation;

    let words = format!("naïve café … {COUNTED_WORDS}");
    let command = format!(r#"{{"command":"echo {words}"}}"#);
    let entries = [
        tool_use_entry(0, "toolu_a", "Bash", &command),
        tool_use_entry(1, "toolu_b", "Bash", &command),
        tool_result_entry_holding(2, "toolu_a", &words),
        tool_result_entry_holding(3, "toolu_b", &words),
    ];
    // Each query with the text it colours in each of the two calls and two
    // results: the lanes and labels in the ledger columns are not coloured.
    let queries = [
        ("\"…\"", "…"),
        ("café", "café"),
        ("naïve", "naïve"),
        ("\"seven eight\"", "seveneight"),
        ("\"│\"", ""),
        ("\"Result\"", ""),
    ];
    for show_timing in [false, true] {
        for content_width in 8..60 {
            let options = RenderOptions {
                content_width,
                show_timing,
                ..test_render_options(ToolDisplayMode::Full)
            };
            let rendered = render_parsed_entries(&entries, &options);
            let label_offset = if show_timing { TIMESTAMP_WIDTH } else { 0 };
            assert!(
                rendered.lines.iter().any(|line| {
                    line.continuation != RowContinuation::None
                        && label_column(line, label_offset).contains('│')
                }),
                "a continued row shows an interleaved call's lane in its label column at width {content_width}:\n{}",
                rendered_text(&rendered)
            );
            if show_timing {
                // Entries without a time render without the time column,
                // which colour expects while timing shows.
                continue;
            }
            for (query, coloured) in queries {
                assert_eq!(
                    coloured_parts(&rendered.lines, query, show_timing)
                        .concat()
                        .replace(' ', ""),
                    coloured.repeat(4),
                    "{query:?} is coloured once in each block at width {content_width}:\n{}",
                    rendered_text(&rendered)
                );
            }
        }
    }
}
