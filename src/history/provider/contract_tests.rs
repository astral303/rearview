//! Behaviors every provider promises, each tested once over every registered
//! provider. Every contract runs through [`run_contract`], the one code path
//! that reaches the fixtures: the fixture list is private to [`runner`].
//!
//! A provider's capability declarations decide which contracts run for it
//! ([`Contract::runs_for`]). A Capable declaration turns on every contract
//! that needs the capability. A Not Capable declaration turns them off, and
//! turns on its declaration contract where it has one. A declaration
//! contract checks the declaration against the provider's behaviour. A
//! provider without a fixture, and a fixture that cannot run a contract its
//! provider's declarations turn on, each fail the test.
//!
//! A new provider implements [`ProviderFixture`] in its own test module and
//! joins the fixture list in [`runner`]. A test a second provider could pass
//! unchanged belongs here. A provider's own test module keeps only what is
//! specific to that agent's storage.
//!
//! The display, search, message-numbering and token-count coverage tests read
//! each provider's [`ProviderFixture::every_record_session`] through
//! [`every_record_sessions`]. It fails for a provider without a fixture.

use super::transcript_reads::split_tests::{
    LineSplits, SplitTranscript, WholeTranscript, assert_resumes_at_every_split,
};
use super::walk::test_support::{
    CountingCanonicaliser, OpeningCanonicalisations, ScriptedLister, assert_canonicalised,
};
use super::walk::{DirectoryLister, SystemLister};
use super::{
    Capability, Deleted, DenialDetail, DiscoveredSessions, Fingerprint, ListedFor, Operation,
    RenamedTitle, ResolvedSession, RootEnvironment, SessionCache, SessionIdResolver, SessionLaunch,
    SessionProvider, SessionRead, SessionRenamer, SessionRoot, SessionStorage, SessionStub,
    SessionTitle, Stored, SubagentFinder, ThreadLinker, TitleAndSummary, TranscriptReader,
};
use super::{Resumption, TranscriptRead};
use crate::cli::DebugLevel;
use crate::clock::{Clock, TestClock};
use crate::error::{AppError, Result};
use crate::history::environment::test_support::waiting_operation;
use crate::history::format::RecordLine;
use crate::history::load_meter::AgentMeter;
use crate::history::path::with_platform_separators;
use crate::history::sqlite_cache::SqliteCache;
use crate::history::{Conversation, Environment, NextStep, ProcessIdentity, Source};
use runner::run_contract;
pub(crate) use runner::{every_record_sessions, registered_fixtures};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// One variant per contract test below, named after it.
#[derive(Clone, Copy, Debug)]
enum Contract {
    SubagentDiscovery,
    SubagentTranscripts,
    SubagentDelete,
    SubagentDeleteCount,
    SubagentsNotCapable,
    WarmCacheRename,
    RenameReturnsTitle,
    SessionIdLookup,
    SessionIdLookupMatchesDiscovery,
    UnknownIdLookup,
    IdCaseRule,
    SessionIdLookupNotCapable,
    SubagentIdLookup,
    SubagentIdReadThroughCache,
    SubagentByIdNotCapable,
    QueryWithoutIdShape,
    ForkCommand,
    ForkNotCapable,
    WorkspaceSessionsDir,
    RootOverride,
    StorageEnvVars,
    RootSpelling,
    ViewerReadConnections,
    ViewerPassage,
    UnreadableDirectory,
    UnreadableSubagentDirectory,
    ForeignFileDelete,
    ResumedReadSplits,
    UndecodableStoredRead,
}

impl Contract {
    /// True when `provider`'s capability declarations turn the contract on.
    fn runs_for(self, provider: &dyn SessionProvider) -> bool {
        let subagents = provider.subagents().is_capable();
        let subagent_by_id = provider.subagent_by_id().is_capable();
        let session_id_lookup = provider.session_id_lookup().is_capable();
        let fork = provider.fork().is_capable();
        let rename = provider.rename().is_capable();
        let delete = provider.delete().is_capable();
        match self {
            Self::SubagentDiscovery
            | Self::SubagentTranscripts
            | Self::UnreadableSubagentDirectory => subagents,
            Self::SubagentDelete | Self::SubagentDeleteCount => subagents && delete,
            Self::SubagentsNotCapable => !subagents,
            Self::SessionIdLookup
            | Self::SessionIdLookupMatchesDiscovery
            | Self::UnknownIdLookup
            | Self::IdCaseRule
            | Self::QueryWithoutIdShape => session_id_lookup,
            Self::SessionIdLookupNotCapable => !session_id_lookup,
            Self::SubagentIdLookup | Self::SubagentIdReadThroughCache => subagent_by_id,
            // A provider declaring `subagents` or `session_id_lookup` Not
            // Capable cannot resolve a sub-agent id; that capability's
            // declaration contract checks the provider.
            Self::SubagentByIdNotCapable => !subagent_by_id && subagents && session_id_lookup,
            Self::ForkCommand => fork,
            Self::ForkNotCapable => !fork,
            Self::WorkspaceSessionsDir => provider.workspace_sessions_dir().is_capable(),
            Self::WarmCacheRename | Self::RenameReturnsTitle => rename,
            Self::ForeignFileDelete => delete,
            Self::RootOverride
            | Self::StorageEnvVars
            | Self::RootSpelling
            | Self::ViewerReadConnections
            | Self::ViewerPassage
            | Self::UnreadableDirectory
            | Self::ResumedReadSplits
            | Self::UndecodableStoredRead => true,
        }
    }
}

/// The argument `[resume].default_args` adds in the fork command contract.
/// Claude's fork alone passes it on.
pub(crate) const CONFIGURED_ARGUMENT: &str = "--claude-only";

/// A command a fixture expects its provider to build.
pub(crate) struct ExpectedCommand {
    pub(crate) program: &'static str,
    pub(crate) arguments: Vec<OsString>,
    /// `None` when the command runs in rearview's current directory.
    pub(crate) current_dir: Option<PathBuf>,
}

/// The case rule a provider compares session ids by.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IdCase {
    /// Hex UUIDs: an id in another case names the same session.
    Insensitive,
    /// Ids drawn from a case-sensitive alphabet (OpenCode's base62): an id
    /// in another case is another id.
    Exact,
}

/// The ids a fixture writes sessions under, in the agent's id shape where it
/// has one.
pub(crate) struct FixtureIds {
    pub(crate) session: &'static str,
    pub(crate) other: &'static str,
    /// An id with the agent's shape that no fixture session uses.
    pub(crate) unknown: &'static str,
    /// `session` as a user might paste it in another case.
    pub(crate) session_in_other_case: &'static str,
}

/// One record kind in a fixture session and its marker text. Every output
/// shows it, and the session list's search and `agent search` both find it.
pub(crate) struct Marker {
    pub(crate) record: &'static str,
    pub(crate) text: &'static str,
    /// True for a marker in a call's header, a launch prompt or a sub-agent's
    /// message: `agent read --tools --subagents` shows it.
    pub(crate) is_in_call_or_subagent: bool,
    /// True for a marker in a sub-agent's thinking: `agent read --subagents
    /// --thinking` shows it, and `agent read --subagents` does not.
    pub(crate) is_in_subagent_thinking: bool,
    /// The summary-mode row of the run containing the marker's call. The
    /// tests check that row, and that the outputs don't show the marker
    /// beside a JSON key. `None` skips both checks, as for a marker outside a
    /// call or in input the viewer shows as JSON.
    pub(crate) summary_row: Option<&'static str>,
}

impl Marker {
    /// A marker outside a call's header, a launch prompt and a sub-agent's
    /// message, such as in a call's body.
    pub(crate) fn shown(record: &'static str, text: &'static str) -> Self {
        Self {
            record,
            text,
            is_in_call_or_subagent: false,
            is_in_subagent_thinking: false,
            summary_row: None,
        }
    }

    /// A marker in a call's header, a launch prompt or a sub-agent's message.
    pub(crate) fn in_call_or_subagent(record: &'static str, text: &'static str) -> Self {
        Self {
            is_in_call_or_subagent: true,
            ..Self::shown(record, text)
        }
    }

    /// A marker in a sub-agent's thinking.
    pub(crate) fn in_subagent_thinking(text: &'static str) -> Self {
        Self {
            is_in_subagent_thinking: true,
            ..Self::shown("sub-agent's thinking", text)
        }
    }

    /// Place the marker in a call whose run shows `row` in summary mode.
    pub(crate) fn in_summary_row(self, row: &'static str) -> Self {
        Self {
            summary_row: Some(row),
            ..self
        }
    }
}

/// Record kinds held in a fixture session and shown in no output, with each
/// one's marker text. Neither the session list's search nor exact
/// `agent search` finds them.
pub(crate) type HiddenMarkers = &'static [(&'static str, &'static str)];

/// A reply's marker and its message number in `agent read`.
pub(crate) struct NumberedReply {
    pub(crate) marker: &'static str,
    pub(crate) number: usize,
}

/// One agent's session with each of its record kinds, as a session list row,
/// and each record kind's marker text.
pub(crate) struct AgentSession {
    pub(crate) row: Conversation,
    pub(crate) markers: Vec<Marker>,
    pub(crate) hidden: HiddenMarkers,
    /// The reply after records without text, such as an empty tool result.
    /// The message-numbering coverage test reads it.
    pub(crate) reply_after_records_without_text: Option<NumberedReply>,
    /// The hand count of tokens in the session's sub-agent transcripts. The
    /// token-count coverage test reads it.
    pub(crate) subagent_tokens: u64,
    /// Keeps a fixture built on disk for the test alive.
    _storage: Option<tempfile::TempDir>,
}

impl AgentSession {
    pub(crate) fn new(
        source: Source,
        path: PathBuf,
        subagents: Vec<PathBuf>,
        markers: Vec<Marker>,
    ) -> Self {
        // Spelled as a path entering rearview is: fixtures join their
        // directories with `/`.
        let path = with_platform_separators(path);
        let subagents: Vec<PathBuf> = subagents
            .into_iter()
            .map(with_platform_separators)
            .collect();
        Self {
            row: list_row(source, &path, &subagents),
            markers,
            hidden: &[],
            reply_after_records_without_text: None,
            subagent_tokens: 0,
            _storage: None,
        }
    }

    /// Name the session's record kinds shown in no output.
    pub(crate) fn with_hidden(self, hidden: HiddenMarkers) -> Self {
        Self { hidden, ..self }
    }

    /// Name the reply after the session's records without text, and its
    /// message number in `agent read`.
    pub(crate) fn with_reply_after_records_without_text(
        self,
        marker: &'static str,
        number: usize,
    ) -> Self {
        Self {
            reply_after_records_without_text: Some(NumberedReply { marker, number }),
            ..self
        }
    }

    /// Set the hand count of tokens in the session's sub-agent transcripts.
    pub(crate) fn with_subagent_tokens(self, subagent_tokens: u64) -> Self {
        Self {
            subagent_tokens,
            ..self
        }
    }

    /// Keep `storage`, the directory the session was built in, alive with
    /// the session.
    pub(crate) fn kept_in(self, storage: tempfile::TempDir) -> Self {
        Self {
            _storage: Some(storage),
            ..self
        }
    }
}

/// Copies `fixture` under its own name into a new temporary directory and
/// appends `lines`. Returns the copy's path and the directory; keep the
/// directory alive while the copy is read.
pub(crate) fn fixture_with_lines(fixture: &Path, lines: &[String]) -> (PathBuf, tempfile::TempDir) {
    let storage = tempfile::tempdir().unwrap();
    let path = storage.path().join(fixture.file_name().unwrap());
    let mut text = std::fs::read_to_string(fixture).unwrap();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();
    (path, storage)
}

/// Appends `lines`, each with a line ending, to the file at `path`.
pub(crate) fn append_lines(path: &Path, lines: &[String]) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    for line in lines {
        std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()).unwrap();
    }
}

