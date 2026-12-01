use super::*;
use crate::clock::{Clock, TestClock};
use crate::history::provider::contract_tests::{AgentSession, every_record_sessions};
use crate::history::provider::{Fingerprint, SessionRoot, SessionStub, TitleAndSummary};
use crate::history::{Conversation, DisplayEntries, Source, normalized_session};
use entries::path_text;
use std::time::{Duration, UNIX_EPOCH};

mod bounded;
mod diff_write;
mod file_keys;
mod lifecycle;
mod message_schema;
mod own_message_counts;
mod record_from_parse;
mod search_texts;
mod sources;
mod stored_rows;
mod subagent_count;
mod transcript_references;

const CACHE_KEY: &str = "every-record";

/// The cache in `directory` as one rearview reaches it, on test time.
pub(crate) fn rearview_at(directory: &Path) -> CacheBase {
    CacheBase::new(
        directory,
        ProcessIdentity::default(),
        std::sync::Arc::new(TestClock::default()),
        crate::history::provider::walk::SystemCanonicaliser::shared(),
    )
}

/// Marks `copy`'s session row `writing`, as a write holds it until its batch
/// commits.
pub(crate) fn mark_writing(copy: &super::CachedSession) {
    SqliteCache::open(&copy.base)
        .unwrap()
        .connection
        .execute(
            "UPDATE sessions SET status = ?2 WHERE generation = ?1",
            rusqlite::params![copy.generation, super::catalogue::WRITING],
        )
        .unwrap();
}

/// Replaces `from` with `to` in the stored part texts of `copy`'s session and
/// keeps its generation, which no write does. A read shows `to` only when it
/// reads the altered rows.
pub(crate) fn alter_stored_texts(copy: &super::CachedSession, from: &str, to: &str) {
    SqliteCache::open(&copy.base)
        .unwrap()
        .connection
        .execute(
            "UPDATE parts SET text = replace(text, ?2, ?3) \
             WHERE session = (SELECT id FROM sessions WHERE generation = ?1)",
            rusqlite::params![copy.generation, from, to],
        )
        .unwrap();
}

/// Adds `text` as a dialogue text to each stored entry outside every message
/// of `copy`'s session, as no write does: `ClaudeHome`'s sessions don't
/// contain any search text outside messages.
pub(crate) fn add_texts_outside_messages(copy: &super::CachedSession, text: &str) {
    let added = SqliteCache::open(&copy.base)
        .unwrap()
        .connection
        .execute(
            "INSERT INTO parts (session, entry, part, kind, search_field, search_origin, \
             entry_sequence, search_position, text) SELECT session, id, 1000, 'text', 0, 1, \
             sequence, 1000, ?2 FROM entries WHERE message IS NULL \
             AND session = (SELECT id FROM sessions WHERE generation = ?1)",
            rusqlite::params![copy.generation, text],
        )
        .unwrap();
    assert!(
        added > 0,
        "the session stores an entry outside every message"
    );
}

/// A start of the cache's generation counter again, with the sessions kept.
#[derive(Clone, Copy, Debug)]
pub(crate) enum GenerationsRestart {
    /// The counter set back to 0: the next writes number below every stored
    /// generation.
    SetBack,
    /// The counter dropped, as a rebuild or a low-space deletion drops
    /// `meta`: the next write starts a numbering of its own.
    Dropped,
}

/// Restarts the generation counter of `copy`'s cache as `restart` names.
pub(crate) fn restart_generations(copy: &super::CachedSession, restart: GenerationsRestart) {
    let statement = match restart {
        GenerationsRestart::SetBack => "UPDATE meta SET value = '0' WHERE key = 'last_generation'",
        GenerationsRestart::Dropped => "DELETE FROM meta WHERE key = 'last_generation'",
    };
    let changed = SqliteCache::open(&copy.base)
        .unwrap()
        .connection
        .execute(statement, [])
        .unwrap();
    assert_eq!(changed, 1, "the cache stores its generation counter");
}

/// Gives the session `copy` reads a new generation, as a write of another
/// copy of it does, and returns that generation.
pub(crate) fn replace_copy(copy: &super::CachedSession) -> i64 {
    let cache = SqliteCache::open(&copy.base).unwrap();
    cache
        .connection
        .query_row(
            "UPDATE sessions SET generation = generation + 1000000 WHERE generation = ?1 \
             RETURNING generation",
            [copy.generation],
            |row| row.get(0),
        )
        .unwrap()
}

/// A read-write connection to the session cache in `base`, as another
/// rearview's write opens it. It doesn't take refresh ownership: a test
/// holding another rearview's ownership keeps it.
fn other_rearviews_connection(base: &Path) -> Connection {
    let connection = connection::open(
        &database_path(base),
        connection::Access::ReadWrite,
        WAITING_BUSY_TIMEOUT,
    )
    .unwrap();
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .unwrap();
    connection
}

/// Removes every session whose `column` of `sessions` holds `value` from the
/// session cache in `base`, as another rearview's write removing it does.
pub(crate) fn remove_sessions_where(base: &Path, column: &str, value: &str) {
    let removed = other_rearviews_connection(base)
        .execute(
            &format!("DELETE FROM sessions WHERE {column} = ?1"),
            [value],
        )
        .unwrap();
    assert!(
        removed > 0,
        "the cache holds a session whose {column} is {value}"
    );
}

