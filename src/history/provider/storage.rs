//! Providers that keep whole session transcripts under one or more roots.

use super::walk::{DirectoryLister, SystemLister};
use super::{FullRead, NoLinks, RootEnvironment, SessionRoot, ThreadLinker, TranscriptReader};
use crate::cli::DebugLevel;
use crate::clock::Clock;
use crate::error::Result;
use crate::history::fingerprint::CachedFingerprint;
use crate::history::parser::ParsedSession;
use crate::history::{FilterTerm, ParsePermit, Source};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The stub of the session `session_id` names, under the root that holds it,
/// as [`SessionIdResolver::resolve_session_id`](super::SessionIdResolver::resolve_session_id)
/// answers. The cache-or-parse step needs the root beside the stub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSession {
    pub root: SessionRoot,
    pub stub: SessionStub,
}

/// A provider's identity in the session cache database.
///
/// Both fields are a compatibility contract with caches users already have.
/// `directory` keys the provider's sessions in the database, and names the
/// folder under `~/.cache/rearview` that releases before the database kept
/// the provider's cache files in. `schema_version` versions what the
/// database records of each session: a bump makes the next load read every
/// session of the provider again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionCache {
    pub directory: &'static str,
    pub schema_version: u32,
}

/// What discovery reports about one session before it is parsed.
///
/// The load loop consumes stubs as given: it never stats, opens, or interprets
/// a locator itself, which is what lets a provider back a session with
/// something other than a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStub {
    /// Where the session lives, in whatever encoding the provider's own
    /// format, launcher, rename and delete understand. A file path for
    /// file-backed providers. Its final component names the session and feeds
    /// the agent CLI's reference digests, so it must be stable and meaningful.
    pub locator: PathBuf,
    /// The locators of every sub-agent transcript the session's agent wrote
    /// for a sub-agent thread, nested ones flattened, in the order the
    /// viewer shows them. Each parses in the session's own format and is
    /// merged into the session at parse time; none is a session of its own.
    pub subagents: Vec<PathBuf>,
    /// Cache entry key, stable while the session stays under this root.
    /// File providers use the locator relative to the root.
    pub cache_key: String,
    /// See [`Fingerprint::spanning`].
    pub fingerprint: Fingerprint,
}

/// The sessions found under one root: the stubs to load, and the ones the
/// provider ignores.
#[derive(Clone, Debug)]
pub struct DiscoveredSessions {
    pub stubs: Vec<SessionStub>,
    /// One entry per reason the provider ignores sessions for, counts of
    /// zero included.
    pub ignored: Vec<IgnoredSessions>,
    /// Transcripts the root holds that are neither sessions nor sub-agent
    /// transcripts of one — threads the agent ran for itself, which its own
    /// list excludes too. Not reported to the user as ignored, since they are
    /// not sessions the user started; the load reports the count under
    /// `--debug`.
    pub skipped: usize,
    /// Directories under the root that could not be listed;
    /// [`ListedFor`] states what each leaves out of `stubs`. The load
    /// reports each under `--debug`.
    pub unreadable_directories: Vec<UnreadableDirectory>,
}

impl DiscoveredSessions {
    /// Every session found is loaded.
    pub fn complete(stubs: Vec<SessionStub>) -> Self {
        Self {
            stubs,
            ignored: Vec::new(),
            skipped: 0,
            unreadable_directories: Vec::new(),
        }
    }
}

/// A directory discovery could not list, with the error listing it raised.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnreadableDirectory {
    pub path: PathBuf,
    pub error: String,
    pub listed_for: ListedFor,
}

/// The transcripts discovery lists a directory to find.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListedFor {
    /// Sessions: the sessions in a directory that cannot be listed are
    /// missing from the stubs.
    Sessions,
    /// One session's sub-agent transcripts: while the directory cannot be
    /// listed, the session's stub doesn't include them.
    SubagentTranscripts,
}

impl ListedFor {
    /// The words a warning prints for the transcripts.
    pub fn noun(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::SubagentTranscripts => "sub-agent transcripts",
        }
    }
}