/// A sub-agent transcript's text the parent's view doesn't show: the marker
/// of a sub-agent's message in the agent's every-record session, and a
/// record containing a text that the agent appends to that session's first
/// sub-agent transcript.
pub(crate) struct SubagentMetadataCase {
    pub(crate) source: Source,
    pub(crate) kind: &'static str,
    pub(crate) subagent_message: &'static str,
    pub(crate) record: fn(&str) -> serde_json::Value,
}

pub(crate) fn subagent_metadata_cases() -> [SubagentMetadataCase; 8] {
    use serde_json::json;
    [
        SubagentMetadataCase {
            source: Source::Claude,
            kind: "metadata row",
            subagent_message: "SPLICED_SUBAGENT_SENTINEL",
            record: |text| {
                json!({"type": "system", "subtype": "away_summary", "content": text,
                    "uuid": "55555555-0000-4000-8000-0000000000ff",
                    "timestamp": "2026-09-01T10:40:00.000Z"})
            },
        },
        SubagentMetadataCase {
            source: Source::Claude,
            kind: "summary",
            subagent_message: "SPLICED_SUBAGENT_SENTINEL",
            record: |text| {
                json!({"type": "summary", "summary": text,
                    "leafUuid": "55555555-0000-4000-8000-0000000000fe"})
            },
        },
        SubagentMetadataCase {
            source: Source::Claude,
            kind: "nested agent_progress",
            subagent_message: "SPLICED_SUBAGENT_SENTINEL",
            record: |text| {
                json!({"type": "progress", "uuid": "55555555-0000-4000-8000-0000000000fd",
                    "timestamp": "2026-09-01T10:41:00.000Z",
                    "data": {"type": "agent_progress", "agentId": "nested",
                        "message": {"type": "assistant", "message": {"role": "assistant",
                            "content": [{"type": "text", "text": text}]}}}})
            },
        },
        SubagentMetadataCase {
            source: Source::Codex,
            kind: "metadata row",
            subagent_message: "child answer searchable",
            record: |text| {
                json!({"timestamp": "2026-08-01T10:05:00.000Z", "type": "event_msg",
                    "payload": {"type": "thread_goal_updated",
                        "goal": {"objective": text, "status": "active", "createdAt": 1}}})
            },
        },
        SubagentMetadataCase {
            source: Source::Kimi,
            kind: "metadata row",
            subagent_message: "kimi child answer searchable",
            record: |text| {
                json!({"type": "context.append_message", "time": 1_786_010_402_400_i64,
                    "message": {"role": "user", "content": [{"type": "text",
                        "text": format!("<hook_result hook_event=\"Stop\">\n{text}\n</hook_result>")}],
                        "origin": {"kind": "hook_result", "event": "Stop"}}})
            },
        },
        SubagentMetadataCase {
            source: Source::Grok,
            kind: "metadata row",
            subagent_message: "grok child answer searchable",
            record: |text| {
                json!({"timestamp": 1, "method": "session/update", "params": {"sessionId": "s",
                    "update": {"sessionUpdate": "session_recap", "summary": text},
                    "_meta": {"agentTimestampMs": 1_070}}})
            },
        },
        SubagentMetadataCase {
            source: Source::Omp,
            kind: "metadata row",
            subagent_message: "OMP sub-agent answer searchable",
            // The fixture's sub-agent transcript ends with the reply `sa1`.
            record: |text| {
                json!({"type": "custom_message", "id": "sm1", "parentId": "sa1",
                    "timestamp": "2026-01-02T03:04:12.400Z", "customType": "note",
                    "content": text, "display": true})
            },
        },
        SubagentMetadataCase {
            source: Source::Omp,
            kind: "title",
            subagent_message: "OMP sub-agent answer searchable",
            record: |text| {
                json!({"type": "title_change", "id": "st1", "parentId": "sa1",
                    "timestamp": "2026-01-02T03:04:12.400Z", "title": text})
            },
        },
    ]
}

/// Copies the directory `from` and everything in it to `to`.
pub(crate) fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Copies the file `from` to `to`, creating `to`'s directory.
pub(crate) fn copy_file(from: &Path, to: &Path) {
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::copy(from, to).unwrap();
}

/// The session list's row for the session at `locator`, read with its
/// sub-agent transcripts `subagents`.
pub(crate) fn list_row(source: Source, locator: &Path, subagents: &[PathBuf]) -> Conversation {
    let stub = SessionStub {
        locator: locator.to_owned(),
        subagents: subagents.to_vec(),
        cache_key: String::new(),
        fingerprint: Fingerprint {
            size: 0,
            modified: None,
        },
    };
    let root = SessionRoot::new(locator.parent().unwrap());
    source
        .provider()
        .storage()
        .parse_session(
            crate::history::FOR_FIXTURES,
            &stub,
            &root,
            None,
            &|| {},
            &TestClock::default(),
        )
        .unwrap()
        .expect("the session is listed")
        .row
}

/// The transcript a record is in; `None` for the session's own.
pub(crate) type RecordTranscript = Option<Arc<Path>>;

/// A session's records as its agent had written them at an earlier time.
pub(crate) struct EarlierRecords {
    /// The count of records each transcript had then. A transcript that
    /// isn't listed had every record.
    pub(crate) records_kept: BTreeMap<RecordTranscript, usize>,
    /// The record whose call was running then: the record is kept without
    /// the call's result.
    pub(crate) running_call: Option<RecordLine>,
}

/// One session's files below a temporary home. A test writes the session
/// there as its agent had written it at an earlier time, and whole again.
pub(crate) trait RewritableSession: Send {
    /// True when an earlier time can lack records of `transcript`: the
    /// session's own, or a sub-agent's.
    fn can_cut(&self, transcript: &RecordTranscript) -> bool;

    /// True when `record` has a finished call that the agent first wrote as
    /// a running call, in the same record.
    fn is_finished_call_written_running_first(&self, record: &RecordLine) -> bool;

    fn write_earlier(&self, earlier: &EarlierRecords);

    fn write_whole(&self);

    /// Writes whole the transcripts `earlier` kept fewer records of, and
    /// leaves the other transcripts' files untouched, as an agent does. The
    /// default writes the session whole.
    fn write_whole_after(&self, _earlier: &EarlierRecords) {
        self.write_whole();
    }

    /// `transcript` written up to each of its splits, and whole.
    fn split_transcript(&self, transcript: &RecordTranscript) -> Box<dyn SplitTranscript + '_>;
}

/// Transcripts of lines whose agent appends whole records: the session's
/// own and each sub-agent's, with the path and the whole text of each.
pub(crate) struct LineTranscripts(BTreeMap<RecordTranscript, (PathBuf, String)>);

impl LineTranscripts {
    /// The transcripts of the session discovery found as `stub`, as they are
    /// now.
    pub(crate) fn of(stub: &SessionStub) -> Self {
        let whole_text = |path: &Path| (path.to_path_buf(), std::fs::read_to_string(path).unwrap());
        let mut transcripts = BTreeMap::from([(None, whole_text(&stub.locator))]);
        for subagent in stub.subagents.iter().filter(|path| path.is_file()) {
            transcripts.insert(Some(Arc::from(subagent.as_path())), whole_text(subagent));
        }
        Self(transcripts)
    }
}

impl RewritableSession for LineTranscripts {
    fn can_cut(&self, transcript: &RecordTranscript) -> bool {
        self.0.contains_key(transcript)
    }

    /// The agent appends whole records and doesn't write one again.
    fn is_finished_call_written_running_first(&self, _record: &RecordLine) -> bool {
        false
    }

    fn write_earlier(&self, earlier: &EarlierRecords) {
        for (transcript, (path, whole)) in &self.0 {
            match earlier.records_kept.get(transcript) {
                None => std::fs::write(path, whole).unwrap(),
                // The agent starts a sub-agent's transcript with its first
                // record.
                Some(0) if transcript.is_some() => std::fs::remove_file(path).unwrap(),
                Some(&kept) => {
                    let lines: Vec<&str> = whole.split_inclusive('\n').collect();
                    std::fs::write(path, lines[..kept].concat()).unwrap();
                }
            }
        }
    }

    fn write_whole(&self) {
        for (path, whole) in self.0.values() {
            std::fs::write(path, whole).unwrap();
        }
    }

    /// A resumed read finds a file rewritten when it has its stored size and
    /// a new modification time.
    fn write_whole_after(&self, earlier: &EarlierRecords) {
        for (transcript, (path, whole)) in &self.0 {
            if earlier.records_kept.contains_key(transcript) {
                std::fs::write(path, whole).unwrap();
            }
        }
    }

    /// Split at each line boundary, inside each line and before each line
    /// ending.
    fn split_transcript(&self, transcript: &RecordTranscript) -> Box<dyn SplitTranscript + '_> {
        let (path, whole) = &self.0[transcript];
        Box::new(LineSplits::with_bytes(path, whole.clone().into_bytes()))
    }
}

/// One provider's sessions, written under a temporary home and read,
/// resolved and deleted there. Every method takes the home as a parameter:
/// the providers read their roots from the environment, which a parallel
/// test run cannot set.
///
/// A default that calls [`cannot_run`](Self::cannot_run) fails the contract
/// that calls it: the fixture overrides it, or its provider declares the
/// capability that contract needs Not Capable.
pub(crate) trait ProviderFixture: Sync {
    fn provider(&self) -> &'static dyn SessionProvider;

    fn ids(&self) -> FixtureIds;

    /// The agent's case rule for ids.
    fn id_case(&self) -> IdCase;

    /// One listable session; returns its locator.
    fn write_session(&self, home: &Path, session: &str) -> PathBuf;

    /// One session with every record kind this agent writes, read by the
    /// display, search, message-numbering and token-count coverage tests. Add
    /// a record kind the agent starts writing to the session, and to its
    /// markers or, when no output shows it, to its hidden markers.
    fn every_record_session(&self) -> AgentSession;

    /// Copies `session`, [`every_record_session`](Self::every_record_session)'s
    /// session, under `home` where discovery under
    /// [`root_under`](Self::root_under)`(home)` finds it with its sub-agent
    /// transcripts. The output contract reads it there.
    fn write_every_record_session(&self, _home: &Path, _session: &AgentSession) {
        self.cannot_run("write its every-record session where discovery finds it")
    }

    /// True when a later record of the every-record session changes or hides
    /// an entry an earlier record shows, such as a log that moves to another
    /// branch.
    fn every_record_session_changes_earlier_entry(&self) -> bool {
        false
    }

    /// Appends one complete turn after the last record of the session
    /// [`write_session`](Self::write_session) wrote at `locator`: a prompt and
    /// a reply holding `reply`, as the agent appends them while it works.
    fn append_turn(&self, _locator: &Path, _reply: &str) {
        self.cannot_run("append a turn to a session")
    }

    /// A sub-agent transcript of `session`; returns its locator.
    fn write_subagent(&self, _home: &Path, _session: &str) -> PathBuf {
        self.cannot_run("record a sub-agent")
    }

    /// A sub-agent transcript of the sub-agent
    /// [`write_subagent`](Self::write_subagent) writes for `session`; returns
    /// its locator.
    fn write_nested_subagent(&self, _home: &Path, _session: &str) -> PathBuf {
        self.cannot_run("record a sub-agent's sub-agent")
    }

    /// The root under `home` that the provider reads its sessions from.
    fn root_under(&self, home: &Path) -> SessionRoot;

    /// Discovery under `home`, through the provider's storage.
    fn discover_under(&self, home: &Path) -> Vec<SessionStub> {
        self.discover_listed_by(home, &SystemLister).unwrap().stubs
    }

    /// Discovery under `home`, through the provider's storage, listing every
    /// directory through `lister`.
    fn discover_listed_by(
        &self,
        home: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        self.storage().discover(&self.root_under(home), lister)
    }

    /// One listable session in a directory discovery lists apart from
    /// [`write_session`](Self::write_session)'s; returns its locator.
    fn write_session_in_another_directory(&self, _home: &Path, _session: &str) -> PathBuf {
        self.cannot_run("write a session in another directory")
    }

