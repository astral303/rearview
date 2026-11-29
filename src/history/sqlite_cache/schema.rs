//! The session cache database's tables. Change [`SCHEMA_VERSION`] with any
//! change here: a database at another version is emptied and rebuilt.

use crate::semantic::filter::SEMANTIC_TURN_VERSION;

/// The version of the tables below, stored in `meta` under
/// [`SCHEMA_VERSION_KEY`].
pub(super) const SCHEMA_VERSION: u32 = 44;
pub(super) const SCHEMA_VERSION_KEY: &str = "schema_version";
/// The `meta` key holding the [`SEMANTIC_TURN_VERSION`] of the stored
/// `semantic_turns`. A database holding another is emptied and rebuilt, as
/// for another schema version.
pub(super) const SEMANTIC_TURN_VERSION_KEY: &str = "semantic_turn_version";

/// Each `meta` key a current database holds with its value: a database
/// holding another value under any of them is emptied and rebuilt.
pub(super) fn layout_versions() -> [(&'static str, String); 2] {
    [
        (SCHEMA_VERSION_KEY, SCHEMA_VERSION.to_string()),
        (SEMANTIC_TURN_VERSION_KEY, SEMANTIC_TURN_VERSION.to_string()),
    ]
}

/// Tables an earlier version held, dropped before [`TABLES`] when the schema
/// changes.
pub(super) const RETIRED_TABLES: &[&str] = &[
    "message_times",
    "search_texts",
    "subagent_search_parts",
    "semantic_routes",
];

/// Every table, dropped in this order when the schema changes.
pub(super) const TABLES: &[&str] = &[
    "semantic_turns",
    "result_items",
    "parts",
    "entries",
    "messages",
    "malformed_lines",
    "threads",
    "transcripts",
    "parse_errors",
    "session_appends",
    "session_checkpoints",
    "transcript_reads",
    "session_files",
    "sessions",
    "roots",
    "meta",
];

/// The tables and their indexes. Every table below `sessions` is keyed by
/// the session it belongs to and deleted with it.
///
/// A `text` column the viewer shows holds its text without terminal codes;
/// the `text_codes` column beside it holds the codes, null for a text without
/// any (see `split_terminal_codes`). A search-only `text` column holds the
/// text without codes and drops them.
pub(super) const CREATE: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- One row per agent directory a write stored under: a root discovery lists
-- sessions under, or a directory beside one, such as Codex's
-- `archived_sessions`, once a stored file lies below it. A directory that
-- doesn't canonicalise doesn't get a row. A stored path names its root by
-- this row and holds only its part below the root: a full path is the
-- reading run's spelling of the root joined with that part.
CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY,
    -- The root's `RootKey`: its canonical path, lowercased on a file system
    -- that ignores case.
    key TEXT NOT NULL UNIQUE
);

-- The catalogue: one row per discovered session, with what the session list
-- and `agent sessions` show and filter on. The session's own transcript is
-- its `session_files` row at position 0.
CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- The storage that found the session: `SessionCache::directory`.
    storage TEXT NOT NULL,
    source TEXT NOT NULL,
    -- The root discovery found the session under.
    root INTEGER NOT NULL REFERENCES roots (id),
    cache_key TEXT NOT NULL,
    -- `writing` until every row of the session is written, then `listed`,
    -- `empty` or `unreadable`.
    status TEXT NOT NULL,
    -- The fingerprint of the session's transcripts the rows were read at.
    file_size INTEGER NOT NULL,
    mtime_secs INTEGER NOT NULL,
    mtime_nsecs INTEGER NOT NULL,
    session_id TEXT,
    -- `session_id` as a lookup compares it: lowercase for a UUID.
    session_id_key TEXT,
    -- The full digest of the session's `ch_` handle.
    handle TEXT,
    project_path TEXT,
    project_name TEXT,
    cwd TEXT,
    timestamp_ms INTEGER,
    preview_first TEXT,
    preview_last TEXT,
    -- The last parse's summary and title, with any terminal codes the agent
    -- wrote in them. A load shows a title kept outside the transcript in
    -- their place (`apply_external_title`).
    summary TEXT,
    custom_title TEXT,
    model TEXT,
    total_tokens INTEGER,
    duration_minutes INTEGER,
    message_count INTEGER,
    assistant_messages INTEGER,
    is_missing_earlier_turns INTEGER,
    -- The `session_entries` failure for a listed session; its entries are
    -- then missing.
    entries_error TEXT,
    -- A number no earlier write of any session in this database carried,
    -- from the `last_generation` meta counter, also across a rebuild (see
    -- `numbering_start`). Every write gives the row a new one, so a reader
    -- holding the old number sees the copy change.
    generation INTEGER NOT NULL,
    UNIQUE (storage, root, cache_key)
);
CREATE INDEX IF NOT EXISTS sessions_by_session_id ON sessions (session_id_key);
CREATE INDEX IF NOT EXISTS sessions_by_handle ON sessions (handle);
CREATE INDEX IF NOT EXISTS sessions_by_time ON sessions (timestamp_ms);