/// Sessions a root holds that the provider ignores, with the reason in the
/// user's words.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IgnoredSessions {
    pub count: usize,
    /// A fixed phrase the provider owns, `compressed sessions unsupported`;
    /// the core shows it and never matches on it.
    pub reason: &'static str,
}

impl IgnoredSessions {
    /// The list's term for these sessions,
    /// `Codex │ 12 ignored: compressed sessions unsupported`, or `None` when
    /// the count is zero.
    pub fn filter_term(&self, source: Source) -> Option<FilterTerm> {
        (self.count > 0).then(|| {
            FilterTerm::new(
                source.display_label(),
                format!("{} ignored: {}", self.count, self.reason),
            )
        })
    }
}

/// Change detector: a cached session is reused while its fingerprint is
/// unchanged. Deliberately the `(size, mtime)` pair the cache already stores,
/// so caches written before this type existed stay valid.
///
/// The fields need not come from a filesystem — a database-backed provider can
/// derive them from content (total payload bytes, newest row timestamp) — but
/// a session with no `modified` is parsed on every load rather than cached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fingerprint {
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl Fingerprint {
    /// The fingerprint of a session discovery didn't list, such as a cached
    /// session under a directory discovery couldn't list.
    pub const UNKNOWN: Self = Self {
        size: 0,
        modified: None,
    };

    /// What a cache entry for this session would be stamped with, or `None`
    /// when discovery reported no `modified` and there is nothing to validate
    /// a later entry against.
    pub fn stamp(&self) -> Option<CachedFingerprint> {
        Some(CachedFingerprint::of(self.size, self.modified?))
    }

    /// One fingerprint over a session and its sub-agent transcripts: the sizes
    /// summed and the newest `modified`, so the `(size, mtime)` stamp changes
    /// when any of them does. A session with no `modified` of its own stays
    /// uncacheable whatever its sub-agents report.
    pub fn spanning(session: Self, subagents: impl IntoIterator<Item = Self>) -> Self {
        let mut spanned = session;
        for subagent in subagents {
            spanned.size += subagent.size;
            spanned.modified = match (spanned.modified, subagent.modified) {
                (Some(newest), Some(candidate)) => Some(newest.max(candidate)),
                (newest, _) => newest,
            };
        }
        spanned
    }
}

/// A session's user-visible name, when the agent stores it outside the
/// transcript itself.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionTitle {
    /// Chosen by the user; restores as the conversation's custom title.
    Custom(String),
    /// Generated by the agent; restores as the conversation's summary.
    Generated(String),
}

/// A session's custom title and summary.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TitleAndSummary {
    pub custom_title: Option<String>,
    pub summary: Option<String>,
}

impl TitleAndSummary {
    /// The title and summary a session shows: those of `copy`, its row or
    /// transcript, unless its agent keeps a title outside the transcript.
    /// `external`, that title, then replaces both: a custom one sets the
    /// title, a generated one the summary.
    pub fn shown(copy: &Self, external: Option<&SessionTitle>) -> Self {
        match external {
            Some(SessionTitle::Custom(title)) => Self {
                custom_title: Some(title.clone()),
                summary: None,
            },
            Some(SessionTitle::Generated(title)) => Self {
                custom_title: None,
                summary: Some(title.clone()),
            },
            None => copy.clone(),
        }
    }
}

/// A provider's discovery and parse of the sessions under its roots.
pub trait SessionStorage: Sync {
    /// Whose sessions these are. A redirected root can hold a sibling agent's
    /// transcripts, so the load loop keeps only what this source claims — and
    /// stamping, caching and diagnostics all follow from here rather than from a
    /// second argument that could disagree.
    fn source(&self) -> Source;

    fn cache(&self) -> SessionCache;

    /// Every root this provider stores sessions under, in the order they
    /// should be searched, as resolved from `environment`. Read only the
    /// variables the provider's
    /// [`storage_env_vars`](super::SessionProvider::storage_env_vars) lists.
    fn roots_in(&self, environment: &RootEnvironment) -> Result<Vec<SessionRoot>>;

