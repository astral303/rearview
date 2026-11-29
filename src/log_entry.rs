use crate::agent::transcript::tool_result_search_text;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type")]
#[serde(rename_all = "lowercase")]
pub enum LogEntry {
    Summary {
        summary: String,
    },
    User {
        message: UserMessage,
        /// ISO 8601 timestamp when this message was sent
        #[serde(default)]
        timestamp: Option<String>,
        /// UUID for linking with turn_duration entries
        #[allow(dead_code)]
        uuid: Option<String>,
        /// The working directory when this message was sent
        cwd: Option<String>,
        /// When set, this message is part of a subagent conversation
        /// spawned by the Task tool call with this ID
        #[serde(default, rename = "parent_tool_use_id")]
        parent_tool_use_id: Option<String>,
        /// The call this message answers. Claude Code sets it to the `Skill`
        /// call on the skill text it records after loading a skill; the
        /// Codex reader, to the question call a user's answer names.
        #[serde(
            default,
            rename = "sourceToolUseID",
            skip_serializing_if = "Option::is_none"
        )]
        source_tool_use_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    Assistant {
        message: AssistantMessage,
        #[serde(default)]
        agent: Option<String>,
        /// ISO 8601 timestamp when this message was sent
        #[serde(default)]
        timestamp: Option<String>,
        /// UUID for linking with turn_duration entries
        #[allow(dead_code)]
        uuid: Option<String>,
        /// When set, this message is part of a subagent conversation
        /// spawned by the Task tool call with this ID
        #[serde(default, rename = "parent_tool_use_id")]
        parent_tool_use_id: Option<String>,
    },
    #[serde(rename = "file-history-snapshot")]
    #[allow(dead_code)]
    FileHistorySnapshot {
        #[serde(rename = "messageId")]
        message_id: String,
        snapshot: serde_json::Value,
        #[serde(rename = "isSnapshotUpdate")]
        is_snapshot_update: bool,
    },
    Progress {
        data: serde_json::Value,
        #[serde(flatten)]
        extra: serde_json::Value,
    },
    #[allow(dead_code)]
    System {
        subtype: String,
        level: Option<String>,
        /// Duration in milliseconds for turn_duration entries
        #[serde(rename = "durationMs")]
        duration_ms: Option<u64>,
        /// Parent UUID for linking turn_duration to preceding message
        #[serde(rename = "parentUuid")]
        parent_uuid: Option<String>,
        #[serde(flatten)]
        extra: serde_json::Value,
    },
    #[serde(rename = "custom-title")]
    CustomTitle {
        #[serde(rename = "customTitle")]
        custom_title: String,
    },
    #[serde(rename = "ai-title")]
    AiTitle {
        #[serde(rename = "aiTitle")]
        ai_title: String,
    },
    #[serde(rename = "agent-name")]
    AgentName {
        #[allow(dead_code)]
        #[serde(rename = "agentName")]
        agent_name: String,
    },
    #[serde(rename = "permission-mode")]
    PermissionMode {
        #[allow(dead_code)]
        #[serde(flatten)]
        extra: serde_json::Value,
    },
    #[serde(rename = "pi-metadata")]
    PiMetadata {
        label: String,
        text: String,
        #[serde(default)]
        timestamp: Option<String>,
        #[serde(default = "default_true")]
        searchable: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
    },
    #[serde(other)]
    Unknown,
}

impl LogEntry {
    /// The timestamp the provider recorded for the entry. Only user,
    /// assistant and metadata entries carry one.
    pub fn timestamp(&self) -> Option<&str> {
        match self {
            LogEntry::User { timestamp, .. }
            | LogEntry::Assistant { timestamp, .. }
            | LogEntry::PiMetadata { timestamp, .. } => timestamp.as_deref(),
            _ => None,
        }
    }

    /// The content blocks of a user or assistant entry; empty for a user
    /// entry of plain text and for any other entry.
    pub fn content_blocks(&self) -> &[ContentBlock] {
        match self {
            LogEntry::Assistant { message, .. } => &message.content,
            LogEntry::User { message, .. } => match &message.content {
                UserContent::Blocks(blocks) => blocks,
                UserContent::String(_) => &[],
            },
            _ => &[],
        }
    }