-- The session's own transcript (position 0) and each sub-agent transcript,
-- in the order discovery named them, each with its fingerprint when written.
CREATE TABLE IF NOT EXISTS session_files (
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('locator', 'subagent', 'continuation')),
    -- The root the file sits under, which can be another than the
    -- session's. A session with a file outside every root is not cached.
    root INTEGER NOT NULL REFERENCES roots (id),
    -- The path below `root`, with the platform's separator.
    path TEXT NOT NULL,
    -- `path` as a lookup compares it, lowercased on a file system that
    -- ignores case.
    key TEXT NOT NULL,
    file_size INTEGER,
    mtime_secs INTEGER,
    mtime_nsecs INTEGER,
    PRIMARY KEY (session, position)
) WITHOUT ROWID;
-- A file named outside a load finds its session's row here.
CREATE INDEX IF NOT EXISTS session_files_by_locator ON session_files (key, root)
    WHERE kind = 'locator';

-- What the last read of each `session_files` file left for the next read,
-- at the file's position: the agent's transcript reader resumes from these
-- values, which nothing else interprets. A file read whole holds the full
-- read's empty values.
CREATE TABLE IF NOT EXISTS transcript_reads (
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    -- The file's place, as `session_files` stores it: a read of another
    -- file at the position does not resume from these values.
    root INTEGER NOT NULL REFERENCES roots (id),
    path TEXT NOT NULL,
    cursor BLOB NOT NULL,
    stable_cursor BLOB NOT NULL,
    identity BLOB NOT NULL,
    rewrite_check BLOB NOT NULL,
    parser_state BLOB NOT NULL,
    -- The line the stable cursor stands at: the file's rows from this line
    -- on are derived again by the next read. Null for a file read whole.
    stable_line INTEGER,
    -- The file's share of the session row at the stable cursor, as the
    -- session row's fold keeps it; empty for the session's own transcript,
    -- whose share `session_checkpoints` holds.
    fold_state BLOB NOT NULL,
    PRIMARY KEY (session, position)
) WITHOUT ROWID;