    /// The directory discovery lists to find the session at `locator`;
    /// `None` for an agent whose discovery doesn't list a directory.
    fn listed_directory_of(&self, locator: &Path) -> Option<PathBuf> {
        locator.parent().map(Path::to_path_buf)
    }

    /// The directory that discovery lists for the sub-agent transcripts of
    /// the session at `locator` and for nothing else. `None` when the agent
    /// keeps sub-agent transcripts in a directory it also lists for
    /// sessions, or outside the file system.
    fn subagent_directory_of(&self, _locator: &Path) -> Option<PathBuf> {
        None
    }

    /// The session `id` names under `home`, as the provider's
    /// [`SessionIdResolver::resolve_session_id_in`] answers with its root
    /// pinned there.
    fn resolve_under(&self, _home: &Path, _id: &str) -> Result<Option<ResolvedSession>> {
        self.cannot_run("resolve a session id")
    }

    /// The provider's session-id resolver.
    fn session_id_resolver(&self) -> &'static dyn SessionIdResolver {
        match self.provider().session_id_lookup() {
            Capability::Capable(resolver) => resolver,
            Capability::NotCapable(_) => self.cannot_run("resolve a session id"),
        }
    }

    /// Writes a title where the agent writes the name it generates for the
    /// session at a locator; `None` for an agent that doesn't generate one.
    fn generated_title_writer(&self) -> Option<fn(&Path, &str)> {
        None
    }

    fn renamer(&self) -> &'static dyn SessionRenamer {
        match self.provider().rename() {
            Capability::Capable(renamer) => renamer,
            Capability::NotCapable(_) => self.cannot_run("rename a session"),
        }
    }

    /// The provider's fork command for `launch`, a session under `home`.
    fn fork_under(&self, _home: &Path, launch: &SessionLaunch) -> Result<Command> {
        match self.provider().fork() {
            Capability::Capable(forker) => forker.fork_command(launch),
            Capability::NotCapable(_) => self.cannot_run("fork a session"),
        }
    }

    /// The command that forks the session written for `ids().session` at
    /// `locator`, launched with [`CONFIGURED_ARGUMENT`].
    fn expected_fork(&self, _locator: &Path) -> ExpectedCommand {
        self.cannot_run("state its fork command")
    }

    /// True when building a session reference canonicalises the directory
    /// the session recorded. Claude's references name the project folder
    /// instead.
    fn canonicalises_recorded_directory(&self) -> bool {
        true
    }

    /// A working directory. [`write_session`](Self::write_session) writes
    /// into the sessions directory the agent names for it.
    fn session_working_dir(&self) -> PathBuf {
        self.cannot_run("name a working directory for its sessions")
    }

    /// The environment variables that point the provider's root at
    /// [`root_under`](Self::root_under)`(home)`.
    fn root_variables(&self, _home: &Path) -> Vec<(&'static str, OsString)> {
        self.cannot_run("point its root at a home through the environment")
    }

    /// Every session `id` names under `home`, as the provider's
    /// [`SessionProvider::find_sessions_by_id`] answers with its root pinned
    /// there.
    fn find_under(&self, _home: &Path, _id: &str) -> Result<Vec<PathBuf>> {
        self.cannot_run("search its sessions by id")
    }

    /// The provider's sub-agent finder.
    fn subagent_finder(&self) -> &'static dyn SubagentFinder {
        match self.provider().subagents() {
            Capability::Capable(finder) => finder,
            Capability::NotCapable(_) => self.cannot_run("name a session's sub-agents"),
        }
    }

    /// The provider's delete of the session at `locator` under `home`.
    fn delete_under(&self, _home: &Path, locator: &Path) -> Result<Deleted> {
        match self.provider().delete() {
            Capability::Capable(deleter) => {
                deleter.delete_session(crate::history::FOR_FIXTURES, locator)
            }
            Capability::NotCapable(_) => self.cannot_run("delete a session"),
        }
    }

    /// True while the agent still stores anything of the session at
    /// `locator`.
    fn is_stored(&self, _home: &Path, locator: &Path) -> bool {
        locator.exists()
    }

    /// The id of the sub-agent [`write_subagent`](Self::write_subagent)
    /// writes for `session`.
    fn subagent_id(&self, _session: &str) -> String {
        self.cannot_run("name a sub-agent's id")
    }

    /// The roots for an override value and a home.
    fn roots_from(&self, _override_dir: Option<&str>, _home: &Path) -> Vec<PathBuf> {
        self.cannot_run("resolve its roots from an override and a home")
    }

    /// A transcript another agent wrote, copied into `directory` under the
    /// name this agent gives its own.
    fn foreign_transcript(&self, directory: &Path) -> PathBuf {
        let (fixture, name) = match self.provider().source() {
            Source::Pi | Source::Omp => ("codex/rollout.jsonl", "session.jsonl"),
            Source::Kimi => ("pi/v3-branched.jsonl", "wire.jsonl"),
            _ => ("pi/v3-branched.jsonl", "session.jsonl"),
        };
        let path = directory.join(name);
        std::fs::copy(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(fixture),
            &path,
        )
        .unwrap();
        path
    }

    /// The session discovery found as `stub`, for a test that writes it as
    /// its agent had written it at an earlier time. The default is for an
    /// agent that appends whole records to transcripts of lines.
    fn rewritable_session(&self, stub: &SessionStub) -> Box<dyn RewritableSession> {
        Box::new(LineTranscripts::of(stub))
    }

    fn storage(&self) -> &'static dyn SessionStorage {
        self.provider().storage()
    }

    /// Fails the running contract: the fixture cannot do `what`, and the
    /// provider's declarations turn the contract on.
    fn cannot_run(&self, what: &str) -> ! {
        panic!(
            "the {} fixture cannot {what}: implement it, or change the declaration \
             that turns this contract on",
            self.provider().labels().name
        )
    }
}

/// The fixture list and the one runner over it. The list is private to this
/// module: a contract cannot loop over the fixtures itself and skip the
/// providers' declarations.
mod runner {
    use super::super::{SessionProvider, providers};
    use super::{AgentSession, Contract, ProviderFixture};
    use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

    /// Every provider's fixture, in registration order.
    static FIXTURES: &[&dyn ProviderFixture] = &[
        &super::super::claude::tests::ClaudeFixture,
        &super::super::codex::tests::CodexFixture,
        &super::super::opencode::tests::OpenCodeFixture,
        &super::super::kimi::tests::KimiFixture,
        &super::super::grok::tests::GrokFixture,
        &super::super::pi::tests::PiFixture,
        &super::super::omp::tests::OmpFixture,
    ];

    /// Fails for a provider without a fixture.
    fn fixture_of(provider: &dyn SessionProvider) -> &'static dyn ProviderFixture {
        FIXTURES
            .iter()
            .copied()
            .find(|fixture| fixture.provider().source() == provider.source())
            .unwrap_or_else(|| {
                panic!(
                    "{} has no fixture: give it one in FIXTURES",
                    provider.labels().name
                )
            })
    }

    /// Runs `contract` over every registered provider whose declarations turn
    /// it on, naming the provider when the contract fails for it.
    pub(super) fn run_contract(contract: Contract, body: impl Fn(&'static dyn ProviderFixture)) {
        let mut ran = false;
        for provider in providers() {
            if !contract.runs_for(*provider) {
                continue;
            }
            ran = true;
            let fixture = fixture_of(*provider);
            if let Err(failure) = catch_unwind(AssertUnwindSafe(|| body(fixture))) {
                eprintln!(
                    "{contract:?} failed for provider {}",
                    provider.labels().name
                );
                resume_unwind(failure);
            }
        }
        assert!(
            ran,
            "no provider's declarations turn {contract:?} on, so it checks nothing"
        );
    }

    /// Every registered provider's every-record session, in registration
    /// order.
    pub(crate) fn every_record_sessions() -> Vec<AgentSession> {
        registered_fixtures()
            .into_iter()
            .map(|fixture| fixture.every_record_session())
            .collect()
    }

    /// Every registered provider's fixture, in registration order.
    pub(crate) fn registered_fixtures() -> Vec<&'static dyn ProviderFixture> {
        providers()
            .iter()
            .map(|provider| fixture_of(*provider))
            .collect()
    }

    #[test]
    fn every_registered_provider_has_one_fixture() {
        let without_one: Vec<_> = providers()
            .iter()
            .filter(|provider| {
                FIXTURES
                    .iter()
                    .filter(|fixture| fixture.provider().source() == provider.source())
                    .count()
                    != 1
            })
            .map(|provider| provider.labels().name)
            .collect();

        assert!(
            without_one.is_empty(),
            "providers without exactly one fixture in FIXTURES: {without_one:?}"
        );
    }
}

/// Every conversation under `home`, through the shared load loop with its
/// session cache database under `cache_base`.
pub(crate) fn load_under(
    fixture: &'static dyn ProviderFixture,
    home: &Path,
    cache_base: &Path,
) -> Vec<Conversation> {
    rows_loaded_through(&fixture_environment(fixture, home, cache_base))
}

/// Every conversation `environment`'s one storage holds, through the shared
/// load loop.
fn rows_loaded_through(environment: &Environment) -> Vec<Conversation> {
    let operation = waiting_operation(environment);
    let rows = super::load_sessions(
        environment,
        environment.storages()[0],
        super::LoadOptions::default(),
        &operation,
        &mut |_, _| {},
    )
    .unwrap()
    .conversations;
    operation.finish().fail_if_low_space().unwrap();
    rows
}

/// `fixture`'s storage pinned to `home`, alone, with its session cache under
/// `cache_base`, on test time.
pub(crate) fn fixture_environment(
    fixture: &'static dyn ProviderFixture,
    home: &Path,
    cache_base: &Path,
) -> Environment {
    fixture_environment_listed_by(fixture, home, cache_base, Arc::new(SystemLister))
}

/// [`fixture_environment`], listing every directory through `lister`.
fn fixture_environment_listed_by(
    fixture: &'static dyn ProviderFixture,
    home: &Path,
    cache_base: &Path,
    lister: Arc<dyn DirectoryLister>,
) -> Environment {
    Environment::new(
        vec![kept_storage_under(fixture, home)],
        cache_base.to_path_buf(),
        ProcessIdentity::default(),
        Arc::new(TestClock::default()),
        lister,
    )
}

/// The provider's storage pinned to `home`.
struct FixtureStorage<'a> {
    fixture: &'a dyn ProviderFixture,
    home: &'a Path,
}

impl SessionStorage for FixtureStorage<'_> {
    fn source(&self) -> Source {
        self.fixture.storage().source()
    }

    fn cache(&self) -> SessionCache {
        self.fixture.storage().cache()
    }

    fn roots_in(&self, _environment: &RootEnvironment) -> Result<Vec<SessionRoot>> {
        Ok(vec![self.fixture.root_under(self.home)])
    }

    fn discover(
        &self,
        _root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        self.fixture.discover_listed_by(self.home, lister)
    }

    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>> {
        self.fixture
            .storage()
            .rediscover_unlisted_session(root, locator, lister)
    }

    fn parse_session(
        &self,
        permit: crate::history::ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<crate::history::parser::ParsedSession> {
        self.fixture.storage().parse_session(
            permit,
            stub,
            root,
            debug_level,
            on_transcript_read,
            clock,
        )
    }

    fn external_titles(&self, root: &SessionRoot) -> HashMap<String, SessionTitle> {
        self.fixture.storage().external_titles(root)
    }

    fn transcript_reader(&self) -> &dyn TranscriptReader {
        self.fixture.storage().transcript_reader()
    }

    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        self.fixture.storage().thread_linker()
    }
}

/// `fixture`'s storage pinned to `home`, kept for the rest of the process as
/// the first build keeps the storages it samples.
pub(crate) fn kept_storage_under(
    fixture: &'static dyn ProviderFixture,
    home: &Path,
) -> &'static dyn SessionStorage {
    let home: &'static Path = Box::leak(home.to_path_buf().into_boxed_path());
    Box::leak(Box::new(FixtureStorage { fixture, home }))
}