/// Marks every session row whose `column` of `sessions` holds `value` in the
/// session cache in `base` `writing`, as another rearview's write marks it
/// until its batch commits.
pub(crate) fn mark_sessions_writing_where(base: &Path, column: &str, value: &str) {
    let marked = other_rearviews_connection(base)
        .execute(
            &format!("UPDATE sessions SET status = ?2 WHERE {column} = ?1"),
            params![value, catalogue::WRITING],
        )
        .unwrap();
    assert!(
        marked > 0,
        "the cache holds a session whose {column} is {value}"
    );
}

/// Renames the table `roots` of the session cache in `base`: every read of a
/// session's row through its root fails.
/// Stores text that isn't JSON as the input of each tool call of the
/// sessions under `cache_key` in the session cache in `base`: a read of one
/// of those calls fails.
pub(crate) fn damage_call_inputs_of(base: &Path, cache_key: &str) {
    let damaged = other_rearviews_connection(base)
        .execute(
            "UPDATE parts SET json = 'not JSON' WHERE kind = 'call' \
             AND session IN (SELECT id FROM sessions WHERE cache_key = ?1)",
            [cache_key],
        )
        .unwrap();
    assert!(damaged > 0, "the session {cache_key} stores a tool call");
}

/// Stores a code that names no origin as the search origin of each searched
/// part in the session cache in `base`: a read of their search texts fails.
pub(crate) fn damage_search_origins(base: &Path) {
    let damaged = other_rearviews_connection(base)
        .execute(
            "UPDATE parts SET search_origin = 99 WHERE search_origin IS NOT NULL",
            [],
        )
        .unwrap();
    assert!(damaged > 0, "the cache stores a searched part");
}

pub(crate) fn hide_roots_table(base: &Path) {
    other_rearviews_connection(base)
        .execute_batch("ALTER TABLE roots RENAME TO roots_hidden")
        .unwrap();
}

/// Stores `bytes`, whether or not they are UTF-8, as the text of each
/// semantic turn of the sessions under `cache_key` in the session cache in
/// `base`.
pub(crate) fn store_semantic_turns_of(base: &Path, cache_key: &str, bytes: &[u8]) {
    let connection = connection::open(
        &database_path(base),
        connection::Access::ReadWrite,
        WAITING_BUSY_TIMEOUT,
    )
    .unwrap();
    let stored = connection
        .execute(
            "UPDATE semantic_turns SET text = CAST(?2 AS TEXT) \
             WHERE session IN (SELECT id FROM sessions WHERE cache_key = ?1)",
            params![cache_key, bytes],
        )
        .unwrap();
    assert!(
        stored > 0,
        "the cache holds semantic turns under {cache_key}"
    );
}

pub(super) fn admitted_cache(base: &Path) -> super::OwnedCache {
    let cache = SqliteCache::open(&rearview_at(base)).unwrap();
    cache.mark_admitted().unwrap();
    cache
}

/// An admitted cache in a temporary directory of its own, removed with it.
pub(super) struct TemporaryCache {
    // Declared before `base`, so its connection closes before the directory
    // is removed: Windows doesn't delete an open database file.
    cache: super::OwnedCache,
    base: tempfile::TempDir,
}

impl TemporaryCache {
    pub(super) fn admitted() -> Self {
        let base = tempfile::tempdir().unwrap();
        let cache = admitted_cache(base.path());
        Self { cache, base }
    }

    pub(super) fn base_path(&self) -> &Path {
        self.base.path()
    }
}

impl std::ops::Deref for TemporaryCache {
    type Target = super::OwnedCache;

    fn deref(&self) -> &super::OwnedCache {
        &self.cache
    }
}

impl std::ops::DerefMut for TemporaryCache {
    fn deref_mut(&mut self) -> &mut super::OwnedCache {
        &mut self.cache
    }
}

/// The session root of tests that store a session's paths without writing
/// its files: `rearview-test-session-root` in the temp folder, created when
/// missing. The cache stores a session only below a root that
/// canonicalises. Every test process reuses this directory and leaves it,
/// because a temporary directory kept in a `static` is never dropped.
#[allow(clippy::disallowed_methods)]
pub(super) fn shared_session_root() -> SessionRoot {
    // Not through `RootEnvironment::of_process`: in a test build it creates
    // a home directory for the test.
    let path = std::env::temp_dir().join("rearview-test-session-root");
    std::fs::create_dir_all(&path).expect("the shared session root exists");
    SessionRoot::new(path)
}

/// Checks the field order on Windows alone: elsewhere a directory is removed
/// with the database open.
#[test]
fn dropped_temporary_cache_doesnt_leave_its_directory() {
    let cache = TemporaryCache::admitted();
    let base = cache.base_path().to_path_buf();

    drop(cache);

    assert!(!base.exists(), "the drop removes {}", base.display());
}

/// The record a load writes for `stub`'s session under `root`, from the
/// provider's parse, and that parse's row.
pub(crate) fn parsed_record_and_row(
    source: Source,
    root: &SessionRoot,
    stub: &SessionStub,
) -> (SessionRecord, Conversation) {
    let stamps = StubStamps::current(stub);
    let listed = source
        .provider()
        .storage()
        .parse_session(
            crate::history::FOR_FIXTURES,
            stub,
            root,
            None,
            &|| {},
            &TestClock::default(),
        )
        .unwrap()
        .expect("the session is listed");
    let ListedRecord::Built(record) = SessionRecord::listed(
        &crate::history::sqlite_cache::RecordPlace {
            storage: storage_of(source),
            source,
            roots: crate::history::sqlite_cache::SessionRoots::of_system(root),
            directories: &crate::history::path::CanonicalDirectories::of_system(),
            linker: source.provider().storage().thread_linker(),
            reader: source.provider().storage().transcript_reader(),
        },
        stub,
        stamps,
        &listed.row,
        listed.transcripts,
    ) else {
        panic!("the session has a record");
    };
    (*record, listed.row)
}