-- Where a resumed read of the session starts its session row and numbering
-- from: the fold of the entries before `sequence`, every one of which a
-- resumed read leaves as stored, and the agent's ledger of what links the
-- session's threads, such as the calls that started them. Missing for a
-- session written without one: its next change is read whole.
CREATE TABLE IF NOT EXISTS session_checkpoints (
    session INTEGER PRIMARY KEY REFERENCES sessions (id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL,
    checkpoint BLOB NOT NULL,
    ledger BLOB NOT NULL
);

-- The session's last write, when it was a resumed write that changed only
-- the search texts of messages numbered `first_message` on, those outside
-- every message of entries at `first_entry` on, and the sub-agent metadata.
-- A reader holding the texts of the copy `previous_generation`, the copy the
-- write resumed, reads only those. Any other write of the session removes
-- the row.
CREATE TABLE IF NOT EXISTS session_appends (
    session INTEGER PRIMARY KEY REFERENCES sessions (id) ON DELETE CASCADE,
    previous_generation INTEGER NOT NULL,
    -- Null when the write didn't change any message's texts.
    first_message INTEGER,
    first_entry INTEGER NOT NULL
);

-- The session row's parse errors.
CREATE TABLE IF NOT EXISTS parse_errors (
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    line_number INTEGER NOT NULL,
    line_content TEXT NOT NULL,
    error_message TEXT NOT NULL,
    context_before TEXT NOT NULL,
    context_after TEXT NOT NULL,
    PRIMARY KEY (session, position)
) WITHOUT ROWID;

-- The transcripts other than the session's own that entries were read
-- from: sub-agents', and earlier transcripts a session continues. The
-- references to a transcript (`threads.transcript`,
-- `entries.record_transcript`, `entries.child`) are checked at the commit:
-- checked at each statement, they make SQLite keep a statement journal, as
-- large as the removal, for each statement deleting a transcript.
CREATE TABLE IF NOT EXISTS transcripts (
    id INTEGER PRIMARY KEY,
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    -- As on `session_files`.
    root INTEGER NOT NULL REFERENCES roots (id),
    path TEXT NOT NULL,
    UNIQUE (session, root, path)
);

-- Thread 0 is the session's own; each later thread is one sub-agent's
-- turns: the transcript they came from and the agent label they carry.
-- Metadata versions share a number so a rename doesn't restart positions.
CREATE TABLE IF NOT EXISTS threads (
    id INTEGER PRIMARY KEY,
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    number INTEGER NOT NULL,
    transcript INTEGER REFERENCES transcripts (id) DEFERRABLE INITIALLY DEFERRED,
    label TEXT,
    nickname TEXT,
    role TEXT,
    agent_path TEXT,
    agent_id TEXT,
    launch_call TEXT
);
CREATE INDEX IF NOT EXISTS threads_by_session ON threads (session, number);
CREATE INDEX IF NOT EXISTS threads_by_transcript ON threads (transcript)
    WHERE transcript IS NOT NULL;

-- Shared fields of a logical message. An ordinal is assigned when the
-- message has visible content; unnumbered source messages retain their
-- fields without taking a printed number. Times are Unix epoch milliseconds,
-- covering only records that contribute to the numbered message.
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY,
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    thread INTEGER NOT NULL REFERENCES threads (id) ON DELETE CASCADE,
    ordinal INTEGER,
    role TEXT,
    reply_id TEXT,
    first_ms INTEGER,
    last_ms INTEGER,
    model TEXT,
    agent TEXT,
    cwd TEXT,
    parent_tool_use_id TEXT,
    source_tool_use_id TEXT,
    -- NULL for an ordinary message, 0 for a finish notice, 1 for a report
    -- carrying text. Sender facts let bounded reads avoid the report body.
    report_has_text INTEGER,
    report_task_id TEXT,
    report_launch_call TEXT,
    usage_input INTEGER,
    usage_output INTEGER,
    usage_cache_creation INTEGER,
    usage_cache_read INTEGER,
    -- A hash of every column above except `thread` and `ordinal`, so a
    -- write compares a message with its new version without reading them.
    digest INTEGER NOT NULL,
    UNIQUE (session, ordinal)
);
CREATE INDEX IF NOT EXISTS messages_by_thread ON messages (thread, ordinal);
CREATE INDEX IF NOT EXISTS messages_by_reply_id ON messages (session, reply_id)
    WHERE reply_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS messages_by_time ON messages (last_ms, first_ms)
    WHERE ordinal IS NOT NULL;

-- `session_entries`' entries. `sequence` is the entry's place in the
-- session's entry stream; `position` its place in its thread.
CREATE TABLE IF NOT EXISTS entries (
    id INTEGER PRIMARY KEY,
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    -- Null for titles, system records and other non-message metadata.
    message INTEGER REFERENCES messages (id) ON DELETE CASCADE,
    -- Empty/hidden source records can supply metadata without contributing
    -- content or time to the numbered message.
    contributes INTEGER NOT NULL CHECK (contributes IN (0, 1)),
    position INTEGER NOT NULL,
    sequence INTEGER NOT NULL,
    record_transcript INTEGER REFERENCES transcripts (id) DEFERRABLE INITIALLY DEFERRED,
    record_line INTEGER NOT NULL,
    kind TEXT NOT NULL,
    -- The time the entry carries: its own, or a sub-agent turn's.
    timestamp_ms INTEGER,
    -- `string` for user content recorded as one string, `blocks` for content
    -- held in `parts`; null for an entry without content in parts.
    content TEXT,
    -- The entry's own text: a summary, a title, an agent name, a metadata
    -- row's text.
    text TEXT,
    text_codes BLOB,
    -- A metadata row's label, or a system record's subtype.
    label TEXT,
    uuid TEXT,
    -- Independent usage metadata stays here; message usage is stored once
    -- on messages, using the last recorded snapshot for that reply.
    usage_input INTEGER,
    usage_output INTEGER,
    usage_cache_creation INTEGER,
    usage_cache_read INTEGER,
    level TEXT,
    duration_ms INTEGER,
    parent_uuid TEXT,
    -- A metadata row's `searchable`.
    flag INTEGER,
    -- The timestamp text the splice orders the entry by, as the transcript
    -- wrote it: a parent entry's own, null without one; a sub-agent turn's,
    -- inherited from an earlier turn when it has none.
    splice_key TEXT,
    -- The sub-agent transcript a spliced turn came from; null for the
    -- session's own entries.
    child INTEGER REFERENCES transcripts (id) DEFERRABLE INITIALLY DEFERRED,
    -- A hash of the columns the row stores besides its place in the session
    -- and its message (`message`, `contributes`, `position`, `sequence`,
    -- `record_transcript`, `child`). A changed entry keeps its columns when
    -- the new entry hashes the same.
    columns_digest INTEGER NOT NULL,
    -- A hash of `columns_digest` and each of its parts' `digest`. A write
    -- keeps the row and its children when the new entry hashes the same.
    digest INTEGER NOT NULL,
    UNIQUE (session, sequence)
);
CREATE INDEX IF NOT EXISTS entries_by_message ON entries (message, sequence);
CREATE INDEX IF NOT EXISTS entries_by_record_transcript ON entries (record_transcript)
    WHERE record_transcript IS NOT NULL;