/// The provider's root under `home`, then each directory beside it.
fn root_with_directories_beside(
    fixture: &'static dyn ProviderFixture,
    home: &Path,
) -> Vec<PathBuf> {
    let root = fixture.root_under(home);
    std::iter::once(root.path.clone())
        .chain(
            root.directories_beside()
                .iter()
                .map(|beside| beside.path.clone()),
        )
        .collect()
}

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths
}

/// The fixture's session, a sub-agent of it, a sub-agent of that one, and an
/// unrelated session, under `home`.
struct SessionFamily {
    session: PathBuf,
    /// The sub-agent, then the sub-agent it ran.
    subagents: Vec<PathBuf>,
    other: PathBuf,
}

impl SessionFamily {
    fn write(fixture: &dyn ProviderFixture, home: &Path) -> Self {
        let ids = fixture.ids();
        let session = fixture.write_session(home, ids.session);
        let subagents = vec![
            fixture.write_subagent(home, ids.session),
            fixture.write_nested_subagent(home, ids.session),
        ];
        let other = fixture.write_session(home, ids.other);
        Self {
            session,
            subagents,
            other,
        }
    }
}

/// One stub per session, its sub-agent transcripts named on it, nested ones
/// flattened; a sub-agent never lists as a session of its own.
#[test]
fn discovery_names_each_sessions_sub_agent_transcripts() {
    run_contract(Contract::SubagentDiscovery, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());

        let mut stubs = fixture.discover_under(home.path());
        stubs.sort_by(|left, right| left.locator.cmp(&right.locator));

        assert_eq!(
            stubs
                .iter()
                .map(|stub| (stub.locator.clone(), sorted(stub.subagents.clone())))
                .collect::<Vec<_>>(),
            sorted(vec![family.session.clone(), family.other.clone()])
                .into_iter()
                .map(|locator| {
                    let subagents = if locator == family.session {
                        sorted(family.subagents.clone())
                    } else {
                        Vec::new()
                    };
                    (locator, subagents)
                })
                .collect::<Vec<_>>()
        );
    });
}

/// `--render` and `rearview <file>` read sub-agents through
/// `subagent_transcripts`, not through discovery.
#[test]
fn subagent_transcripts_returns_each_sub_agent_of_session() {
    run_contract(Contract::SubagentTranscripts, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());

        let named = fixture
            .subagent_finder()
            .subagent_transcripts(&family.session)
            .unwrap();

        assert_eq!(sorted(named), sorted(family.subagents));
    });
}

/// A sub-agent session left behind would list as a session the user never
/// started, under an id they never saw.
#[test]
fn delete_removes_every_sub_agent_session_with_session() {
    run_contract(Contract::SubagentDelete, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());

        let deleted = fixture.delete_under(home.path(), &family.session).unwrap();

        assert!(
            matches!(deleted.stored, Stored::SessionFiles(1) | Stored::Copies(1)),
            "{deleted:?}"
        );
        assert!(!fixture.is_stored(home.path(), &family.session));
        for subagent in &family.subagents {
            assert!(
                !fixture.is_stored(home.path(), subagent),
                "{} survived its session's delete",
                subagent.display()
            );
        }
        assert!(fixture.is_stored(home.path(), &family.other));
    });
}

/// The delete report names the sub-agent sessions a delete removed beside
/// the one the user named.
#[test]
fn delete_counts_sub_agent_sessions_it_removes() {
    run_contract(Contract::SubagentDeleteCount, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());

        let deleted = fixture.delete_under(home.path(), &family.session).unwrap();

        assert_eq!(deleted.subagent_sessions, family.subagents.len());
    });
}

/// Discovery runs through [`ProviderFixture::discover_under`]. Where the
/// provider's own discovery reads its walk depth from the environment, as
/// Pi's does, the fixture copies the walk, and this contract does not run the
/// provider's discovery.
#[test]
fn provider_declaring_subagents_not_capable_doesnt_report_sub_agent() {
    run_contract(Contract::SubagentsNotCapable, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        let session = fixture.write_session(home.path(), ids.session);
        let other = fixture.write_session(home.path(), ids.other);

        let mut stubs = fixture.discover_under(home.path());
        stubs.sort_by(|left, right| left.locator.cmp(&right.locator));
        assert_eq!(
            stubs
                .iter()
                .map(|stub| (stub.locator.clone(), stub.subagents.clone()))
                .collect::<Vec<_>>(),
            sorted(vec![session.clone(), other])
                .into_iter()
                .map(|locator| (locator, Vec::new()))
                .collect::<Vec<_>>()
        );
        if fixture.provider().delete().is_capable() {
            let deleted = fixture.delete_under(home.path(), &session).unwrap();
            assert_eq!(deleted.subagent_sessions, 0);
        }
    });
}

/// A rename the cache's change detector cannot see, such as a rewritten
/// sidecar or index, still reaches the next load: a warm load would
/// otherwise restore the old name from the cache indefinitely.
#[test]
fn rename_reaches_next_load_through_warm_cache() {
    run_contract(Contract::WarmCacheRename, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let clock = TestClock::default();
        let session = fixture.write_session(home.path(), fixture.ids().session);
        fixture
            .renamer()
            .rename_session(
                crate::history::FOR_FIXTURES,
                &session,
                "old name",
                clock.wall(),
            )
            .unwrap();

        let first = load_under(fixture, home.path(), cache.path());
        assert_eq!(first[0].custom_title.as_deref(), Some("old name"));

        clock.advance(std::time::Duration::from_secs(1));
        fixture
            .renamer()
            .rename_session(
                crate::history::FOR_FIXTURES,
                &session,
                "fresh name",
                clock.wall(),
            )
            .unwrap();

        let second = load_under(fixture, home.path(), cache.path());
        assert_eq!(second[0].custom_title.as_deref(), Some("fresh name"));
    });
}

/// [`super::walk::session_stamp`] of an unchanged session equals
/// discovery's stamp, sub-agent transcripts included, when its locator is a
/// file, for every agent; it is `None` for a locator inside a database file.
/// The TUI compares the two to find a changed session after a failed
/// refresh.
#[test]
fn session_stamp_of_unchanged_session_matches_discovery() {
    let mut stamped_with_subagents = Vec::new();
    for fixture in registered_fixtures() {
        let source = fixture.provider().source();
        let home = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        for stub in fixture.discover_under(home.path()) {
            let stamp = super::walk::session_stamp(&stub.locator, &stub.subagents);
            let expected = if stub.locator.is_file() {
                stub.fingerprint.stamp()
            } else {
                None
            };
            assert_eq!(
                stamp,
                expected,
                "{source:?}: {} stamps as discovery found it, or not at all for a locator \
                 that isn't a file",
                stub.locator.display()
            );
            if expected.is_some() && !stub.subagents.is_empty() {
                stamped_with_subagents.push(source);
            }
        }
    }
    assert!(
        !stamped_with_subagents.is_empty(),
        "some agent's session is stamped with its sub-agent transcripts"
    );
}

/// An agent that keeps a session's title outside the transcript doesn't
/// write any other title or summary, before a rename and after one: the
/// parse names that title alone. `apply_external_title` relies on it to
/// replace both.
#[test]
fn session_titled_outside_its_transcript_parses_that_title_alone() {
    let mut titled_outside = Vec::new();
    for fixture in registered_fixtures() {
        let source = fixture.provider().source();
        let home = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let [stub] = <[_; 1]>::try_from(fixture.discover_under(home.path()))
            .unwrap_or_else(|stubs| panic!("{source:?}: one session in the home: {stubs:?}"));
        let root = fixture.root_under(home.path());
        for renamed in [false, true] {
            if renamed {
                fixture
                    .renamer()
                    .rename_session(
                        crate::history::FOR_FIXTURES,
                        &stub.locator,
                        "Chosen name",
                        TestClock::default().wall(),
                    )
                    .unwrap();
            }
            let (_, row) =
                crate::history::sqlite_cache::tests::parsed_record_and_row(source, &root, &stub);
            let Some(title) = fixture
                .storage()
                .external_titles(&root)
                .remove(&row.session_id)
            else {
                continue;
            };
            titled_outside.push((source, title.clone()));
            let parsed = TitleAndSummary {
                custom_title: row.custom_title,
                summary: row.summary,
            };
            assert_eq!(
                TitleAndSummary::shown(&parsed, Some(&title)),
                parsed,
                "{source:?}, renamed {renamed}: the parse names the title outside the transcript \
                 alone"
            );
        }
    }
    assert!(
        titled_outside
            .iter()
            .any(|(_, title)| matches!(title, SessionTitle::Generated(_))),
        "some fixture keeps a generated title outside its transcript: {titled_outside:?}"
    );
    assert!(
        titled_outside
            .iter()
            .any(|(_, title)| matches!(title, SessionTitle::Custom(_))),
        "some fixture keeps a chosen title outside its transcript: {titled_outside:?}"
    );
}

/// A rename returns the title the next read of the session shows: the
/// title kept beside the transcript as `external_titles` reads it, or a
/// title in the transcript as the next parse reads it. After an empty
/// rename, an agent can name its generated title. The empty rename clears
/// the name the first rename chose.
#[test]
fn rename_returns_title_next_read_shows() {
    run_contract(Contract::RenameReturnsTitle, |fixture| {
        let source = fixture.provider().source();
        let home = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let [stub] = <[_; 1]>::try_from(fixture.discover_under(home.path()))
            .unwrap_or_else(|stubs| panic!("one session in the home: {stubs:?}"));
        let root = fixture.root_under(home.path());
        for title in ["Chosen name", ""] {
            let renamed = fixture
                .renamer()
                .rename_session(
                    crate::history::FOR_FIXTURES,
                    &stub.locator,
                    title,
                    TestClock::default().wall(),
                )
                .unwrap();

            let (_, row) =
                crate::history::sqlite_cache::tests::parsed_record_and_row(source, &root, &stub);
            let outside = fixture
                .storage()
                .external_titles(&root)
                .remove(&row.session_id);
            match renamed {
                RenamedTitle::OutsideTranscript(returned) => assert_eq!(
                    returned, outside,
                    "{title:?}: the rename returns the title kept beside the transcript"
                ),
                RenamedTitle::InTranscript => {
                    assert_eq!(
                        outside, None,
                        "{title:?}: the agent doesn't keep a title beside the transcript"
                    );
                    assert_eq!(
                        row.custom_title.as_deref(),
                        Some(title).filter(|title| !title.is_empty()),
                        "{title:?}: the next parse reads the title, and none after an empty \
                         rename"
                    );
                }
            }
        }
    });
}

/// The origin of a session's name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Naming {
    /// The user chose it, through the agent's renamer.
    Chosen,
    /// The agent generated it.
    Generated,
}

impl Naming {
    /// Each way `fixture`'s agent names a session.
    pub(crate) fn every_one_of(fixture: &dyn ProviderFixture) -> Vec<Self> {
        let chosen = fixture
            .provider()
            .rename()
            .is_capable()
            .then_some(Self::Chosen);
        let generated = fixture.generated_title_writer().map(|_| Self::Generated);
        chosen.into_iter().chain(generated).collect()
    }

    /// Writes `title` as `fixture`'s agent writes a name of this origin for
    /// the session at `locator`.
    pub(crate) fn name(self, fixture: &dyn ProviderFixture, locator: &Path, title: &str) {
        match self {
            Self::Chosen => {
                fixture
                    .renamer()
                    .rename_session(
                        crate::history::FOR_FIXTURES,
                        locator,
                        title,
                        crate::clock::TestClock::start_wall(),
                    )
                    .unwrap();
            }
            Self::Generated => {
                let write = fixture
                    .generated_title_writer()
                    .expect("the agent generates names");
                write(locator, title);
            }
        }
    }
}

/// Sets each of `fields` in the JSON object in the file at `path`.
pub(crate) fn rewrite_json_fields(path: &Path, fields: serde_json::Value) {
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for (field, text) in fields.as_object().unwrap() {
        value[field] = text.clone();
    }
    std::fs::write(path, value.to_string()).unwrap();
}