/// The record a load writes for `stub`'s session under `root`, from the
/// provider's parse.
pub(crate) fn parsed_record(
    source: Source,
    root: &SessionRoot,
    stub: &SessionStub,
) -> SessionRecord {
    parsed_record_and_row(source, root, stub).0
}

/// `session`'s row as the catalogue lists it after its parse is written to
/// the cache in `base`: a row reading its copy.
pub(crate) fn cached_row(base: &Path, session: &AgentSession) -> Conversation {
    parsed_and_cached_row(base, session).1
}

/// `session`'s row as its parse lists it, and as the catalogue lists it
/// after the parse is written to the cache in `base`.
pub(crate) fn parsed_and_cached_row(
    base: &Path,
    session: &AgentSession,
) -> (Conversation, Conversation) {
    let cache = admitted_cache(base);
    let source = session.row.source;
    let storage = storage_of(source);
    cache.admit_storage(storage).unwrap();
    let root = root_of(session);
    let stub = stub_of(session, 1);
    let (record, parsed) = parsed_record_and_row(source, &root, &stub);
    cache.write(&record).unwrap();
    let CatalogueSession::Listed(listed) = cache
        .catalogue_session(storage, source, &root, &stub.cache_key, false)
        .unwrap()
        .unwrap()
    else {
        panic!("the fixture session is listed")
    };
    (parsed, *listed)
}

/// Each agent's every-record session cached in one database in `base`, as
/// their copies.
pub(super) fn every_record_copies(base: &Path) -> Vec<super::CachedSession> {
    every_record_rows(base)
        .into_iter()
        .map(|listed| listed.cached_session.unwrap())
        .collect()
}

/// Each agent's every-record session cached in one database in `base`, as
/// the catalogue lists them.
pub(super) fn every_record_rows(base: &Path) -> Vec<Conversation> {
    let cache = admitted_cache(base);
    every_record_sessions()
        .iter()
        .map(|session| {
            let row = &session.row;
            let storage = storage_of(row.source);
            cache.admit_storage(storage).unwrap();
            let root = root_of(session);
            let stub = stub_of(session, 1);
            cache
                .write(&parsed_record(row.source, &root, &stub))
                .unwrap();
            let CatalogueSession::Listed(listed) = cache
                .catalogue_session(storage, row.source, &root, &stub.cache_key, false)
                .unwrap()
                .unwrap()
            else {
                panic!("the fixture session is listed")
            };
            *listed
        })
        .collect()
}

fn source_record(source: Source, path: &Path) -> (SessionRecord, SessionRoot) {
    let session = AgentSession::new(source, path.to_path_buf(), Vec::new(), Vec::new());
    let root = root_of(&session);
    let record = parsed_record(source, &root, &stub_of(&session, 1));
    (record, root)
}

/// `session`'s stub, as discovery would find its transcripts modified at
/// `modified_secs`.
pub(super) fn stub_of(session: &AgentSession, modified_secs: u64) -> SessionStub {
    let fingerprint = if session.row.source == Source::OpenCode {
        opencode_fingerprint(&root_of(session), &session.row.path)
    } else {
        Fingerprint {
            size: 1_000,
            modified: Some(UNIX_EPOCH + Duration::from_secs(modified_secs)),
        }
    };
    SessionStub {
        locator: session.row.path.clone(),
        subagents: session.row.subagents.clone(),
        cache_key: CACHE_KEY.to_owned(),
        fingerprint,
    }
}

/// The stamp of the OpenCode session at `locator` under `root`, as its
/// storage reads it from the database.
pub(super) fn opencode_fingerprint(root: &SessionRoot, locator: &Path) -> Fingerprint {
    let stamp = Source::OpenCode
        .provider()
        .storage()
        .current_fingerprint(root, locator)
        .unwrap()
        .unwrap();
    Fingerprint {
        size: stamp.file_size,
        modified: Some(UNIX_EPOCH + Duration::new(stamp.mtime_secs, stamp.mtime_nsecs)),
    }
}

/// The root of `session`: the deepest directory holding all its files.
pub(super) fn root_of(session: &AgentSession) -> SessionRoot {
    SessionRoot::new(
        crate::history::environment::test_support::directory_holding_files(
            &session.row.path,
            &session.row.subagents,
        ),
    )
}

pub(super) fn storage_of(source: Source) -> SessionCache {
    source.provider().storage().cache()
}

