//! Every display output over each registered agent's every-record session,
//! read through the session row's agent from the session cache a load wrote.
//! The tests fail on a record kind an output drops, on a hidden record kind an
//! output shows, on a call whose run shows another summary-mode row than its
//! fixture names, and on a call an output shows as raw JSON. Each agent's
//! session and markers are in its provider's `ProviderFixture`.

use super::export::{ExportFormat, ExportOptions, export_content, format_entry_for_clipboard};
use super::viewer::{
    RenderOptions, ToolDisplayMode, parse_conversation_file_interactively,
    render_parsed_conversation,
};
use crate::clock::{Clock, TestClock};
use crate::display::{DisplayFormat, DisplayOptions, printout};
use crate::history::environment::test_support::{
    cache_session, current_copy, environment_reading, test_cache_base,
};
use crate::history::provider::contract_tests::{AgentSession, every_record_sessions};
use crate::history::{Conversation, DisplayEntries, InteractiveCache};
use std::collections::BTreeSet;

const WITH_TOOLS_AND_THINKING: ExportOptions = ExportOptions {
    show_tools: true,
    show_thinking: true,
};

/// Cache `session` in the test's session cache, where the outputs read it.
/// Returns its row as the load lists it.
fn cache_every_record_session(session: &AgentSession) -> Conversation {
    let row = &session.row;
    cache_session(row.source, &row.path, &row.subagents)
}

/// `row`'s entries as the TUI's exports and clipboard copy read them from the
/// test's session cache.
fn entries_of(row: &Conversation) -> DisplayEntries {
    current_copy(crate::history::display_log_entries_interactively(
        &InteractiveCache::at(test_cache_base()),
        address_of(row),
        &row.publication,
    ))
}

fn address_of(row: &Conversation) -> &crate::history::sqlite_cache::SessionAddress {
    row.cache_address
        .as_ref()
        .expect("the load lists the row at its address")
}

fn viewer_text(row: &Conversation, tool_display: ToolDisplayMode) -> String {
    viewer_text_with_thinking(row, tool_display, true)
}