#[test]
fn session_id_resolves_to_its_session_with_its_sub_agents() {
    run_contract(Contract::SessionIdLookup, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());

        let resolved = fixture
            .resolve_under(home.path(), fixture.ids().session)
            .unwrap()
            .unwrap();

        assert_eq!(resolved.stub.locator, family.session);
        assert_eq!(
            sorted(resolved.stub.subagents.clone()),
            sorted(family.subagents)
        );
    });
}

/// The stub matches discovery's, fingerprint included.
#[test]
fn session_id_resolves_to_stub_discovery_lists() {
    run_contract(Contract::SessionIdLookupMatchesDiscovery, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());

        let resolved = fixture
            .resolve_under(home.path(), fixture.ids().session)
            .unwrap()
            .unwrap();
        let listed = fixture
            .discover_under(home.path())
            .into_iter()
            .find(|stub| stub.locator == family.session)
            .unwrap();

        assert_eq!(resolved.stub.fingerprint, listed.fingerprint);
    });
}

/// Asserts the shape first: the miss must come from the lookup, not from
/// rejecting the query as text.
#[test]
fn id_provider_never_recorded_resolves_to_nothing() {
    run_contract(Contract::UnknownIdLookup, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        fixture.write_session(home.path(), ids.session);

        assert!(
            fixture
                .session_id_resolver()
                .is_session_id_shape(ids.unknown)
        );
        assert_eq!(
            fixture.resolve_under(home.path(), ids.unknown).unwrap(),
            None
        );
    });
}

/// A paste in another case names the same session when the agent writes
/// hex UUIDs, and another session when its ids are case-sensitive.
#[test]
fn id_in_another_case_resolves_by_agents_case_rule() {
    run_contract(Contract::IdCaseRule, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        let session = fixture.write_session(home.path(), ids.session);
        let resolve = |id| {
            fixture
                .resolve_under(home.path(), id)
                .unwrap()
                .map(|resolved| resolved.stub.locator)
        };
        assert_eq!(resolve(ids.session), Some(session.clone()));

        let resolved = resolve(ids.session_in_other_case);

        match fixture.id_case() {
            IdCase::Insensitive => assert_eq!(resolved, Some(session)),
            IdCase::Exact => assert_eq!(resolved, None),
        }
    });
}

/// Searches by the id the list shows, not the name the fixture writes the
/// session under: a transcript can state an id of its own.
#[test]
fn provider_declaring_session_id_lookup_not_capable_finds_sessions_by_id_only_through_its_search() {
    run_contract(Contract::SessionIdLookupNotCapable, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let session = fixture.write_session(home.path(), fixture.ids().session);
        let listed = load_under(fixture, home.path(), cache.path());
        let asked: Vec<Source> = super::session_id_resolvers()
            .map(|(source, _)| source)
            .collect();

        assert!(
            !asked.contains(&fixture.provider().source()),
            "the registry asks {asked:?}"
        );
        assert_eq!(
            fixture
                .find_under(home.path(), &listed[0].session_id)
                .unwrap(),
            vec![session]
        );
    });
}

/// The one exception to every filter the list applies: a sub-agent's id
/// opens it as a session of its own, with the sub-agents beneath it.
#[test]
fn sub_agent_id_resolves_to_stub_of_its_own() {
    run_contract(Contract::SubagentIdLookup, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        let family = SessionFamily::write(fixture, home.path());

        let resolved = fixture
            .resolve_under(home.path(), &fixture.subagent_id(ids.session))
            .unwrap()
            .unwrap();

        assert_eq!(resolved.stub.locator, family.subagents[0]);
        assert_eq!(resolved.stub.subagents, family.subagents[1..].to_vec());
    });
}

/// True when `fixture`'s storage parses the sub-agent `resolved` names as a
/// listed session; false for an empty one.
fn subagent_lists(fixture: &dyn ProviderFixture, resolved: &ResolvedSession) -> bool {
    fixture
        .storage()
        .parse_session(
            crate::history::FOR_FIXTURES,
            &resolved.stub,
            &resolved.root,
            None,
            &|| {},
            &crate::clock::TestClock::default(),
        )
        .unwrap()
        .is_ok()
}

/// True when `read` is the read of a sub-agent whose parse lists it when
/// `lists` is true, and finds it empty otherwise.
fn reads_as_parsed(read: &SessionRead, lists: bool) -> bool {
    matches!(
        (lists, read),
        (true, SessionRead::Listed(_)) | (false, SessionRead::Empty(_))
    )
}

/// A pasted sub-agent ID missing from the session cache reads as not cached
/// and asks for a session refresh. The refresh reads it as the sub-agent's
/// parsed session.
#[test]
fn uncached_subagent_id_reads_as_its_parsed_session_through_session_refresh() {
    run_contract(Contract::SubagentIdReadThroughCache, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache_base = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        fixture.write_session(home.path(), ids.session);
        fixture.write_subagent(home.path(), ids.session);
        let resolved = fixture
            .resolve_under(home.path(), &fixture.subagent_id(ids.session))
            .unwrap()
            .unwrap();
        let lists = subagent_lists(fixture, &resolved);
        let environment = fixture_environment(fixture, home.path(), cache_base.path());
        let source = fixture.provider().source();
        let locator = resolved.stub.locator.clone();

        let (read, next) =
            super::read_resolved_session(&environment, source, resolved, false).into_parts();

        assert!(matches!(read, SessionRead::NotCached));
        assert_eq!(next, NextStep::CacheInBackground);
        let operation = waiting_operation(&environment);
        let (refreshed, _) = super::cache_sessions(
            &environment,
            source,
            &[&locator],
            false,
            &operation,
            AgentMeter::UNMETERED,
        )
        .unwrap()
        .pop()
        .unwrap()
        .into_parts();
        operation.finish().fail_if_low_space().unwrap();
        assert!(
            reads_as_parsed(&refreshed, lists),
            "the sub-agent reads as its parsed session"
        );
    });
}

/// A sub-agent opened by its ID during a refresh waits for it, then a
/// session refresh reads it through the provider's lookup of a session
/// discovery leaves out, and the cache serves it after. Otherwise the
/// completed refresh removes the sub-agent's row.
#[test]
fn subagent_opened_by_id_during_refresh_is_read_again_once_it_completes() {
    run_contract(Contract::SubagentIdReadThroughCache, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache_base = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        fixture.write_session(home.path(), ids.session);
        fixture.write_subagent(home.path(), ids.session);
        let resolved = fixture
            .resolve_under(home.path(), &fixture.subagent_id(ids.session))
            .unwrap()
            .unwrap();
        let lists = subagent_lists(fixture, &resolved);
        let environment = fixture_environment(fixture, home.path(), cache_base.path());
        let source = fixture.provider().source();
        let refresh = crate::history::sqlite_cache::refresh::RefreshOwnership::acquire_for_test(
            environment.cache_base(),
        )
        .unwrap();

        let (_, opened) =
            super::read_resolved_session(&environment, source, resolved.clone(), false)
                .into_parts();
        assert!(
            matches!(opened, NextStep::AwaitRefresh(_)),
            "the sub-agent's read records the refresh to await"
        );
        drop(refresh);
        let locator = resolved.stub.locator.as_path();
        let operation = waiting_operation(&environment);
        let cached = super::cache_sessions(
            &environment,
            source,
            &[locator],
            false,
            &operation,
            AgentMeter::UNMETERED,
        )
        .unwrap()
        .pop()
        .unwrap();
        operation.finish().fail_if_low_space().unwrap();
        let reread = super::reread_sessions(&environment, source, &[locator], false)
            .pop()
            .unwrap();

        for (read_again, next) in [cached.into_parts(), reread.into_parts()] {
            assert!(
                reads_as_parsed(&read_again, lists),
                "the sub-agent is read again after the refresh"
            );
            assert_eq!(next, NextStep::Settled);
        }
    });
}

/// Asserts first that the session's id resolves to a stub naming the
/// sub-agent: the miss must be a refusal, not a sub-agent the fixture failed
/// to write.
#[test]
fn provider_declaring_subagent_by_id_not_capable_doesnt_resolve_sub_agent_id() {
    run_contract(Contract::SubagentByIdNotCapable, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let ids = fixture.ids();
        let family = SessionFamily::write(fixture, home.path());
        let session = fixture
            .resolve_under(home.path(), ids.session)
            .unwrap()
            .unwrap();
        assert!(
            session.stub.subagents.contains(&family.subagents[0]),
            "the session's stub does not name the sub-agent {}: {:?}",
            family.subagents[0].display(),
            session.stub.subagents
        );

        let resolved = fixture
            .resolve_under(home.path(), &fixture.subagent_id(ids.session))
            .unwrap();

        assert_eq!(resolved, None);
    });
}

/// Text typed into the search box resolves to no session.
#[test]
fn query_without_id_shape_resolves_to_nothing() {
    run_contract(Contract::QueryWithoutIdShape, |fixture| {
        let resolver = fixture.session_id_resolver();
        assert!(!resolver.is_session_id_shape("deployment"));
        assert_eq!(
            super::resolve_in_storage(
                resolver,
                fixture.storage(),
                &RootEnvironment::of_process(),
                "deployment"
            )
            .unwrap(),
            None
        );
    });
}

/// True when the actions menu offers Fork on a row of `fixture`'s agent, once
/// the agent's `fork` declaration has been read.
fn actions_menu_offers_fork(fixture: &dyn ProviderFixture) -> bool {
    fixture.provider().fork();
    let menu = crate::tui::claude_home::app_reading(
        vec![fixture.every_record_session().row],
        crate::history::environment::test_support::test_environment(Vec::new(), None),
    );
    menu.is_action_available(crate::tui::SessionAction::Fork)
}

/// The actions menu offers Fork, and the fork starts the agent on the session
/// the user picked.
#[test]
fn fork_command_starts_agent_on_session() {
    run_contract(Contract::ForkCommand, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let recorded_project = tempfile::tempdir().unwrap();
        let session = fixture.write_session(home.path(), fixture.ids().session);
        let launch = SessionLaunch {
            environment: &RootEnvironment::of_process(),
            path: &session,
            project_path: Some(recorded_project.path()),
            configured_args: &[CONFIGURED_ARGUMENT.to_owned()],
        };

        let fork = fixture.fork_under(home.path(), &launch).unwrap();

        let expected = fixture.expected_fork(&session);
        assert_eq!(fork.get_program(), expected.program);
        assert_eq!(
            fork.get_args().collect::<Vec<_>>(),
            expected
                .arguments
                .iter()
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
        );
        assert_eq!(fork.get_current_dir(), expected.current_dir.as_deref());
        assert!(actions_menu_offers_fork(fixture));
    });
}

/// The actions menu does not offer Fork, and `--fork-session` refuses with
/// the agent's name and builds no command.
#[test]
fn provider_declaring_fork_not_capable_refuses_fork_session() {
    run_contract(Contract::ForkNotCapable, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let session = fixture.write_session(home.path(), fixture.ids().session);
        let provider = fixture.provider();
        let launch = SessionLaunch {
            environment: &RootEnvironment::of_process(),
            path: &session,
            project_path: None,
            configured_args: &[],
        };

        let refusal = super::launch_command(provider.source(), &launch, true).unwrap_err();

        assert!(
            matches!(
                refusal,
                AppError::NotCapable {
                    agent,
                    operation: Operation::Fork,
                    detail: Some(DenialDetail::ResumeThenForkInside),
                } if agent == provider.labels().display
            ),
            "{refusal:?}"
        );
        assert!(!actions_menu_offers_fork(fixture));
    });
}