    /// Every session under `root`, as stubs the load loop consumes without
    /// touching the sessions themselves, and what the root holds that this
    /// provider ignores. Every directory is listed through `lister`.
    ///
    /// There is deliberately no default: how sessions are arranged inside a
    /// root is the provider's own knowledge. File-backed providers compose the
    /// helpers in [`walk`](super::walk), listing the directories that hold
    /// sessions through a [`DiscoveryLister`](super::walk::DiscoveryLister)
    /// over `lister`.
    fn discover(
        &self,
        root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions>;

    /// The stub of the session at `locator` under `root`, with its current
    /// fingerprint, for a session [`discover`](Self::discover) leaves out,
    /// such as a sub-agent opened by its ID. A read calls this when the
    /// root's discovery does not list `locator`. `None` when the session is
    /// gone, or when discovery lists every session the provider resolves.
    /// Every directory is listed through `lister`.
    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>>;

    /// Validate a non-file locator from metadata, without loading its body.
    /// Database providers can override this with their targeted lookup.
    fn current_fingerprint(
        &self,
        root: &SessionRoot,
        locator: &Path,
    ) -> Result<Option<CachedFingerprint>> {
        Ok(self
            .discover(root, &SystemLister)?
            .stubs
            .into_iter()
            .find(|stub| stub.locator == locator)
            .and_then(|stub| stub.fingerprint.stamp()))
    }

    /// Parse one session into a conversation, its sub-agent transcripts
    /// merged in, or the reason the list doesn't show a row for it, such as a
    /// locator holding nothing this provider recognises.
    ///
    /// `root` is supplied because the user can redirect a provider's session
    /// directory outside the agent's own tree, where transcripts may be written
    /// in a sibling agent's format.
    ///
    /// `on_transcript_read` is called once for each transcript read, the
    /// session's own and each sub-agent's, so a load can report progress
    /// inside a session with many sub-agents.
    ///
    /// A row without any time is dated `clock`'s current time. `permit`
    /// admits the parses.
    fn parse_session(
        &self,
        permit: ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<ParsedSession>;

    /// Titles stored beside the transcripts rather than in them, by session id.
    ///
    /// A rename that only rewrites such a sidecar leaves the session's
    /// fingerprint unchanged, so a cached session would keep its old name until
    /// the transcript itself changed. The load loop overlays these on every
    /// cache hit; a parse reads the sidecar itself. The default is for providers
    /// whose titles live in the transcript, where a rename already invalidates
    /// the cache.
    fn external_titles(&self, _root: &SessionRoot) -> HashMap<String, SessionTitle> {
        HashMap::new()
    }

    /// Remove the cache an earlier release kept for this provider in another
    /// layout under `cache_base`, for the roots `environment` names. The load
    /// loop calls this after every load, warm loads included, so it must cost
    /// little once the old cache is gone. The default is for providers whose
    /// cache never moved.
    fn remove_superseded_cache(&self, _cache_base: &Path, _environment: &RootEnvironment) {}

    /// The reader that resumes a read of one of this provider's transcripts.
    /// The default reads every changed transcript whole; a provider
    /// overrides it once its format can resume.
    fn transcript_reader(&self) -> &dyn TranscriptReader {
        &FullRead
    }

    /// The linker a resumed read relinks this provider's sub-agent threads
    /// through. The default doesn't link any.
    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        &NoLinks
    }
}

/// A storage that answers as `inner` but pins its roots.
///
/// For tests of storages that resolve their roots from the process
/// environment, which tests must not touch. Extracted once codex, kimi and
/// opencode each carried a copy — the third copy their twin notes named as
/// the cue.
#[cfg(test)]
pub(crate) struct RootedStorage<S: SessionStorage> {
    pub(crate) inner: S,
    pub(crate) root: SessionRoot,
}

#[cfg(test)]
impl<S: SessionStorage> SessionStorage for RootedStorage<S> {
    fn source(&self) -> Source {
        self.inner.source()
    }