CREATE INDEX IF NOT EXISTS entries_by_child ON entries (child, record_line)
    WHERE child IS NOT NULL;
CREATE INDEX IF NOT EXISTS entries_by_time ON entries (timestamp_ms)
    WHERE timestamp_ms IS NOT NULL;

-- Each user, assistant and metadata entry's semantic turn, as
-- `entry_semantic_turn` computes it from the entry as written, terminal
-- codes included. An entry without a semantic turn doesn't have a row. The
-- semantic stage reads a session's turns from here alone. A write moving an
-- entry moves its turn in the same function; the key is checked at the
-- commit, as the two rows move in separate statements. A deleted entry
-- deletes its turn.
CREATE TABLE IF NOT EXISTS semantic_turns (
    session INTEGER NOT NULL,
    sequence INTEGER NOT NULL,
    -- The ordinal of the entry's message when the entry contributes to it,
    -- as the parts' `message_ordinal`; a turn without one isn't read.
    ordinal INTEGER,
    text TEXT NOT NULL,
    PRIMARY KEY (session, sequence),
    FOREIGN KEY (session, sequence) REFERENCES entries (session, sequence)
        ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
) WITHOUT ROWID;

-- Each content part retains its original position, including reference-only
-- images and unknown blocks. Parts numbered below zero are read by search
-- alone, and hold only their search field, search place and text, without
-- terminal codes:
-- - `result-text`: a searched result with items in `result_items`, the
--   text items joined by line breaks;
-- - `derived`: a search text of the entry not held as written by a block,
--   such as a tool call's header or a task report's text.
-- A part of kind `subagent-metadata`, outside every
-- entry, holds a sub-agent transcript's text outside its spliced turns.
-- `agent search` reads it without an active time window.
CREATE TABLE IF NOT EXISTS parts (
    id INTEGER PRIMARY KEY,
    -- The part's session, so one session's parts are read without its
    -- entries.
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    -- Null for a part outside every entry, numbered by `part` in its
    -- session.
    entry INTEGER REFERENCES entries (id) ON DELETE CASCADE,
    part INTEGER NOT NULL,
    kind TEXT NOT NULL,
    -- The search field lexical search reads `text` in; null when search
    -- does not read the part.
    search_field INTEGER,
    -- Set with `search_field` on an entry's part: the entry's `sequence`,
    -- and the `ordinal` of the entry's message when the entry contributes
    -- to it. Search places the text by these without reading the entry.
    entry_sequence INTEGER,
    message_ordinal INTEGER,
    -- Set with `search_field` on an entry's part: the text's position among
    -- the entry's search texts as the parse lays them out, so a read of the
    -- session's search texts in `(entry_sequence, search_position)` order
    -- lays them out as the parse does. Its field's rank fills the high
    -- bits, the text's index in its field the low 16, or the low 32 in an
    -- entry with a field of more than 65,536 texts.
    search_position INTEGER,
    -- A `subagent-metadata` part's `session_files` position of the
    -- sub-agent transcript holding the text.
    file_position INTEGER,
    -- A call's id, or the call a result answers.
    call_id TEXT,
    -- A call's tool name, or a standalone result's.
    name TEXT,
    -- A call's tool kind.
    tool TEXT,
    -- `array` for a result whose items `result_items` holds, `json` for one
    -- `json` holds, null otherwise.
    result_shape TEXT,
    -- A hash of what an entry's part and its result items store besides
    -- its search place: a changed entry keeps each part that hashes the
    -- same. Null for a part outside every entry.
    digest INTEGER,
    -- Set with `search_field`: the origin lexical search weighs a match in
    -- `text` by, `SearchOrigin::code`. A result's origin is its call's
    -- tool's, from the call a write looks up when the result is written,
    -- and again when a write changes or deletes that call.
    search_origin INTEGER,
    -- The fields of an `Agent` or `AgentMessage` call's input that link
    -- sub-agents to the calls launching and addressing them, as a JSON
    -- object of the fields the input holds; null for any other call and
    -- for one without any of them. A bounded read reads them for every
    -- call of the session without its input.
    call_context TEXT,
    -- The long columns last: a read of the columns above does not read
    -- their overflow pages.
    -- Text, thinking, or a result's content recorded as one string.
    text TEXT,
    text_codes BLOB,
    -- A call's input, or a result's content as recorded when it is neither
    -- text nor an array of text items. Image payloads stay in the source.
    json TEXT,
    UNIQUE (entry, part)
);
-- A windowed read or scan reads the parts of a run of messages through this
-- index.
CREATE INDEX IF NOT EXISTS parts_by_message ON parts (session, message_ordinal);
-- One session's parts, and a scan of some sessions' parts in each row range,
-- are read through this index, in the rows' order.
CREATE INDEX IF NOT EXISTS parts_by_session ON parts (session);
-- Search reads a session's launching calls through this index, for the
-- handles of sub-agent hits, without the rows of its other parts. It holds
-- every column that read needs from `parts`.
CREATE INDEX IF NOT EXISTS parts_launching_calls ON parts (session, entry, part, call_id)
    WHERE kind = 'call' AND tool = 'agent';