/// The lookup `--show-dir` runs names the directory the agent writes a
/// working directory's sessions to: the one directory under the root that
/// holds them, named as the fixture names it by hand.
#[test]
fn working_directory_maps_to_directory_holding_its_sessions() {
    run_contract(Contract::WorkspaceSessionsDir, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let session = fixture.write_session(home.path(), fixture.ids().session);
        let variables = fixture.root_variables(home.path());
        let variable = |name: &str| {
            variables
                .iter()
                .find(|(listed, _)| *listed == name)
                .map(|(_, value)| value.clone())
        };
        let environment = RootEnvironment::new(&variable, Some(home.path().to_path_buf()), None);
        let Capability::Capable(sessions_dir_of) = fixture.provider().workspace_sessions_dir()
        else {
            panic!("the contract runs where `workspace_sessions_dir` is Capable");
        };

        let sessions_dir = sessions_dir_of(&environment, &fixture.session_working_dir()).unwrap();

        assert_eq!(
            sessions_dir.parent(),
            Some(fixture.root_under(home.path()).path.as_path())
        );
        assert!(
            session.starts_with(&sessions_dir),
            "{} is not in {}",
            session.display(),
            sessions_dir.display()
        );
    });
}

/// The roots sit under the agent's home, an override replaces them, and an
/// empty override means unset.
#[test]
fn sessions_root_is_agents_home_or_its_override() {
    run_contract(Contract::RootOverride, |fixture| {
        // A temporary directory is absolute on Windows too, where `/opt/agent`
        // is not.
        let directory = tempfile::tempdir().unwrap();
        let home = &directory.path().join("home");
        let overridden_home = &directory.path().join("agent");

        let defaults = fixture.roots_from(None, home);
        assert!(!defaults.is_empty());
        assert!(
            defaults.iter().all(|root| root.starts_with(home)),
            "{defaults:?}"
        );

        let overridden = fixture.roots_from(Some(&overridden_home.to_string_lossy()), home);
        assert!(!overridden.is_empty());
        assert!(
            overridden
                .iter()
                .all(|root| root.starts_with(overridden_home)),
            "the override replaces every default: {overridden:?}"
        );

        assert_eq!(
            fixture.roots_from(Some(""), home),
            defaults,
            "an empty override means unset"
        );
    });
}

/// Root resolution reads exactly the variables the provider lists, and with
/// each of them pointing into one directory, every root lies inside it.
#[test]
fn listed_environment_variables_decide_every_root() {
    run_contract(Contract::StorageEnvVars, |fixture| {
        let provider = fixture.provider();
        let listed: BTreeSet<&str> = provider.storage_env_vars().iter().copied().collect();
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let current_dir = directory.path().join("current");
        let redirected = directory.path().join("redirected");
        let read = RefCell::new(BTreeSet::new());
        let resolve = |variable: &dyn Fn(&str) -> Option<OsString>| {
            let recording = |name: &str| {
                read.borrow_mut().insert(name.to_owned());
                variable(name)
            };
            let environment =
                RootEnvironment::new(&recording, Some(home.clone()), Some(current_dir.clone()));
            provider.storage().roots_in(&environment).unwrap()
        };

        let roots = resolve(&|name| {
            listed
                .contains(name)
                .then(|| redirected.join(name).into_os_string())
        });
        assert!(!roots.is_empty());
        assert!(
            roots.iter().all(|root| root.path.starts_with(&redirected)),
            "a root does not follow the listed variables: {roots:?}"
        );
        resolve(&|_| None);

        let read: BTreeSet<String> = read.into_inner();
        assert_eq!(
            read.iter().map(String::as_str).collect::<BTreeSet<_>>(),
            listed,
            "the variables root resolution reads"
        );
    });
}

/// The home directory and every listed variable given with forward slashes
/// name the roots they name with the platform's separator.
#[test]
fn forward_slashes_in_variables_name_roots_with_platform_separator() {
    run_contract(Contract::StorageEnvVars, |fixture| {
        let provider = fixture.provider();
        let listed: BTreeSet<&str> = provider.storage_env_vars().iter().copied().collect();
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let redirected = directory.path().join("redirected");
        let roots_spelled = |spell: &dyn Fn(&Path) -> PathBuf| {
            let variable = |name: &str| {
                listed
                    .contains(name)
                    .then(|| spell(&redirected.join(name)).into_os_string())
            };
            let environment = RootEnvironment::new(&variable, Some(spell(&home)), None);
            provider
                .storage()
                .roots_in(&environment)
                .unwrap()
                .into_iter()
                .map(|root| root.path.into_os_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            roots_spelled(&with_forward_slashes),
            roots_spelled(&Path::to_path_buf),
            "directories named with forward slashes name the roots the platform's spelling names"
        );
    });
}

/// The agent's directory named another way, as a user who sets the agent's
/// variable in two shells names it, keys the sessions the first name cached:
/// the load restores each of them without parsing any, and the cache keeps
/// one copy of each.
#[test]
fn other_spelling_of_root_restores_sessions_first_spelling_cached() {
    run_contract(Contract::RootSpelling, |fixture| {
        let directory = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let ids = fixture.ids();
        fixture.write_session(&home, ids.session);
        fixture.write_session(&home, ids.other);
        let cached = load_under(fixture, &home, cache.path()).len();
        assert_eq!(cached, 2, "the first load lists both sessions");

        for spelling in other_spellings(directory.path(), &home) {
            let rows = load_under(fixture, &spelling, cache.path());

            assert!(
                rows.len() == cached && rows.iter().all(|row| row.cached_session.is_some()),
                "a load through {} restores every session without parsing it",
                spelling.display()
            );
            assert_eq!(
                stored_session_count(cache.path()),
                cached,
                "the cache keeps one copy of each session after a load through {}",
                spelling.display()
            );
        }
    });
}

/// Two storages reaching one directory through two spellings list each
/// session once, under the first. The first load canonicalises the cache
/// directory, each storage's root with the directories beside it, and the
/// directory the sessions recorded; a later load, which restores the cache the
/// first one filled, canonicalises the roots alone. No load canonicalises a
/// session's file or its directory.
#[test]
fn session_reached_through_two_spellings_of_root_lists_once() {
    run_contract(Contract::RootSpelling, |fixture| {
        let directory = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let ids = fixture.ids();
        let first = fixture.write_session(&home, ids.session);
        fixture.write_session(&home, ids.other);

        for (load, spelling) in other_spellings(directory.path(), &home)
            .into_iter()
            .enumerate()
        {
            let canonicaliser = Arc::new(CountingCanonicaliser::default());
            let environment = Environment::new(
                vec![
                    kept_storage_under(fixture, &home),
                    kept_storage_under(fixture, &spelling),
                ],
                cache.path().to_path_buf(),
                ProcessIdentity::default(),
                Arc::new(TestClock::default()),
                Arc::new(SystemLister),
            )
            .with_canonicaliser(canonicaliser.clone());

            let rows = crate::history::load_all_conversations(&environment, false, None).unwrap();

            assert_eq!(
                rows.len(),
                2,
                "each session lists once through {}",
                spelling.display()
            );
            assert!(
                rows.iter().any(|row| row.path == first),
                "the first storage keeps its row through {}",
                spelling.display()
            );
            let first_load = load == 0;
            let first_root = root_with_directories_beside(fixture, &home);
            let second_root = root_with_directories_beside(fixture, &spelling);
            let recorded_directory = rows
                .iter()
                .find_map(|row| row.cwd.clone())
                .filter(|_| first_load && fixture.canonicalises_recorded_directory());
            let expected: Vec<(&Path, &str)> = first_load
                .then_some((cache.path(), "the first load: the cache directory"))
                .into_iter()
                .chain(first_root.iter().map(|path| {
                    (
                        path.as_path(),
                        "the first storage's root and directories beside it",
                    )
                }))
                .chain(recorded_directory.iter().map(|path| {
                    (
                        path.as_path(),
                        "the first load: the directory the sessions recorded",
                    )
                }))
                .chain(second_root.iter().map(|path| {
                    (
                        path.as_path(),
                        "the second storage's root and directories beside it",
                    )
                }))
                .collect();
            assert_canonicalised(&canonicaliser.canonicalised(), &expected);
        }
    });
}

/// The viewer opens a listed row's current copy, its catalogue row and its
/// currency on one connection to the session cache.
#[test]
fn viewer_reads_listed_rows_copy_on_one_connection() {
    run_contract(Contract::ViewerReadConnections, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let environment = fixture_environment(fixture, home.path(), cache.path());
        let rows = rows_loaded_through(&environment);
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let _counting = crate::history::sqlite_cache::connection::test_hooks::on_every_connection(
            environment.cache_base().path(),
            {
                let opened = Arc::clone(&opened);
                move |_| {
                    opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            },
        );

        for row in &rows {
            let address = row
                .cache_address
                .as_ref()
                .expect("a listed row has its address");
            let before = opened.load(std::sync::atomic::Ordering::SeqCst);
            let viewed = crate::history::viewed_copy_interactively(
                &crate::history::InteractiveCache::at(environment.cache_base().clone()),
                address,
                &row.publication,
                None,
            );

            assert!(
                matches!(viewed.into_read(), crate::history::CachedRead::Current(_)),
                "the viewer reads the row's copy"
            );
            assert_eq!(
                opened.load(std::sync::atomic::Ordering::SeqCst) - before,
                1,
                "the viewer's read opens one connection"
            );
        }
        assert!(!rows.is_empty(), "the load lists the session");
    });
}

/// The viewer resolves a passage of one message to the entries the agent
/// commands' numbered read gives that message.
#[test]
fn viewer_passage_entries_match_numbered_read_for_every_message() {
    run_contract(Contract::ViewerPassage, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let environment = fixture_environment(fixture, home.path(), cache.path());
        let interactive = crate::history::InteractiveCache::at(environment.cache_base().clone());
        let rows = rows_loaded_through(&environment);
        assert!(!rows.is_empty(), "the load lists the session");

        for row in &rows {
            let numbers = row
                .cached_session
                .as_ref()
                .expect("a listed row reads its copy")
                .read_copy(|held| held.numbered_entries(None))
                .unwrap()
                .numbers;
            let mut entries_by_message: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
            for (position, number) in numbers.iter().enumerate() {
                if let Some(number) = number {
                    entries_by_message
                        .entry(number.ordinal)
                        .or_default()
                        .push(position);
                }
            }
            assert!(
                !entries_by_message.is_empty(),
                "the every-record session has messages"
            );
            for (ordinal, positions) in entries_by_message {
                let viewed = crate::history::environment::test_support::current_copy(
                    crate::history::viewed_copy_interactively(
                        &interactive,
                        row.cache_address
                            .as_ref()
                            .expect("a listed row has its address"),
                        &row.publication,
                        Some(&[crate::agent::refs::MessageRange::single(ordinal)]),
                    ),
                );
                assert_eq!(
                    viewed.passage_entries, positions,
                    "the passage m{ordinal} resolves to the entries the numbered read gives it"
                );
            }
        }
    });
}

/// The viewer and agent `read` read a listed row's copy at its address:
/// once the load lists the row, neither canonicalises a path. Each agent's
/// fixture writes the session's files below the root itself.
#[test]
fn reads_of_listed_row_dont_canonicalise_a_path() {
    run_contract(Contract::RootSpelling, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let canonicaliser = Arc::new(
            crate::history::provider::walk::test_support::CountingCanonicaliser::default(),
        );
        let environment = fixture_environment(fixture, home.path(), cache.path())
            .with_canonicaliser(canonicaliser.clone());
        let rows = rows_loaded_through(&environment);
        let canonicalised_by_load = canonicaliser.canonicalised().len();

        for row in &rows {
            let address = row
                .cache_address
                .as_ref()
                .expect("a listed row has its address");
            let viewed = crate::history::display_log_entries_interactively(
                &crate::history::InteractiveCache::at(environment.cache_base().clone()),
                address,
                &row.publication,
            );
            assert!(
                matches!(viewed.into_read(), crate::history::CachedRead::Current(_)),
                "the viewer reads the row's copy"
            );
            let read = crate::agent::transcript::AgentTranscript::load_cached_as_is(
                environment.cache_base(),
                address,
                &row.path,
            )
            .unwrap();
            assert!(
                matches!(read, crate::agent::transcript::CachedTranscript::Copy(_)),
                "agent `read` reads the row's copy"
            );
        }
        assert!(!rows.is_empty(), "the load lists the session");
        assert_eq!(
            canonicaliser.canonicalised()[canonicalised_by_load..],
            [] as [PathBuf; 0],
            "the reads don't canonicalise a path"
        );
    });
}