    fn cache(&self) -> SessionCache {
        self.inner.cache()
    }

    fn roots_in(&self, _environment: &RootEnvironment) -> Result<Vec<SessionRoot>> {
        Ok(vec![self.root.clone()])
    }

    fn discover(
        &self,
        root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        self.inner.discover(root, lister)
    }

    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>> {
        self.inner
            .rediscover_unlisted_session(root, locator, lister)
    }

    fn parse_session(
        &self,
        permit: ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<ParsedSession> {
        self.inner
            .parse_session(permit, stub, root, debug_level, on_transcript_read, clock)
    }

    fn external_titles(&self, root: &SessionRoot) -> HashMap<String, SessionTitle> {
        self.inner.external_titles(root)
    }

    fn remove_superseded_cache(&self, cache_base: &Path, environment: &RootEnvironment) {
        self.inner.remove_superseded_cache(cache_base, environment)
    }

    fn transcript_reader(&self) -> &dyn TranscriptReader {
        self.inner.transcript_reader()
    }

    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        self.inner.thread_linker()
    }
}

/// `inner` with its roots resolved under `home`, as the user's environment
/// resolves them under the user's home, without any variable set.
#[cfg(test)]
pub(crate) struct StorageUnderHome<S: SessionStorage> {
    pub(crate) inner: S,
    pub(crate) home: PathBuf,
}

#[cfg(test)]
impl<S: SessionStorage> SessionStorage for StorageUnderHome<S> {
    fn source(&self) -> Source {
        self.inner.source()
    }

    fn cache(&self) -> SessionCache {
        self.inner.cache()
    }

    fn roots_in(&self, _environment: &RootEnvironment) -> Result<Vec<SessionRoot>> {
        let no_variables = |_: &str| None;
        self.inner.roots_in(&RootEnvironment::new(
            &no_variables,
            Some(self.home.clone()),
            Some(self.home.clone()),
        ))
    }

    fn discover(
        &self,
        root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        self.inner.discover(root, lister)
    }

    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>> {
        self.inner
            .rediscover_unlisted_session(root, locator, lister)
    }

    fn parse_session(
        &self,
        permit: ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<ParsedSession> {
        self.inner
            .parse_session(permit, stub, root, debug_level, on_transcript_read, clock)
    }

    fn external_titles(&self, root: &SessionRoot) -> HashMap<String, SessionTitle> {
        self.inner.external_titles(root)
    }

    fn remove_superseded_cache(&self, cache_base: &Path, environment: &RootEnvironment) {
        self.inner.remove_superseded_cache(cache_base, environment)
    }

    fn transcript_reader(&self) -> &dyn TranscriptReader {
        self.inner.transcript_reader()
    }

    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        self.inner.thread_linker()
    }
}

/// A storage that answers as `inner` from the roots it pins, with its parses
/// watched by a test through `watch`.
#[cfg(test)]
pub(crate) struct WatchedStorage {
    pub(crate) inner: &'static dyn SessionStorage,
    pub(crate) roots: Vec<SessionRoot>,
    pub(crate) watch: ParseWatch,
}

#[cfg(test)]
impl SessionStorage for WatchedStorage {
    fn source(&self) -> Source {
        self.inner.source()
    }

    fn cache(&self) -> SessionCache {
        self.inner.cache()
    }

    fn roots_in(&self, _environment: &RootEnvironment) -> Result<Vec<SessionRoot>> {
        Ok(self.roots.clone())
    }

    fn discover(
        &self,
        root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        self.inner.discover(root, lister)
    }

    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>> {
        self.inner
            .rediscover_unlisted_session(root, locator, lister)
    }

