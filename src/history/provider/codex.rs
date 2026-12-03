//! Codex sessions, stored as dated rollout files under `~/.codex/sessions/`
//! and listed in `~/.codex/state_5.sqlite`.

use super::sqlite::{self, SchemaPin};
use super::subagents::SubagentForest;
use super::walk::{DirectoryLister, DiscoveryLister, SessionFiles, SystemLister, Transcripts};
use super::{
    Capability, Deleted, DiscoveredSessions, IgnoredSessions, ReadError, RefNamespaces,
    RenamedTitle, ResolvedSession, RootEnvironment, SessionCache, SessionDeleter, SessionForker,
    SessionIdResolver, SessionLaunch, SessionProvider, SessionRenamer, SessionResumer, SessionRoot,
    SessionStorage, SessionStub, SessionTitle, SessionsDirLookup, SourceLabels, Stored,
    SubagentFinder, ThreadLinker, TranscriptReader, resolved_session_paths, walk,
};
use crate::cli::DebugLevel;
use crate::clock::Clock;
use crate::error::{AppError, Result, SessionDatabaseFailure};
use crate::history::format::codex::{ForksContinuing, RolloutFileName, ThreadKind};
use crate::history::format::dropped::DroppedRecords;
use crate::history::format::{self, SessionFormat, codex};
use crate::history::{ParsePermit, Source, parser};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

pub struct CodexProvider;

/// Moves Codex's whole home, `~/.codex` by default.
const HOME_VARIABLE: &str = "CODEX_HOME";

impl SessionProvider for CodexProvider {
    fn source(&self) -> Source {
        Source::Codex
    }

    fn labels(&self) -> SourceLabels {
        SourceLabels {
            name: "codex",
            list: "CDX",
            display: "Codex",
        }
    }

    fn ref_namespaces(&self) -> RefNamespaces {
        RefNamespaces {
            conversation: "agent-codex-v1",
            project: "agent-codex-project-v1",
        }
    }

    fn storage(&self) -> &dyn SessionStorage {
        &CodexStorage
    }

    fn storage_env_vars(&self) -> &'static [&'static str] {
        &[HOME_VARIABLE]
    }

    fn format(&self) -> &dyn SessionFormat {
        &codex::CODEX_ROLLOUT
    }

    fn resume(&self) -> Capability<&dyn SessionResumer> {
        Capability::Capable(&CodexLauncher)
    }

    fn fork(&self) -> Capability<&dyn SessionForker> {
        Capability::Capable(&CodexLauncher)
    }

    fn rename(&self) -> Capability<&dyn SessionRenamer> {
        Capability::Capable(self)
    }

    fn delete(&self) -> Capability<&dyn SessionDeleter> {
        Capability::Capable(self)
    }

    fn subagents(&self) -> Capability<&dyn SubagentFinder> {
        Capability::Capable(self)
    }

    fn subagent_by_id(&self) -> Capability {
        Capability::Capable(())
    }

    fn session_id_lookup(&self) -> Capability<&dyn SessionIdResolver> {
        Capability::Capable(self)
    }

    fn find_sessions_by_id(
        &self,
        environment: &RootEnvironment,
        session_id: &str,
    ) -> Result<Vec<PathBuf>> {
        resolved_session_paths(self, &CodexStorage, environment, session_id)
    }

    fn workspace_sessions_dir(&self) -> Capability<SessionsDirLookup> {
        Capability::NotCapable(None)
    }

    /// Codex exports the thread id its rollout is named by.
    fn current_session_variable(&self) -> Capability<&'static str> {
        Capability::Capable("CODEX_THREAD_ID")
    }
}

impl SessionRenamer for CodexProvider {
    /// A Codex title lives in the session index, not the transcript, so a
    /// rename appends an index record and leaves the rollout untouched.
    fn rename_session(
        &self,
        permit: ParsePermit<'_>,
        path: &Path,
        title: &str,
        renamed_at: DateTime<Utc>,
    ) -> Result<RenamedTitle> {
        format::require_owned_transcript(permit, Source::Codex, path)?;
        let name = codex::thread_name(title);
        append_index_record(
            path,
            &thread_id_of(path)?,
            name.as_deref().unwrap_or_default(),
            renamed_at,
        )?;
        Ok(RenamedTitle::OutsideTranscript(
            name.map(SessionTitle::Custom),
        ))
    }
}

impl SessionDeleter for CodexProvider {
    /// Remove every rollout of the thread and of the threads beneath it, the
    /// reviews Codex ran on it included, from the sessions tree and the
    /// archived tree beside it, then their index records, as Codex's own
    /// delete does. A rollout left in the sessions tree would list as the
    /// thread, or as a session of its own, on the next load. Walk the
    /// sessions tree even when the database is present: the database names
    /// one rollout per thread, the newest.
    ///
    /// Remove nothing while a fork continues one of those rollouts: Codex
    /// reads the fork's earlier turns from them.
    fn delete_session(&self, permit: ParsePermit<'_>, path: &Path) -> Result<Deleted> {
        format::require_owned_transcript(permit, Source::Codex, path)?;
        let Some(thread_id) =
            RolloutFileName::parse_path(path).map(|name| name.thread_id.to_owned())
        else {
            // A stray copy outside Codex's naming: the named thread and its
            // title are not what the user pointed at.
            std::fs::remove_file(path)?;
            return Ok(Deleted::just_the_session());
        };
        let Some(sessions_root) = codex::sessions_tree_of(path) else {
            // Outside a sessions tree there is nowhere to look for the
            // thread's other rollouts or its sub-agent threads.
            std::fs::remove_file(path)?;
            return Ok(Deleted::just_the_session());
        };
        let transcripts =
            walk::transcripts_at_depth(&SystemLister, sessions_root, codex::SESSIONS_TREE_DEPTH)?;
        let archived =
            codex::archived_rollouts_beside(sessions_root).map_err(refusal_if_transient)?;
        let subagents = CodexThreadIndex::under_tree(
            sessions_root,
            Some(&transcripts),
            sqlite::DEFAULT_BUSY_TIMEOUT,
            &SystemLister,
        )?
        .threads_beneath(&thread_id);
        let mut doomed = subagents
            .iter()
            .cloned()
            .chain([thread_id.clone()])
            .collect::<HashSet<_>>();
        let archived_subagents =
            codex::archived_threads_beneath(&doomed, &archived).map_err(refusal_if_transient)?;
        doomed.extend(archived_subagents.iter().cloned());
        let doomed_rollouts = rollouts_of(&doomed, transcripts.plain.iter().chain(&archived));
        refuse_while_forks_continue(path, &doomed, &doomed_rollouts)?;
        let mut session_files = remove_rollouts(&doomed_rollouts, &thread_id)?;
        if path.exists() {
            // The target sat outside the dated tree the walk covers.
            std::fs::remove_file(path)?;
            session_files += 1;
        }
        prune_index_records(path, &doomed)?;
        Ok(Deleted {
            stored: Stored::SessionFiles(session_files),
            subagent_sessions: subagents.len() + archived_subagents.len(),
        })
    }
}

impl SubagentFinder for CodexProvider {
    /// The sub-agent rollouts of the thread named in `locator`'s file name,
    /// from the index of the sessions tree holding `locator`. A rollout
    /// outside a sessions tree, or not named the Codex way, has none.
    fn subagent_transcripts(&self, locator: &Path) -> Result<Vec<PathBuf>> {
        let (Some(name), Some(sessions_tree)) = (
            RolloutFileName::parse_path(locator),
            codex::sessions_tree_of(locator),
        ) else {
            return Ok(Vec::new());
        };
        Ok(CodexThreadIndex::under_tree(
            sessions_tree,
            None,
            sqlite::DEFAULT_BUSY_TIMEOUT,
            &SystemLister,
        )?
        .subagent_rollouts(name.thread_id))
    }
}

impl SessionIdResolver for CodexProvider {
    /// Only a UUID is searched for: an ordinary query must not walk the tree.
    fn is_session_id_shape(&self, query: &str) -> bool {
        crate::search::is_uuid(query)
    }

    /// A rollout's name carries the thread it records. An undo leaves older
    /// rollouts of that thread behind, and the newest is the one listed.
    fn resolve_session_id_in(
        &self,
        root: &SessionRoot,
        session_id: &str,
    ) -> Result<Option<ResolvedSession>> {
        let index = CodexThreadIndex::under(root, &SystemLister)?;
        Ok(index.stub_of(root, session_id).map(|stub| ResolvedSession {
            root: root.clone(),
            stub,
        }))
    }
}

/// Every thread under a sessions root: which threads are sessions, which are
/// sub-agents of which, and which Codex ran for itself. Read from Codex's
/// state database when it is present, else from the header of each thread's
/// newest rollout; both classify by the same `source` JSON, so they answer
/// alike.
pub(crate) struct CodexThreadIndex {
    /// The rollout of every thread, skipped ones included.
    rollout_of: HashMap<String, PathBuf>,
    /// Every thread and its parent, skipped ones included. A skipped
    /// `threads` row records no parent; [`Self::threads_beneath`] reads it.
    parent_of: Vec<(String, Option<String>)>,
    /// The threads Codex ran for itself.
    skipped: BTreeSet<String>,
    /// The threads that list, with skipped threads and everything beneath
    /// them removed: what discovery and session-id lookup answer from.
    listed: SubagentForest<String>,
    /// Rollouts Codex compressed to `.jsonl.zst`: counted for the user,
    /// never read.
    compressed_count: usize,
}

/// One thread as a `threads` row or a rollout header records it.
struct IndexedThread {
    thread_id: String,
    rollout: PathBuf,
    kind: ThreadKind,
}

impl CodexThreadIndex {
    /// Reads the database when its file exists and fails when it cannot be
    /// used; reads the rollout headers only when the file is absent, so the
    /// list cannot differ between launches. The tree is listed through
    /// `lister`.
    pub(crate) fn under(root: &SessionRoot, lister: &dyn DirectoryLister) -> Result<Self> {
        Self::under_tree(&root.path, None, sqlite::DEFAULT_BUSY_TIMEOUT, lister)
    }

    /// [`Self::under`] for the tree at `sessions_tree`, waiting
    /// `busy_timeout` for a lock on the database. `walked` is the tree's
    /// transcripts when the caller has already walked it, so a read of the
    /// headers does not walk it a second time.
    fn under_tree(
        sessions_tree: &Path,
        walked: Option<&Transcripts>,
        busy_timeout: Duration,
        lister: &dyn DirectoryLister,
    ) -> Result<Self> {
        let database =
            state_database_beside_sessions_tree(sessions_tree).filter(|database| database.exists());
        if let Some(database) = database {
            return Self::from_state_database(&database, sessions_tree, busy_timeout);
        }
        Ok(match walked {
            Some(transcripts) => Self::from_rollout_headers(transcripts),
            None => Self::from_rollout_headers(&walk::transcripts_at_depth(
                lister,
                sessions_tree,
                codex::SESSIONS_TREE_DEPTH,
            )?),
        })
    }

    /// One first-line read per rollout. Only well-named rollouts are
    /// threads, and an undo leaves several files per thread; the newest is
    /// the one Codex itself resumes, so it is the only one read. A rollout
    /// whose header cannot be read still indexes as a session with no
    /// parent, so the load records whatever it holds against its fingerprint
    /// rather than reading it again on every run.
    fn from_rollout_headers(transcripts: &Transcripts) -> Self {
        let threads = codex::newest_rollouts_per_thread(&transcripts.plain)
            .into_iter()
            .filter_map(|rollout| {
                let thread_id = RolloutFileName::parse_path(&rollout)?.thread_id.to_owned();
                let kind = codex::thread_kind_of(&rollout).unwrap_or(ThreadKind::Session);
                Some(IndexedThread {
                    thread_id,
                    rollout,
                    kind,
                })
            })
            .collect();
        Self::from_threads(threads, transcripts.compressed_count)
    }

    /// Two queries of Codex's own record, opening no rollout. An edge in
    /// `thread_spawn_edges` decides over `source`: one corpus row reads
    /// `unknown` with an edge. A skipped row's parent is in no column, so
    /// delete reads it from the header. A database none of whose rows names
    /// a rollout under `sessions_tree`, plain or compressed, describes
    /// another tree, so it is unusable.
    fn from_state_database(
        database: &Path,
        sessions_tree: &Path,
        busy_timeout: Duration,
    ) -> Result<Self> {
        let connection = sqlite::open_session_list(database, busy_timeout)?;
        let cannot_be_read = |error: rusqlite::Error| {
            sqlite::unusable_database(database, SessionDatabaseFailure::CannotBeRead, &error)
        };
        let parent_of_subagent = parent_of_subagent(&connection).map_err(cannot_be_read)?;
        let rows = thread_rows(&connection).map_err(cannot_be_read)?;
        let row_count = rows.len();
        let mut threads = Vec::new();
        let mut compressed_count = 0;
        for row in rows {
            let Some(rollout) = rerooted_rollout(sessions_tree, &row.rollout_path) else {
                continue;
            };
            if rollout.is_file() {
                let kind = thread_kind_of_row(&row, &parent_of_subagent);
                threads.push(IndexedThread {
                    thread_id: row.id,
                    rollout,
                    kind,
                });
            } else if rollout.with_extension("jsonl.zst").is_file() {
                compressed_count += 1;
            }
        }
        if row_count > 0 && threads.is_empty() && compressed_count == 0 {
            return Err(AppError::SessionListUnreadable {
                reason: SessionDatabaseFailure::NamesNoSessionFile,
                detail: format!(
                    "{}: no threads row names a rollout under {}",
                    database.display(),
                    sessions_tree.display()
                ),
            });
        }
        Ok(Self::from_threads(threads, compressed_count))
    }

    fn from_threads(threads: Vec<IndexedThread>, compressed_count: usize) -> Self {
        let mut rollout_of = HashMap::new();
        let mut parent_of = Vec::new();
        let mut skipped = BTreeSet::new();
        for thread in threads {
            if thread.kind.is_skipped() {
                skipped.insert(thread.thread_id.clone());
            }
            let parent = thread.kind.parent_thread_id().map(str::to_owned);
            parent_of.push((thread.thread_id.clone(), parent));
            rollout_of.insert(thread.thread_id, thread.rollout);
        }
        let listed =
            SubagentForest::new(parent_of.iter().cloned()).without(skipped.iter().cloned());
        Self {
            rollout_of,
            parent_of,
            skipped,
            listed,
            compressed_count,
        }
    }

    /// The sessions under `root` as discovery reports them.
    fn discovered(&self, root: &SessionRoot) -> DiscoveredSessions {
        let sessions = self
            .listed
            .sessions()
            .into_iter()
            .map(|(thread_id, subagents)| self.session_files(&thread_id, &subagents))
            .collect();
        DiscoveredSessions {
            stubs: walk::session_stubs(root, sessions),
            ignored: vec![IgnoredSessions {
                count: self.compressed_count,
                reason: COMPRESSED_SESSIONS_UNSUPPORTED,
            }],
            skipped: self.parent_of.len() - self.listed.len(),
            unreadable_directories: Vec::new(),
        }
    }

    /// The stub `thread_id` would list under, or `None` for a thread the
    /// index does not list. A sub-agent thread answers with a stub of its
    /// own carrying the threads beneath it. Codex writes the id in lowercase,
    /// so the index is probed with the lowercased form.
    fn stub_of(&self, root: &SessionRoot, thread_id: &str) -> Option<SessionStub> {
        let thread_id = crate::search::session_id_for_lookup(thread_id).into_owned();
        if !self.listed.contains(&thread_id) {
            return None;
        }
        let subagents = self.listed.subagents_of(&thread_id);
        let files = self.session_files(&thread_id, &subagents);
        walk::session_stubs(root, vec![files]).into_iter().next()
    }

    /// Every thread beneath `thread_id`, nested ones and the threads Codex
    /// ran for itself included: what a delete removes with it. A skipped
    /// `threads` row records no parent, so the rollout header of each
    /// skipped thread indexed without one is read here, by delete alone.
    fn threads_beneath(&self, thread_id: &str) -> Vec<String> {
        let every_thread = SubagentForest::new(self.parent_of.iter().map(|(id, parent)| {
            let parent = match parent {
                None if self.skipped.contains(id) => codex::thread_kind_of(&self.rollout_of[id])
                    .and_then(|header| header.parent_thread_id().map(str::to_owned)),
                parent => parent.clone(),
            };
            (id.clone(), parent)
        }));
        every_thread.subagents_of(&thread_id.to_owned())
    }