/// `agent read` and the printout of a session by its path, from a cache its
/// own load filled, canonicalise the paths `OpeningCanonicalisations` lists
/// for each route. `agent read` of a current copy doesn't refresh it. Its
/// refresh of an older copy reads below the roots its key discovery
/// canonicalised, and canonicalises again a directory beside the root that
/// key discovery could not canonicalise. Each agent's fixture has one root.
/// Kimi's legacy second root and Codex's archived rollouts have tests of
/// their own in those agents' modules.
#[test]
fn reads_of_session_by_path_canonicalise_roots_and_recorded_and_transcript_directories() {
    use crate::history::environment::test_support::{
        agent_read_of, canonicalised_by_opening, canonicalised_by_opening_older_copy, printout_of,
    };
    run_contract(Contract::RootSpelling, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fixture.write_every_record_session(home.path(), &fixture.every_record_session());
        let environment = fixture_environment(fixture, home.path(), cache.path());
        let rows = rows_loaded_through(&environment);
        let row = rows.first().expect("the load lists the session");
        if !row.path.is_file() {
            // A session an agent keeps in a database is read by its session
            // ID, not its path.
            return;
        }
        let canonical = crate::history::provider::walk::SystemCanonicaliser::shared()
            .canonicalise(&row.path)
            .unwrap();
        let canonical_directory = canonical.parent().unwrap().to_path_buf();
        let spelled_alike = canonical == row.path;
        let storage = kept_storage_under(fixture, home.path());
        let roots = root_with_directories_beside(fixture, home.path());
        let recorded_directory = row
            .cwd
            .clone()
            .filter(|_| fixture.canonicalises_recorded_directory());
        let expected = OpeningCanonicalisations {
            key_discovery: roots
                .iter()
                .map(|path| {
                    (
                        path.as_path(),
                        "key discovery: the root and directories beside it",
                    )
                })
                .chain(recorded_directory.iter().map(|path| {
                    (
                        path.as_path(),
                        "key discovery: the directory the session recorded",
                    )
                }))
                .collect(),
            canonical_directory: (!spelled_alike).then_some((
                canonical_directory.as_path(),
                "the canonical path's directory, compared with each key's file because the \
                 path doesn't match a key's text",
            )),
            canonicalised_again: roots
                .iter()
                .filter(|path| !path.exists())
                .map(|path| {
                    (
                        path.as_path(),
                        "the refresh: a directory beside the root that key discovery could \
                         not canonicalise",
                    )
                })
                .collect(),
            record_placement: roots
                .iter()
                .map(|path| {
                    (
                        path.as_path(),
                        "the record placement: the root and directories beside it",
                    )
                })
                .collect(),
        };

        assert_canonicalised(
            &canonicalised_by_opening(storage, &agent_read_of(&row.path)),
            &expected.agent_read(),
        );
        assert_canonicalised(
            &canonicalised_by_opening_older_copy(storage, &row.path, &agent_read_of(&row.path)),
            &expected.agent_read_of_older_copy(),
        );
        assert_canonicalised(
            &canonicalised_by_opening(storage, &printout_of(row.source, &row.path)),
            &expected.printout(),
        );
        assert_canonicalised(
            &canonicalised_by_opening(storage, &agent_read_of(&canonical)),
            &expected.agent_read_by_canonical_path(),
        );
        assert_canonicalised(
            &canonicalised_by_opening_older_copy(storage, &row.path, &agent_read_of(&canonical)),
            &expected.agent_read_by_canonical_path_of_older_copy(),
        );
        assert_canonicalised(
            &canonicalised_by_opening(storage, &printout_of(row.source, &canonical)),
            &expected.printout(),
        );
    });
}

/// A session cached through one name of the agent's directory and restored
/// through another shows the second name in its transcript's path and in
/// each sub-agent transcript's, as discovery through that name spells them.
#[test]
fn session_restored_through_other_spelling_shows_its_paths_in_that_spelling() {
    run_contract(Contract::RootSpelling, |fixture| {
        let directory = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        fixture.write_every_record_session(&home, &fixture.every_record_session());
        load_under(fixture, &home, cache.path());

        for spelling in other_spellings(directory.path(), &home) {
            let environment = fixture_environment(fixture, &spelling, cache.path());
            let rows = rows_loaded_through(&environment);
            let discovered = fixture.discover_under(&spelling);

            assert!(
                !rows.is_empty() && rows.iter().all(|row| row.cached_session.is_some()),
                "a load through {} restores the session",
                spelling.display()
            );
            for row in &rows {
                let viewed = crate::history::display_log_entries_interactively(
                    &crate::history::InteractiveCache::at(environment.cache_base().clone()),
                    row.cache_address
                        .as_ref()
                        .expect("a listed row has its address"),
                    &row.publication,
                );
                assert!(
                    matches!(viewed.into_read(), crate::history::CachedRead::Current(_)),
                    "the viewer reads the copy of the row restored through {}",
                    spelling.display()
                );
            }
            assert_eq!(
                spelled_transcripts(rows.into_iter().map(|row| (row.path, row.subagents))),
                spelled_transcripts(
                    discovered
                        .into_iter()
                        .map(|stub| (stub.locator, stub.subagents))
                ),
                "the restored paths are spelled as discovery through {} spells them",
                spelling.display()
            );
        }
    });
}

/// Each session's transcript then its sub-agent transcripts, as the text
/// each path is spelled with, sorted by session. `PathBuf` equality would
/// ignore a separator's spelling on Windows.
fn spelled_transcripts(
    sessions: impl IntoIterator<Item = (PathBuf, Vec<PathBuf>)>,
) -> Vec<Vec<OsString>> {
    let mut spelled: Vec<Vec<OsString>> = sessions
        .into_iter()
        .map(|(transcript, subagents)| {
            std::iter::once(transcript)
                .chain(subagents)
                .map(PathBuf::into_os_string)
                .collect()
        })
        .collect();
    spelled.sort();
    spelled
}

/// Rows restored through another name of the agent's directory keep their
/// places in the list: a list refresh finds each by its path and doesn't
/// report a change. While discovery cannot list the directory of one of them, the
/// load and the list refresh keep its row.
#[test]
fn rows_restored_through_other_spelling_are_found_by_their_paths() {
    run_contract(Contract::RootSpelling, |fixture| {
        let directory = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let ids = fixture.ids();
        let hidden = fixture.write_session(&home, ids.session);
        fixture.write_session_in_another_directory(&home, ids.other);
        load_under(fixture, &home, cache.path());

        for spelling in other_spellings(directory.path(), &home) {
            let lister = Arc::new(ScriptedLister::default());
            let environment =
                fixture_environment_listed_by(fixture, &spelling, cache.path(), lister.clone());
            let mut app = crate::tui::claude_home::app_reading(
                rows_loaded_through(&environment),
                environment.clone(),
            );

            crate::tui::claude_home::serve_list_refresh(&mut app, Default::default());
            assert_eq!(
                app.status_message(),
                None,
                "a list refresh through {} finds both restored rows by their paths",
                spelling.display()
            );

            let refused =
                fixture.listed_directory_of(&spelling.join(hidden.strip_prefix(&home).unwrap()));
            if let Some(refused) = &refused {
                lister.refuse(refused);
            }
            assert_eq!(
                rows_loaded_through(&environment).len(),
                2,
                "a load through {} keeps the row under the directory it cannot list",
                spelling.display()
            );
            crate::tui::claude_home::serve_list_refresh(&mut app, Default::default());
            assert_eq!(
                app.conversations().len(),
                2,
                "a list refresh through {} keeps the row under the directory it cannot list",
                spelling.display()
            );
            // Dropped first: the app marks this thread as the TUI's drawing
            // thread, and agent commands refuse to run on that thread.
            drop(app);
            let agent = |arguments: &[&str]| {
                crate::agent::service::execute(
                    crate::agent::test_support::agent_command(arguments),
                    environment.clone(),
                )
            };
            let sessions = agent(&["sessions", "--all"]).unwrap_or_else(crate::error_report);
            let references: BTreeSet<&str> = sessions
                .split_whitespace()
                .filter_map(|atom| atom.strip_prefix("ref="))
                .collect();
            assert_eq!(
                references.len(),
                2,
                "agent sessions through {} lists the session under the directory it cannot \
                 list:\n{sessions}",
                spelling.display()
            );
            for reference in references {
                let outline = agent(&["outline", reference]);
                assert!(
                    outline.is_ok(),
                    "agent outline through {} resolves {reference}, the reference agent \
                     sessions printed: {outline:?}",
                    spelling.display()
                );
            }
        }
    });
}

/// The agent's directory named with forward slashes: a load parsing its
/// sessions and a load restoring them show every transcript path with the
/// platform's separator, and the cache doesn't store a path spelled
/// otherwise.
#[test]
fn directory_named_with_forward_slashes_stores_and_shows_platform_separators() {
    run_contract(Contract::RootSpelling, |fixture| {
        let directory = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        fixture.write_every_record_session(&home, &fixture.every_record_session());
        let spelling = with_forward_slashes(&home);

        let parsed = load_under(fixture, &spelling, cache.path());
        let restored = load_under(fixture, &spelling, cache.path());

        assert!(
            !restored.is_empty() && restored.iter().all(|row| row.cached_session.is_some()),
            "the second load restores the session"
        );
        let shown: Vec<&Path> = parsed
            .iter()
            .chain(&restored)
            .flat_map(|row| std::iter::once(&row.path).chain(&row.subagents))
            .map(PathBuf::as_path)
            .collect();
        assert!(
            shown.iter().all(|path| is_platform_spelled(path)),
            "every shown path has the platform's separator: {shown:?}"
        );
        let stored = stored_paths(cache.path());
        assert!(
            !stored.is_empty()
                && stored
                    .iter()
                    .all(|path| is_platform_spelled(Path::new(path))),
            "every stored path has the platform's separator: {stored:?}"
        );
    });
}

/// `path` with forward slashes on Windows, where it reads as with
/// backslashes; `path` itself elsewhere.
fn with_forward_slashes(path: &Path) -> PathBuf {
    #[cfg(windows)]
    return PathBuf::from(path.to_string_lossy().replace('\\', "/"));
    #[cfg(not(windows))]
    path.to_path_buf()
}

/// False for a path with a forward slash on Windows.
fn is_platform_spelled(path: &Path) -> bool {
    !cfg!(windows) || !path.to_string_lossy().contains('/')
}