    fn parse_session(
        &self,
        permit: ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<ParsedSession> {
        self.watch.begin_parse(&stub.locator);
        let on_transcript_read = || {
            on_transcript_read();
            self.watch.end_transcript_read();
        };
        self.inner
            .parse_session(permit, stub, root, debug_level, &on_transcript_read, clock)
    }

    fn external_titles(&self, root: &SessionRoot) -> HashMap<String, SessionTitle> {
        self.inner.external_titles(root)
    }

    fn remove_superseded_cache(&self, cache_base: &Path, environment: &RootEnvironment) {
        self.inner.remove_superseded_cache(cache_base, environment)
    }

    fn transcript_reader(&self) -> &dyn TranscriptReader {
        self.inner.transcript_reader()
    }

    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        self.inner.thread_linker()
    }
}

/// The parses of [`WatchedStorage`]s, as a test watches them: the sessions
/// parsed, how many parses began after a moment the test marks, an action
/// run as each parse begins, an action run after each transcript read, and a
/// hold that keeps each parse from running until the test releases it.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct ParseWatch(std::sync::Arc<ParseWatchState>);

#[cfg(test)]
type ParseAction = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(test)]
#[derive(Default)]
struct ParseWatchState {
    parses: std::sync::Mutex<Vec<BegunParse>>,
    is_marked: std::sync::atomic::AtomicBool,
    action: std::sync::Mutex<Option<ParseAction>>,
    after_read: std::sync::Mutex<Option<ParseAction>>,
    is_held: std::sync::Mutex<bool>,
    released: std::sync::Condvar,
}

#[cfg(test)]
struct BegunParse {
    locator: std::path::PathBuf,
    is_after_mark: bool,
}

#[cfg(test)]
impl ParseWatch {
    /// Count every parse that begins from now on.
    pub(crate) fn mark(&self) {
        self.0
            .is_marked
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The parses that began after [`Self::mark`].
    pub(crate) fn parses_after_mark(&self) -> usize {
        self.sessions_parsed_after_mark().len()
    }

    /// The parses that began.
    pub(crate) fn parses_begun(&self) -> usize {
        self.0.parses.lock().unwrap().len()
    }

    /// The locator of each session whose parse began, once per parse,
    /// sorted.
    pub(crate) fn parsed_sessions(&self) -> Vec<std::path::PathBuf> {
        self.locators_parsed(|_| true)
    }

    /// [`Self::parsed_sessions`] for the parses that began after
    /// [`Self::mark`].
    pub(crate) fn sessions_parsed_after_mark(&self) -> Vec<std::path::PathBuf> {
        self.locators_parsed(|parse| parse.is_after_mark)
    }

    fn locators_parsed(
        &self,
        is_included: impl Fn(&BegunParse) -> bool,
    ) -> Vec<std::path::PathBuf> {
        let mut locators: Vec<_> = self
            .0
            .parses
            .lock()
            .unwrap()
            .iter()
            .filter(|parse| is_included(parse))
            .map(|parse| parse.locator.clone())
            .collect();
        locators.sort();
        locators
    }

    /// Run `action` as each later parse begins, on the parsing thread,
    /// before the parse reads its transcript.
    pub(crate) fn run_as_each_parse_begins(&self, action: impl Fn() + Send + Sync + 'static) {
        *self.0.action.lock().unwrap() = Some(std::sync::Arc::new(action));
    }

    /// Run `action` after each later parse reads a transcript, on the thread
    /// that read it.
    pub(crate) fn run_after_each_transcript_read(&self, action: impl Fn() + Send + Sync + 'static) {
        *self.0.after_read.lock().unwrap() = Some(std::sync::Arc::new(action));
    }

    /// Keep every later parse from running until [`Self::release`].
    pub(crate) fn hold(&self) {
        *self.0.is_held.lock().unwrap() = true;
    }

    /// Let every held and later parse run.
    pub(crate) fn release(&self) {
        *self.0.is_held.lock().unwrap() = false;
        self.0.released.notify_all();
    }

    fn begin_parse(&self, locator: &Path) {
        self.0.parses.lock().unwrap().push(BegunParse {
            locator: locator.to_path_buf(),
            is_after_mark: self.0.is_marked.load(std::sync::atomic::Ordering::SeqCst),
        });
        // Cloned out so parses running in parallel don't wait for each
        // other's action.
        let action = self.0.action.lock().unwrap().clone();
        if let Some(action) = action {
            action();
        }
        let mut is_held = self.0.is_held.lock().unwrap();
        while *is_held {
            is_held = self.0.released.wait(is_held).unwrap();
        }
    }

    fn end_transcript_read(&self) {
        let action = self.0.after_read.lock().unwrap().clone();
        if let Some(action) = action {
            action();
        }
    }
}

/// A borrowed storage answers as the storage itself, so a test outside a
/// provider's module can pin the roots of the storage the provider hands out.
#[cfg(test)]
impl<S: SessionStorage + ?Sized> SessionStorage for &S {
    fn source(&self) -> Source {
        (**self).source()
    }