-- A write of a result whose call an earlier write stored reads the call's
-- tool through this index.
CREATE INDEX IF NOT EXISTS parts_calls ON parts (session, call_id, tool)
    WHERE kind = 'call';
-- A write of a session's parts outside every entry matches them by `part`.
CREATE UNIQUE INDEX IF NOT EXISTS parts_outside_entries ON parts (session, part)
    WHERE entry IS NULL;

-- A result array's original item positions, including reference-only
-- items. Text is kept separately from image and other opaque payloads.
CREATE TABLE IF NOT EXISTS result_items (
    part INTEGER NOT NULL REFERENCES parts (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    kind TEXT NOT NULL,
    text TEXT,
    text_codes BLOB,
    item_type TEXT,
    PRIMARY KEY (part, position)
) WITHOUT ROWID;

-- The lines of the session's transcript that did not parse as an entry.
CREATE TABLE IF NOT EXISTS malformed_lines (
    session INTEGER NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    line_number INTEGER NOT NULL,
    -- All four are null for a format that records only the line's number.
    line_content TEXT,
    error_message TEXT,
    context_before TEXT,
    context_after TEXT,
    PRIMARY KEY (session, position)
) WITHOUT ROWID;
"#;

#[cfg(test)]
mod tests {
    use super::{CREATE, SCHEMA_VERSION, TABLES};
    use std::collections::BTreeSet;

    /// The [`SCHEMA_VERSION`] and the hash of [`schema_text`] it was pinned
    /// with. A change to either fails `schema_text_matches_its_version`
    /// until both are set again.
    const PINNED_SCHEMA: (u32, &str) = (
        44,
        "d54dcfff6cd2920287fd07f9c064bb2e4d1411600ef59711ff812cf840e6ee5b",
    );

    /// [`CREATE`] without its `--` comments and with its whitespace
    /// collapsed: a reworded comment keeps the hash, so it doesn't need a
    /// new `SCHEMA_VERSION`. The normalisation would also alter whitespace or
    /// `--` inside a quoted SQL literal; `CREATE` doesn't hold such a literal.
    fn schema_text() -> String {
        CREATE
            .lines()
            .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn schema_text_matches_its_version() {
        let hash = blake3::hash(schema_text().as_bytes()).to_hex();
        let (pinned_version, pinned_hash) = PINNED_SCHEMA;

        assert_eq!(
            SCHEMA_VERSION, pinned_version,
            "PINNED_SCHEMA in schema.rs pins the current SCHEMA_VERSION: set it to \
             ({SCHEMA_VERSION}, \"{hash}\")"
        );
        assert_eq!(
            hash.as_str(),
            pinned_hash,
            "SCHEMA_VERSION changes with the tables' text: raise it to {next} and set \
             PINNED_SCHEMA in schema.rs to ({next}, \"{hash}\")",
            next = SCHEMA_VERSION + 1
        );
    }

    #[test]
    fn tables_list_every_table_the_schema_creates() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch(CREATE).unwrap();
        let created: BTreeSet<String> = connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite%'",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let listed: BTreeSet<String> = TABLES.iter().map(|table| (*table).to_owned()).collect();

        assert_eq!(
            listed, created,
            "TABLES in schema.rs lists every table CREATE makes, so a rebuild drops each one"
        );
    }
}