fn viewer_text_with_thinking(
    row: &Conversation,
    tool_display: ToolDisplayMode,
    show_thinking: bool,
) -> String {
    let conversation = current_copy(parse_conversation_file_interactively(
        &InteractiveCache::at(test_cache_base()),
        address_of(row),
        &row.publication,
    ))
    .conversation;
    let options = RenderOptions {
        tool_display,
        show_thinking,
        show_timing: false,
        content_width: 200,
        revealed_blocks: Default::default(),
        expanded_tool_outputs: BTreeSet::new(),
        can_expand: false,
        today: TestClock::default().today(),
        zone: TestClock::default().zone(),
    };
    render_parsed_conversation(&conversation, &options)
        .lines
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

/// Each entry's clipboard copy, in order.
fn clipboard_text(row: &Conversation) -> String {
    entries_of(row)
        .entries
        .iter()
        .map(|entry| format_entry_for_clipboard(entry, WITH_TOOLS_AND_THINKING))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every output's text for `row`, with tools and thinking shown.
fn outputs(row: &Conversation) -> Vec<(&'static str, String)> {
    let printout_options = DisplayOptions {
        no_tools: false,
        show_thinking: true,
        ..DisplayOptions::default()
    };
    let printed = |format| {
        let session = crate::history::printed_log_entries(
            &environment_reading(std::slice::from_ref(row)),
            row.source,
            &row.path,
            false,
            &mut std::io::sink(),
        )
        .unwrap();
        printout(session, &printout_options, format)
    };
    let export = |format| {
        export_content(&row.path, format, WITH_TOOLS_AND_THINKING, || {
            Ok(entries_of(row))
        })
        .unwrap()
    };
    vec![
        ("viewer", viewer_text(row, ToolDisplayMode::Full)),
        (
            "terminal printout",
            printed(DisplayFormat::Ledger { content_width: 200 }),
        ),
        (
            "terminal printout's plain form",
            printed(DisplayFormat::Plain),
        ),
        ("Plain export", export(ExportFormat::Plain)),
        ("Markdown export", export(ExportFormat::Markdown)),
        ("Ledger export", export(ExportFormat::Ledger)),
        ("clipboard copy", clipboard_text(row)),
    ]
}

/// Each output's dropped record kinds and shown hidden record kinds.
fn display_gaps(session: &AgentSession) -> Vec<String> {
    let agent = session.row.source;
    let row = cache_every_record_session(session);
    let mut gaps = Vec::new();
    for (output, text) in outputs(&row) {
        for marker in &session.markers {
            if !text.contains(marker.text) {
                gaps.push(format!(
                    "{agent:?} {output} is missing the {}",
                    marker.record
                ));
            }
        }
        for (record, marker) in session.hidden {
            if text.contains(marker) {
                gaps.push(format!("{agent:?} {output} shows the hidden {record}"));
            }
        }
    }
    gaps
}

#[test]
fn every_display_output_shows_each_agents_record_kinds_and_no_hidden_one() {
    let gaps: Vec<String> = every_record_sessions()
        .iter()
        .flat_map(display_gaps)
        .collect();

    assert!(gaps.is_empty(), "{}", gaps.join("\n"));
}

/// Each marker of `session` in a sub-agent's thinking that the viewer, in a
/// tools mode, doesn't show with thinking shown or shows with thinking
/// hidden; and how many such markers `session` has.
fn subagent_thinking_gaps(session: &AgentSession) -> (Vec<String>, usize) {
    let agent = session.row.source;
    let row = cache_every_record_session(session);
    let markers: Vec<_> = session
        .markers
        .iter()
        .filter(|marker| marker.is_in_subagent_thinking)
        .collect();
    let mut gaps = Vec::new();
    for tool_display in [
        ToolDisplayMode::Hidden,
        ToolDisplayMode::Truncated,
        ToolDisplayMode::Full,
    ] {
        let shown = viewer_text_with_thinking(&row, tool_display, true);
        let hidden = viewer_text_with_thinking(&row, tool_display, false);
        for marker in &markers {
            if !shown.contains(marker.text) {
                gaps.push(format!(
                    "{agent:?} {tool_display:?} with thinking shown is missing {}",
                    marker.text
                ));
            }
            if hidden.contains(marker.text) {
                gaps.push(format!(
                    "{agent:?} {tool_display:?} with thinking hidden shows {}",
                    marker.text
                ));
            }
        }
    }
    (gaps, markers.len())
}

#[test]
fn viewer_shows_each_agents_subagent_thinking_in_every_tools_mode_only_with_thinking_shown() {
    let mut gaps = Vec::new();
    let mut markers = 0;
    for session in every_record_sessions() {
        let (session_gaps, session_markers) = subagent_thinking_gaps(&session);
        gaps.extend(session_gaps);
        markers += session_markers;
    }

    assert!(gaps.is_empty(), "{}", gaps.join("\n"));
    assert!(
        markers > 0,
        "some agent's fixture contains a sub-agent's thinking"
    );
}

/// Each call marker whose run shows another summary-mode row than the
/// fixture names, and each output line that shows a call marker beside a JSON
/// key.
fn call_gaps(session: &AgentSession) -> Vec<String> {
    let agent = session.row.source;
    let cached = cache_every_record_session(session);
    let calls: Vec<_> = session
        .markers
        .iter()
        .filter_map(|marker| Some((marker, marker.summary_row?)))
        .collect();
    let summary = viewer_text(&cached, ToolDisplayMode::Hidden);
    let mut gaps: Vec<String> = calls
        .iter()
        .filter(|(_, row)| {
            !summary
                .lines()
                .any(|line| line.trim_end().ends_with(&format!("│ {row}")))
        })
        .map(|(marker, row)| {
            format!(
                "{agent:?} summary mode has no `{row}` row for the {}",
                marker.record
            )
        })
        .collect();
    for (output, text) in outputs(&cached) {
        for (marker, _) in &calls {
            if text
                .lines()
                .any(|line| line.contains(marker.text) && line.contains("\":"))
            {
                gaps.push(format!(
                    "{agent:?} {output} shows the {} as raw JSON",
                    marker.record
                ));
            }
        }
    }
    if !gaps.is_empty() {
        gaps.push(format!("{agent:?} summary mode:\n{summary}"));
    }
    gaps
}

/// Search texts, each with its origin's name.
type TextsWithOrigins = Vec<(String, &'static str)>;

/// The texts of `row`'s session the viewer's search covers, and the texts
/// the session list reads from the cache outside the sub-agent metadata,
/// each with its origin, line breaks as spaces, sorted.
fn viewer_and_list_search_texts(row: &Conversation) -> (TextsWithOrigins, TextsWithOrigins) {
    let conversation = current_copy(parse_conversation_file_interactively(
        &InteractiveCache::at(test_cache_base()),
        address_of(row),
        &row.publication,
    ))
    .conversation;
    let mut viewer: Vec<_> = super::viewer::StopTexts::of(&conversation)
        .origins_and_texts()
        .map(|(origin, text)| (text.replace('\n', " "), origin.name()))
        .collect();
    viewer.sort();
    let cached = crate::search::lexical::SessionSearchTexts::read(
        row.cached_session
            .as_ref()
            .expect("the load caches the row"),
    )
    .expect("the cache contains the copy");
    let mut list: Vec<_> = cached
        .texts_outside_subagent_metadata()
        .into_iter()
        .map(|(text, origin)| (text.to_owned(), origin.name()))
        .collect();
    list.sort();
    (viewer, list)
}

#[test]
fn viewer_search_covers_each_agents_texts_list_search_reads() {
    let mut gaps = Vec::new();
    let mut texts = 0;
    for session in every_record_sessions() {
        let row = cache_every_record_session(&session);
        let (viewer, list) = viewer_and_list_search_texts(&row);
        texts += viewer.len();
        if viewer != list {
            gaps.push(format!(
                "{:?}:\nviewer: {viewer:#?}\nlist: {list:#?}",
                row.source
            ));
        }
    }

    assert!(
        gaps.is_empty(),
        "the viewer's search covers the texts the list's search reads, with their origins:\n{}",
        gaps.join("\n")
    );
    assert!(texts > 0, "the fixtures contain search texts");
}

#[test]
fn each_agents_calls_show_their_summary_row_and_no_output_shows_them_as_raw_json() {
    let gaps: Vec<String> = every_record_sessions().iter().flat_map(call_gaps).collect();

    assert!(gaps.is_empty(), "{}", gaps.join("\n"));
}