    /// The timestamp of a user or assistant entry: the ones that date a
    /// session and extend its duration. A metadata record (`Model`, `Usage`,
    /// `Compaction`) is not activity, so a session holding nothing but model
    /// changes is neither dated by them nor given a duration from them.
    pub fn activity_timestamp(&self) -> Option<&str> {
        match self {
            LogEntry::User { timestamp, .. } | LogEntry::Assistant { timestamp, .. } => {
                timestamp.as_deref()
            }
            _ => None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// The label on a session recap's metadata row. The viewer and exports match it
/// to hide a recap while thinking is off.
pub const RECAP_LABEL: &str = "Recap";

/// The label on a row holding a hook's output or error.
pub const HOOK_LABEL: &str = "Hook";

/// The label on an agent's notice in the conversation.
pub const NOTICE_LABEL: &str = "Notice";

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct UserMessage {
    #[allow(dead_code)]
    pub role: String,
    pub content: UserContent,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum UserContent {
    String(String),
    Blocks(Vec<ContentBlock>),
}

impl UserContent {
    /// The message's text when the message is nothing but text.
    pub fn whole_text(&self) -> Option<&str> {
        match self {
            UserContent::String(text) => Some(text),
            UserContent::Blocks(blocks) => match blocks.as_slice() {
                [ContentBlock::Text { text }] => Some(text),
                _ => None,
            },
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct AssistantMessage {
    #[allow(dead_code)]
    pub role: String,
    pub content: Vec<ContentBlock>,
    pub model: Option<String>,
    pub usage: Option<TokenUsage>,
    /// Unique message ID to deduplicate streaming entries
    pub id: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    Shell,
    /// A script, shown as the tools it calls in its header and its source in
    /// its body. Its canonical input is the `source`, the tools it `calls`
    /// in order of first use, empty when it doesn't call a tool, and the
    /// settings it ran under: `yield_after_ms`, after which the call returns
    /// while the script runs on, and `max_output_tokens`.
    Script,
    /// A shell command the user ran themselves through the agent, which the
    /// model did not call. Its header reads `ran {command}`, with no tool name
    /// to print.
    UserShell,
    Read,
    Edit,
    Write,
    Grep,
    Glob,
    /// Lists one directory's entries. Its canonical input names the directory
    /// as `path`; a call without one lists the working directory.
    DirectoryListing,
    /// Names a file without reading it. Its canonical input names the file as
    /// `file_path`; the call has no result.
    FileReference,
    Skill,
    Agent,
    AgentMessage,
    /// A message another agent sent this one. Its canonical input names the
    /// sender as `sender`, and may carry the message's `kind`, its readable
    /// `message`, and `encrypted_by`, the agent that stored the text
    /// encrypted.
    ReceivedMessage,
    /// A sub-agent handing its report back to the agent that launched it.
    AgentReport,
    Wait,
    /// Questions the agent put to the user. Its canonical input is
    /// `questions`, a list of `{title, options}`, each option a string.
    UserQuestion,
    /// An update to the agent's task list. A reader that lays it out writes
    /// `steps`, a list of `{text, status}` with the status `pending`,
    /// `in_progress` or `completed`, and may add an `explanation` and the
    /// `calls` of the script that made the update; any other input shows as
    /// it is.
    TaskList,
    WebFetch,
    WebSearch,
    /// A result the agent received without calling anything, which a client
    /// handed it under a tool's authority. It classifies a `ToolResult`, not a
    /// call, so it reaches no header.
    ResultReceipt,
    #[default]
    Other,
}

/// The input key of an `AgentReport` call whose result confirmed delivery.
/// The Claude reader replaces the call's input with `{"delivered": true}` and
/// drops the result; the report shows once, in the parent's `Task` row.
pub const DELIVERED_REPORT_KEY: &str = "delivered";

/// The words a run's collapsed row uses for one kind of tool activity.
pub struct ToolSummaryPhrase {
    /// Render order, lowest first. Steps of ten leave room for a new kind
    /// between two others.
    pub order: u32,
    pub verb: &'static str,
    pub noun: &'static str,
    pub plural_noun: &'static str,
}

impl Tool {
    /// True when the canonical input names the file the tool works on as
    /// `file_path`. `Grep`, `Glob` and `DirectoryListing` take `path` instead,
    /// the directory they search or list.
    pub fn takes_file_path(self) -> bool {
        matches!(
            self,
            Tool::Read | Tool::Edit | Tool::Write | Tool::FileReference
        )
    }

    /// The kind this tool counts as in a run's row. A command the user ran
    /// counts as a shell command: the row names what happened, not who asked
    /// for it.
    pub fn summary_kind(self) -> Self {
        match self {
            Tool::UserShell => Tool::Shell,
            named => named,
        }
    }

    /// The verb and noun a run's row uses for this tool, once folded into its
    /// kind.
    pub fn summary_phrase(self) -> ToolSummaryPhrase {
        let (order, verb, noun, plural_noun) = match self.summary_kind() {
            Tool::Grep => (10, "Searched for", "pattern", "patterns"),
            Tool::Glob => (20, "Searched for", "file pattern", "file patterns"),
            Tool::DirectoryListing => (25, "listed", "directory", "directories"),
            Tool::Read => (30, "read", "file", "files"),
            Tool::FileReference => (35, "referenced", "file", "files"),
            Tool::Shell | Tool::UserShell => (40, "ran", "shell command", "shell commands"),
            Tool::Script => (45, "ran", "script", "scripts"),
            Tool::Edit => (50, "edited", "file", "files"),
            Tool::Write => (60, "wrote", "file", "files"),
            Tool::Skill => (65, "loaded", "skill", "skills"),
            Tool::Agent => (70, "started", "agent", "agents"),
            Tool::AgentMessage => (80, "messaged", "agent", "agents"),
            Tool::ReceivedMessage => (82, "received", "message", "messages"),
            Tool::AgentReport => (85, "handed back", "report", "reports"),
            Tool::Wait => (90, "waited", "time", "times"),
            Tool::UserQuestion => (95, "asked the user", "time", "times"),
            Tool::TaskList => (100, "updated the task list", "time", "times"),
            Tool::WebFetch => (110, "fetched", "URL", "URLs"),
            Tool::WebSearch => (120, "searched the web", "time", "times"),
            Tool::ResultReceipt => (130, "received", "tool result", "tool results"),
            Tool::Other => (140, "called", "tool", "tools"),
        };
        ToolSummaryPhrase {
            order,
            verb,
            noun,
            plural_noun,
        }
    }
}

/// The user's answer to a question an agent asked, as a text block of the
/// user's message holds it: the question as a one-line quote, a blank line,
/// then the answer. Codex writes this form itself when the question's id is
/// over 512 bytes.
pub struct QuotedAnswer<'a> {
    pub question: &'a str,
    pub answer: &'a str,
}

/// The most bytes of a question's title Codex quotes in an answer.
const QUOTED_QUESTION_BYTE_LIMIT: usize = 512;

impl<'a> QuotedAnswer<'a> {
    pub fn text(&self) -> String {
        format!(
            "> {}\n\n{}",
            Self::quoted_question(self.question),
            self.answer
        )
    }

    /// `title` as Codex quotes it in an answer: truncated to 512 bytes at a
    /// character boundary, its line breaks as spaces.
    pub fn quoted_question(title: &str) -> String {
        let end = title.floor_char_boundary(QUOTED_QUESTION_BYTE_LIMIT);
        title[..end].replace(['\n', '\r'], " ")
    }

    /// The question and the answer of a text of the shape [`Self::text`]
    /// writes: a `> ` line, a blank line, then the answer. `None` for text of
    /// another shape. A message the user typed can have this shape too:
    /// read it as an answer only on a message whose `source_tool_use_id`
    /// names a question call.
    pub fn parse(text: &'a str) -> Option<Self> {
        let (question, answer) = text.strip_prefix("> ")?.split_once("\n\n")?;
        (!question.contains('\n')).then_some(Self { question, answer })
    }
}

/// The replaced lines then the replacement, each signed as git prints a hunk:
/// the diff body of an `Edit`, whether the renderer builds it from
/// `old_string` and `new_string` or a provider from its own replacement pairs.
pub fn replacement_diff(old: &str, new: &str) -> String {
    old.lines()
        .map(|line| format!("-{line}"))
        .chain(new.lines().map(|line| format!("+{line}")))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "type")]
#[serde(rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        #[allow(dead_code)]
        id: String,
        /// The provider's own name for the tool; what headers print.
        name: String,
        /// Claude's transcripts carry no `tool` field, so a block read from one
        /// is `Other` until the Claude provider assigns it.
        #[serde(default)]
        tool: Tool,
        /// In the canonical shape for `tool` (`command` for `Shell`, `file_path`
        /// for `Read`, …); the provider reshapes its own keys when it maps.
        input: serde_json::Value,
    },
    ToolResult {
        #[allow(dead_code)]
        tool_use_id: String,
        #[serde(default)]
        content: Option<serde_json::Value>, // Optional in some user tool result entries
        /// The tool a standalone result names for itself. A client can hand the
        /// agent an output under a tool's authority without the agent having
        /// called anything; such a result answers no call and names its own
        /// tool. `None` for a result that answers a call, which the call above
        /// it names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        standalone_tool_name: Option<String>,
    },
    Thinking {
        thinking: String,
        #[allow(dead_code)]
        signature: String,
    },
    #[allow(dead_code)]
    Image {
        source: serde_json::Value,
    },
    /// Unknown content block type.
    #[serde(other)]
    Other,
}

/// The text an image shows as, in a message or a tool result:
/// `[Image: image/png]`, or `[Image]` when its record doesn't state a media
/// type of the form `type/subtype`.
pub fn image_placeholder(media_type: Option<&str>) -> String {
    match media_type.filter(|media_type| is_media_type(media_type)) {
        Some(media_type) => format!("[Image: {media_type}]"),
        None => "[Image]".to_owned(),
    }
}

/// True for `type/subtype`, each half made of ASCII letters, digits and
/// `.`, `+` or `-`.
fn is_media_type(text: &str) -> bool {
    let is_name = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
    };
    text.split_once('/')
        .is_some_and(|(kind, subtype)| is_name(kind) && is_name(subtype))
}

/// The text a tool reference shows as in a tool result: `[Tool: Monitor]`.
/// A tool search returns one for each tool it finds.
pub fn tool_reference_placeholder(tool_name: &str) -> String {
    format!("[Tool: {tool_name}]")
}

/// Extract only Text blocks (for previews and user-facing display)
pub fn extract_text_from_blocks(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The block a search text comes from, as search ranks it (see
/// [`crate::search::SearchOrigin`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextSource {
    /// Text of the conversation itself: a prompt, a reply, thinking, a
    /// sub-agent's report, a metadata row.
    Said,
    /// The tool call `call_id` of `tool`.
    Call { call_id: String, tool: Tool },
    /// The result answering the call `call_id`. A standalone result's
    /// `call_id` doesn't match any call of the session.
    Result { call_id: String },
}

impl TextSource {
    /// The source of a text `block` holds: said for text and thinking.
    pub fn of_block(block: &ContentBlock) -> Self {
        match block {
            ContentBlock::ToolUse { id, tool, .. } => Self::Call {
                call_id: id.clone(),
                tool: *tool,
            },
            ContentBlock::ToolResult { tool_use_id, .. } => Self::Result {
                call_id: tool_use_id.clone(),
            },
            _ => Self::Said,
        }
    }
}

/// A search text with its source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcedText {
    pub text: String,
    pub source: TextSource,
}

impl SourcedText {
    pub fn said(text: String) -> Self {
        Self {
            text,
            source: TextSource::Said,
        }
    }

    /// The texts of `sourced`, in order.
    pub fn texts(sourced: Vec<Self>) -> Vec<String> {
        sourced.into_iter().map(|sourced| sourced.text).collect()
    }
}

/// The search text of each Text block and each ToolResult's content, one
/// entry per block, without empty ones.
pub fn search_texts_of_blocks(blocks: &[ContentBlock]) -> Vec<String> {
    SourcedText::texts(sourced_search_texts_of_blocks(blocks))
}

/// [`search_texts_of_blocks`], each text with its block's source.
pub fn sourced_search_texts_of_blocks(blocks: &[ContentBlock]) -> Vec<SourcedText> {
    blocks
        .iter()
        .filter_map(|block| {
            let text = match block {
                ContentBlock::Text { text } => Some(text.clone()),
                ContentBlock::ToolResult {
                    content: Some(content),
                    ..
                } => tool_result_search_text(content),
                _ => None,
            }?;
            Some(SourcedText {
                text,
                source: TextSource::of_block(block),
            })
        })
        .filter(|sourced| !sourced.text.is_empty())
        .collect()
}

/// A searchable metadata entry as search reads it: `[label] text`.
pub fn labeled_metadata_text(label: &str, text: &str) -> String {
    if text.is_empty() {
        format!("[{label}]")
    } else {
        format!("[{label}] {text}")
    }
}

pub fn extract_text_from_user(content: &UserContent) -> String {
    match content {
        UserContent::String(text) => text.clone(),
        UserContent::Blocks(blocks) => extract_text_from_blocks(blocks),
    }
}

pub fn extract_text_from_assistant(message: &AssistantMessage) -> String {
    extract_text_from_blocks(&message.content)
}

/// Agent progress data from subagent conversations
#[derive(Debug, Deserialize, Serialize)]
pub struct AgentProgressData {
    #[allow(dead_code)]
    #[serde(rename = "type")]
    pub progress_type: String,
    #[serde(rename = "agentId")]
    pub agent_id: String,
    pub message: AgentMessage,
    #[allow(dead_code)]
    pub prompt: Option<String>,
}

/// Individual message within an agent conversation
#[derive(Debug, Deserialize, Serialize)]
pub struct AgentMessage {
    #[serde(rename = "type")]
    pub message_type: String, // "user" or "assistant"
    pub message: AgentMessageContent,
}

/// Content of an agent message (mirrors UserMessage/AssistantMessage structure)
#[derive(Debug, Deserialize, Serialize)]
pub struct AgentMessageContent {
    #[allow(dead_code)]
    pub role: String,
    pub content: AgentContent,
    /// The reply id: the records of one reply share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Agent message content is always an array of content blocks
#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum AgentContent {
    Blocks(Vec<ContentBlock>),
}

/// Who a sub-agent is, as the provider records it: the nickname and role it
/// ran under, and the task path its `spawn_agent` call named. The nickname is display
/// text only: the sub-agent's key stays its thread id, since a nickname
/// repeats across a long session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SubagentIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, rename = "agentPath", skip_serializing_if = "Option::is_none")]
    pub agent_path: Option<String>,
    /// The id the parent's records address the sub-agent by: a Claude agent
    /// id. A `SendMessage` call names it, and a report's task id carries it.
    #[serde(default, rename = "agentId", skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

impl SubagentIdentity {
    pub fn is_empty(&self) -> bool {
        self.nickname.is_none()
            && self.role.is_none()
            && self.agent_path.is_none()
            && self.agent_id.is_none()
    }
}

/// The agent id an `agent_progress` payload names, and the identity it
/// carries; `None` for any other payload or one without an identity.
pub fn agent_progress_identity(data: &serde_json::Value) -> Option<(&str, SubagentIdentity)> {
    if data.get("type").and_then(|t| t.as_str()) != Some("agent_progress") {
        return None;
    }
    let agent_id = data.get("agentId")?.as_str()?;
    let identity = serde_json::from_value(data.get("identity")?.clone()).ok()?;
    Some((agent_id, identity))
}

/// Format a parent_tool_use_id into a short display ID.
/// Strips the "toolu_" prefix and takes the first 7 characters.
pub fn short_parent_id(parent_tool_use_id: &str) -> String {
    let stripped = parent_tool_use_id
        .strip_prefix("toolu_")
        .unwrap_or(parent_tool_use_id);
    stripped[..stripped.len().min(7)].to_string()
}

/// Attempt to parse agent progress data from a Progress entry
pub fn parse_agent_progress(data: &serde_json::Value) -> Option<AgentProgressData> {
    // Check if this is an agent_progress type
    if data.get("type").and_then(|t| t.as_str()) != Some("agent_progress") {
        return None;
    }
    serde_json::from_value(data.clone()).ok()
}

/// The timestamp of a `Progress` record: its own `timestamp` field, beside
/// `data`.
pub fn progress_timestamp(extra: &serde_json::Value) -> Option<String> {
    extra
        .get("timestamp")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The id of the call that launched the sub-agent a `Progress` record
/// belongs to: its `parentToolUseID` field, beside `data`, as Claude Code
/// writes it and the splice writes it for a thread whose launch is known.
pub fn progress_launch_call(extra: &serde_json::Value) -> Option<String> {
    extra
        .get("parentToolUseID")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The user or assistant entry an `agent_progress` payload carries, shaped
/// as a Claude sidechain entry: `parent_tool_use_id` is the payload's
/// `agentId`, `timestamp` the record's. Any other entry is returned
/// unchanged.
pub fn convert_agent_progress(entry: LogEntry) -> LogEntry {
    let LogEntry::Progress { data, extra } = &entry else {
        return entry;
    };
    let timestamp = progress_timestamp(extra);
    let Some(AgentProgressData {
        agent_id,
        message:
            AgentMessage {
                message_type,
                message:
                    AgentMessageContent {
                        content: AgentContent::Blocks(blocks),
                        ..
                    },
            },
        ..
    }) = parse_agent_progress(data)
    else {
        return entry;
    };
    let parent_tool_use_id = Some(agent_id);
    match message_type.as_str() {
        "user" => LogEntry::User {
            message: UserMessage {
                role: message_type,
                content: UserContent::Blocks(blocks),
            },
            timestamp,
            uuid: None,
            cwd: None,
            parent_tool_use_id,
            source_tool_use_id: None,
            usage: None,
        },
        "assistant" => LogEntry::Assistant {
            message: AssistantMessage {
                role: message_type,
                content: blocks,
                model: None,
                usage: None,
                id: None,
            },
            agent: None,
            timestamp,
            uuid: None,
            parent_tool_use_id,
        },
        _ => entry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::transcript::bounded_tool_result_text;
    use serde_json::json;

    fn agent_progress(message_type: &str, content: serde_json::Value) -> LogEntry {
        LogEntry::Progress {
            data: json!({
                "type": "agent_progress",
                "agentId": "agent-abcdef",
                "message": {
                    "type": message_type,
                    "message": { "role": message_type, "content": content },
                },
            }),
            extra: json!({ "timestamp": "2026-09-26T15:54:12Z" }),
        }
    }

    #[test]
    fn agent_progress_reply_converts_into_sub_agent_assistant_entry() {
        let entry = convert_agent_progress(agent_progress(
            "assistant",
            json!([
                { "type": "text", "text": "done" },
                { "type": "tool_use", "id": "call_1", "name": "exec", "tool": "shell",
                  "input": { "command": "ls" } },
            ]),
        ));

        let LogEntry::Assistant {
            message,
            parent_tool_use_id,
            timestamp,
            ..
        } = entry
        else {
            panic!("an assistant entry, got {entry:?}");
        };
        assert_eq!(parent_tool_use_id.as_deref(), Some("agent-abcdef"));
        assert_eq!(timestamp.as_deref(), Some("2026-09-26T15:54:12Z"));
        assert!(matches!(&message.content[0], ContentBlock::Text { text } if text == "done"));
        assert!(matches!(
            &message.content[1],
            ContentBlock::ToolUse {
                tool: Tool::Shell,
                ..
            }
        ));
    }

    #[test]
    fn agent_progress_user_turn_converts_into_sub_agent_user_entry() {
        let entry = convert_agent_progress(agent_progress(
            "user",
            json!([{ "type": "tool_result", "tool_use_id": "call_1", "content": "ok" }]),
        ));

        let LogEntry::User {
            message,
            parent_tool_use_id,
            ..
        } = entry
        else {
            panic!("a user entry, got {entry:?}");
        };
        assert_eq!(parent_tool_use_id.as_deref(), Some("agent-abcdef"));
        assert!(matches!(
            message.content,
            UserContent::Blocks(blocks) if matches!(&blocks[0], ContentBlock::ToolResult { .. })
        ));
    }

    #[test]
    fn converting_doesnt_change_other_entries() {
        let hook_progress = LogEntry::Progress {
            data: json!({ "type": "hook_progress" }),
            extra: json!({}),
        };
        assert!(matches!(
            convert_agent_progress(hook_progress),
            LogEntry::Progress { .. }
        ));
        let summary = LogEntry::Summary {
            summary: "s".into(),
        };
        assert!(matches!(
            convert_agent_progress(summary),
            LogEntry::Summary { .. }
        ));
    }

    #[test]
    fn metadata_record_carries_timestamp_but_is_not_activity() {
        let metadata = LogEntry::PiMetadata {
            label: "Model".into(),
            text: "gpt".into(),
            timestamp: Some("2024-03-01T00:06:00.000Z".into()),
            searchable: false,
            usage: None,
        };
        assert_eq!(metadata.timestamp(), Some("2024-03-01T00:06:00.000Z"));
        assert_eq!(metadata.activity_timestamp(), None);
    }

    #[test]
    fn quoted_answer_reads_back_as_its_question_and_answer() {
        let written = QuotedAnswer {
            question: "Which profile\nfor the cool start?",
            answer: "warm idle\n\nthen cold",
        }
        .text();

        let read = QuotedAnswer::parse(&written).expect("the text a quoted answer wrote");
        assert_eq!(
            (read.question, read.answer),
            (
                "Which profile for the cool start?",
                "warm idle\n\nthen cold"
            )
        );
        assert!(QuotedAnswer::parse("a typed reply\n\nwithout a quote").is_none());
    }

    #[test]
    fn answer_starting_with_quote_reads_back_whole() {
        let written = QuotedAnswer {
            question: "Which profile?",
            answer: "> warm idle\n\n> cold start",
        }
        .text();

        let read = QuotedAnswer::parse(&written).expect("the text a quoted answer wrote");
        assert_eq!(
            (read.question, read.answer),
            ("Which profile?", "> warm idle\n\n> cold start")
        );
    }

    #[test]
    fn extract_text_from_blocks_only_text() {
        let blocks = vec![
            ContentBlock::Text {
                text: "hello".into(),
            },
            ContentBlock::ToolResult {
                tool_use_id: "id".into(),
                standalone_tool_name: None,
                content: Some(json!("tool output")),
            },
        ];
        assert_eq!(extract_text_from_blocks(&blocks), "hello");
    }

    #[test]
    fn search_texts_hold_each_text_block_and_tool_result_string() {
        let blocks = vec![
            ContentBlock::Text {
                text: "hello".into(),
            },
            ContentBlock::ToolResult {
                tool_use_id: "id".into(),
                standalone_tool_name: None,
                content: Some(json!("tool output here")),
            },
        ];
        assert_eq!(
            search_texts_of_blocks(&blocks),
            ["hello", "tool output here"]
        );
    }

    #[test]
    fn search_texts_include_tool_result_array() {
        let blocks = vec![ContentBlock::ToolResult {
            tool_use_id: "id".into(),
            standalone_tool_name: None,
            content: Some(json!([
                {"type": "text", "text": "line one"},
                {"type": "text", "text": "line two"}
            ])),
        }];
        let result = search_texts_of_blocks(&blocks).concat();
        assert!(result.contains("line one"));
        assert!(result.contains("line two"));
    }

    #[test]
    fn image_placeholder_names_valid_media_type() {
        assert_eq!(image_placeholder(Some("image/png")), "[Image: image/png]");
        assert_eq!(
            image_placeholder(Some("image/svg+xml")),
            "[Image: image/svg+xml]"
        );
    }

    #[test]
    fn image_placeholder_doesnt_name_malformed_media_type() {
        for media_type in [None, Some(""), Some("png"), Some("image/"), Some("/png")] {
            assert_eq!(image_placeholder(media_type), "[Image]", "{media_type:?}");
        }
        for media_type in ["image/ png", "image/png\n[Tool: Read]", "image /png"] {
            assert_eq!(
                image_placeholder(Some(media_type)),
                "[Image]",
                "whitespace or a line break inside {media_type:?}"
            );
        }
    }

    #[test]
    fn search_texts_read_image_in_array_as_placeholder_without_its_data() {
        let blocks = vec![ContentBlock::ToolResult {
            tool_use_id: "id".into(),
            standalone_tool_name: None,
            content: Some(json!([
                {"type": "text", "text": "visible"},
                {"type": "image", "source": {"media_type": "image/png", "data": "base64..."}}
            ])),
        }];
        assert_eq!(
            search_texts_of_blocks(&blocks),
            ["visible\n[Image: image/png]"]
        );
    }

    #[test]
    fn search_texts_handle_none_content() {
        let blocks = vec![ContentBlock::ToolResult {
            tool_use_id: "id".into(),
            standalone_tool_name: None,
            content: None,
        }];
        assert!(search_texts_of_blocks(&blocks).is_empty());
    }

    #[test]
    fn search_texts_handle_empty_string_content() {
        let blocks = vec![ContentBlock::ToolResult {
            tool_use_id: "id".into(),
            standalone_tool_name: None,
            content: Some(json!("")),
        }];
        assert!(search_texts_of_blocks(&blocks).is_empty());
    }

    #[test]
    fn bounded_tool_result_text_array_with_plain_strings() {
        let content = json!(["line one", "line two"]);
        let result = bounded_tool_result_text(&content);
        assert_eq!(result, Some("line one\nline two".into()));
    }

    #[test]
    fn bounded_tool_result_text_object_without_type() {
        let content = json!([{"text": "no type field"}]);
        let result = bounded_tool_result_text(&content);
        assert_eq!(result, Some("no type field".into()));
    }

    #[test]
    fn deserializes_user_message_with_document_block() {
        // Unknown block types parse as `Other` without hiding text blocks.
        let message: UserMessage = serde_json::from_value(json!({
            "role": "user",
            "content": [
                {
                    "type": "document",
                    "source": {
                        "type": "base64",
                        "media_type": "application/pdf",
                        "data": "JVBERi0xLjcK..."
                    }
                },
                { "type": "text", "text": "summarize this" }
            ]
        }))
        .expect("document block should deserialize as Other");

        match &message.content {
            UserContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 2);
                assert!(matches!(blocks[0], ContentBlock::Other));
            }
            other => panic!("expected blocks, got {other:?}"),
        }
        assert_eq!(extract_text_from_user(&message.content), "summarize this");
    }

    #[test]
    fn tool_use_block_without_tool_field_deserializes_as_other() {
        let block: ContentBlock = serde_json::from_value(json!({
            "type": "tool_use",
            "id": "toolu_1",
            "name": "Bash",
            "input": {"command": "pwd"}
        }))
        .unwrap();

        assert!(matches!(
            block,
            ContentBlock::ToolUse {
                tool: Tool::Other,
                ..
            }
        ));
    }

    #[test]
    fn tool_field_round_trips_through_json() {
        let block = ContentBlock::ToolUse {
            id: "toolu_1".into(),
            name: "shell_command".into(),
            tool: Tool::Shell,
            input: json!({"command": "pwd"}),
        };

        let json = serde_json::to_value(&block).unwrap();
        assert_eq!(json["tool"], json!("shell"));
        let restored: ContentBlock = serde_json::from_value(json).unwrap();
        assert!(matches!(
            restored,
            ContentBlock::ToolUse {
                tool: Tool::Shell,
                ..
            }
        ));
    }

    #[test]
    fn quoted_question_is_truncated_at_character_boundary_with_line_breaks_as_spaces() {
        let title = format!("{}é\nrest", "x".repeat(511));

        assert_eq!(
            QuotedAnswer::quoted_question(&title),
            "x".repeat(511),
            "the two-byte `é` would end past byte 512"
        );
        assert_eq!(
            QuotedAnswer::quoted_question("Keep recording\r\nonce warm?"),
            "Keep recording  once warm?"
        );
    }
}