    /// The rollouts of the threads listed beneath `thread_id`: the sub-agent
    /// transcripts discovery names on its stub. A thread the index does not
    /// list has none.
    fn subagent_rollouts(&self, thread_id: &str) -> Vec<PathBuf> {
        self.rollouts(&self.listed.subagents_of(&thread_id.to_owned()))
    }

    /// `thread_id` and `subagents` come from one of the forests, and every
    /// thread indexed there was indexed with its rollout.
    fn session_files(&self, thread_id: &str, subagents: &[String]) -> SessionFiles {
        SessionFiles {
            transcript: self.rollout_of[thread_id].clone(),
            subagents: self.rollouts(subagents),
        }
    }

    /// The rollout of each of `thread_ids`; each must be indexed.
    fn rollouts(&self, thread_ids: &[String]) -> Vec<PathBuf> {
        thread_ids
            .iter()
            .map(|id| self.rollout_of[id.as_str()].clone())
            .collect()
    }
}

struct CodexStorage;

impl SessionStorage for CodexStorage {
    fn source(&self) -> Source {
        Source::Codex
    }

    fn cache(&self) -> SessionCache {
        SessionCache {
            directory: "codex",
            schema_version: 37,
        }
    }

    fn roots_in(&self, environment: &RootEnvironment) -> Result<Vec<SessionRoot>> {
        Ok(vec![sessions_root_from(
            environment.var(HOME_VARIABLE).as_deref(),
            environment.home().ok_or_else(AppError::home_not_found)?,
        )])
    }

    /// A session is a thread that runs under no other, or under one with no
    /// rollout; the threads beneath it are its sub-agent transcripts, as
    /// [`CodexThreadIndex`] reads them. Rollouts Codex compressed are
    /// counted, not listed: nothing here decodes them, and with compression
    /// on every rollout older than a week is one, so a history that stops a
    /// week back would otherwise look complete.
    fn discover(
        &self,
        root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        let discovery = DiscoveryLister::beneath(lister, &root.path);
        let index = CodexThreadIndex::under(root, &discovery)?;
        Ok(DiscoveredSessions {
            unreadable_directories: discovery.into_unreadable_directories(),
            ..index.discovered(root)
        })
    }

    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>> {
        let Some(name) = RolloutFileName::parse_path(locator) else {
            return Ok(None);
        };
        Ok(CodexThreadIndex::under(root, lister)?.stub_of(root, name.thread_id))
    }

    /// Leaves out of the row each discarded turn's sub-agents and the threads
    /// beneath them, and folds each sub-agent's copy of a report it handed
    /// back as the view does. A transient error reading the discarded turns
    /// leaves the row uncached.
    fn parse_session(
        &self,
        permit: ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<parser::ParsedSession> {
        if let Some(database) = state_database_beside_sessions_tree(&root.path) {
            SCHEMA_PIN.warn_when_schema_outruns_reader(&database, debug_level);
        }
        let thread = codex::read_thread(
            permit.admit(&stub.locator),
            &stub.locator,
            DroppedRecords::default(),
        )?;
        let discarded = thread
            .as_ref()
            .map(|thread| {
                thread
                    .discarded_turn_subagents
                    .transcripts_among(&stub.subagents)
            })
            .unwrap_or_default();
        let shown = SessionStub {
            subagents: stub
                .subagents
                .iter()
                .filter(|subagent| !discarded.paths.contains(*subagent))
                .cloned()
                .collect(),
            ..stub.clone()
        };
        let row = parser::process_linked_session(
            permit,
            &shown,
            thread.map(|thread| thread.projection),
            &codex::CODEX_ROLLOUT,
            codex::link_subagent_threads,
            debug_level,
            on_transcript_read,
            clock,
        )?;
        Ok(row.map(|mut listed| {
            listed.row.has_transient_read_error |= discarded.has_transient_error;
            listed
        }))
    }

    fn transcript_reader(&self) -> &dyn TranscriptReader {
        &codex::CODEX_ROLLOUT
    }

    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        &codex::CODEX_ROLLOUT
    }

    /// Thread names live in `session_index.jsonl`, so a rename never touches
    /// the rollout the cache validates against.
    fn external_titles(&self, root: &SessionRoot) -> HashMap<String, SessionTitle> {
        let Some(index) = codex::index_beside_sessions_tree(&root.path) else {
            return HashMap::new();
        };
        codex::index_titles(&index)
            .into_iter()
            .map(|(id, name)| (id, SessionTitle::Custom(name)))
            .collect()
    }
}

/// The reason shown for rollouts Codex's `local_thread_store_compression`
/// rewrote to `.jsonl.zst`. Worded in sessions: a rollout is a file, and the
/// user knows sessions.
const COMPRESSED_SESSIONS_UNSUPPORTED: &str = "compressed sessions unsupported";

const STATE_DATABASE_FILENAME: &str = "state_5.sqlite";

fn state_database_beside_sessions_tree(sessions_tree: &Path) -> Option<PathBuf> {
    sessions_tree
        .parent()
        .map(|home| home.join(STATE_DATABASE_FILENAME))
}

/// The pin: the newest `_sqlx_migrations` version this release was developed
/// against, `thread attachment reverse lookup`. Move it forward after reading
/// the migrations beyond it for changes to the two queried tables.
const NEWEST_VERIFIED_MIGRATION: i64 = 59;

/// The newest migration applied beyond [`NEWEST_VERIFIED_MIGRATION`], or
/// `None` while the reader is current.
fn newest_unverified_migration(connection: &Connection) -> Option<String> {
    connection
        .query_row(
            "SELECT MAX(version) FROM _sqlx_migrations WHERE version > ?1",
            [NEWEST_VERIFIED_MIGRATION],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .map(|version| version.to_string())
}

static SCHEMA_PIN: SchemaPin = SchemaPin {
    newest_verified: &NEWEST_VERIFIED_MIGRATION,
    newest_unverified: newest_unverified_migration,
    reported: Once::new(),
};

/// One row of `threads`, in the columns this reader reads.
struct ThreadRow {
    id: String,
    rollout_path: String,
    source: String,
}

fn thread_rows(connection: &Connection) -> rusqlite::Result<Vec<ThreadRow>> {
    let mut statement = connection.prepare("SELECT id, rollout_path, source FROM threads")?;
    let rows = statement.query_map([], |row| {
        Ok(ThreadRow {
            id: row.get(0)?,
            rollout_path: row.get(1)?,
            source: row.get(2)?,
        })
    })?;
    rows.collect()
}

/// The parent of each sub-agent thread, from `thread_spawn_edges`, keyed by
/// the sub-agent.
fn parent_of_subagent(connection: &Connection) -> rusqlite::Result<HashMap<String, String>> {
    let mut statement =
        connection.prepare("SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, String>(0)?))
    })?;
    rows.collect()
}

fn thread_kind_of_row(row: &ThreadRow, parent_of_subagent: &HashMap<String, String>) -> ThreadKind {
    match parent_of_subagent.get(&row.id) {
        Some(parent_thread_id) => ThreadKind::Subagent {
            parent_thread_id: parent_thread_id.clone(),
        },
        None => {
            let source = serde_json::from_str::<Value>(&row.source).ok();
            codex::thread_kind_of_source(source.as_ref(), None)
        }
    }
}

/// `rollout_path` re-rooted onto `sessions_tree`: the column is absolute,
/// and a copied Codex home holds the same files under a new root. `None`
/// for a path outside a sessions tree, at a depth the walk does not read,
/// or not named as a rollout.
fn rerooted_rollout(sessions_tree: &Path, rollout_path: &str) -> Option<PathBuf> {
    let within_tree = path_within_sessions_tree(Path::new(rollout_path))?;
    if within_tree.components().count() != codex::SESSIONS_TREE_DEPTH + 1 {
        return None;
    }
    let rollout = sessions_tree.join(within_tree);
    RolloutFileName::parse_path(&rollout)
        .is_some()
        .then_some(rollout)
}

/// `path` relative to the sessions tree holding it,
/// `YYYY/MM/DD/rollout-….jsonl`, or `None` outside one.
fn path_within_sessions_tree(path: &Path) -> Option<&Path> {
    path.strip_prefix(codex::sessions_tree_of(path)?).ok()
}

fn sessions_root_from(codex_home: Option<&str>, home: &Path) -> SessionRoot {
    let base = codex_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    sessions_root_at(base.join("sessions"))
}

/// The sessions tree at `sessions`, with the archived tree beside it: a
/// session's fork, continuation or sub-agent can be archived while the
/// session is not.
fn sessions_root_at(sessions: PathBuf) -> SessionRoot {
    let archived = codex::archived_tree_beside(&sessions);
    let root = SessionRoot::new(sessions).in_agent_tree();
    match archived {
        Some(archived) => root.with_directory_beside(archived),
        None => root,
    }
}

/// Codex resumes and forks by thread id, not by path. The id is in the
/// filename, which Codex itself treats as authoritative when resolving a
/// thread to a file.
struct CodexLauncher;

impl SessionResumer for CodexLauncher {
    fn resume_command(&self, launch: &SessionLaunch) -> Result<std::process::Command> {
        let mut command = std::process::Command::new("codex");
        command.arg("resume").arg(thread_id_of(launch.path)?);
        if let Some(project_path) = launch.project_path {
            command.current_dir(project_path);
        }
        Ok(command)
    }
}

impl SessionForker for CodexLauncher {
    /// A fork runs where the user is now, not where the original session ran:
    /// the branch belongs to the current project.
    fn fork_command(&self, launch: &SessionLaunch) -> Result<std::process::Command> {
        let mut command = std::process::Command::new("codex");
        command.arg("fork").arg(thread_id_of(launch.path)?);
        Ok(command)
    }
}

fn thread_id_of(path: &Path) -> Result<String> {
    RolloutFileName::parse_path(path)
        .map(|name| name.thread_id.to_owned())
        .ok_or_else(|| {
            AppError::ConfigError(format!(
                "{} is not named as a Codex rollout",
                path.display()
            ))
        })
}