    fn cache(&self) -> SessionCache {
        (**self).cache()
    }

    fn roots_in(&self, environment: &RootEnvironment) -> Result<Vec<SessionRoot>> {
        (**self).roots_in(environment)
    }

    fn discover(
        &self,
        root: &SessionRoot,
        lister: &dyn DirectoryLister,
    ) -> Result<DiscoveredSessions> {
        (**self).discover(root, lister)
    }

    fn rediscover_unlisted_session(
        &self,
        root: &SessionRoot,
        locator: &Path,
        lister: &dyn DirectoryLister,
    ) -> Result<Option<SessionStub>> {
        (**self).rediscover_unlisted_session(root, locator, lister)
    }

    fn parse_session(
        &self,
        permit: ParsePermit<'_>,
        stub: &SessionStub,
        root: &SessionRoot,
        debug_level: Option<DebugLevel>,
        on_transcript_read: &(dyn Fn() + Sync),
        clock: &dyn Clock,
    ) -> Result<ParsedSession> {
        (**self).parse_session(permit, stub, root, debug_level, on_transcript_read, clock)
    }

    fn external_titles(&self, root: &SessionRoot) -> HashMap<String, SessionTitle> {
        (**self).external_titles(root)
    }

    fn remove_superseded_cache(&self, cache_base: &Path, environment: &RootEnvironment) {
        (**self).remove_superseded_cache(cache_base, environment)
    }

    fn transcript_reader(&self) -> &dyn TranscriptReader {
        (**self).transcript_reader()
    }

    fn thread_linker(&self) -> &'static dyn ThreadLinker {
        (**self).thread_linker()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn fingerprint(size: u64, modified_secs: Option<u64>) -> Fingerprint {
        Fingerprint {
            size,
            modified: modified_secs.map(|secs| UNIX_EPOCH + Duration::from_secs(secs)),
        }
    }

    /// The stamp must move when a sub-agent transcript grows after the
    /// session's own last write, or the cached row would keep the old counts.
    #[test]
    fn spanning_fingerprint_sums_sizes_and_keeps_newest_modified() {
        let spanned = Fingerprint::spanning(
            fingerprint(100, Some(1_000)),
            [fingerprint(20, Some(3_000)), fingerprint(5, Some(2_000))],
        );

        assert_eq!(spanned, fingerprint(125, Some(3_000)));
        assert_eq!(
            Fingerprint::spanning(fingerprint(100, Some(1_000)), []),
            fingerprint(100, Some(1_000)),
            "a session without sub-agents keeps its own fingerprint"
        );
    }

    #[test]
    fn session_without_modified_time_stays_uncacheable() {
        let spanned = Fingerprint::spanning(fingerprint(100, None), [fingerprint(20, Some(3_000))]);

        assert_eq!(spanned.modified, None);
        assert_eq!(spanned.stamp(), None);
    }

    #[test]
    fn ignored_sessions_make_term_only_when_some_were_ignored() {
        let none = IgnoredSessions {
            count: 0,
            reason: "compressed sessions unsupported",
        };
        assert_eq!(none.filter_term(Source::Codex), None);

        let some = IgnoredSessions { count: 12, ..none };
        assert_eq!(
            some.filter_term(Source::Codex),
            Some(FilterTerm::new(
                "Codex",
                "12 ignored: compressed sessions unsupported"
            ))
        );
    }
}