#[test]
fn every_agents_cached_entries_preserve_agent_messages_and_viewer_output() {
    use crate::agent::transcript::AgentTranscript;
    use crate::tui::viewer::{self, RenderOptions, ToolDisplayMode};

    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    for session in every_record_sessions() {
        let row = &session.row;
        let storage = storage_of(row.source);
        let root = root_of(&session);
        let record = parsed_record(row.source, &root, &stub_of(&session, 1));
        cache.write(&record).unwrap();
        let Some(CatalogueSession::Listed(restored)) = cache
            .catalogue_session(storage, row.source, &root, CACHE_KEY, false)
            .unwrap()
        else {
            panic!("{:?}'s session is listed", row.source)
        };
        assert_eq!(
            restored
                .subagents
                .iter()
                .map(|path| path_text(path))
                .collect::<Vec<_>>(),
            row.subagents
                .iter()
                .map(|path| path_text(path))
                .collect::<Vec<_>>(),
            "{:?}'s sub-agents are restored as discovery spells them",
            row.source
        );
        let expected = normalized_session(
            crate::history::FOR_FIXTURES,
            row.source,
            &row.path,
            &row.subagents,
        )
        .unwrap();

        let read = cache.entries(storage, &root, CACHE_KEY).unwrap().unwrap();

        let malformed = |entries: &TranscriptEntries| {
            entries
                .malformed_lines
                .iter()
                .map(|line| line.line_number)
                .collect::<Vec<_>>()
        };
        let malformed_details = |entries: &TranscriptEntries| {
            entries
                .malformed_lines
                .iter()
                .map(|line| {
                    format!(
                        "{} {:?}",
                        line.line_number,
                        line.detail.as_ref().map(|detail| (
                            &detail.line_content,
                            &detail.error_message,
                            &detail.context_before,
                            &detail.context_after
                        ))
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(malformed_details(&read), malformed_details(&expected));
        // A title the agent keeps outside the transcript doesn't have an
        // entry: the transcript reads it from the session row, as a numbered
        // read does.
        let read_transcript =
            AgentTranscript::from_entries(&row.path, read.entries.clone(), malformed(&read))
                .unwrap()
                .titled(TitleAndSummary {
                    custom_title: restored.custom_title.clone(),
                    summary: restored.summary.clone(),
                });
        let expected_transcript = AgentTranscript::from_entries(
            &row.path,
            expected.entries.clone(),
            malformed(&expected),
        )
        .unwrap()
        .titled(TitleAndSummary {
            custom_title: row.custom_title.clone(),
            summary: row.summary.clone(),
        });
        assert_eq!(
            canonical_message_times(read_transcript),
            canonical_message_times(expected_transcript),
            "{:?}'s cached agent messages match the parse's",
            row.source,
        );
        assert!(
            expected
                .entries
                .iter()
                .any(|(record, _)| record.transcript.is_some())
                || row.subagents.is_empty(),
            "{:?}'s every-record session splices its sub-agents in",
            row.source
        );
        let expected = viewer::parsed_conversation(DisplayEntries::from(expected));
        let read = viewer::parsed_conversation(DisplayEntries::from(read));
        for tool_display in [
            ToolDisplayMode::Hidden,
            ToolDisplayMode::Truncated,
            ToolDisplayMode::Full,
        ] {
            for show_thinking in [false, true] {
                for show_timing in [false, true] {
                    let options = RenderOptions {
                        tool_display,
                        show_thinking,
                        show_timing,
                        content_width: 120,
                        revealed_blocks: Default::default(),
                        expanded_tool_outputs: Default::default(),
                        can_expand: false,
                        today: TestClock::default().today(),
                        zone: TestClock::default().zone(),
                    };
                    let expected = viewer::render_parsed_conversation(&expected, &options);
                    let read = viewer::render_parsed_conversation(&read, &options);
                    assert_eq!(
                        format!("{:?}", read.lines),
                        format!("{:?}", expected.lines),
                        "{:?}'s cached entries render the parse's viewer lines",
                        row.source
                    );
                    assert_eq!(
                        format!("{:?}", read.messages),
                        format!("{:?}", expected.messages)
                    );
                    assert_eq!(format!("{:?}", read.calls), format!("{:?}", expected.calls));
                }
            }
        }
    }
}

fn canonical_message_times(
    mut transcript: crate::agent::transcript::AgentTranscript,
) -> crate::agent::transcript::AgentTranscript {
    use crate::agent::transcript::AgentMessagePart;
    for message in &mut transcript.messages {
        for part in &mut message.parts {
            let (AgentMessagePart::Text { source, .. }
            | AgentMessagePart::ToolUse { source, .. }
            | AgentMessagePart::ToolResult { source, .. }
            | AgentMessagePart::Thinking { source, .. }) = part;
            source.timestamp = source
                .timestamp
                .as_deref()
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                .map(|time| {
                    time.with_timezone(&chrono::Utc)
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                });
        }
    }
    transcript
}

pub(super) fn write_test_entries(
    cache: &mut CacheWriter,
    entries: TranscriptEntries,
) -> (SessionCache, SessionRoot) {
    let session = every_record_sessions().remove(0);
    let storage = storage_of(session.row.source);
    let mut record = parsed_record(
        session.row.source,
        &root_of(&session),
        &stub_of(&session, 1),
    );
    // The entries name their transcripts by relative paths: each is a file
    // of the session below the root.
    let root = shared_session_root();
    record.catalogue.roots = super::SessionRoots::of_system(&root);
    record.catalogue.files.clear();
    let mut entries = entries;
    let mut transcripts = std::collections::BTreeSet::new();
    for (line, _) in &mut entries.entries {
        if let Some(transcript) = &mut line.transcript {
            let path = root.path.join(&**transcript);
            *transcript = std::sync::Arc::from(path.as_path());
            transcripts.insert(path);
        }
    }
    for transcript in transcripts {
        record.catalogue.add_test_file("subagent", transcript, None);
    }
    record.entries = Some(RecordEntries::Written(entries));
    cache.mark_admitted().unwrap();
    cache.write(&record).unwrap();
    (storage, root)
}

#[test]
fn every_tool_result_is_stored_and_other_opaque_payloads_keep_only_their_positions() {
    use crate::history::format::RecordLine;
    use crate::log_entry::{ContentBlock, LogEntry, UserContent, UserMessage};
    use serde_json::{Value, json};

    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    let source = base.path().join("source.jsonl");
    let unused = "opaque-payload".repeat(100_000);
    let blocks = vec![
        ContentBlock::Thinking {
            thinking: "retained thinking".to_owned(),
            signature: unused.clone(),
        },
        ContentBlock::Image {
            source: json!({"type": "base64", "data": unused}),
        },
        ContentBlock::ToolResult {
            tool_use_id: "mixed".to_owned(),
            standalone_tool_name: None,
            content: Some(json!([
                {"type": "image", "source": {"data": unused}},
                {"type": "text", "text": "retained result"},
                "retained bare string",
                {"type": "tool_reference", "tool_name": "unused tool"},
                {"type": "text", "text": "extra fields", "metadata": {"count": 1}},
            ])),
        },
        ContentBlock::Text {
            text: "question".to_owned(),
        },
    ];
    let original_record = RecordLine {
        transcript: Some(std::sync::Arc::from(source.as_path())),
        line: 1,
    };
    let expected_entries = vec![
        (
            original_record.clone(),
            LogEntry::User {
                message: UserMessage {
                    role: "user".to_owned(),
                    content: UserContent::Blocks(blocks),
                },
                timestamp: None,
                uuid: None,
                cwd: None,
                parent_tool_use_id: None,
                source_tool_use_id: None,
                usage: None,
            },
        ),
        (
            2.into(),
            LogEntry::FileHistorySnapshot {
                message_id: unused.clone(),
                snapshot: json!({"unused": unused}),
                is_snapshot_update: true,
            },
        ),
    ];
    let lines = expected_entries
        .iter()
        .map(|(_, entry)| serde_json::to_string(entry).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&source, lines).unwrap();
    let (mut record, root) = source_record(Source::Claude, &source);
    record.entries = Some(RecordEntries::Written(TranscriptEntries {
        entries: expected_entries.clone(),
        malformed_lines: Vec::new(),
    }));
    let storage = storage_of(Source::Claude);
    cache.write(&record).unwrap();
    let read = cache.entries(storage, &root, CACHE_KEY).unwrap().unwrap();
    assert_eq!(read.entries[0].0, original_record);
    let LogEntry::User {
        message:
            UserMessage {
                content: UserContent::Blocks(blocks),
                ..
            },
        ..
    } = &read.entries[0].1
    else {
        panic!("the first entry reads back as a user message with blocks")
    };
    assert!(
        matches!(&blocks[0], ContentBlock::Thinking { thinking, signature } if thinking == "retained thinking" && signature.is_empty())
    );
    assert!(matches!(
        &blocks[1],
        ContentBlock::Image {
            source: Value::Null
        }
    ));
    assert_eq!(
        blocks.len(),
        4,
        "the original part indexes survive omitted images"
    );
    let ContentBlock::ToolResult {
        content: Some(content),
        ..
    } = &blocks[2]
    else {
        panic!("the third block reads back as a result with content")
    };
    assert_eq!(content[1]["text"], "retained result");
    assert_eq!(content[2], "retained bare string");
    assert!(content[0].get("source").is_some());
    assert_eq!(content[4]["metadata"]["count"], 1);
    assert!(matches!(
        &read.entries[1].1,
        LogEntry::FileHistorySnapshot {
            snapshot: Value::Null,
            ..
        }
    ));
    use crate::agent::transcript::{AgentTranscript, agent_part_text};
    use crate::tui::viewer::{self, RenderOptions, ToolDisplayMode};
    let path = std::path::Path::new("session.jsonl");
    let expected_agent =
        AgentTranscript::from_entries(path, expected_entries.clone(), Vec::new()).unwrap();
    let cached_agent =
        AgentTranscript::from_entries(path, read.entries.clone(), Vec::new()).unwrap();
    let text_and_sources = |agent: &AgentTranscript| {
        agent
            .messages
            .iter()
            .flat_map(|message| {
                message
                    .parts
                    .iter()
                    .map(|part| (agent_part_text(part), part.source().clone()))
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        text_and_sources(&cached_agent),
        text_and_sources(&expected_agent)
    );
    let key =
        crate::agent::refs::AgentConversationKey::new("project", "source.jsonl", source.clone());
    let resolved = crate::agent::refs::ResolvedConversation {
        reference: key.conversation_ref(),
        key,
    };
    for (expected, cached) in expected_agent.messages.iter().zip(&cached_agent.messages) {
        let anchor = expected_agent.message_anchor(&resolved, expected);
        assert_eq!(cached_agent.message_anchor(&resolved, cached), anchor);
        assert_eq!(
            cached_agent.resolve_anchor(&resolved, &anchor).unwrap(),
            expected.ordinal
        );
    }
    let options = RenderOptions {
        tool_display: ToolDisplayMode::Full,
        show_thinking: true,
        show_timing: false,
        content_width: 120,
        revealed_blocks: Default::default(),
        expanded_tool_outputs: Default::default(),
        can_expand: false,
        today: TestClock::default().today(),
        zone: TestClock::default().zone(),
    };
    let expected_view = viewer::render_parsed_conversation(
        &viewer::parsed_conversation(DisplayEntries::from(expected_entries)),
        &options,
    );
    let cached_view = viewer::render_parsed_conversation(
        &viewer::parsed_conversation(DisplayEntries::from(read)),
        &options,
    );
    assert_eq!(
        format!("{:?}", cached_view.lines),
        format!("{:?}", expected_view.lines)
    );
    assert_eq!(
        format!("{:?}", cached_view.calls),
        format!("{:?}", expected_view.calls)
    );
    cache.checkpoint().unwrap();
    let size = std::fs::metadata(database_path(base.path())).unwrap().len();
    assert!(
        size < 3 * 1024 * 1024,
        "the thinking signature, image and snapshot payloads stay out of the database: {size} bytes"
    );
}

#[test]
fn subagent_metadata_is_shared_across_transactions_and_preserves_origins() {
    use crate::history::format::RecordLine;
    use crate::log_entry::LogEntry;
    use serde_json::json;
    use std::sync::Arc;

    let base = tempfile::tempdir().unwrap();
    let mut cache = admitted_cache(base.path());
    let progress = |nickname: &str, reply: &str| LogEntry::Progress {
        data: json!({"type": "agent_progress", "agentId": "shared label",
            "identity": {"nickname": nickname, "role": "reviewer", "agentPath": "/root/reviewer"},
            "message": {"type": "assistant", "message": {"role": "assistant", "id": reply, "content": [{"type": "text", "text": "answer"}]}}}),
        extra: json!({"timestamp": "2026-01-01T00:00:00Z", "parentToolUseID": "launch"}),
    };
    let first: Arc<std::path::Path> = Arc::from(std::path::Path::new("first.jsonl"));
    let second: Arc<std::path::Path> = Arc::from(std::path::Path::new("second.jsonl"));
    let mut entries: Vec<_> = (1..=20_001)
        .map(|line| {
            (
                RecordLine {
                    transcript: Some(first.clone()),
                    line,
                },
                progress("Scout", &format!("reply-{line}")),
            )
        })
        .collect();
    entries.push((
        RecordLine {
            transcript: Some(second.clone()),
            line: 1,
        },
        progress("Scout", "second-thread-reply"),
    ));
    entries.push((
        RecordLine {
            transcript: Some(first.clone()),
            line: 20_002,
        },
        progress("Renamed", "renamed-reply"),
    ));
    let (storage, root) = write_test_entries(
        &mut cache,
        TranscriptEntries {
            entries,
            malformed_lines: Vec::new(),
        },
    );
    let rows: (i64, i64, i64) = cache
        .connection
        .query_row(
            "SELECT (SELECT COUNT(*) FROM threads), (SELECT COUNT(*) FROM transcripts), \
         (SELECT COUNT(*) FROM entries)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(rows, (3, 2, 20_003));
    let positions = cache
        .connection
        .prepare(
            "SELECT t.number, e.position FROM entries e JOIN messages m ON m.id=e.message \
             JOIN threads t ON t.id=m.thread \
         WHERE e.sequence >= 20000 ORDER BY e.sequence",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        positions,
        [(1, 20_000), (2, 0), (1, 20_001)],
        "a metadata change keeps the logical thread and its next position"
    );
    let raw_wrappers: i64 = cache
        .connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('entries') WHERE name IN ('data', 'extra')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw_wrappers, 0);
    let read = cache.entries(storage, &root, CACHE_KEY).unwrap().unwrap();
    let below_root = |path: &Arc<std::path::Path>| Some(root.path.join(&**path));
    assert_eq!(
        read.entries[20_000]
            .0
            .transcript
            .as_deref()
            .map(Path::to_path_buf),
        below_root(&first)
    );
    assert_eq!(
        read.entries[20_001]
            .0
            .transcript
            .as_deref()
            .map(Path::to_path_buf),
        below_root(&second)
    );
    let LogEntry::Progress { data, extra } = &read.entries[20_002].1 else {
        panic!("the renamed sub-agent's turn reads back as a progress entry")
    };
    assert_eq!(data["identity"]["nickname"], "Renamed");
    assert_eq!(data["message"]["message"]["id"], "renamed-reply");
    assert_eq!(extra["parentToolUseID"], "launch");
    assert_eq!(
        cache
            .connection
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0
    );
}

#[test]
fn results_rendered_as_raw_json_are_stored_as_recorded() {
    use crate::log_entry::{ContentBlock, LogEntry, UserContent, UserMessage};
    use serde_json::json;

    let base = tempfile::tempdir().unwrap();
    let source = base.path().join("source.jsonl");
    let result_content =
        json!([{"type": "image", "source": {"type": "base64", "data": "encoded image"}}]);
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": "question"}}),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "image-result", "content": result_content},
            {"type": "tool_result", "tool_use_id": "object-result", "content": {"task_name": "/root/scout"}},
        ]}}),
    ].map(|line| line.to_string()).join("\n");
    std::fs::write(&source, &lines).unwrap();
    let session = every_record_sessions()
        .into_iter()
        .find(|session| session.row.source == Source::Claude)
        .unwrap();
    let storage = storage_of(Source::Claude);
    let mut record = parsed_record(Source::Claude, &root_of(&session), &stub_of(&session, 1));
    let root = SessionRoot::new(base.path());
    record.catalogue.roots = super::SessionRoots::of_system(&root);
    let metadata = std::fs::metadata(&source).unwrap();
    record.catalogue.files.clear();
    record.catalogue.add_test_file(
        "locator",
        source.clone(),
        Some(CachedFingerprint::of(
            metadata.len(),
            metadata.modified().unwrap(),
        )),
    );
    record.entries = Some(RecordEntries::Written(
        normalized_session(crate::history::FOR_FIXTURES, Source::Claude, &source, &[]).unwrap(),
    ));
    let cache = admitted_cache(&base.path().join("cache"));
    cache.write(&record).unwrap();
    let read = cache.entries(storage, &root, CACHE_KEY).unwrap().unwrap();
    let LogEntry::User {
        message:
            UserMessage {
                content: UserContent::Blocks(blocks),
                ..
            },
        ..
    } = &read.entries[1].1
    else {
        panic!("the second entry reads back as a user message with result blocks")
    };
    assert!(
        matches!(&blocks[0], ContentBlock::ToolResult { content: Some(value), .. } if value == &result_content)
    );
    assert!(
        matches!(&blocks[1], ContentBlock::ToolResult { content: Some(value), .. } if value == &json!({"task_name": "/root/scout"}))
    );
    assert_eq!(
        cache
            .connection
            .query_row(
                "SELECT COUNT(*) FROM parts WHERE result_shape = 'json'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        2,
        "each of the two results that are neither text nor text items is stored as a JSON part"
    );

    std::fs::write(&source, lines.replace("image-result", "replaced-result")).unwrap();
    assert!(
        cache.entries(storage, &root, CACHE_KEY).is_err(),
        "a changed source doesn't silently supply a different result"
    );
}

#[test]
fn writing_session_again_replaces_its_rows() {
    let base = tempfile::tempdir().unwrap();
    let mut cache = admitted_cache(base.path());
    let session = every_record_sessions().remove(0);
    let row = &session.row;
    let storage = storage_of(row.source);
    let root = root_of(&session);
    let write = |cache: &mut CacheWriter, modified_secs| {
        let stub = stub_of(&session, modified_secs);
        cache
            .write(&parsed_record(row.source, &root, &stub))
            .unwrap();
    };
    write(&mut cache, 1);

    write(&mut cache, 2);

    let current = cache.current_fingerprints(storage, &root, &[]).unwrap();
    assert_eq!(
        current
            .get(CACHE_KEY)
            .map(|fingerprint| fingerprint.mtime_secs),
        Some(2)
    );
    let sessions: i64 = cache
        .connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sessions, 1);
    let expected = normalized_session(
        crate::history::FOR_FIXTURES,
        row.source,
        &row.path,
        &row.subagents,
    )
    .unwrap();
    let read = cache.entries(storage, &root, CACHE_KEY).unwrap().unwrap();
    assert_eq!(read.entries.len(), expected.entries.len());
}

#[test]
fn storage_written_under_another_schema_version_loses_its_sessions() {
    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    let session = every_record_sessions().remove(0);
    let row = &session.row;
    let storage = storage_of(row.source);
    let root = root_of(&session);
    cache.admit_storage(storage).unwrap();
    cache
        .write(&parsed_record(row.source, &root, &stub_of(&session, 1)))
        .unwrap();

    cache.admit_storage(storage).unwrap();
    let kept = cache.current_fingerprints(storage, &root, &[]).unwrap();
    cache
        .admit_storage(SessionCache {
            schema_version: storage.schema_version + 1,
            ..storage
        })
        .unwrap();

    assert_eq!(kept.len(), 1, "the same version keeps the sessions");
    assert!(
        cache
            .current_fingerprints(storage, &root, &[])
            .unwrap()
            .is_empty()
    );
}

/// A run that stopped between a session's catalogue row and its last entry
/// leaves the row marked writing.
#[test]
fn session_still_being_written_is_not_current() {
    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    let session = every_record_sessions().remove(0);
    let row = &session.row;
    let storage = storage_of(row.source);
    let root = root_of(&session);
    cache
        .write(&parsed_record(row.source, &root, &stub_of(&session, 1)))
        .unwrap();

    cache
        .connection
        .execute("UPDATE sessions SET status = ?1", [catalogue::WRITING])
        .unwrap();

    assert!(
        cache
            .current_fingerprints(storage, &root, &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn removed_session_doesnt_leave_rows() {
    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    let session = every_record_sessions().remove(0);
    let row = &session.row;
    let storage = storage_of(row.source);
    let root = root_of(&session);
    cache
        .write(&parsed_record(row.source, &root, &stub_of(&session, 1)))
        .unwrap();

    cache
        .remove(storage, &root, &[CACHE_KEY.to_owned()])
        .unwrap();

    // `roots` keeps the agent directory's row: later sessions under it use it.
    for table in schema::TABLES
        .iter()
        .filter(|table| !["meta", "roots"].contains(*table))
    {
        let rows: i64 = cache
            .connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            rows, 0,
            "the removal deletes the session's rows from {table}"
        );
    }
}

/// A database stamped with another `SEMANTIC_TURN_VERSION` is emptied, and
/// records the current version once built again.
#[test]
fn database_of_another_semantic_turn_version_is_emptied() {
    use crate::semantic::filter::SEMANTIC_TURN_VERSION;
    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    let session = every_record_sessions().remove(0);
    let row = &session.row;
    let root = root_of(&session);
    cache
        .write(&parsed_record(row.source, &root, &stub_of(&session, 1)))
        .unwrap();
    let count = |connection: &Connection, table: &str| -> i64 {
        connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert!(
        count(&cache.connection, "semantic_turns") > 0,
        "the fixture stores semantic turns"
    );
    cache
        .set_meta(
            schema::SEMANTIC_TURN_VERSION_KEY,
            &(SEMANTIC_TURN_VERSION - 1).to_string(),
        )
        .unwrap();
    drop(cache);

    let reopened = SqliteCache::open(&rearview_at(base.path())).unwrap();

    assert_eq!(
        (
            count(&reopened.connection, "sessions"),
            count(&reopened.connection, "semantic_turns"),
            reopened.meta(schema::SEMANTIC_TURN_VERSION_KEY).unwrap(),
        ),
        (0, 0, Some(SEMANTIC_TURN_VERSION.to_string())),
        "the database is emptied and records the current semantic turn version"
    );
}

/// A database written under another version of these tables is emptied and
/// built again.
#[test]
fn database_of_another_schema_version_is_emptied() {
    let base = tempfile::tempdir().unwrap();
    let cache = admitted_cache(base.path());
    let session = every_record_sessions().remove(0);
    let row = &session.row;
    let root = root_of(&session);
    cache
        .write(&parsed_record(row.source, &root, &stub_of(&session, 1)))
        .unwrap();
    cache
        .set_meta(
            schema::SCHEMA_VERSION_KEY,
            &(schema::SCHEMA_VERSION - 1).to_string(),
        )
        .unwrap();
    cache.connection.execute_batch(
        "CREATE TABLE message_times (session INTEGER, ordinal INTEGER, first_second INTEGER, last_second INTEGER); \
         INSERT INTO message_times VALUES (1, 1, 0, 0);"
    ).unwrap();
    cache
        .connection
        .execute(
            "UPDATE parts SET text=?1 WHERE kind='text'",
            ["retained text".repeat(100_000)],
        )
        .unwrap();
    cache.checkpoint().unwrap();
    let previous_bytes = std::fs::metadata(database_path(base.path())).unwrap().len();
    drop(cache);

    let reopened = SqliteCache::open(&rearview_at(base.path())).unwrap();

    assert!(reopened.is_admitted().unwrap());
    assert_eq!(
        reopened
            .connection
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        reopened
            .connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='message_times'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
    assert!(
        std::fs::metadata(database_path(base.path())).unwrap().len() < previous_bytes,
        "a rebuild releases the previous database's allocation"
    );
    assert_eq!(
        reopened
            .connection
            .pragma_query_value(None, "page_size", |row| row.get::<_, u32>(0))
            .unwrap(),
        PAGE_SIZE
    );
    assert_eq!(
        reopened
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
}

#[test]
fn one_kib_cache_is_rebuilt_at_selected_size() {
    let base = tempfile::tempdir().unwrap();
    let mut cache = SqliteCache::open(&rearview_at(base.path())).unwrap();
    write_test_entries(
        &mut cache,
        TranscriptEntries {
            entries: Vec::new(),
            malformed_lines: Vec::new(),
        },
    );
    cache
        .connection
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    cache
        .connection
        .pragma_update(None, "page_size", 1024)
        .unwrap();
    cache.connection.execute_batch("VACUUM").unwrap();
    drop(cache);
    let reopened = SqliteCache::open(&rearview_at(base.path())).unwrap();
    assert!(reopened.is_admitted().unwrap());
    assert_eq!(
        reopened
            .connection
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(
        reopened
            .connection
            .pragma_query_value(None, "page_size", |row| row.get::<_, u32>(0))
            .unwrap(),
        PAGE_SIZE
    );
}

#[test]
fn writer_keeps_temporary_storage_in_memory_and_reader_keeps_default() {
    // `PRAGMA temp_store` values.
    const DEFAULT: i64 = 0;
    const MEMORY: i64 = 2;
    let base = tempfile::tempdir().unwrap();
    let writer = admitted_cache(base.path());
    let reader = SqliteCache::open_waiting_at_most(&rearview_at(base.path()), WAITING_BUSY_TIMEOUT)
        .unwrap()
        .expect("the admitted cache opens for reading");
    let temp_store = |connection: &Connection| {
        connection
            .pragma_query_value(None, "temp_store", |row| row.get::<_, i64>(0))
            .unwrap()
    };

    assert_eq!(
        temp_store(&writer.connection),
        MEMORY,
        "the writer keeps its statement journals in memory"
    );
    assert_eq!(
        temp_store(&reader.connection),
        DEFAULT,
        "the reader keeps SQLite's default temporary storage"
    );
}

/// The file SQLite keeps beside the database in `base` under `suffix`.
fn beside_database(base: &Path, suffix: &str) -> PathBuf {
    base.join(format!("{DATABASE_FILE_NAME}{suffix}"))
}

#[test]
fn last_connection_to_close_empties_write_ahead_log_and_keeps_both_files() {
    let base = tempfile::tempdir().unwrap();
    let mut cache = SqliteCache::open(&rearview_at(base.path())).unwrap();
    write_test_entries(
        &mut cache,
        TranscriptEntries {
            entries: Vec::new(),
            malformed_lines: Vec::new(),
        },
    );
    let write_ahead_log = beside_database(base.path(), "-wal");
    assert!(
        std::fs::metadata(&write_ahead_log).unwrap().len() > 0,
        "the write leaves frames in the write-ahead log"
    );

    drop(cache);

    assert_eq!(
        std::fs::metadata(&write_ahead_log)
            .map(|file| file.len())
            .ok(),
        Some(0),
        "the write-ahead log is kept empty once the last connection closes"
    );
    assert!(
        beside_database(base.path(), "-shm").exists(),
        "the shared-memory file is kept once the last connection closes"
    );
}

#[test]
fn rebuild_doesnt_leave_write_ahead_log_while_database_is_out_of_wal_mode() {
    let base = tempfile::tempdir().unwrap();
    let mut cache = SqliteCache::open(&rearview_at(base.path())).unwrap();
    write_test_entries(
        &mut cache,
        TranscriptEntries {
            entries: Vec::new(),
            malformed_lines: Vec::new(),
        },
    );

    cache.rebuild().unwrap();

    assert_eq!(
        cache
            .connection
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    assert!(
        !beside_database(base.path(), "-wal").exists(),
        "the database out of WAL mode doesn't have a write-ahead log beside it"
    );
}