/// Append `{id, thread_name, updated_at}` to the session index; the newest
/// record for an id is the one Codex and the title lookup read.
fn append_index_record(
    path: &Path,
    thread_id: &str,
    thread_name: &str,
    updated_at: DateTime<Utc>,
) -> Result<()> {
    let index = codex::session_index_path(path).ok_or_else(|| {
        AppError::ConfigError(format!(
            "{} is not inside a Codex sessions tree",
            path.display()
        ))
    })?;
    let record = json!({
        "id": thread_id,
        "thread_name": thread_name,
        "updated_at": updated_at.to_rfc3339_opts(SecondsFormat::Millis, true),
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(index)?;
    writeln!(file, "{record}")?;
    Ok(())
}

fn rollouts_of<'a>(
    threads: &HashSet<String>,
    rollouts: impl IntoIterator<Item = &'a PathBuf>,
) -> Vec<(&'a Path, RolloutFileName<'a>)> {
    rollouts
        .into_iter()
        .filter_map(|rollout| {
            let name = RolloutFileName::parse_path(rollout)?;
            threads
                .contains(name.thread_id)
                .then_some((rollout.as_path(), name))
        })
        .collect()
}

/// Fail when a fork continues the rollout at `path` or one of `rollouts`, or
/// when a transient error left a rollout unchecked.
fn refuse_while_forks_continue(
    path: &Path,
    doomed: &HashSet<String>,
    rollouts: &[(&Path, RolloutFileName<'_>)],
) -> Result<()> {
    let deleted_rollouts = rollouts
        .iter()
        .map(|(_, name)| name.rollout_id)
        .chain(RolloutFileName::parse_path(path).map(|name| name.rollout_id))
        .map(str::to_owned)
        .collect::<HashSet<_>>();
    let refusal = match codex::forks_continuing(path, doomed, &deleted_rollouts) {
        ForksContinuing::None => return Ok(()),
        ForksContinuing::Found(forks) => fork_refusal(&forks),
        ForksContinuing::Unchecked => UNREAD_FILE_REFUSAL.to_owned(),
    };
    Err(AppError::DeleteRefused(refusal))
}

const UNREAD_FILE_REFUSAL: &str =
    "A session file could not be read to check this session for forks. Try again.";

/// A delete refusal with a retry message after a transient `error`; `error`
/// itself after any other.
fn refusal_if_transient(error: AppError) -> AppError {
    if ReadError::of(&error) == ReadError::Transient {
        AppError::DeleteRefused(UNREAD_FILE_REFUSAL.to_owned())
    } else {
        error
    }
}

fn fork_refusal(forks: &BTreeSet<String>) -> String {
    let names = forks
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if forks.len() == 1 {
        format!("The fork {names} shows turns from this session. Delete the fork first.")
    } else {
        format!("The forks {names} show turns from this session. Delete the forks first.")
    }
}

/// Remove `rollouts`, counting the files of `thread_id` among them.
fn remove_rollouts(rollouts: &[(&Path, RolloutFileName<'_>)], thread_id: &str) -> Result<usize> {
    let mut session_files = 0;
    for (rollout, name) in rollouts {
        std::fs::remove_file(rollout)?;
        if name.thread_id == thread_id {
            session_files += 1;
        }
    }
    Ok(session_files)
}

/// Drop every index record naming a thread in `thread_ids`, atomically, so a
/// deleted session's title cannot reattach to a future thread by accident.
fn prune_index_records(path: &Path, thread_ids: &HashSet<String>) -> Result<()> {
    let Some(index) = codex::session_index_path(path) else {
        return Ok(());
    };
    super::retain_index_records(&index, |record| {
        record
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|id| !thread_ids.contains(id))
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::clock::TestClock;
    use crate::history::provider::RootOrigin;
    use crate::history::provider::contract_tests::{
        AgentSession, ExpectedCommand, FixtureIds, IdCase, Marker, ProviderFixture, append_lines,
        fixture_with_lines,
    };
    use std::ffi::{OsStr as StdOsStr, OsString};

    const THREAD: &str = "019f0000-0000-7000-8000-00000000000a";
    const SUBAGENT_THREAD: &str = "019f0000-0000-7000-8000-00000000000b";
    const OTHER_THREAD: &str = "019f0000-0000-7000-8000-00000000000c";
    const NESTED_SUBAGENT_THREAD: &str = "019f0000-0000-7000-8000-00000000000d";

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex")
            .join(name)
    }

    /// The path Codex files a rollout under: the day of `stamp`, then
    /// `rollout-<stamp>-<ids>.jsonl`.
    fn rollout_path(home: &Path, stamp: &str, ids: &str) -> PathBuf {
        let day = stamp[..10].replace('-', "/");
        let directory = home.join("sessions").join(day);
        std::fs::create_dir_all(&directory).unwrap();
        directory.join(format!("rollout-{stamp}-{ids}.jsonl"))
    }

    /// Copies the rollout fixture to where Codex would file it and returns
    /// the transcript path.
    fn write_rollout(home: &Path, stamp: &str, ids: &str) -> PathBuf {
        let path = rollout_path(home, stamp, ids);
        std::fs::copy(fixture("rollout.jsonl"), &path).unwrap();
        path
    }

    /// Writes a rollout of the thread `ids` names, run as a sub-agent of
    /// `parent`, where Codex would file it, and returns the transcript path.
    fn write_subagent_rollout(home: &Path, stamp: &str, ids: &str, parent: &str) -> PathBuf {
        let path = rollout_path(home, stamp, ids);
        let thread_id = ids.split('_').next().unwrap();
        codex::test_support::write_subagent_rollout(&path, thread_id, parent);
        path
    }

    /// Writes a rollout of the thread `ids` names as Codex's compression
    /// leaves it, where Codex would file it. Its content is never decoded.
    fn write_compressed_rollout(home: &Path, stamp: &str, ids: &str) {
        let path = rollout_path(home, stamp, ids).with_extension("jsonl.zst");
        std::fs::write(path, "never decoded").unwrap();
    }

    /// The path Codex moves a rollout to when it archives the thread: one flat
    /// directory beside the sessions tree.
    fn archived_rollout_path(home: &Path, stamp: &str, ids: &str) -> PathBuf {
        let directory = home.join("archived_sessions");
        std::fs::create_dir_all(&directory).unwrap();
        directory.join(format!("rollout-{stamp}-{ids}.jsonl"))
    }

    /// Writes `session_index.jsonl` beside the sessions tree with one record
    /// per `(thread id, name)` pair.
    fn write_index(home: &Path, names: &[(&str, &str)]) {
        let records = names
            .iter()
            .map(|(id, name)| {
                json!({"id": id, "thread_name": name, "updated_at": "2026-08-19T10:00:00Z"})
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(home.join("session_index.jsonl"), format!("{records}\n")).unwrap();
    }

    fn discovered_names(home: &Path) -> Vec<String> {
        let root = SessionRoot::new(home.join("sessions"));
        CodexStorage
            .discover(&root, &SystemLister)
            .unwrap()
            .stubs
            .into_iter()
            .map(|stub| {
                stub.locator
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// Codex's sessions for the provider contracts in `contract_tests`.
    pub(crate) struct CodexFixture;

    impl ProviderFixture for CodexFixture {
        fn provider(&self) -> &'static dyn SessionProvider {
            Source::Codex.provider()
        }

        fn ids(&self) -> FixtureIds {
            FixtureIds {
                session: THREAD,
                other: OTHER_THREAD,
                unknown: "019f0000-0000-7000-8000-00000000000e",
                session_in_other_case: "019F0000-0000-7000-8000-00000000000A",
            }
        }

        fn id_case(&self) -> IdCase {
            IdCase::Insensitive
        }

        fn root_under(&self, home: &Path) -> SessionRoot {
            sessions_root(home)
        }

        fn write_session(&self, home: &Path, session: &str) -> PathBuf {
            write_rollout(home, "2026-08-18T09-00-00", session)
        }

        fn append_turn(&self, locator: &Path, reply: &str) {
            let message = |second: u32, id: &str, role: &str, content: Value| {
                json!({
                    "timestamp": format!("2026-08-01T10:05:{second:02}.000Z"),
                    "type": "response_item",
                    "payload": {"type": "message", "id": id, "role": role, "content": [content]},
                })
            };
            let mut answer = message(
                4,
                "msg_a_later",
                "assistant",
                json!({"type": "output_text", "text": reply}),
            );
            answer["payload"]["phase"] = json!("final_answer");
            append_lines(
                locator,
                &[
                    message(
                        0,
                        "msg_u_later",
                        "user",
                        json!({"type": "input_text", "text": "a later question"}),
                    )
                    .to_string(),
                    answer.to_string(),
                ],
            );
        }

        /// The day after [`Self::write_session`]'s, in that day's directory.
        fn write_session_in_another_directory(&self, home: &Path, session: &str) -> PathBuf {
            write_rollout(home, "2026-08-19T09-00-00", session)
        }

        fn every_record_session(&self) -> AgentSession {
            let line = |second: u32, kind: &str, payload: Value| {
                json!({
                    "timestamp": format!("2026-08-01T10:03:{second:02}.000Z"),
                    "type": kind,
                    "payload": payload,
                })
                .to_string()
            };
            let goal = json!({
                "threadId": THREAD,
                "objective": "GOAL_SENTINEL: ship the parser",
                "status": "active",
                "tokensUsed": 0,
                "timeUsedSeconds": 0,
                "createdAt": 1785578580,
                "updatedAt": 1785578580,
            });
            let (session, storage) = fixture_with_lines(
                &fixture("rollout.jsonl"),
                &[
                    line(
                        0,
                        "event_msg",
                        json!({"type": "turn_aborted", "turn_id": "turn_2", "reason": "interrupted"}),
                    ),
                    line(
                        1,
                        "event_msg",
                        json!({"type": "thread_goal_updated", "threadId": THREAD, "goal": goal}),
                    ),
                    line(
                        2,
                        "response_item",
                        json!({"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "WEB_SEARCH_SENTINEL"}}),
                    ),
                    line(
                        3,
                        "response_item",
                        json!({"type": "web_search_call", "id": "ws_2", "status": "completed", "action": {"type": "open_page", "url": "https://example.com/docs"}}),
                    ),
                    line(
                        4,
                        "response_item",
                        json!({"type": "web_search_call", "id": "ws_3", "status": "completed", "action": {"type": "find_in_page", "url": "https://example.com/docs", "pattern": "needle"}}),
                    ),
                    line(
                        5,
                        "response_item",
                        json!({"type": "message", "id": "msg_u3", "role": "user", "content": [{"type": "input_text", "text": "Is the notes file empty?"}]}),
                    ),
                    line(
                        6,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_empty", "name": "shell", "arguments": "{\"command\":[\"cat\",\"notes.txt\"]}", "call_id": "call_empty"}),
                    ),
                    line(
                        7,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_empty", "call_id": "call_empty", "output": ""}),
                    ),
                    line(
                        8,
                        "response_item",
                        json!({"type": "message", "id": "msg_a3", "role": "assistant", "content": [{"type": "output_text", "text": "NUMBERED_REPLY_SENTINEL: the command printed nothing."}], "phase": "final_answer"}),
                    ),
                    line(
                        9,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_spawn", "name": "spawn_agent", "arguments": "{\"task_name\":\"scout\",\"agent_type\":\"explorer\",\"service_tier\":\"flex\",\"message\":\"LAUNCH_PROMPT_SENTINEL: list the release steps.\"}", "call_id": "call_spawn"}),
                    ),
                    line(
                        10,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_spawn", "call_id": "call_spawn", "output": "{\"task_name\":\"/root/scout\"}"}),
                    ),
                    // A launch without a task name; its result names a
                    // sub-agent without a transcript.
                    line(
                        10,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_spawn_v1", "name": "spawn_agent", "namespace": "multi_agent_v1", "arguments": "{\"message\":\"PROMPT_WITHOUT_TASK_NAME_SENTINEL: find the stale-copy check.\",\"agent_type\":\"LAUNCH_TYPE_SENTINEL\",\"fork_context\":true}", "call_id": "call_spawn_v1"}),
                    ),
                    line(
                        10,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_spawn_v1", "call_id": "call_spawn_v1", "output": "{\"agent_id\":\"019f0000-0000-7000-8000-0000000000e1\",\"nickname\":\"Hubble\"}"}),
                    ),
                    line(
                        11,
                        "response_item",
                        json!({"type": "message", "id": "msg_u4", "role": "user", "content": [{"type": "input_text", "text": "Show the last commit"}]}),
                    ),
                    line(
                        12,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_exec", "status": "completed", "call_id": "call_exec", "name": "exec", "input": "const result = await tools.exec_command({ cmd: \"git log -1 EXEC_COMMAND_SENTINEL\" });\ntext(result.output);"}),
                    ),
                    line(
                        13,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_exec", "call_id": "call_exec", "output": [{"type": "input_text", "text": "commit a1b2c3d"}]}),
                    ),
                    line(
                        14,
                        "response_item",
                        json!({"type": "message", "id": "msg_u5", "role": "user", "content": [{"type": "input_text", "text": "Add the release notes"}]}),
                    ),
                    // A patch of two files: the reader splits it into a call
                    // per file, and the one result answers both.
                    line(
                        15,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_patch", "status": "completed", "call_id": "call_patch", "name": "apply_patch", "input": "*** Begin Patch\n*** Add File: NOTES.md\n+# Notes\n+PATCH_SENTINEL: the release steps\n*** Add File: RELEASE.md\n+# Release\n*** End Patch"}),
                    ),
                    line(
                        16,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_patch", "call_id": "call_patch", "output": [{"type": "input_text", "text": "Done: 2 files added"}]}),
                    ),
                    line(
                        17,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_send", "name": "send_message", "arguments": "{\"target\":\"/root/scout\",\"message\":\"SEND_MESSAGE_SENTINEL: add the dates\"}", "call_id": "call_send"}),
                    ),
                    line(
                        18,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_send", "call_id": "call_send", "output": ""}),
                    ),
                    line(
                        19,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_plan", "name": "update_plan", "arguments": "{\"explanation\":\"Ship the notes\",\"plan\":[{\"step\":\"PLAN_STEP_SENTINEL: date the notes\",\"status\":\"in_progress\"}]}", "call_id": "call_plan"}),
                    ),
                    line(
                        20,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_plan", "call_id": "call_plan", "output": "Plan updated"}),
                    ),
                    line(
                        21,
                        "response_item",
                        json!({"type": "agent_message", "id": "amsg_from_sender", "author": "/root/RECEIVED_FROM_SENTINEL", "recipient": "/root", "content": [{"type": "input_text", "text": "Message Type: MESSAGE\nTask name: /root\nSender: /root/RECEIVED_FROM_SENTINEL\nPayload:\n"}, {"type": "encrypted_content", "encrypted_content": "ENCRYPTED_SENTINEL_4"}]}),
                    ),
                    line(
                        22,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_sleep", "name": "sleep", "namespace": "clock", "arguments": "{\"duration_ms\":45000}", "call_id": "call_sleep"}),
                    ),
                    line(
                        23,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_sleep", "call_id": "call_sleep", "output": "Wall time: 12.1 seconds\nSleep interrupted by new input."}),
                    ),
                    line(
                        24,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_question", "name": "request_user_input_async", "arguments": "{\"questions\":[{\"title\":\"QUESTION_TITLE_SENTINEL: which profile?\",\"options\":[\"warm idle\",\"QUESTION_OPTION_SENTINEL\"]},{\"title\":\"Keep recording once warm?\"}]}", "call_id": "call_question"}),
                    ),
                    line(
                        25,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_question", "call_id": "call_question", "output": "{\"accepted\":true}"}),
                    ),
                    // The two questions answered in separate messages.
                    line(
                        26,
                        "response_item",
                        json!({"type": "message", "id": "msg_answer_1", "role": "user", "content": [{"type": "input_text", "text": "<send_user_message_question_reply>\n[{\"answer\":\"PICKED_OPTION_SENTINEL: warm idle\",\"question\":\"QUESTION_TITLE_SENTINEL: which profile?\",\"questionItemId\":\"[\\\"request_user_input_async\\\",\\\"call_question\\\",0]\"}]\n</send_user_message_question_reply>"}]}),
                    ),
                    line(
                        27,
                        "response_item",
                        json!({"type": "message", "id": "msg_answer_2", "role": "user", "content": [{"type": "input_text", "text": "<send_user_message_question_reply>\n[{\"answer\":\"Yes, until I stop it.\\nTYPED_ANSWER_SENTINEL: then save the log.\",\"question\":\"Keep recording once warm?\",\"questionItemId\":\"[\\\"request_user_input_async\\\",\\\"call_question\\\",1]\"}]\n</send_user_message_question_reply>"}]}),
                    ),
                    // An envelope quoted after other text, as a parent passes
                    // one on to a sub-agent.
                    line(
                        28,
                        "response_item",
                        json!({"type": "message", "id": "msg_quoted_answer", "role": "user", "content": [{"type": "input_text", "text": "user: <send_user_message_question_reply>\n[{\"answer\":\"QUOTED_ENVELOPE_SENTINEL\",\"question\":\"Ship it?\",\"questionItemId\":\"call_other\"}]\n</send_user_message_question_reply>"}]}),
                    ),
                    // A script with a control comment that calls two tools,
                    // then one without a control comment.
                    line(
                        29,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_script", "status": "completed", "call_id": "call_script", "name": "exec", "input": "// @exec: {\"yield_time_ms\":60000,\"max_output_tokens\":14000}\nconst r = await Promise.allSettled([tools.update_plan({plan:[{step:\"SCRIPT_SOURCE_SENTINEL: date the notes\",status:\"in_progress\"}]}), tools.exec_command({cmd:\"git status\"})]);\ntext(JSON.stringify(r));"}),
                    ),
                    line(
                        30,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_script", "call_id": "call_script", "output": [{"type": "input_text", "text": "Script completed"}]}),
                    ),
                    line(
                        31,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_mcp_script", "status": "completed", "call_id": "call_mcp_script", "name": "exec", "input": "const r = await tools.mcp__ide__find_definition({symbol: \"MCP_SCRIPT_SENTINEL\"});\ntext(r.content[0].text);"}),
                    ),
                    line(
                        32,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_mcp_script", "call_id": "call_mcp_script", "output": [{"type": "input_text", "text": "src/lib.rs:12"}]}),
                    ),
                    // Scripts that poll a process, and type into one.
                    line(
                        33,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_poll", "status": "completed", "call_id": "call_poll", "name": "exec", "input": "// @exec: {\"yield_time_ms\":60000,\"max_output_tokens\":480}\ntext(await tools.write_stdin({session_id:24279,chars:\"\",yield_time_ms:50000,max_output_tokens:330}))"}),
                    ),
                    line(
                        34,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_poll", "call_id": "call_poll", "output": [{"type": "input_text", "text": "Process running with session ID 24279"}]}),
                    ),
                    line(
                        35,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_typed", "status": "completed", "call_id": "call_typed", "name": "exec", "input": "text(await tools.write_stdin({session_id:72867,chars:\"TYPED_INPUT_SENTINEL\\n\",yield_time_ms:10000}))"}),
                    ),
                    line(
                        36,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_typed", "call_id": "call_typed", "output": [{"type": "input_text", "text": "Process exited with code 0"}]}),
                    ),
                    // A direct call that types several lines.
                    line(
                        36,
                        "response_item",
                        json!({"type": "function_call", "id": "fc_typed_lines", "name": "write_stdin", "arguments": "{\"session_id\":72868,\"chars\":\"import json\\nprint(TYPED_LINES_SENTINEL)\\n\",\"yield_time_ms\":5000}", "call_id": "call_typed_lines"}),
                    ),
                    line(
                        36,
                        "response_item",
                        json!({"type": "function_call_output", "id": "fco_typed_lines", "call_id": "call_typed_lines", "output": ">>> >>> "}),
                    ),
                    line(
                        37,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_script_plan", "status": "completed", "call_id": "call_script_plan", "name": "exec", "input": "// @exec: {\"max_output_tokens\":3600}\ntext(await tools.update_plan({explanation:\"PLAN_EXPLANATION_SENTINEL: one step left\",plan:[{step:\"Read the notes\",status:\"completed\"},{step:\"SCRIPT_PLAN_STEP_SENTINEL: date them\",status:\"in_progress\"},{step:\"Ship\",status:\"pending\"}]}))"}),
                    ),
                    line(
                        38,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_script_plan", "call_id": "call_script_plan", "output": [{"type": "input_text", "text": "Plan updated"}]}),
                    ),
                    line(
                        39,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_patch_variable", "status": "completed", "call_id": "call_patch_variable", "name": "exec", "input": "const patch = \"*** Begin Patch\\n*** Update File: NOTES.md\\n@@\\n-# Notes\\n+# Notes, PATCH_VARIABLE_SENTINEL\\n*** End Patch\";\ntext(await tools.apply_patch(patch));"}),
                    ),
                    line(
                        40,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_patch_variable", "call_id": "call_patch_variable", "output": [{"type": "input_text", "text": "Done: 1 file updated"}]}),
                    ),
                    // A shell command and a patch in `String.raw` templates.
                    line(
                        41,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_raw_command", "status": "completed", "call_id": "call_raw_command", "name": "exec", "input": "const r = await tools.exec_command({cmd:String.raw`rg -n \"RAW_COMMAND_SENTINEL\\s+\\d\" docs`,workdir:\"/repo\"});\ntext(r.output);"}),
                    ),
                    line(
                        42,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_raw_command", "call_id": "call_raw_command", "output": [{"type": "input_text", "text": "docs/notes.md:3"}]}),
                    ),
                    line(
                        43,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_raw_patch", "status": "completed", "call_id": "call_raw_patch", "name": "exec", "input": "const patch = String.raw`*** Begin Patch\n*** Add File: PATHS.md\n+RAW_PATCH_SENTINEL: C:\\Users\n*** End Patch`;\ntext(await tools.apply_patch(patch));"}),
                    ),
                    line(
                        44,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_raw_patch", "call_id": "call_raw_patch", "output": [{"type": "input_text", "text": "Done: 1 file added"}]}),
                    ),
                    // A script that runs three shell commands at once.
                    line(
                        45,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_several_commands", "status": "completed", "call_id": "call_several_commands", "name": "exec", "input": "const [status, log, todo] = await Promise.all([\n  tools.exec_command({cmd:\"git status --short\"}),\n  tools.exec_command({cmd:\"git log -5 --oneline\"}),\n  tools.exec_command({cmd:\"rg -n SEVERAL_COMMANDS_SENTINEL src\"}),\n]);\ntext([status, log, todo].map(r => r.output).join(\"\\n\"));"}),
                    ),
                    line(
                        46,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_several_commands", "call_id": "call_several_commands", "output": [{"type": "input_text", "text": "src/lib.rs:7"}]}),
                    ),
                    line(
                        47,
                        "response_item",
                        json!({"type": "message", "id": "msg_u6", "role": "user", "content": [{"type": "input_text", "text": "Show the window"}]}),
                    ),
                    line(
                        48,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_image", "status": "completed", "call_id": "call_image", "name": "exec", "input": "await tools.view_image({ path: \"window.png\" });"}),
                    ),
                    line(
                        49,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_image", "call_id": "call_image", "output": [{"type": "input_text", "text": "IMAGE_RESULT_SENTINEL: Script completed"}, {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo=", "detail": "high"}]}),
                    ),
                    // A script passes a command's result to `text()`. Codex
                    // stores the result as JSON. The output's second line
                    // starts with a word found nowhere else in the session.
                    line(
                        50,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_json_result", "status": "completed", "call_id": "call_json_result", "name": "exec", "input": "const r = await tools.exec_command({cmd:\"cat FINDINGS.md\"});\ntext(r);"}),
                    ),
                    line(
                        51,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_json_result", "call_id": "call_json_result", "output": [{"type": "input_text", "text": "Script completed\nWall time 0.3 seconds\nOutput:\n"}, {"type": "input_text", "text": "{\"chunk_id\":\"aa7720\",\"wall_time_seconds\":0.148416,\"exit_code\":0,\"original_token_count\":9,\"output\":\"Recorded findings\\r\\nlead | JSON_RESULT_SENTINEL\\r\\n\"}"}]}),
                    ),
                    // Codex truncated a script's output inside a command's
                    // output. The line after the marker starts with a word
                    // found nowhere else in the session.
                    line(
                        52,
                        "response_item",
                        json!({"type": "custom_tool_call", "id": "ctc_truncated_result", "status": "completed", "call_id": "call_truncated_result", "name": "exec", "input": "const r = await tools.exec_command({cmd:\"cargo build\"});\ntext(r);"}),
                    ),
                    line(
                        53,
                        "response_item",
                        json!({"type": "custom_tool_call_output", "id": "ctco_truncated_result", "call_id": "call_truncated_result", "output": [{"type": "input_text", "text": "Script completed\nWall time 0.5 seconds\nOutput:\n"}, {"type": "input_text", "text": concat!(
                            "Warning: truncated output (original token count: 2000)\nTotal output lines: 1\n\n",
                            r#"{"chunk_id":"dd1150","wall_time_seconds":0.4,"exit_code":101,"original_token_count":2200,"output":"Compiling rearview\r\nwarning: unused var"#,
                            "…1930 tokens truncated…",
                            r#"iable\r\ntardy | TRUNCATED_RESULT_SENTINEL\r\n  --> src/lib.rs:7:13\r\nerror: could not compile `rearview` (lib) due to 1 previous error\r\n"}"#,
                        )}]}),
                    ),
                ],
            );
            const PATCH_RUN: &str = "Edited 2 files, messaged 1 agent, received 1 message, waited 1 time, asked the user 1 time, updated the task list 1 time";
            const LAUNCH_RUN: &str = "Started 2 agents";
            const SCRIPT_RUN: &str = "Ran 4 shell commands, ran 2 scripts, edited 2 files, waited 3 times, updated the task list 1 time";
            const RESULT_RUN: &str = "Read 1 file, ran 2 shell commands";
            AgentSession::new(
                Source::Codex,
                session,
                vec![
                    fixture("subagent.jsonl"),
                    fixture("subagent-without-user-text.jsonl"),
                ],
                vec![
                    Marker::shown("user text", "active codex question"),
                    Marker::shown("assistant text", "codex answer searchable"),
                    Marker::shown("thinking", "reasoning summary visible"),
                    Marker::shown("tool call", "TOOL_INPUT_VISIBLE"),
                    Marker::shown("tool result", "tool output searchable"),
                    Marker::in_call_or_subagent("sub-agent message", "child answer searchable"),
                    Marker::in_call_or_subagent(
                        "message of a sub-agent without user text",
                        "TASKED_SUBAGENT_SENTINEL",
                    ),
                    Marker::in_subagent_thinking("SUBAGENT_THINKING_SENTINEL"),
                    Marker::shown("interrupted-turn notice", "Conversation interrupted"),
                    Marker::shown("goal", "GOAL_SENTINEL"),
                    Marker::in_call_or_subagent("web search", "WEB_SEARCH_SENTINEL")
                        .in_summary_row("Fetched 1 URL, searched the web 2 times"),
                    Marker::in_call_or_subagent("launch prompt", "LAUNCH_PROMPT_SENTINEL")
                        .in_summary_row(LAUNCH_RUN),
                    Marker::shown("launch setting", "service_tier: flex")
                        .in_summary_row(LAUNCH_RUN),
                    Marker::in_call_or_subagent(
                        "agent type of a launch without a task name",
                        "LAUNCH_TYPE_SENTINEL",
                    )
                    .in_summary_row(LAUNCH_RUN),
                    Marker::in_call_or_subagent(
                        "prompt of a launch without a task name",
                        "PROMPT_WITHOUT_TASK_NAME_SENTINEL",
                    )
                    .in_summary_row(LAUNCH_RUN),
                    Marker::in_call_or_subagent(
                        "exec script's shell command",
                        "EXEC_COMMAND_SENTINEL",
                    )
                    .in_summary_row("Ran 1 shell command"),
                    Marker::shown("patch", "PATCH_SENTINEL").in_summary_row(PATCH_RUN),
                    Marker::shown("plan update", "PLAN_STEP_SENTINEL").in_summary_row(PATCH_RUN),
                    Marker::shown("readable message from an agent", "INTER_AGENT_TASK_TEXT")
                        .in_summary_row("Ran 1 script, received 1 message, waited 1 time"),
                    Marker::in_call_or_subagent(
                        "encrypted message from an agent",
                        "RECEIVED_FROM_SENTINEL",
                    )
                    .in_summary_row(PATCH_RUN),
                    Marker::in_call_or_subagent("sleep's duration", "sleep: 45s")
                        .in_summary_row(PATCH_RUN),
                    Marker::in_call_or_subagent(
                        "question count",
                        "request_user_input_async: 2 questions",
                    )
                    .in_summary_row(PATCH_RUN),
                    Marker::shown("question's title", "QUESTION_TITLE_SENTINEL")
                        .in_summary_row(PATCH_RUN),
                    Marker::shown("question's option", "QUESTION_OPTION_SENTINEL")
                        .in_summary_row(PATCH_RUN),
                    Marker::shown("question shown to the user", "shown to the user"),
                    Marker::shown("answer to a question", "PICKED_OPTION_SENTINEL"),
                    Marker::shown("typed answer to a question", "TYPED_ANSWER_SENTINEL"),
                    Marker::shown("quoted reply envelope", "QUOTED_ENVELOPE_SENTINEL"),
                    Marker::shown("message to an agent", "SEND_MESSAGE_SENTINEL")
                        .in_summary_row(PATCH_RUN),
                    Marker::in_call_or_subagent(
                        "script's tools and settings",
                        "exec: update_plan, exec_command · yields after 1m · output ≤ 14,000 tokens",
                    )
                    .in_summary_row(SCRIPT_RUN),
                    Marker::shown("script's source", "SCRIPT_SOURCE_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::shown("source of a script without settings", "MCP_SCRIPT_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::in_call_or_subagent("poll of a process", "poll session 24279")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::in_call_or_subagent("input typed into a process", "TYPED_INPUT_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::shown("lines typed into a process", "TYPED_LINES_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::shown("plan update's explanation", "PLAN_EXPLANATION_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::shown("plan update's step from a script", "SCRIPT_PLAN_STEP_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::shown("patch in a script's variable", "PATCH_VARIABLE_SENTINEL")
                        .in_summary_row(SCRIPT_RUN),
                    Marker::in_call_or_subagent(
                        "script's shell command in a `String.raw` template",
                        "RAW_COMMAND_SENTINEL",
                    )
                    .in_summary_row(SCRIPT_RUN),
                    Marker::shown(
                        "patch in a script's variable containing a `String.raw` template",
                        "RAW_PATCH_SENTINEL",
                    )
                    .in_summary_row(SCRIPT_RUN),
                    Marker::in_call_or_subagent(
                        "later shell command of a script that runs several",
                        "SEVERAL_COMMANDS_SENTINEL",
                    )
                    .in_summary_row(SCRIPT_RUN),
                    Marker::shown("text beside an image in a result", "IMAGE_RESULT_SENTINEL"),
                    Marker::shown("image in a result", "[Image: image/png]"),
                    Marker::shown(
                        "command result a script passed to `text()`",
                        "JSON_RESULT_SENTINEL",
                    )
                    .in_summary_row(RESULT_RUN),
                    Marker::shown(
                        "command result Codex truncated inside its output",
                        "TRUNCATED_RESULT_SENTINEL",
                    )
                    .in_summary_row(RESULT_RUN),
                ],
            )
            .with_hidden(&[
                ("image's data in a result", "iVBORw0KGgo="),
                ("base instructions", "BASE_INSTRUCTIONS_SENTINEL"),
                ("environment context", "ENV_CONTEXT_SENTINEL"),
                ("AGENTS.md instructions", "AGENTS_MD_SENTINEL"),
                ("developer message", "DEVELOPER_SENTINEL"),
                ("encrypted content", "ENCRYPTED_SENTINEL"),
                ("user-message event", "EVENT_DUPLICATE_SENTINEL"),
                ("compaction's replacement history", "REPLACEMENT_SENTINEL"),
                ("world state", "WORLD_STATE_SENTINEL"),
                ("sub-agent's inherited prompt", "INHERITED_PARENT_SENTINEL"),
                ("sub-agent's inherited reply", "INHERITED_ANSWER_SENTINEL"),
                ("sub-agent's developer message", "DEVELOPER_TASK_SENTINEL"),
            ])
            .with_reply_after_records_without_text("NUMBERED_REPLY_SENTINEL", 28)
            // 500 input, 400 of them cached, and 25 output in the sub-agent
            // without user text; 0 in the other, without a `token_count` event.
            .with_subagent_tokens(525)
            .kept_in(storage)
        }

        /// Each transcript is filed as Codex files a rollout: under its start
        /// day, named for its start time and thread.
        fn write_every_record_session(&self, home: &Path, session: &AgentSession) {
            for transcript in std::iter::once(&session.row.path).chain(&session.row.subagents) {
                let text = std::fs::read_to_string(transcript).unwrap();
                let header: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
                let thread = header["payload"]["id"].as_str().unwrap();
                let started = header["payload"]["timestamp"].as_str().unwrap();
                let stamp = started[..19].replace(':', "-");
                std::fs::write(rollout_path(home, &stamp, thread), text).unwrap();
            }
        }

        fn write_subagent(&self, home: &Path, session: &str) -> PathBuf {
            write_subagent_rollout(home, "2026-08-18T09-10-00", SUBAGENT_THREAD, session)
        }

        fn write_nested_subagent(&self, home: &Path, _session: &str) -> PathBuf {
            write_subagent_rollout(
                home,
                "2026-08-18T09-10-00",
                NESTED_SUBAGENT_THREAD,
                SUBAGENT_THREAD,
            )
        }

        fn resolve_under(&self, home: &Path, id: &str) -> Result<Option<ResolvedSession>> {
            let root = sessions_root(home);
            Ok(CodexThreadIndex::under(&root, &SystemLister)?
                .stub_of(&root, id)
                .map(|stub| ResolvedSession { root, stub }))
        }

        fn expected_fork(&self, _locator: &Path) -> ExpectedCommand {
            ExpectedCommand {
                program: "codex",
                arguments: ["fork", THREAD].map(OsString::from).into(),
                current_dir: None,
            }
        }

        fn subagent_id(&self, _session: &str) -> String {
            SUBAGENT_THREAD.to_owned()
        }

        fn roots_from(&self, override_dir: Option<&str>, home: &Path) -> Vec<PathBuf> {
            vec![sessions_root_from(override_dir, home).path]
        }
    }

    #[test]
    fn sessions_root_is_codex_home_or_its_override() {
        let home = Path::new("/home/user");
        let default = sessions_root_from(None, home);
        assert_eq!(default.path, home.join(".codex/sessions"));
        assert_eq!(
            default.origin(),
            RootOrigin::AgentTree,
            "CODEX_HOME moves the whole home, so the root is always Codex's own tree"
        );
        assert_eq!(
            sessions_root_from(Some("/opt/codex"), home).path,
            Path::new("/opt/codex").join("sessions")
        );
    }

    /// Skip an edited thread's earlier rollouts: Codex resumes from the newest
    /// one, and the reader follows it back to them.
    #[test]
    fn edited_thread_is_discovered_once_as_its_newest_rollout() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let edited = format!("{THREAD}_{OTHER_THREAD}");
        write_rollout(home.path(), "2026-08-19T10-00-00", &edited);

        assert_eq!(
            discovered_names(home.path()),
            vec![format!("rollout-2026-08-19T10-00-00-{edited}.jsonl")]
        );
    }

    /// An edit left unsent starts a rollout that holds no prompt of its own.
    #[test]
    fn edit_left_unsent_keeps_thread_listed() {
        let home = tempfile::tempdir().unwrap();
        let root = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let inherited = std::fs::metadata(&root).unwrap().len();
        let unsent = rollout_path(
            home.path(),
            "2026-08-19T10-00-00",
            &format!("{THREAD}_{OTHER_THREAD}"),
        );
        let header = json!({
            "timestamp": "2026-08-19T10:00:00.000Z",
            "type": "session_meta",
            "payload": {
                "id": THREAD,
                "timestamp": "2026-08-19T10:00:00.000Z",
                "cwd": "/tmp/project",
                "history_base": {"thread_id": THREAD, "end_byte_offset": inherited},
            },
        });
        std::fs::write(&unsent, format!("{header}\n")).unwrap();
        let root = sessions_root(home.path());

        let discovered = CodexStorage.discover(&root, &SystemLister).unwrap();
        let [stub] = discovered.stubs.as_slice() else {
            panic!("one thread: {:?}", discovered.stubs);
        };
        let conversation = CodexStorage
            .parse_session(
                crate::history::FOR_FIXTURES,
                stub,
                &root,
                None,
                &|| {},
                &TestClock::default(),
            )
            .unwrap()
            .expect("the thread lists with the conversation it inherits")
            .row;

        assert_eq!(stub.locator, unsent);
        assert!(conversation.preview.starts_with("active codex question"));
    }

    /// Rollout names carry seconds only; the UUIDv7 rollout id breaks the tie,
    /// the same way Codex picks the file it resumes.
    #[test]
    fn rollouts_in_same_second_resolve_by_rollout_id() {
        let home = tempfile::tempdir().unwrap();
        let older = format!("{THREAD}_019f0000-0000-7000-8000-000000000001");
        let newer = format!("{THREAD}_019f0000-0000-7000-8000-000000000002");
        write_rollout(home.path(), "2026-08-19T10-00-00", &older);
        write_rollout(home.path(), "2026-08-19T10-00-00", &newer);

        assert_eq!(
            discovered_names(home.path()),
            vec![format!("rollout-2026-08-19T10-00-00-{newer}.jsonl")]
        );
    }

    /// Codex's `local_thread_store_compression` rewrites rollouts older than a
    /// week to `.jsonl.zst`. Nothing here decodes them, so the list reports
    /// how many it ignored rather than showing a history that stops a week
    /// back as complete.
    #[test]
    fn compressed_rollouts_are_counted_for_user_and_not_listed() {
        let home = tempfile::tempdir().unwrap();
        let root = SessionRoot::new(home.path().join("sessions"));
        let ignored = |count| {
            vec![IgnoredSessions {
                count,
                reason: COMPRESSED_SESSIONS_UNSUPPORTED,
            }]
        };
        write_rollout(home.path(), "2026-08-19T10-00-00", THREAD);
        assert_eq!(
            CodexStorage.discover(&root, &SystemLister).unwrap().ignored,
            ignored(0)
        );

        write_compressed_rollout(home.path(), "2026-08-01T10-00-00", OTHER_THREAD);
        let discovered = CodexStorage.discover(&root, &SystemLister).unwrap();
        assert_eq!(discovered.ignored, ignored(1));
        assert_eq!(
            discovered.stubs.len(),
            1,
            "a compressed rollout is not a session to load"
        );

        write_compressed_rollout(home.path(), "2026-08-02T10-00-00", NESTED_SUBAGENT_THREAD);
        assert_eq!(
            CodexStorage.discover(&root, &SystemLister).unwrap().ignored,
            ignored(2)
        );
    }

    #[test]
    fn files_not_named_as_rollouts_are_not_codex_transcripts() {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/08/19");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::copy(fixture("rollout.jsonl"), day.join("backup.jsonl")).unwrap();
        std::fs::copy(
            fixture("rollout.jsonl"),
            day.join("rollout-2026-08-19T10-00-00-not-a-uuid.jsonl"),
        )
        .unwrap();

        assert!(discovered_names(home.path()).is_empty());
    }

    #[test]
    fn resume_takes_thread_id_from_filename() {
        let path = PathBuf::from(format!(
            "/codex/sessions/2026/08/19/rollout-2026-08-19T10-00-00-{THREAD}.jsonl"
        ));
        let project = PathBuf::from("/tmp/project");
        let launch = SessionLaunch {
            environment: &RootEnvironment::of_process(),
            path: &path,
            project_path: Some(&project),
            configured_args: &["--claude-only".to_owned()],
        };
        let Capability::Capable(resumer) = Source::Codex.provider().resume() else {
            panic!("Codex resumes");
        };

        let resume = resumer.resume_command(&launch).unwrap();
        assert_eq!(resume.get_program(), StdOsStr::new("codex"));
        assert_eq!(
            resume.get_args().collect::<Vec<_>>(),
            vec![StdOsStr::new("resume"), StdOsStr::new(THREAD)],
            "codex resumes by thread id and must not inherit Claude's configured arguments"
        );
        assert_eq!(resume.get_current_dir(), Some(project.as_path()));

        let stray = PathBuf::from("/elsewhere/copy.jsonl");
        assert!(
            resumer
                .resume_command(&SessionLaunch {
                    environment: &RootEnvironment::of_process(),
                    path: &stray,
                    project_path: None,
                    configured_args: &[],
                })
                .is_err(),
            "a file without a rollout name has no thread id to resume"
        );
    }

    #[test]
    fn rename_appends_index_record_title_lookup_reads() {
        let home = tempfile::tempdir().unwrap();
        let transcript = write_rollout(home.path(), "2026-08-19T10-00-00", THREAD);

        CodexProvider
            .rename_session(
                crate::history::FOR_FIXTURES,
                &transcript,
                "renamed\nCodex",
                TestClock::start_wall(),
            )
            .unwrap();

        let index = std::fs::read_to_string(home.path().join("session_index.jsonl")).unwrap();
        let record: Value = serde_json::from_str(index.lines().last().unwrap()).unwrap();
        assert_eq!(record["id"], THREAD);
        assert_eq!(record["thread_name"], "renamed Codex");
        assert_eq!(record["updated_at"], "2026-07-01T12:00:00.000Z");
        let reparsed = codex::CODEX_ROLLOUT
            .parse_transcript(crate::history::FOR_FIXTURES, &transcript)
            .unwrap()
            .unwrap();
        assert_eq!(reparsed.title.as_deref(), Some("renamed Codex"));
    }

    /// An edited prompt leaves earlier rollouts of the thread on disk; if
    /// delete removed only the newest, the next load would list one of them
    /// as the thread.
    #[test]
    fn delete_removes_every_rollout_of_thread_and_its_index_records() {
        let home = tempfile::tempdir().unwrap();
        let original = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let newest = write_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            &format!("{THREAD}_{OTHER_THREAD}"),
        );
        let unrelated = write_rollout(home.path(), "2026-08-19T11-00-00", OTHER_THREAD);
        std::fs::write(
            home.path().join("session_index.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"id": THREAD, "thread_name": "doomed", "updated_at": "2026-08-19T10:00:00Z"}),
                json!({"id": OTHER_THREAD, "thread_name": "kept", "updated_at": "2026-08-19T11:00:00Z"}),
            ),
        )
        .unwrap();

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &newest)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(2),
                subagent_sessions: 0,
            }
        );
        assert!(!newest.exists());
        assert!(
            !original.exists(),
            "an earlier rollout would list as the thread"
        );
        assert!(unrelated.exists());
        let index = std::fs::read_to_string(home.path().join("session_index.jsonl")).unwrap();
        assert!(!index.contains("doomed"));
        assert!(index.contains("kept"));
    }

    /// A deleted sub-agent thread's index record would keep naming a thread
    /// Codex no longer stores.
    #[test]
    fn delete_prunes_sub_agent_threads_index_records() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        write_subagent_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );
        write_rollout(home.path(), "2026-08-19T11-00-00", OTHER_THREAD);
        write_index(
            home.path(),
            &[
                (THREAD, "parent"),
                (SUBAGENT_THREAD, "sub-agent"),
                (NESTED_SUBAGENT_THREAD, "nested sub-agent"),
                (OTHER_THREAD, "kept"),
            ],
        );

        CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &parent)
            .unwrap();

        assert_eq!(
            codex::index_titles(&home.path().join("session_index.jsonl")),
            HashMap::from([(OTHER_THREAD.to_owned(), "kept".to_owned())])
        );
    }

    /// A sub-agent thread counts once however many rollouts an edited prompt
    /// left it, and every one of them is deleted.
    #[test]
    fn delete_counts_threads_session_files_apart_from_its_subagent_threads() {
        let home = tempfile::tempdir().unwrap();
        let original = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let reverted = write_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            &format!("{THREAD}_{OTHER_THREAD}"),
        );
        let subagent =
            write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let subagent_reverted = write_subagent_rollout(
            home.path(),
            "2026-08-19T10-10-00",
            &format!("{SUBAGENT_THREAD}_{NESTED_SUBAGENT_THREAD}"),
            THREAD,
        );

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &reverted)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(2),
                subagent_sessions: 1,
            }
        );
        for file in [original, reverted, subagent, subagent_reverted] {
            assert!(!file.exists(), "{} survived", file.display());
        }
    }

    #[test]
    fn deleting_subagent_thread_removes_its_own_subagents_and_leaves_its_parent() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let subagent =
            write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let nested = write_subagent_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &subagent)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(1),
                subagent_sessions: 1,
            }
        );
        assert!(parent.exists());
        assert!(!subagent.exists());
        assert!(!nested.exists());
    }

    /// A header can name any thread as its parent, one of its own sub-agents
    /// included; the walk must not follow such a chain for ever.
    #[test]
    fn parent_chain_that_loops_back_on_thread_terminates() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_subagent_rollout(
            home.path(),
            "2026-08-18T09-00-00",
            THREAD,
            NESTED_SUBAGENT_THREAD,
        );
        let subagent =
            write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let nested = write_subagent_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &parent)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(1),
                subagent_sessions: 2,
            }
        );
        for file in [parent, subagent, nested] {
            assert!(!file.exists(), "{} survived", file.display());
        }
    }

    const EDITED_ROLLOUT_ID: &str = "019f0000-0000-7000-8000-0000000000e1";

    fn write_continuing_rollout(
        path: &Path,
        thread_id: &str,
        base_rollout_id: &str,
        end_byte_offset: u64,
    ) {
        let header = json!({
            "timestamp": "2026-08-20T11:00:00.000Z",
            "type": "session_meta",
            "payload": {
                "id": thread_id,
                "timestamp": "2026-08-20T11:00:00.000Z",
                "cwd": "/tmp/project",
                "history_base": {"thread_id": base_rollout_id, "end_byte_offset": end_byte_offset},
            },
        });
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("{header}\n")).unwrap();
    }

    /// A thread edited once: its first rollout, then the rollout the edit
    /// started.
    fn write_edited_thread(home: &Path) -> (PathBuf, PathBuf) {
        let first = write_rollout(home, "2026-08-18T09-00-00", THREAD);
        let inherited = std::fs::metadata(&first).unwrap().len();
        let edited = rollout_path(
            home,
            "2026-08-19T10-00-00",
            &format!("{THREAD}_{EDITED_ROLLOUT_ID}"),
        );
        write_continuing_rollout(&edited, THREAD, THREAD, inherited);
        (first, edited)
    }

    #[test]
    fn deleting_thread_with_fork_removes_nothing_and_names_fork() {
        let home = tempfile::tempdir().unwrap();
        let (first, edited) = write_edited_thread(home.path());
        let fork = rollout_path(home.path(), "2026-08-20T11-00-00", OTHER_THREAD);
        write_continuing_rollout(&fork, OTHER_THREAD, EDITED_ROLLOUT_ID, 100);

        let refusal = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &edited)
            .unwrap_err();

        assert!(matches!(refusal, AppError::DeleteRefused(_)), "{refusal:?}");
        assert_eq!(
            refusal.to_string(),
            format!(
                "The fork {OTHER_THREAD} shows turns from this session. Delete the fork first."
            )
        );
        for file in [first, edited, fork] {
            assert!(file.exists(), "{} was removed", file.display());
        }
    }

    #[test]
    fn deleting_thread_with_archived_fork_removes_nothing_and_names_fork() {
        let home = tempfile::tempdir().unwrap();
        let first = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let fork = home
            .path()
            .join("archived_sessions/2026/08/20")
            .join(format!("rollout-2026-08-20T11-00-00-{OTHER_THREAD}.jsonl"));
        write_continuing_rollout(&fork, OTHER_THREAD, THREAD, 100);

        let refusal = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &first)
            .unwrap_err();

        assert!(refusal.to_string().contains(OTHER_THREAD), "{refusal}");
        assert!(first.exists());
        assert!(fork.exists());
    }

    const SUBAGENT_EDITED_ROLLOUT_ID: &str = "019f0000-0000-7000-8000-0000000000e2";

    #[test]
    fn delete_removes_threads_and_its_subagents_archived_files() {
        let home = tempfile::tempdir().unwrap();
        let archived = archived_rollout_path(home.path(), "2026-08-17T08-00-00", THREAD);
        std::fs::copy(fixture("rollout.jsonl"), &archived).unwrap();
        let current = write_rollout(
            home.path(),
            "2026-08-18T09-00-00",
            &format!("{THREAD}_{EDITED_ROLLOUT_ID}"),
        );
        let archived_subagent =
            archived_rollout_path(home.path(), "2026-08-17T08-10-00", SUBAGENT_THREAD);
        codex::test_support::write_subagent_rollout(&archived_subagent, SUBAGENT_THREAD, THREAD);
        let subagent = write_subagent_rollout(
            home.path(),
            "2026-08-18T09-10-00",
            &format!("{SUBAGENT_THREAD}_{SUBAGENT_EDITED_ROLLOUT_ID}"),
            THREAD,
        );
        let unrelated = archived_rollout_path(home.path(), "2026-08-17T07-00-00", OTHER_THREAD);
        std::fs::copy(fixture("rollout.jsonl"), &unrelated).unwrap();

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &current)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(2),
                subagent_sessions: 1,
            }
        );
        for file in [archived, current, archived_subagent, subagent] {
            assert!(!file.exists(), "{} survived", file.display());
        }
        assert!(unrelated.exists());
    }

    #[test]
    fn delete_removes_archived_subagent_and_its_archived_nested_subagent() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let subagent = archived_rollout_path(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD);
        codex::test_support::write_subagent_rollout(&subagent, SUBAGENT_THREAD, THREAD);
        let nested =
            archived_rollout_path(home.path(), "2026-08-18T09-20-00", NESTED_SUBAGENT_THREAD);
        codex::test_support::write_subagent_rollout(
            &nested,
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &parent)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(1),
                subagent_sessions: 2,
            }
        );
        for file in [parent, subagent, nested] {
            assert!(!file.exists(), "{} survived", file.display());
        }
    }

    #[test]
    fn delete_fails_and_removes_nothing_when_archived_tree_cannot_be_listed() {
        let home = tempfile::tempdir().unwrap();
        let session = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        std::fs::write(home.path().join("archived_sessions"), "not a directory").unwrap();

        let error = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &session)
            .unwrap_err();

        assert!(matches!(error, AppError::Io(_)), "{error:?}");
        assert!(session.exists());
    }

    #[cfg(windows)]
    #[test]
    fn delete_is_refused_until_locked_archived_file_can_be_read() {
        use std::os::windows::fs::OpenOptionsExt;

        let home = tempfile::tempdir().unwrap();
        let session = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let archived = archived_rollout_path(home.path(), "2026-08-17T08-00-00", THREAD);
        std::fs::copy(fixture("rollout.jsonl"), &archived).unwrap();
        let other = archived_rollout_path(home.path(), "2026-08-17T07-00-00", OTHER_THREAD);
        std::fs::copy(fixture("rollout.jsonl"), &other).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&other)
            .unwrap();

        let refusal = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &session)
            .unwrap_err();

        assert_eq!(refusal.to_string(), UNREAD_FILE_REFUSAL);
        assert!(session.exists());
        assert!(archived.exists());
        drop(lock);
        CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &session)
            .unwrap();
        assert!(!session.exists());
        assert!(!archived.exists());
    }

    #[test]
    fn deleting_thread_with_fork_of_its_archived_file_removes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let archived = archived_rollout_path(home.path(), "2026-08-17T08-00-00", THREAD);
        std::fs::copy(fixture("rollout.jsonl"), &archived).unwrap();
        let current = write_rollout(
            home.path(),
            "2026-08-18T09-00-00",
            &format!("{THREAD}_{EDITED_ROLLOUT_ID}"),
        );
        let fork = rollout_path(home.path(), "2026-08-20T11-00-00", OTHER_THREAD);
        write_continuing_rollout(&fork, OTHER_THREAD, THREAD, 100);

        let refusal = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &current)
            .unwrap_err();

        assert!(refusal.to_string().contains(OTHER_THREAD), "{refusal}");
        for file in [archived, current, fork] {
            assert!(file.exists(), "{} was removed", file.display());
        }
    }

    #[test]
    fn deleting_edited_thread_doesnt_count_its_own_later_rollout_as_fork() {
        let home = tempfile::tempdir().unwrap();
        let (first, edited) = write_edited_thread(home.path());
        let unrelated = rollout_path(home.path(), "2026-08-20T11-00-00", OTHER_THREAD);
        write_continuing_rollout(
            &unrelated,
            OTHER_THREAD,
            "019f0000-0000-7000-8000-0000000000f1",
            100,
        );

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &edited)
            .unwrap();

        assert_eq!(
            deleted,
            Deleted {
                stored: Stored::SessionFiles(2),
                subagent_sessions: 0,
            }
        );
        assert!(!first.exists());
        assert!(!edited.exists());
        assert!(unrelated.exists());
    }

    #[cfg(windows)]
    #[test]
    fn delete_is_refused_until_locked_rollout_can_be_read() {
        use std::os::windows::fs::OpenOptionsExt;

        let home = tempfile::tempdir().unwrap();
        let (first, edited) = write_edited_thread(home.path());
        let other = write_rollout(home.path(), "2026-08-20T11-00-00", OTHER_THREAD);
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&other)
            .unwrap();

        let refusal = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &edited)
            .unwrap_err();

        assert_eq!(
            refusal.to_string(),
            "A session file could not be read to check this session for forks. Try again."
        );
        assert!(first.exists());
        assert!(edited.exists());
        drop(lock);
        CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &edited)
            .unwrap();
        assert!(!edited.exists());
    }

    fn sessions_root(home: &Path) -> SessionRoot {
        sessions_root_at(home.join("sessions"))
    }

    /// Codex archived the session's and the sub-agent's rollouts from before
    /// an edit. The cache stores each file below its own root, the restored
    /// row names each and the viewer reads them all; a load after the files
    /// are deleted deletes the session's rows.
    #[test]
    fn archived_rollouts_are_stored_below_archived_tree_and_read_with_session() {
        use crate::history::environment::test_support::{
            current_copy, load_rows, test_environment,
        };
        let home = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let storage: &'static dyn SessionStorage =
            Box::leak(Box::new(crate::history::provider::WatchedStorage {
                inner: &CodexStorage,
                roots: vec![sessions_root(home.path())],
                watch: Default::default(),
            }));
        load_rows(storage, base.path());
        let rows = load_rows(storage, base.path());

        assert_eq!(rows.len(), 1, "the load lists the thread alone");
        let row = &rows[0];
        assert!(
            row.cached_session.is_some(),
            "the second load restores the session"
        );
        assert_eq!(
            (&row.path, &row.subagents),
            (&written.session, &vec![written.subagent.clone()]),
            "the restored row names the newest rollouts"
        );
        let below = |tree: &str, path: &Path| {
            let below = path.strip_prefix(home.path().join(tree)).unwrap();
            let below = crate::history::path::with_platform_separators(below);
            (tree.to_owned(), below.to_string_lossy().into_owned())
        };
        let mut expected = vec![
            below("sessions", &written.session),
            below("sessions", &written.subagent),
            below("archived_sessions", &written.session_base),
            below("archived_sessions", &written.subagent_base),
        ];
        expected.sort();
        let files = stored_places(base.path(), "session_files");
        assert_eq!(
            files, expected,
            "each file is stored below the tree holding it"
        );
        let read_from = stored_places(base.path(), "transcripts");
        assert!(
            read_from.contains(&below("archived_sessions", &written.session_base))
                && read_from.iter().all(|place| files.contains(place)),
            "the entries read from the archived rollout name it below the archived tree, as \
             the session's files place it: {read_from:?}"
        );
        let cache = crate::history::InteractiveCache::at(
            test_environment(Vec::new(), Some(base.path()))
                .cache_base()
                .clone(),
        );
        let viewed = current_copy(crate::history::display_log_entries_interactively(
            &cache,
            row.cache_address
                .as_ref()
                .expect("the load lists the row at its address"),
            &row.publication,
        ));
        let viewed = format!("{:?}", viewed.entries);
        assert!(
            viewed.contains("alpha") && viewed.contains(&format!("{SUBAGENT_THREAD} first report")),
            "the viewer reads the archived rollouts' turns: {viewed}"
        );

        for file in [
            &written.session,
            &written.session_base,
            &written.subagent,
            &written.subagent_base,
        ] {
            std::fs::remove_file(file).unwrap();
        }
        assert!(load_rows(storage, base.path()).is_empty());
        assert_eq!(
            (
                stored_places(base.path(), "session_files"),
                stored_places(base.path(), "transcripts"),
            ),
            (Vec::new(), Vec::new()),
            "the cache deletes the files of both trees with the session"
        );
    }

    /// The storage of Codex sessions under `home`'s sessions tree, with its
    /// archived tree beside it.
    fn storage_under(home: &Path) -> &'static dyn SessionStorage {
        Box::leak(Box::new(crate::history::provider::WatchedStorage {
            inner: &CodexStorage,
            roots: vec![sessions_root(home)],
            watch: Default::default(),
        }))
    }

    /// The viewer's, agent `read`'s and the printout's text of `row`, a
    /// row a load through `environment` listed.
    fn texts_read(
        environment: &crate::history::Environment,
        row: &crate::history::Conversation,
    ) -> [String; 3] {
        use crate::history::environment::test_support::current_copy;
        let address = row
            .cache_address
            .as_ref()
            .expect("a listed row has its address");
        let viewed = current_copy(crate::history::display_log_entries_interactively(
            &crate::history::InteractiveCache::at(environment.cache_base().clone()),
            address,
            &row.publication,
        ));
        let read = crate::agent::transcript::AgentTranscript::load_cached_as_is(
            environment.cache_base(),
            address,
            &row.path,
        )
        .unwrap()
        .into_copy(&row.session_id)
        .unwrap();
        let printed = crate::history::printed_log_entries(
            environment,
            Source::Codex,
            &row.path,
            false,
            &mut std::io::sink(),
        )
        .unwrap();
        [
            format!("{:?}", viewed.entries),
            format!("{:?}", read.messages),
            format!("{:?}", printed.entries),
        ]
    }

    /// A rearview that loaded Codex's sessions before Codex created its
    /// archived tree reads a session whose earlier rollouts Codex archived
    /// since, once a later load in the same process lists it: the viewer,
    /// agent `read` and the printout read the archived rollouts' turns.
    #[test]
    fn session_archived_after_earlier_load_in_process_reads_its_archived_turns() {
        use crate::history::environment::test_support::{load_rows_in, test_environment};
        let home = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-20T11-00-00", OTHER_THREAD);
        let storage = storage_under(home.path());
        let environment = test_environment(vec![storage], Some(base.path()));
        load_rows_in(&environment, storage);
        assert!(!home.path().join("archived_sessions").exists());

        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let rows = load_rows_in(&environment, storage);

        let row = rows
            .iter()
            .find(|row| row.path == written.session)
            .expect("the later load lists the session");
        for text in texts_read(&environment, row) {
            assert!(
                text.contains("alpha") && text.contains(&format!("{SUBAGENT_THREAD} first report")),
                "each read shows the archived rollouts' turns: {text}"
            );
        }
    }

    /// A session whose earlier rollouts Codex archived, opened by `agent read`,
    /// the printout and the TUI's open of a named file, through its path as
    /// typed and through its canonical path. The archived tree is a
    /// directory beside the sessions root, canonicalised with it. `agent
    /// read`'s refresh reads below the roots its key discovery canonicalised.
    /// Each route starts from a cache its own load filled.
    #[test]
    fn session_with_archived_rollouts_opens_canonicalising_each_root_once_per_route() {
        use crate::history::environment::test_support::{
            agent_read_of, canonicalised_by_opening, direct_open_of, printout_of,
        };
        use crate::history::provider::walk::test_support::{
            OpeningCanonicalisations, assert_canonicalised,
        };
        let home = tempfile::tempdir().unwrap();
        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let storage = storage_under(home.path());
        let canonical_session = crate::history::provider::walk::SystemCanonicaliser::shared()
            .canonicalise(&written.session)
            .unwrap();
        let canonical_directory = canonical_session.parent().unwrap().to_path_buf();
        let spelled_alike = canonical_session == written.session;
        let sessions = home.path().join("sessions");
        let archived = home.path().join("archived_sessions");
        let project = Path::new("/tmp/project");
        let expected = OpeningCanonicalisations {
            key_discovery: vec![
                (sessions.as_path(), "key discovery: the sessions root"),
                (
                    archived.as_path(),
                    "key discovery: the archived tree beside it",
                ),
                (
                    project,
                    "key discovery: the session's recorded project directory",
                ),
            ],
            canonical_directory: (!spelled_alike).then_some((
                canonical_directory.as_path(),
                "the canonical path's directory, compared with each key's file because the \
                 path doesn't match a key's text",
            )),
            canonicalised_again: Vec::new(),
            record_placement: vec![
                (
                    sessions.as_path(),
                    "the record placement: the sessions root",
                ),
                (
                    archived.as_path(),
                    "the record placement: the archived tree beside it",
                ),
            ],
        };

        assert_canonicalised(
            &canonicalised_by_opening(storage, &agent_read_of(&written.session)),
            &expected.agent_read(),
        );
        assert_canonicalised(
            &canonicalised_by_opening(storage, &printout_of(Source::Codex, &written.session)),
            &expected.printout(),
        );
        assert_canonicalised(
            &canonicalised_by_opening(storage, &agent_read_of(&canonical_session)),
            &expected.agent_read_by_canonical_path(),
        );
        assert_canonicalised(
            &canonicalised_by_opening(storage, &printout_of(Source::Codex, &canonical_session)),
            &expected.printout(),
        );
        let direct_open = |typed: &Path| {
            assert_canonicalised(
                &canonicalised_by_opening(storage, &direct_open_of(typed, "alpha")),
                &[
                    (typed, "the TUI's open: the typed path"),
                    (sessions.as_path(), "the TUI's open: the sessions root"),
                    (
                        archived.as_path(),
                        "the TUI's open: the archived tree beside it",
                    ),
                ],
            )
        };
        direct_open(&written.session);
        direct_open(&canonical_session);
    }

    /// The same session read by `agent read` on an empty cache:
    /// key discovery caches the session to key it, below the roots it
    /// canonicalised, and the command reads that parse, so each root is
    /// canonicalised once.
    #[test]
    fn session_with_archived_rollouts_read_on_empty_cache_canonicalises_each_root_once() {
        use crate::history::environment::test_support::{
            agent_read_of, canonicalised_by_opening_on_empty_cache,
        };
        use crate::history::provider::walk::test_support::assert_canonicalised;
        let home = tempfile::tempdir().unwrap();
        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let sessions = home.path().join("sessions");
        let archived = home.path().join("archived_sessions");

        assert_canonicalised(
            &canonicalised_by_opening_on_empty_cache(
                storage_under(home.path()),
                &agent_read_of(&written.session),
            ),
            &[
                (sessions.as_path(), "key discovery: the sessions root"),
                (
                    archived.as_path(),
                    "key discovery: the archived tree beside it",
                ),
                (
                    Path::new("/tmp/project"),
                    "key discovery: the session's recorded project directory",
                ),
            ],
        );
    }

    /// Sets the modification time of the file at `path` two minutes after
    /// its own, so a load reads it as changed.
    fn modify_two_minutes_later(path: &Path) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        let modified = file.metadata().unwrap().modified().unwrap();
        file.set_modified(modified + std::time::Duration::from_secs(120))
            .unwrap();
    }

    /// A row a load listed before Codex created its archived tree, read
    /// after another rearview cached a copy whose earlier rollouts Codex
    /// archived since: the viewer finds that copy missing at the row's
    /// address and asks for a refresh, which the session-refresh worker runs,
    /// and the viewer, agent `read` and printout then read the archived turns.
    #[test]
    fn live_row_reads_copy_naming_archived_tree_created_after_its_load_once_refreshed() {
        use crate::history::environment::test_support::{load_rows_in, test_environment};
        use crate::tui::claude_home::{
            recover_viewer, viewer_lacks_copy, viewer_over, viewer_text,
        };
        let home = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let archived = home.path().join("archived_sessions");
        let bases: Vec<(PathBuf, Vec<u8>)> = [&written.session_base, &written.subagent_base]
            .into_iter()
            .map(|base| (base.clone(), std::fs::read(base).unwrap()))
            .collect();
        std::fs::remove_dir_all(&archived).unwrap();
        let storage = storage_under(home.path());
        let environment = test_environment(vec![storage], Some(base.path()));
        let row = load_rows_in(&environment, storage)
            .into_iter()
            .find(|row| row.path == written.session)
            .expect("the load lists the session");
        std::fs::create_dir_all(&archived).unwrap();
        for (base, text) in &bases {
            std::fs::write(base, text).unwrap();
        }
        modify_two_minutes_later(&written.session);
        load_rows_in(&test_environment(vec![storage], Some(base.path())), storage);

        let mut viewer = viewer_over(row, environment.clone());
        assert!(
            viewer_lacks_copy(&viewer),
            "the copy naming a root the row's address lacks reads as missing"
        );
        recover_viewer(&mut viewer);
        let viewed = viewer_text(&viewer);
        drop(viewer);
        assert!(
            viewed.contains("alpha"),
            "the viewer shows the archived rollouts' turns once its refresh ran: {viewed}"
        );
        let refreshed = load_rows_in(&environment, storage)
            .into_iter()
            .find(|row| row.path == written.session)
            .expect("the refresh lists the session");

        for text in texts_read(&environment, &refreshed) {
            assert!(
                text.contains("alpha"),
                "each read shows the archived rollouts' turns: {text}"
            );
        }
    }

    /// Codex archives a session's earlier rollouts after `agent read` has
    /// listed the sessions by path and before the command refreshes the
    /// changed session: the command reads the archived rollouts' turns
    /// through the refreshed row's address, not the one the first listing
    /// gave the target.
    #[test]
    fn agent_read_of_session_archived_between_key_discovery_and_refresh_shows_archived_turns() {
        use crate::agent::service::AgentService;
        use crate::agent::test_support::agent_command;
        use crate::history::provider::walk::test_support::ScriptedLister;
        let home = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let archived = home.path().join("archived_sessions");
        let bases: Vec<(PathBuf, Vec<u8>)> = [&written.session_base, &written.subagent_base]
            .into_iter()
            .map(|base| (base.clone(), std::fs::read(base).unwrap()))
            .collect();
        std::fs::remove_dir_all(&archived).unwrap();
        let storage = storage_under(home.path());
        let lister = std::sync::Arc::new(ScriptedLister::default());
        let environment = crate::history::Environment::new(
            vec![storage],
            base.path().to_path_buf(),
            crate::history::ProcessIdentity::default(),
            std::sync::Arc::new(TestClock::default()),
            lister.clone(),
        );
        AgentService::new(environment.clone())
            .execute(agent_command(&["sessions", "--all"]))
            .unwrap();
        let session: PathBuf = written.session.components().collect();
        modify_two_minutes_later(&session);
        let sessions_tree = home.path().join("sessions");
        let key_discovery = lister.times_listed(&sessions_tree) + 1;
        lister.run_before_listing(&sessions_tree, key_discovery + 1, move || {
            std::fs::create_dir_all(&archived).unwrap();
            for (base, text) in &bases {
                std::fs::write(base, text).unwrap();
            }
        });

        let output = AgentService::new(environment)
            .execute(agent_command(&["read", &session.to_string_lossy()]))
            .unwrap();

        assert!(
            output.contains("alpha"),
            "the command reads the archived rollouts' turns: {output}"
        );
    }

    /// A sessions tree reached through a link, beside an archived tree that
    /// is not: the printout of the canonical path of a session whose earlier
    /// rollouts Codex archived reads their turns through the archived tree
    /// beside the link, as discovery through the link places it.
    #[test]
    fn canonical_path_through_linked_sessions_tree_prints_archived_turns() {
        use crate::history::environment::test_support::{load_rows_in, test_environment};
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let sessions = elsewhere.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap();
        crate::history::provider::walk::test_support::link_directory(
            &sessions,
            &home.path().join("sessions"),
        );
        let written = codex::test_support::write_session_with_archived_bases(
            home.path(),
            THREAD,
            SUBAGENT_THREAD,
        );
        let storage = storage_under(home.path());
        let environment = test_environment(vec![storage], Some(base.path()));
        load_rows_in(&environment, storage);
        let canonical = crate::history::provider::walk::SystemCanonicaliser::shared()
            .canonicalise(&written.session)
            .unwrap();
        assert!(
            canonical.starts_with(
                crate::history::provider::walk::SystemCanonicaliser::shared()
                    .canonicalise(&sessions)
                    .unwrap()
            ),
            "the canonical path lies below the link's target"
        );

        let printed = crate::history::printed_log_entries(
            &environment,
            Source::Codex,
            &canonical,
            false,
            &mut std::io::sink(),
        )
        .unwrap();

        let printed = format!("{:?}", printed.entries);
        assert!(
            printed.contains("alpha")
                && printed.contains(&format!("{SUBAGENT_THREAD} first report")),
            "the printout shows the archived rollouts' turns: {printed}"
        );
    }

    /// A session without archived rollouts, written while the archived tree
    /// is missing: the cache keeps a `roots` row for the sessions tree
    /// alone, and doesn't keep one for the directory that didn't
    /// canonicalise.
    #[test]
    fn missing_archived_tree_doesnt_get_root_row() {
        use crate::history::environment::test_support::load_rows;
        let home = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        codex::test_support::write_edited_thread_with_subagents(home.path(), THREAD);
        let storage: &'static dyn SessionStorage =
            Box::leak(Box::new(crate::history::provider::WatchedStorage {
                inner: &CodexStorage,
                roots: vec![sessions_root(home.path())],
                watch: Default::default(),
            }));
        assert!(!home.path().join("archived_sessions").exists());

        load_rows(storage, base.path());

        let database = base
            .path()
            .join(crate::history::sqlite_cache::DATABASE_FILE_NAME);
        let roots: Vec<String> = rusqlite::Connection::open(database)
            .unwrap()
            .prepare("SELECT key FROM roots")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let trees: Vec<String> = roots
            .iter()
            .map(|key| {
                Path::new(key)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            trees,
            ["sessions"],
            "the cache keeps a row for the sessions tree alone: {roots:?}"
        );
    }

    /// Each path `table` of the session cache under `base` stores, as the
    /// name of its root's directory and the path below it, sorted.
    fn stored_places(base: &Path, table: &str) -> Vec<(String, String)> {
        let database = base.join(crate::history::sqlite_cache::DATABASE_FILE_NAME);
        let connection = rusqlite::Connection::open(database).unwrap();
        let mut statement = connection
            .prepare(&format!(
                "SELECT r.key, t.path FROM {table} t JOIN roots r ON r.id = t.root"
            ))
            .unwrap();
        let mut places: Vec<(String, String)> = statement
            .query_map([], |row| {
                let root: String = row.get(0)?;
                let tree = Path::new(&root).file_name().unwrap().to_string_lossy();
                Ok((tree.into_owned(), row.get(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        places.sort();
        places
    }

    fn resolved_stub(home: &Path, thread_id: &str) -> Option<SessionStub> {
        let root = sessions_root(home);
        CodexThreadIndex::under(&root, &SystemLister)
            .unwrap()
            .stub_of(&root, thread_id)
    }

    /// A pasted thread id names no file on disk: the rollout holding it is
    /// named for a timestamp and the ids together.
    #[test]
    fn thread_id_resolves_to_its_newest_rollout() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let newest = write_rollout(home.path(), "2026-08-19T10-00-00", THREAD);

        let stub = resolved_stub(home.path(), THREAD).unwrap();

        assert_eq!(stub.locator, newest);
        assert!(stub.subagents.is_empty());
    }

    /// A Guardian review's id opens nothing, because the review restates the
    /// thread it reviewed; a sub-agent thread's id opens the thread.
    #[test]
    fn guardian_reviews_thread_id_resolves_to_nothing() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let review = rollout_path(home.path(), "2026-08-19T11-00-00", OTHER_THREAD);
        codex::test_support::write_guardian_rollout(&review, OTHER_THREAD, THREAD);

        assert_eq!(resolved_stub(home.path(), OTHER_THREAD), None);
    }

    /// An undo leaves a sub-agent thread a superseded rollout beside its
    /// newest; only the newest is read into the session.
    #[test]
    fn sub_agent_threads_superseded_rollout_is_not_among_its_sessions_sub_agents() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let subagent_newest = write_subagent_rollout(
            home.path(),
            "2026-08-18T09-20-00",
            &format!("{SUBAGENT_THREAD}_019f0000-0000-7000-8000-000000000001"),
            THREAD,
        );

        let discovered = CodexStorage
            .discover(&sessions_root(home.path()), &SystemLister)
            .unwrap();

        assert_eq!(discovered.stubs.len(), 1);
        assert_eq!(discovered.stubs[0].subagents, vec![subagent_newest]);
        assert_eq!(discovered.skipped, 0);
    }

    /// A Guardian review restates the thread it reviewed; listing it or
    /// reading it into its parent would count that conversation twice.
    #[test]
    fn guardian_review_is_neither_listed_nor_read_into_its_parent() {
        use crate::history::environment::test_support::load_rows;

        let home = tempfile::tempdir().unwrap();
        let cache_base = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let review = rollout_path(home.path(), "2026-08-19T11-00-00", OTHER_THREAD);
        std::fs::copy(fixture("guardian.jsonl"), &review).unwrap();
        let root = sessions_root(home.path());

        let discovered = CodexStorage.discover(&root, &SystemLister).unwrap();
        assert_eq!(
            discovered
                .stubs
                .iter()
                .map(|stub| stub.locator.clone())
                .collect::<Vec<_>>(),
            vec![parent]
        );
        assert!(discovered.stubs[0].subagents.is_empty());
        assert_eq!(discovered.skipped, 1);
        assert_eq!(
            discovered.ignored,
            vec![IgnoredSessions {
                count: 0,
                reason: COMPRESSED_SESSIONS_UNSUPPORTED,
            }],
            "a skipped review is not reported as an ignored session"
        );

        let storage = crate::history::provider::storage::RootedStorage {
            inner: CodexStorage,
            root,
        };
        let listed = load_rows(&storage, cache_base.path());
        assert_eq!(listed.len(), 1);
        let mut parent_alone = discovered.stubs[0].clone();
        parent_alone.subagents.clear();
        let parent_alone = parser::process_session_file(
            crate::history::FOR_FIXTURES,
            &parent_alone,
            &codex::CODEX_ROLLOUT,
            None,
            &|| {},
            &TestClock::default(),
        )
        .unwrap()
        .unwrap()
        .row;
        assert_eq!(
            listed[0].total_tokens, parent_alone.total_tokens,
            "the review's tokens are not counted"
        );
        assert!(
            !listed[0]
                .agent_search_text
                .contains("GUARDIAN_REVIEW_SENTINEL")
        );
    }

    /// A load counts progress in transcripts, so parsing a session announces
    /// its own rollout and each sub-agent rollout, nested ones included.
    #[test]
    fn parsing_session_announces_each_rollout_it_reads() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        write_subagent_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );
        let discovered = CodexStorage
            .discover(&sessions_root(home.path()), &SystemLister)
            .unwrap();
        let announced = std::sync::atomic::AtomicUsize::new(0);

        parser::process_session_file(
            crate::history::FOR_FIXTURES,
            &discovered.stubs[0],
            &codex::CODEX_ROLLOUT,
            None,
            &|| {
                announced.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            },
            &TestClock::default(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(announced.into_inner(), 3);
    }

    #[test]
    fn row_leaves_out_discarded_turns_sub_agents_and_threads_beneath_them() {
        use crate::history::environment::test_support::load_rows;

        let home = tempfile::tempdir().unwrap();
        let cache_base = tempfile::tempdir().unwrap();
        let thread = codex::test_support::write_edited_thread_with_subagents(home.path(), THREAD);
        let storage = crate::history::provider::storage::RootedStorage {
            inner: CodexStorage,
            root: sessions_root(home.path()),
        };
        let mut kept_only = CodexStorage
            .discover(&storage.root, &SystemLister)
            .unwrap()
            .stubs[0]
            .clone();
        kept_only.subagents = vec![thread.kept.clone()];
        let kept_only = parser::process_session_file(
            crate::history::FOR_FIXTURES,
            &kept_only,
            &codex::CODEX_ROLLOUT,
            None,
            &|| {},
            &TestClock::default(),
        )
        .unwrap()
        .unwrap()
        .row;

        let parsed = load_rows(&storage, cache_base.path());
        let restored = load_rows(&storage, cache_base.path());

        let [parsed] = parsed.as_slice() else {
            panic!("the first load lists one session, not {}", parsed.len());
        };
        assert_eq!(
            parsed.load_held_content().unwrap().row.agent_search_text,
            kept_only.agent_search_text
        );
        let [restored] = restored.as_slice() else {
            panic!("the second load lists one session, not {}", restored.len());
        };
        assert!(
            restored.cached_session.is_some(),
            "the second load restores the session from the cache"
        );
        for row in [parsed, restored] {
            assert_eq!(row.subagents, vec![thread.kept.clone()]);
            assert_eq!(row.message_count, kept_only.message_count);
        }
    }

    #[test]
    fn discarded_turns_sub_agent_opens_by_its_id_and_is_deleted_with_thread() {
        let home = tempfile::tempdir().unwrap();
        let thread = codex::test_support::write_edited_thread_with_subagents(home.path(), THREAD);

        let opened = resolved_stub(home.path(), codex::test_support::DISCARDED_SUBAGENT).unwrap();
        assert_eq!(opened.locator, thread.discarded);
        assert_eq!(opened.subagents, vec![thread.nested.clone()]);
        let nested = resolved_stub(home.path(), codex::test_support::NESTED_SUBAGENT).unwrap();
        assert_eq!(nested.locator, thread.nested);

        let deleted = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &thread.newest)
            .unwrap();

        assert_eq!(deleted.subagent_sessions, 5);
        let session_files = [&thread.root, &thread.first_edit, &thread.newest];
        for file in session_files.into_iter().cloned().chain(thread.subagents()) {
            assert!(!file.exists(), "left {}", file.display());
        }
    }

    #[cfg(windows)]
    #[test]
    fn locked_rollout_outside_chain_leaves_row_uncached_with_its_earlier_turns() {
        use std::os::windows::fs::OpenOptionsExt;

        let home = tempfile::tempdir().unwrap();
        let thread = codex::test_support::write_edited_thread_with_subagents(home.path(), THREAD);
        let root = sessions_root(home.path());
        let stub = CodexStorage.discover(&root, &SystemLister).unwrap().stubs[0].clone();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&thread.first_edit)
            .unwrap();

        let row = CodexStorage
            .parse_session(
                crate::history::FOR_FIXTURES,
                &stub,
                &root,
                None,
                &|| {},
                &TestClock::default(),
            )
            .unwrap()
            .unwrap()
            .row;

        assert!(row.has_transient_read_error, "the row is read again");
        assert!(!row.is_missing_earlier_turns);
        assert!(
            row.full_text.contains("alpha"),
            "the root's turn before the edit"
        );
        assert!(
            row.subagents.contains(&thread.outside_chain),
            "its sub-agent shows until the rollout can be read"
        );
    }

    /// A `thread_spawn` rollout whose parent is not on disk is still the only
    /// record of its conversation, so it lists as a session.
    #[test]
    fn sub_agent_thread_whose_parent_is_absent_lists_as_session() {
        let home = tempfile::tempdir().unwrap();
        let orphan =
            write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let nested = write_subagent_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );

        let discovered = CodexStorage
            .discover(&sessions_root(home.path()), &SystemLister)
            .unwrap();

        assert_eq!(discovered.stubs.len(), 1);
        assert_eq!(discovered.stubs[0].locator, orphan);
        assert_eq!(discovered.stubs[0].subagents, vec![nested]);
    }

    /// A sub-agent thread keeps writing after its parent's last record; the
    /// row must pick that up without the parent's file changing.
    #[test]
    fn sub_agent_thread_that_grows_after_its_parent_invalidates_row() {
        use crate::history::environment::test_support::load_rows;

        let home = tempfile::tempdir().unwrap();
        let cache_base = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let subagent = rollout_path(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD);
        std::fs::copy(fixture("subagent.jsonl"), &subagent).unwrap();
        let storage = crate::history::provider::storage::RootedStorage {
            inner: CodexStorage,
            root: sessions_root(home.path()),
        };
        let first = load_rows(&storage, cache_base.path());
        assert_eq!(first.len(), 1);
        let first_text = first[0]
            .load_held_content()
            .unwrap()
            .row
            .agent_search_text
            .clone();
        assert!(first_text.contains("child answer searchable"));
        assert!(!first_text.contains("later sub-agent answer"));

        let mut grown = std::fs::OpenOptions::new()
            .append(true)
            .open(&subagent)
            .unwrap();
        writeln!(
            grown,
            "{}",
            concat!(
                "{\"timestamp\":\"2026-08-02T10:00:07.000Z\",\"type\":\"response_item\",",
                "\"payload\":{\"type\":\"message\",\"role\":\"assistant\",",
                "\"content\":[{\"type\":\"output_text\",\"text\":\"later sub-agent answer\"}]}}",
            )
        )
        .unwrap();
        drop(grown);

        let second = load_rows(&storage, cache_base.path());
        assert!(
            second[0]
                .load_held_content()
                .unwrap()
                .row
                .agent_search_text
                .contains("later sub-agent answer"),
            "the fingerprint spans the sub-agent, so its growth reads the session again"
        );
    }

    const GUARDIAN_THREAD: &str = "019f0000-0000-7000-8000-00000000000f";
    const GUARDIAN_SOURCE: &str = r#"{"subagent":{"other":"guardian"}}"#;

    /// The `source` column of a `thread_spawn` row, as Codex 0.150 and later
    /// write it.
    fn thread_spawn_source(parent_thread_id: &str) -> String {
        json!({"subagent": {"thread_spawn": {"parent_thread_id": parent_thread_id, "depth": 1}}})
            .to_string()
    }

    /// Codex's `state_5.sqlite`, restricted to the tables this provider
    /// reads, transcribed from a database at the migration the reader is
    /// pinned at, less the two `REFERENCES` clauses naming tables that are
    /// not transcribed. Transcribed rather than approximated: the schema
    /// moves with every Codex release.
    mod state_database {
        use super::super::{
            NEWEST_VERIFIED_MIGRATION, STATE_DATABASE_FILENAME, path_within_sessions_tree,
        };
        use crate::history::format::codex::RolloutFileName;
        use rusqlite::Connection;
        use std::path::{Path, PathBuf};

        pub(super) fn create(home: &Path) -> Connection {
            let connection = Connection::open(home.join(STATE_DATABASE_FILENAME)).unwrap();
            connection
                .pragma_update(None, "journal_mode", "WAL")
                .unwrap();
            connection
                .execute_batch(
                    r#"
                    CREATE TABLE _sqlx_migrations (
                        version BIGINT PRIMARY KEY,
                        description TEXT NOT NULL,
                        installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                        success BOOLEAN NOT NULL,
                        checksum BLOB NOT NULL,
                        execution_time BIGINT NOT NULL
                    );
                    CREATE TABLE threads (
                        id TEXT PRIMARY KEY,
                        rollout_path TEXT NOT NULL,
                        created_at INTEGER NOT NULL,
                        updated_at INTEGER NOT NULL,
                        source TEXT NOT NULL,
                        model_provider TEXT NOT NULL,
                        cwd TEXT NOT NULL,
                        title TEXT NOT NULL,
                        sandbox_policy TEXT NOT NULL,
                        approval_mode TEXT NOT NULL,
                        tokens_used INTEGER NOT NULL DEFAULT 0,
                        has_user_event INTEGER NOT NULL DEFAULT 0,
                        archived INTEGER NOT NULL DEFAULT 0,
                        archived_at INTEGER,
                        git_sha TEXT,
                        git_branch TEXT,
                        git_origin_url TEXT,
                        cli_version TEXT NOT NULL DEFAULT '',
                        first_user_message TEXT NOT NULL DEFAULT '',
                        agent_nickname TEXT,
                        agent_role TEXT,
                        memory_mode TEXT NOT NULL DEFAULT 'enabled',
                        model TEXT,
                        reasoning_effort TEXT,
                        agent_path TEXT,
                        created_at_ms INTEGER,
                        updated_at_ms INTEGER,
                        thread_source TEXT,
                        preview TEXT NOT NULL DEFAULT '',
                        recency_at INTEGER NOT NULL DEFAULT 0,
                        recency_at_ms INTEGER NOT NULL DEFAULT 0,
                        history_mode TEXT NOT NULL DEFAULT 'legacy',
                        name TEXT,
                        is_pinned INTEGER NOT NULL DEFAULT 0,
                        thread_section_id TEXT,
                        section_position INTEGER,
                        section_entered_at_ms INTEGER,
                        project_id TEXT,
                        originator TEXT,
                        daybreak_enabled BOOLEAN,
                        creator_user_id TEXT,
                        creator_account_id TEXT
                    );
                    CREATE TABLE thread_spawn_edges (
                        parent_thread_id TEXT NOT NULL,
                        child_thread_id TEXT NOT NULL PRIMARY KEY,
                        status TEXT NOT NULL
                    );
                    "#,
                )
                .unwrap();
            insert_migration(
                &connection,
                NEWEST_VERIFIED_MIGRATION,
                "thread attachment reverse lookup",
            );
            connection
        }

        pub(super) fn insert_migration(connection: &Connection, version: i64, description: &str) {
            connection
                .execute(
                    "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                     VALUES (?1, ?2, 1, X'', 0)",
                    rusqlite::params![version, description],
                )
                .unwrap();
        }

        /// A `threads` row for the thread `rollout` is named for, with
        /// `rollout_path` naming the file under another machine's Codex
        /// home, as a copied home's database does.
        pub(super) fn insert_thread(connection: &Connection, rollout: &Path, source: &str) {
            let thread_id = RolloutFileName::parse_path(rollout)
                .unwrap()
                .thread_id
                .to_owned();
            let filed_elsewhere = PathBuf::from("/elsewhere/.codex/sessions")
                .join(path_within_sessions_tree(rollout).unwrap());
            connection
                .execute(
                    "INSERT INTO threads (id, rollout_path, created_at, updated_at, source,
                                          model_provider, cwd, title, sandbox_policy, approval_mode)
                     VALUES (?1, ?2, 0, 0, ?3, 'openai', '/tmp/project', '', 'read-only', 'never')",
                    rusqlite::params![thread_id, filed_elsewhere.to_string_lossy(), source],
                )
                .unwrap();
        }

        pub(super) fn insert_edge(
            connection: &Connection,
            parent_thread_id: &str,
            child_thread_id: &str,
        ) {
            connection
                .execute(
                    "INSERT INTO thread_spawn_edges (parent_thread_id, child_thread_id, status)
                     VALUES (?1, ?2, 'open')",
                    [parent_thread_id, child_thread_id],
                )
                .unwrap();
        }
    }

    /// Each listed session's transcript with its sub-agent transcripts, in
    /// transcript order.
    fn listed_sessions(discovered: &DiscoveredSessions) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let mut sessions = discovered
            .stubs
            .iter()
            .map(|stub| (stub.locator.clone(), stub.subagents.clone()))
            .collect::<Vec<_>>();
        sessions.sort();
        sessions
    }

    fn discover(home: &Path) -> DiscoveredSessions {
        CodexStorage
            .discover(&sessions_root(home), &SystemLister)
            .unwrap()
    }

    /// A session, its sub-agent thread, a nested sub-agent and a Guardian
    /// review of the session, each with a `threads` row and the sub-agents
    /// with edges. The sub-agent rollouts carry session headers, so the
    /// rollout headers would list three sessions.
    struct IndexedFamily {
        thread: PathBuf,
        subagent: PathBuf,
        nested: PathBuf,
    }

    fn indexed_family(home: &Path) -> IndexedFamily {
        let thread = write_rollout(home, "2026-08-18T09-00-00", THREAD);
        let subagent = write_rollout(home, "2026-08-18T09-10-00", SUBAGENT_THREAD);
        let nested = write_rollout(home, "2026-08-19T10-00-00", NESTED_SUBAGENT_THREAD);
        let review = rollout_path(home, "2026-08-19T11-00-00", GUARDIAN_THREAD);
        codex::test_support::write_guardian_rollout(&review, GUARDIAN_THREAD, THREAD);
        let connection = state_database::create(home);
        state_database::insert_thread(&connection, &thread, "cli");
        state_database::insert_thread(&connection, &subagent, &thread_spawn_source(THREAD));
        state_database::insert_thread(&connection, &nested, &thread_spawn_source(SUBAGENT_THREAD));
        state_database::insert_thread(&connection, &review, GUARDIAN_SOURCE);
        state_database::insert_edge(&connection, THREAD, SUBAGENT_THREAD);
        state_database::insert_edge(&connection, SUBAGENT_THREAD, NESTED_SUBAGENT_THREAD);
        IndexedFamily {
            thread,
            subagent,
            nested,
        }
    }

    #[test]
    fn database_lists_each_session_with_its_sub_agent_threads() {
        let home = tempfile::tempdir().unwrap();
        let family = indexed_family(home.path());

        let discovered = discover(home.path());

        assert_eq!(
            listed_sessions(&discovered),
            vec![(family.thread, vec![family.subagent, family.nested])],
            "an absolute rollout_path re-roots onto the sessions tree"
        );
        assert_eq!(discovered.skipped, 1, "the Guardian row is skipped");
        assert_eq!(
            discovered.ignored,
            vec![IgnoredSessions {
                count: 0,
                reason: COMPRESSED_SESSIONS_UNSUPPORTED,
            }]
        );
    }

    /// The same exception the rollout headers make: a sub-agent thread's ID
    /// opens the thread as a session of its own, a Guardian review's opens
    /// nothing.
    #[test]
    fn thread_id_resolves_through_database() {
        let home = tempfile::tempdir().unwrap();
        let family = indexed_family(home.path());

        let by_id = resolved_stub(home.path(), SUBAGENT_THREAD).unwrap();

        assert_eq!(by_id.locator, family.subagent);
        assert_eq!(by_id.subagents, vec![family.nested]);
        assert_eq!(
            resolved_stub(home.path(), GUARDIAN_THREAD),
            None,
            "a Guardian review's ID resolves to nothing"
        );
    }

    /// One corpus row reads `unknown` with an edge: the edge decides.
    #[test]
    fn row_edge_names_as_sub_agent_is_one_whatever_its_source_holds() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let unknown = write_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD);
        let interactive = write_rollout(home.path(), "2026-08-18T09-20-00", OTHER_THREAD);
        let connection = state_database::create(home.path());
        state_database::insert_thread(&connection, &parent, "cli");
        state_database::insert_thread(&connection, &unknown, "unknown");
        state_database::insert_thread(&connection, &interactive, "cli");
        state_database::insert_edge(&connection, THREAD, SUBAGENT_THREAD);
        state_database::insert_edge(&connection, THREAD, OTHER_THREAD);
        drop(connection);

        assert_eq!(
            listed_sessions(&discover(home.path())),
            vec![(parent, vec![unknown, interactive])]
        );
    }

    /// A `thread_spawn` row is the only record of its conversation when its
    /// parent has no row, or when no edge names it: it lists as a session.
    #[test]
    fn thread_spawn_row_with_no_parent_row_or_no_edge_is_session() {
        let home = tempfile::tempdir().unwrap();
        let orphan =
            write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let nested = write_subagent_rollout(
            home.path(),
            "2026-08-19T10-00-00",
            NESTED_SUBAGENT_THREAD,
            SUBAGENT_THREAD,
        );
        let edgeless =
            write_subagent_rollout(home.path(), "2026-08-19T11-00-00", OTHER_THREAD, THREAD);
        let connection = state_database::create(home.path());
        state_database::insert_thread(&connection, &orphan, &thread_spawn_source(THREAD));
        state_database::insert_thread(&connection, &nested, &thread_spawn_source(SUBAGENT_THREAD));
        state_database::insert_thread(&connection, &edgeless, &thread_spawn_source(THREAD));
        state_database::insert_edge(&connection, THREAD, SUBAGENT_THREAD);
        state_database::insert_edge(&connection, SUBAGENT_THREAD, NESTED_SUBAGENT_THREAD);
        drop(connection);

        assert_eq!(
            listed_sessions(&discover(home.path())),
            vec![(orphan, vec![nested]), (edgeless, vec![])]
        );
    }

    #[test]
    fn row_whose_rollout_is_absent_is_dropped_and_compressed_one_is_counted() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let gone = rollout_path(home.path(), "2026-08-19T10-00-00", OTHER_THREAD);
        write_compressed_rollout(home.path(), "2026-08-01T10-00-00", SUBAGENT_THREAD);
        let compressed = rollout_path(home.path(), "2026-08-01T10-00-00", SUBAGENT_THREAD);
        let connection = state_database::create(home.path());
        for rollout in [&parent, &gone, &compressed] {
            state_database::insert_thread(&connection, rollout, "cli");
        }
        drop(connection);

        let discovered = discover(home.path());

        assert_eq!(listed_sessions(&discovered), vec![(parent, vec![])]);
        assert_eq!(
            discovered.ignored,
            vec![IgnoredSessions {
                count: 1,
                reason: COMPRESSED_SESSIONS_UNSUPPORTED,
            }]
        );
        assert_eq!(discovered.skipped, 0);
    }

    #[test]
    fn rollout_with_no_threads_row_is_not_listed() {
        let home = tempfile::tempdir().unwrap();
        let listed = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        write_rollout(home.path(), "2026-08-19T10-00-00", OTHER_THREAD);
        let connection = state_database::create(home.path());
        state_database::insert_thread(&connection, &listed, "cli");
        drop(connection);

        assert_eq!(
            listed_sessions(&discover(home.path())),
            vec![(listed, vec![])]
        );
    }

    /// The reason and detail of the failure to list `home`.
    fn discover_failure(home: &Path) -> (SessionDatabaseFailure, String) {
        match CodexStorage.discover(&sessions_root(home), &SystemLister) {
            Err(AppError::SessionListUnreadable { reason, detail }) => (reason, detail),
            other => panic!("expected an unusable database, got {other:?}"),
        }
    }

    /// An older Codex, or a copied tree, has no database; the headers are
    /// the list then.
    #[test]
    fn absent_database_lists_from_rollout_headers() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let subagent =
            write_subagent_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD);
        let review = rollout_path(home.path(), "2026-08-19T11-00-00", GUARDIAN_THREAD);
        codex::test_support::write_guardian_rollout(&review, GUARDIAN_THREAD, THREAD);

        let discovered = discover(home.path());

        assert_eq!(listed_sessions(&discovered), vec![(parent, vec![subagent])]);
        assert_eq!(discovered.skipped, 1);
    }

    /// A present database is the list, or the load fails: reading the
    /// headers whenever the database could not be used would list different
    /// sessions between launches.
    #[test]
    fn present_database_that_cannot_be_opened_or_read_fails_load() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let database = home.path().join(STATE_DATABASE_FILENAME);

        std::fs::create_dir(&database).unwrap();
        let (reason, detail) = discover_failure(home.path());
        assert_eq!(
            reason,
            SessionDatabaseFailure::CannotBeOpened,
            "a directory in the database's place"
        );
        assert!(detail.contains(STATE_DATABASE_FILENAME), "{detail}");

        std::fs::remove_dir(&database).unwrap();
        std::fs::write(&database, "not sqlite at all").unwrap();
        assert_eq!(
            discover_failure(home.path()).0,
            SessionDatabaseFailure::CannotBeRead,
            "a file that is not a database"
        );

        std::fs::remove_file(&database).unwrap();
        Connection::open(&database)
            .unwrap()
            .execute_batch("CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY)")
            .unwrap();
        assert_eq!(
            discover_failure(home.path()).0,
            SessionDatabaseFailure::CannotBeRead,
            "a database without the tables"
        );
    }

    /// Codex holds the database while it writes. The reader waits the busy
    /// timeout for the lock, then fails as locked rather than reading the
    /// headers.
    #[test]
    fn locked_database_fails_load_as_locked_after_busy_wait() {
        let home = tempfile::tempdir().unwrap();
        let rollout = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let connection = state_database::create(home.path());
        state_database::insert_thread(&connection, &rollout, "cli");
        drop(connection);
        let writer = Connection::open(home.path().join(STATE_DATABASE_FILENAME)).unwrap();
        writer
            .pragma_update(None, "locking_mode", "EXCLUSIVE")
            .unwrap();
        writer
            .execute("UPDATE threads SET title = 'held'", [])
            .unwrap();

        let failure = CodexThreadIndex::under_tree(
            &home.path().join("sessions"),
            None,
            Duration::from_millis(50),
            &SystemLister,
        );

        match failure {
            Err(AppError::SessionListUnreadable { reason, .. }) => {
                assert_eq!(reason, SessionDatabaseFailure::Locked);
            }
            Err(other) => panic!("expected a locked database, got {other}"),
            Ok(index) => panic!(
                "expected a locked database, got an index of {} threads",
                index.parent_of.len()
            ),
        }
    }

    /// A database whose rows all name absent rollouts describes another
    /// tree, so the load fails.
    #[test]
    fn database_whose_rows_all_name_missing_files_fails_load() {
        let home = tempfile::tempdir().unwrap();
        write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let gone = rollout_path(home.path(), "2026-08-19T10-00-00", OTHER_THREAD);
        let connection = state_database::create(home.path());
        state_database::insert_thread(&connection, &gone, "cli");
        drop(connection);

        assert_eq!(
            discover_failure(home.path()).0,
            SessionDatabaseFailure::NamesNoSessionFile
        );
    }

    #[test]
    fn database_beyond_pin_warns_of_newer_migration_and_is_still_read() {
        let home = tempfile::tempdir().unwrap();
        let parent = write_rollout(home.path(), "2026-08-18T09-00-00", THREAD);
        let subagent = write_rollout(home.path(), "2026-08-18T09-10-00", SUBAGENT_THREAD);
        let connection = state_database::create(home.path());
        state_database::insert_thread(&connection, &parent, "cli");
        state_database::insert_thread(&connection, &subagent, &thread_spawn_source(THREAD));
        state_database::insert_edge(&connection, THREAD, SUBAGENT_THREAD);
        assert_eq!(
            newest_unverified_migration(&connection),
            None,
            "a database at the pin has nothing to report"
        );

        let newer = NEWEST_VERIFIED_MIGRATION + 1;
        state_database::insert_migration(&connection, newer, "from the future");
        assert_eq!(
            newest_unverified_migration(&connection),
            Some(newer.to_string())
        );
        assert_eq!(
            listed_sessions(&discover(home.path())),
            vec![(parent, vec![subagent])],
            "the sub-agent rollout carries a session header, so only the database lists one session"
        );

        connection
            .execute("DROP TABLE _sqlx_migrations", [])
            .unwrap();
        assert_eq!(
            newest_unverified_migration(&connection),
            None,
            "a database from before the journal is older than the pin, not newer"
        );
    }

    /// The rollouts a delete of `thread` removes, and one it leaves.
    struct DeletableFamily {
        /// The thread's newest rollout, the one a `threads` row names.
        thread: PathBuf,
        /// A rollout of the thread an undo superseded; the tree alone
        /// names it.
        superseded_rollout: PathBuf,
        subagent: PathBuf,
        nested: PathBuf,
        /// A Guardian review of the thread.
        review: PathBuf,
        unrelated: PathBuf,
    }

    fn deletable_family(home: &Path) -> DeletableFamily {
        let review = rollout_path(home, "2026-08-19T11-00-00", GUARDIAN_THREAD);
        codex::test_support::write_guardian_rollout(&review, GUARDIAN_THREAD, THREAD);
        DeletableFamily {
            superseded_rollout: write_rollout(home, "2026-08-18T09-00-00", THREAD),
            thread: write_rollout(
                home,
                "2026-08-19T10-00-00",
                &format!("{THREAD}_{OTHER_THREAD}"),
            ),
            subagent: write_subagent_rollout(home, "2026-08-18T09-10-00", SUBAGENT_THREAD, THREAD),
            nested: write_subagent_rollout(
                home,
                "2026-08-19T10-00-00",
                NESTED_SUBAGENT_THREAD,
                SUBAGENT_THREAD,
            ),
            review,
            unrelated: write_rollout(home, "2026-08-19T12-00-00", OTHER_THREAD),
        }
    }

    /// Every rollout left under `home`, relative to it.
    fn surviving_rollouts(home: &Path) -> Vec<PathBuf> {
        walk::jsonl_files_at_depth(
            &SystemLister,
            &home.join("sessions"),
            codex::SESSIONS_TREE_DEPTH,
        )
        .unwrap()
        .into_iter()
        .map(|rollout| rollout.strip_prefix(home).unwrap().to_path_buf())
        .collect()
    }

    /// Delete reads the threads beneath the target from the same index the
    /// list does, so a present database it cannot read stops the delete
    /// before any file is removed.
    #[test]
    fn delete_with_present_database_it_cannot_read_removes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let family = deletable_family(home.path());
        std::fs::write(
            home.path().join(STATE_DATABASE_FILENAME),
            "not sqlite at all",
        )
        .unwrap();
        let before = surviving_rollouts(home.path());

        let failure = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &family.thread)
            .unwrap_err();

        assert!(
            matches!(
                failure,
                AppError::SessionListUnreadable {
                    reason: SessionDatabaseFailure::CannotBeRead,
                    ..
                }
            ),
            "{failure}"
        );
        assert_eq!(surviving_rollouts(home.path()), before);
    }

    /// The database names one rollout per thread and no parent for a
    /// Guardian review; a delete through it must still remove the superseded
    /// rollout and the review, as a delete through the rollout headers does.
    #[test]
    fn delete_through_database_removes_same_files_as_delete_through_headers() {
        let with_database = tempfile::tempdir().unwrap();
        let headers_only = tempfile::tempdir().unwrap();
        let indexed = deletable_family(with_database.path());
        let walked = deletable_family(headers_only.path());
        let connection = state_database::create(with_database.path());
        state_database::insert_thread(&connection, &indexed.thread, "cli");
        state_database::insert_thread(&connection, &indexed.subagent, &thread_spawn_source(THREAD));
        state_database::insert_thread(
            &connection,
            &indexed.nested,
            &thread_spawn_source(SUBAGENT_THREAD),
        );
        state_database::insert_thread(&connection, &indexed.review, GUARDIAN_SOURCE);
        state_database::insert_thread(&connection, &indexed.unrelated, "cli");
        state_database::insert_edge(&connection, THREAD, SUBAGENT_THREAD);
        state_database::insert_edge(&connection, SUBAGENT_THREAD, NESTED_SUBAGENT_THREAD);
        drop(connection);

        let deleted_through_database = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &indexed.thread)
            .unwrap();
        let deleted_through_headers = CodexProvider
            .delete_session(crate::history::FOR_FIXTURES, &walked.thread)
            .unwrap();

        assert_eq!(deleted_through_database, deleted_through_headers);
        assert_eq!(
            deleted_through_database,
            Deleted {
                stored: Stored::SessionFiles(2),
                subagent_sessions: 3,
            }
        );
        assert!(
            !indexed.superseded_rollout.exists(),
            "the database names no superseded rollout; the tree does"
        );
        assert_eq!(
            surviving_rollouts(with_database.path()),
            surviving_rollouts(headers_only.path())
        );
        assert_eq!(
            surviving_rollouts(with_database.path()),
            vec![
                indexed
                    .unrelated
                    .strip_prefix(with_database.path())
                    .unwrap()
            ]
        );
    }
}