/// Every path the session cache under `cache_base` stores for a session's
/// files and the transcripts its entries came from.
fn stored_paths(cache_base: &Path) -> Vec<String> {
    let database = cache_base.join(crate::history::sqlite_cache::DATABASE_FILE_NAME);
    let connection = rusqlite::Connection::open(database).unwrap();
    let mut statement = connection
        .prepare("SELECT path FROM session_files UNION ALL SELECT path FROM transcripts")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Other names of `home`, a directory in `directory`, that the file system
/// canonicalises to it: through `..`, with forward slashes on Windows, in upper
/// case where file names ignore case, and through a symbolic link on Unix.
fn other_spellings(directory: &Path, home: &Path) -> Vec<PathBuf> {
    let elsewhere = directory.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let mut spellings = vec![elsewhere.join("..").join(home.file_name().unwrap())];
    #[cfg(windows)]
    spellings.push(with_forward_slashes(home));
    #[cfg(any(windows, target_os = "macos"))]
    spellings.push(home.with_file_name(home.file_name().unwrap().to_string_lossy().to_uppercase()));
    #[cfg(unix)]
    {
        let link = directory.join("link");
        std::os::unix::fs::symlink(home, &link).unwrap();
        spellings.push(link);
    }
    spellings
}

/// Every session row the session cache under `cache_base` holds, whatever
/// its root.
fn stored_session_count(cache_base: &Path) -> usize {
    let database = cache_base.join(crate::history::sqlite_cache::DATABASE_FILE_NAME);
    rusqlite::Connection::open(database)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap() as usize
}

/// A directory discovery cannot list doesn't hide any session: the other
/// directories still list, discovery reports the directory, and the cached
/// sessions under it stay listed from the session cache, by the list and by
/// agent `sessions`. Agent `sessions` reports the directory in one `io`
/// warning.
#[test]
fn unreadable_directory_keeps_its_cached_sessions_listed() {
    run_contract(Contract::UnreadableDirectory, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let hidden = fixture.write_session(home.path(), fixture.ids().session);
        let other = fixture.write_session_in_another_directory(home.path(), fixture.ids().other);
        let lister = Arc::new(ScriptedLister::default());
        let environment =
            fixture_environment_listed_by(fixture, home.path(), cache.path(), lister.clone());
        let root = fixture.root_under(home.path());
        let listed_before = listed_paths(&environment);
        assert_eq!(listed_before, sorted(vec![hidden.clone(), other.clone()]));
        let cached_before = cached_keys(&environment, &root);
        assert_eq!(
            cached_before.len(),
            2,
            "the first load cached both sessions"
        );
        let refused = fixture.listed_directory_of(&hidden);
        if let Some(refused) = &refused {
            lister.refuse(refused);
        }

        let listed = listed_paths(&environment);
        let found = environment.storages()[0]
            .discover(&root, lister.as_ref())
            .unwrap();

        assert_eq!(
            listed, listed_before,
            "the sessions under the unreadable directory stay listed"
        );
        assert_eq!(
            found
                .unreadable_directories
                .into_iter()
                .map(|directory| directory.path)
                .collect::<Vec<_>>(),
            Vec::from_iter(refused.clone()),
            "discovery reports the directory it could not list"
        );
        assert_eq!(
            cached_keys(&environment, &root),
            cached_before,
            "the cache keeps the rows of the sessions under the directory"
        );

        let output = crate::agent::service::execute(
            crate::agent::test_support::agent_command(&["sessions", "--all"]),
            fixture_environment_listed_by(fixture, home.path(), cache.path(), lister),
        )
        .unwrap_or_else(crate::error_report);
        let directory_warnings = output
            .lines()
            .filter(|line| {
                line.starts_with("protocol agent-warning kind=io ")
                    && line.contains(&crate::agent::protocol::escape_atom(" sessions in "))
                    && refused.as_ref().is_some_and(|refused| {
                        line.contains(&crate::agent::protocol::escape_atom(
                            &refused.file_name().unwrap().to_string_lossy(),
                        ))
                    })
            })
            .count();
        assert_eq!(
            directory_warnings,
            usize::from(refused.is_some()),
            "agent sessions reports each unreadable directory of sessions in one io warning:\n{output}"
        );
        assert!(
            output
                .lines()
                .any(|line| line.starts_with("sessions matched=2 ")),
            "agent sessions lists the cached sessions under the unreadable directory:\n{output}"
        );
    });
}

/// A sub-agent directory that discovery cannot list is reported once, by
/// discovery for `--debug` and in one `io` warning of agent `sessions`. Its
/// session lists without those sub-agents until a load lists the directory
/// again. A session without a sub-agent directory isn't reported.
#[test]
fn unreadable_subagent_directory_is_reported_and_its_session_lists_without_its_subagents() {
    run_contract(Contract::UnreadableSubagentDirectory, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let family = SessionFamily::write(fixture, home.path());
        // An agent without such a directory: see `ProviderFixture::subagent_directory_of`.
        let Some(directory) = fixture.subagent_directory_of(&family.session) else {
            return;
        };
        let lister = Arc::new(ScriptedLister::default());
        let environment =
            fixture_environment_listed_by(fixture, home.path(), cache.path(), lister.clone());
        assert_eq!(
            subagents_listed_for(&rows_loaded_through(&environment), &family.session),
            Some(sorted(family.subagents.clone())),
            "the first load lists the session with its sub-agents"
        );
        assert_eq!(
            unreadable_directories(fixture, home.path(), lister.as_ref()),
            Vec::new(),
            "discovery doesn't report the other session's missing sub-agent directory"
        );
        lister.refuse(&directory);

        let rows = rows_loaded_through(&environment);
        let sessions = crate::agent::service::execute(
            crate::agent::test_support::agent_command(&["sessions", "--all"]),
            fixture_environment_listed_by(fixture, home.path(), cache.path(), lister.clone()),
        )
        .unwrap_or_else(crate::error_report);

        assert_eq!(
            subagents_listed_for(&rows, &family.session),
            Some(Vec::new()),
            "the load lists the session without its sub-agents"
        );
        assert_eq!(
            unreadable_directories(fixture, home.path(), lister.as_ref()),
            vec![(directory.clone(), ListedFor::SubagentTranscripts)],
            "discovery reports the directory once, as a sub-agent directory"
        );
        let directory_warnings: Vec<&str> = sessions
            .lines()
            .filter(|line| {
                line.starts_with("protocol agent-warning kind=io ")
                    && line.contains(&crate::agent::protocol::escape_atom(
                        &directory.to_string_lossy(),
                    ))
            })
            .collect();
        assert_eq!(
            directory_warnings.len(),
            1,
            "agent sessions reports the directory in one io warning:\n{sessions}"
        );
        assert!(
            directory_warnings[0].contains(&crate::agent::protocol::escape_atom(
                "sub-agent transcripts in"
            )),
            "the warning shows \"sub-agent transcripts\": {}",
            directory_warnings[0]
        );

        let environment_listing_again = fixture_environment_listed_by(
            fixture,
            home.path(),
            cache.path(),
            Arc::new(ScriptedLister::default()),
        );
        assert_eq!(
            subagents_listed_for(
                &rows_loaded_through(&environment_listing_again),
                &family.session
            ),
            Some(sorted(family.subagents.clone())),
            "the next load that lists the directory lists the sub-agents"
        );
    });
}

/// The sub-agents of the session at `session` in `rows`, sorted; `None`
/// when `rows` doesn't list the session.
fn subagents_listed_for(rows: &[Conversation], session: &Path) -> Option<Vec<PathBuf>> {
    rows.iter()
        .find(|row| row.path == session)
        .map(|row| sorted(row.subagents.clone()))
}

/// Each directory that `fixture`'s discovery under `home` could not list
/// through `lister`, with the transcripts it was listed for.
fn unreadable_directories(
    fixture: &dyn ProviderFixture,
    home: &Path,
    lister: &dyn DirectoryLister,
) -> Vec<(PathBuf, ListedFor)> {
    fixture
        .discover_listed_by(home, lister)
        .unwrap()
        .unreadable_directories
        .into_iter()
        .map(|directory| (directory.path, directory.listed_for))
        .collect()
}

/// The path of every session a load through `environment`'s one storage
/// lists, sorted.
fn listed_paths(environment: &Environment) -> Vec<PathBuf> {
    sorted(
        rows_loaded_through(environment)
            .into_iter()
            .map(|row| row.path)
            .collect(),
    )
}

/// The cache keys `environment`'s session cache stores for its one
/// storage's `root`, sorted.
fn cached_keys(environment: &Environment, root: &SessionRoot) -> Vec<String> {
    let storage = environment.storages()[0];
    let mut keys = SqliteCache::open_waiting(environment.cache_base())
        .unwrap()
        .unwrap()
        .stored_keys(storage.cache(), root)
        .unwrap();
    keys.sort();
    keys
}

/// A delete aimed at another agent's transcript, named as this agent names
/// its own, removes nothing.
#[test]
fn file_provider_does_not_own_survives_its_delete() {
    run_contract(Contract::ForeignFileDelete, |fixture| {
        let directory = tempfile::tempdir().unwrap();
        let foreign = fixture.foreign_transcript(directory.path());

        assert!(fixture.delete_under(directory.path(), &foreign).is_err());
        assert!(foreign.exists());
    });
}

/// Each transcript of the every-record session, read whole up to each of its
/// splits ([`RewritableSession::split_transcript`]) and resumed through the
/// provider's reader once whole, derives what one whole read derives. The own
/// transcript reads whole as a session's does, a sub-agent's through the
/// reader, as a resumed read reads a changed sub-agent's. Each transcript
/// resumes at a split at least once. A split changes an earlier entry only in
/// a session whose fixture declares
/// [`ProviderFixture::every_record_session_changes_earlier_entry`].
#[test]
fn resumed_read_at_every_split_of_every_record_session_equals_whole_read() {
    run_contract(Contract::ResumedReadSplits, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let session = fixture.every_record_session();
        fixture.write_every_record_session(home.path(), &session);
        let [stub] = <[_; 1]>::try_from(fixture.discover_under(home.path()))
            .unwrap_or_else(|stubs| panic!("one session in the home: {stubs:?}"));
        let rewritable = fixture.rewritable_session(&stub);
        let reader = fixture.storage().transcript_reader();
        let format = fixture.provider().format();
        let own_read_whole = |path: &Path| {
            format
                .parse_transcript(crate::history::FOR_FIXTURES, path)
                .unwrap()
                .map(WholeTranscript::from)
        };
        let subagent_read_whole = |path: &Path| {
            reader
                .read_whole(crate::history::FOR_FIXTURES, path)
                .unwrap()
                .map(WholeTranscript::from)
        };

        let mut transcripts = vec![(
            assert_resumes_at_every_split(
                &*rewritable.split_transcript(&None),
                reader,
                &own_read_whole,
            ),
            &stub.locator,
        )];
        for subagent in &stub.subagents {
            transcripts.push((
                assert_resumes_at_every_split(
                    &*rewritable.split_transcript(&Some(Arc::from(subagent.as_path()))),
                    reader,
                    &subagent_read_whole,
                ),
                subagent,
            ));
        }

        let changes_earlier_entry = fixture.every_record_session_changes_earlier_entry();
        let mut splits_changing_earlier_entry = 0;
        for (outcomes, path) in transcripts {
            assert!(
                outcomes.windows > 0,
                "{} resumes at a split: {outcomes:?}",
                path.display()
            );
            assert!(
                changes_earlier_entry || outcomes.changes_earlier_entry == 0,
                "{} doesn't change an earlier entry at any split: {outcomes:?}",
                path.display()
            );
            splits_changing_earlier_entry += outcomes.changes_earlier_entry;
        }
        assert!(
            !changes_earlier_entry || splits_changing_earlier_entry > 0,
            "a later record of the every-record session changes an earlier entry"
        );
    });
}

/// A stored read whose stable cursor or reader state doesn't decode, such as
/// one another version of the reader wrote, reads each transcript of the
/// every-record session whole.
#[test]
fn stored_read_that_doesnt_decode_reads_whole() {
    run_contract(Contract::UndecodableStoredRead, |fixture| {
        let home = tempfile::tempdir().unwrap();
        let session = fixture.every_record_session();
        fixture.write_every_record_session(home.path(), &session);
        let [stub] = <[_; 1]>::try_from(fixture.discover_under(home.path()))
            .unwrap_or_else(|stubs| panic!("one session in the home: {stubs:?}"));
        let reader = fixture.storage().transcript_reader();
        for transcript in std::iter::once(&stub.locator).chain(&stub.subagents) {
            let read = reader
                .read_whole(crate::history::FOR_FIXTURES, transcript)
                .unwrap()
                .expect("the transcript reads whole")
                .transcript_read;
            let unreadable = [
                (
                    "stable cursor",
                    TranscriptRead {
                        stable_cursor: b"not a cursor".to_vec(),
                        ..read.clone()
                    },
                ),
                (
                    "reader state",
                    TranscriptRead {
                        parser_state: b"not a state".to_vec(),
                        ..read.clone()
                    },
                ),
            ];

            for (part, stored) in unreadable {
                let resumption = reader
                    .read_from(crate::history::FOR_FIXTURES, transcript, &stored)
                    .unwrap();
                assert!(
                    matches!(resumption, Resumption::FullRead),
                    "{}: a stored read whose {part} doesn't decode reads whole: {resumption:?}",
                    transcript.display()
                );
            }
        }
    });
}
