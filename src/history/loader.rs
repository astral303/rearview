//! Loading every provider's conversations, at once or streamed to the TUI.

use super::listing::{self, SessionOrigin, SessionTimes};
use super::load_meter::{AgentMeter, LoadMeter};
use super::path::{CanonicalDirectories, FileIdentity};
use super::provider::walk::Canonicaliser;
use super::provider::{
    Deleted, DiscoveredSession, FoundSession, LeftOutRows, LoadOptions, SkippedSessions,
    UnreadableDirectory,
};
use super::sqlite_cache::{
    AwaitedRefresh, Cancellation, Observation, OperationScope, OtherRearview, Patience,
    SessionAddress, WriteErrorClass,
};
use super::{
    Conversation, Environment, FilterTerm, KnownSessions, LoadProgress, LoaderMessage,
    RefreshOptions, Source, StaleSession,
};
use crate::cli::DebugLevel;
use crate::clock::Moment;
use crate::debug;
use crate::error::{AppError, Result};
use chrono::{DateTime, Local};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// How often the streaming loader passes progress on to the TUI. Every report
/// redraws the status line, and a fast provider reports hundreds of times a
/// second.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DeleteEmptyScope {
    All,
    Local,
}

/// A session that was started and never answered.
#[derive(Debug, Clone)]
pub struct EmptySession {
    pub source: Source,
    pub path: PathBuf,
    pub session_id: String,
    pub project_name: String,
    pub timestamp: DateTime<Local>,
    pub preview: Option<String>,
    pub user_messages: usize,
}

impl From<Conversation> for EmptySession {
    fn from(conversation: Conversation) -> Self {
        Self {
            source: conversation.source,
            path: conversation.path,
            session_id: conversation.session_id,
            project_name: conversation
                .project_name
                .unwrap_or_else(|| "(none)".to_owned()),
            timestamp: conversation.timestamp,
            preview: (!conversation.preview.trim().is_empty()).then_some(conversation.preview),
            user_messages: conversation.message_count - conversation.assistant_messages,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DeleteEmptySummary {
    /// The sessions deleted, or the ones a dry run would delete. Refused
    /// deletes are in `refused`.
    pub candidates: Vec<EmptySession>,
    pub deleted: usize,
    pub refused: Vec<RefusedDelete>,
}

#[derive(Debug, Clone)]
pub struct RefusedDelete {
    pub session: EmptySession,
    pub reason: String,
}

/// Each provider's load outcome. If no provider found a history to read,
/// the failures are fatal.
struct ProviderHistory {
    /// One entry per provider that failed, in registration order. Kept per
    /// provider because each is reported under its own name.
    failures: Vec<(Source, AppError)>,
    /// At least one provider has a session root on disk that loaded cleanly.
    usable: bool,
    /// Each provider that loaded, in registration order, with the sessions
    /// its discovery found.
    discovered: Vec<(Source, Vec<DiscoveredSession>)>,
    unreadable_directories: Vec<(Source, UnreadableDirectory)>,
}

impl ProviderHistory {
    /// Load every provider in registration order, through the session cache
    /// as `operation` allows. Each provider's sessions reach `report` as one
    /// `Batch` the moment that provider completes, after a `Progress` for
    /// every session, so a caller can show the load as it happens rather than
    /// after the slowest provider. An `Ignored` precedes the batch for each
    /// reason the provider ignored sessions for, and a `SkippedSessions` for
    /// the sessions that do not hold a conversation, the unreadable ones and
    /// each file an earlier provider listed: the first provider to list a
    /// file keeps its row. `meter` records what each provider's load read. A
    /// changed session whose cached row `left_out` holds keeps that row
    /// unread.
    ///
    /// Clears the record a low-space deletion left once the load ends as
    /// the live owner (see
    /// [`OperationScope::clear_deletion_record_after_full_load`]).
    ///
    /// Fails when a write finds the cache's drive low on space, or the
    /// drive doesn't have room for a deleted cache; any other provider
    /// failure is the provider's.
    fn load(
        environment: &Environment,
        show_last: bool,
        debug_level: Option<DebugLevel>,
        meter: Option<&LoadMeter>,
        left_out: LeftOutRows,
        operation: &OperationScope,
        report: &mut dyn FnMut(LoaderMessage),
    ) -> Result<Self> {
        let mut history = Self {
            failures: Vec::new(),
            usable: false,
            discovered: Vec::new(),
            unreadable_directories: Vec::new(),
        };
        let mut seen = SeenPaths::new(environment.shared_canonicaliser());
        let root_environment = environment.root_environment();
        for &storage in environment.storages() {
            let root_on_disk = storage
                .roots_in(&root_environment)
                .is_ok_and(|roots| roots.iter().any(|root| root.path.exists()));
            let source = storage.source();
            let options = LoadOptions {
                show_last,
                debug_level,
                meter: AgentMeter::of(meter, source),
                left_out,
            };
            let loaded = super::provider::load_sessions(
                environment,
                storage,
                options,
                operation,
                &mut |done, total| {
                    report(LoaderMessage::Progress(LoadProgress {
                        source,
                        done,
                        total,
                    }));
                },
            );
            match loaded {
                Err(error) if WriteErrorClass::of(&error) == WriteErrorClass::LowSpace => {
                    return Err(error);
                }
                Ok(mut loaded) => {
                    history.usable |= root_on_disk;
                    for term in loaded.ignored {
                        debug::warn(debug_level, &term.to_string());
                        report(LoaderMessage::Ignored(term));
                    }
                    let conversations = seen.keep_first_of_each_file(loaded.conversations);
                    loaded.skipped.unlisted.extend(
                        conversations
                            .listed_elsewhere
                            .iter()
                            .map(|row| (row.path.clone(), FoundSession::of(row))),
                    );
                    if !loaded.skipped.is_empty() {
                        report(LoaderMessage::SkippedSessions(loaded.skipped));
                    }
                    if !conversations.first.is_empty() {
                        report(LoaderMessage::Batch(conversations.first));
                    }
                    history.discovered.push((source, loaded.discovered));
                    history.unreadable_directories.extend(
                        loaded
                            .unreadable_directories
                            .into_iter()
                            .map(|directory| (source, directory)),
                    );
                }
                Err(error) => {
                    if let Some(term) = sessions_not_loaded_term(source, &error) {
                        report(LoaderMessage::Ignored(term));
                    }
                    history.failures.push((source, error));
                }
            }
        }
        match operation.clear_deletion_record_after_full_load() {
            Err(error) if WriteErrorClass::of(&error) == WriteErrorClass::LowSpace => {
                return Err(error);
            }
            // The failed batch revoked the write permission when its class
            // stops writes: the operation ends as any failed write ends it.
            Err(error) => debug::warn(
                debug_level,
                &format!("Failed to clear the session cache's low-space record: {error}"),
            ),
            Ok(()) => {}
        }
        Ok(history)
    }

    /// The error to report when no provider had a history to read: the first
    /// failure, which names a cause, rather than reporting that no history
    /// was found.
    fn into_fatal_error(mut self) -> AppError {
        if self.failures.is_empty() {
            return AppError::NoHistoryFound(super::provider::display_names_in_prose());
        }
        self.failures.remove(0).1
    }

    fn failure_reports(&self) -> impl Iterator<Item = String> + '_ {
        self.failures.iter().map(|(source, error)| {
            format!("Failed to load {} history: {error}", source.display_label())
        })
    }
}

/// The list's term for a provider whose session list is present but could
/// not be read, `OpenCode │ session database locked: sessions not loaded`,
/// so the list shows why it holds none of that provider's sessions. `None`
/// for any other failure, which `--debug` alone reports.
pub(super) fn sessions_not_loaded_term(source: Source, error: &AppError) -> Option<FilterTerm> {
    match error {
        AppError::SessionListUnreadable { reason, .. } => Some(FilterTerm::new(
            source.display_label(),
            format!("{reason}: sessions not loaded"),
        )),
        _ => None,
    }
}

/// The list's term for each agent with loaded sessions missing earlier turns,
/// `Codex │ 2 sessions missing earlier turns`, in registration order.
pub fn missing_earlier_turns_terms(conversations: &[Conversation]) -> Vec<FilterTerm> {
    super::provider::providers()
        .iter()
        .map(|provider| provider.source())
        .filter_map(|source| {
            let count = conversations
                .iter()
                .filter(|row| row.source == source && row.is_missing_earlier_turns)
                .count();
            let sessions = if count == 1 { "session" } else { "sessions" };
            (count > 0).then(|| {
                FilterTerm::new(
                    source.display_label(),
                    format!("{count} {sessions} missing earlier turns"),
                )
            })
        })
        .collect()
}

/// Every agent's conversations, and what the load found but ignores.
pub struct LoadedHistory {
    pub conversations: Vec<Conversation>,
    /// One term per reason an agent's sessions were ignored for, named for
    /// the user.
    pub ignored: Vec<FilterTerm>,
    /// Each agent that loaded, in registration order, with every session its
    /// discovery found and what the load recorded of it.
    pub discovered: Vec<(Source, Vec<DiscoveredSession>)>,
    /// Each agent whose sessions could not be listed, and why.
    pub failures: Vec<(Source, AppError)>,
    /// Each directory an agent's discovery could not list, in registration
    /// order.
    pub unreadable_directories: Vec<(Source, UnreadableDirectory)>,
}

/// The conversations of [`load_history`], waiting for refresh ownership as
/// long as another rearview keeps it, for callers that don't use the
/// ignored terms.
pub fn load_all_conversations(
    environment: &Environment,
    show_last: bool,
    debug_level: Option<DebugLevel>,
) -> Result<Vec<Conversation>> {
    let operation = OperationScope::new(
        environment.cache_base(),
        Patience::UntilAcquired,
        Arc::default(),
    );
    let history = load_history(
        environment,
        show_last,
        debug_level,
        None,
        LeftOutRows::NONE,
        &operation,
    )?;
    operation.finish().fail_if_low_space()?;
    Ok(history.conversations)
}

/// Every agent's conversations from every project, and what the load found
/// but ignores, read under `operation`: a root holding a changed session
/// waits for refresh ownership as its patience allows, then reads the cache
/// as it is. The caller finishes the operation. `meter` records what each
/// agent's load read. A changed session whose cached row `left_out` holds
/// keeps that row unread. A row without any time is dated `environment`'s
/// current time.
pub fn load_history(
    environment: &Environment,
    show_last: bool,
    debug_level: Option<DebugLevel>,
    meter: Option<&LoadMeter>,
    left_out: LeftOutRows,
    operation: &OperationScope,
) -> Result<LoadedHistory> {
    let mut conversations = Vec::new();
    let mut ignored = Vec::new();
    let history = ProviderHistory::load(
        environment,
        show_last,
        debug_level,
        meter,
        left_out,
        operation,
        &mut |message| match message {
            LoaderMessage::Batch(batch) => conversations.extend(batch),
            LoaderMessage::Ignored(term) => ignored.push(term),
            _ => {}
        },
    )?;
    if !history.usable {
        return Err(history.into_fatal_error());
    }
    for report in history.failure_reports() {
        debug::warn(debug_level, &report);
    }
    finalize_conversations(&mut conversations);
    debug::info(
        debug_level,
        &format!("Total global conversations loaded: {}", conversations.len()),
    );
    Ok(LoadedHistory {
        conversations,
        ignored,
        discovered: history.discovered,
        failures: history.failures,
        unreadable_directories: history.unreadable_directories,
    })
}

fn finalize_conversations(conversations: &mut [Conversation]) {
    conversations.sort_by_key(|conversation| std::cmp::Reverse(conversation.timestamp));
    for (index, conversation) in conversations.iter_mut().enumerate() {
        conversation.index = index;
    }
}

/// The files already listed, so a session reachable through two roots, or
/// through two providers sharing a redirected directory, appears once: the
/// first to load keeps the row.
pub(crate) struct SeenPaths {
    directories: CanonicalDirectories,
    seen: HashSet<FileIdentity>,
}

/// A provider's rows split by whether an earlier provider listed their file.
struct FirstOfEachFile {
    first: Vec<Conversation>,
    listed_elsewhere: Vec<Conversation>,
}

impl SeenPaths {
    /// No file seen yet. A file without an identity has its directory
    /// canonicalised through `canonicaliser`.
    pub(crate) fn new(canonicaliser: &Arc<dyn Canonicaliser>) -> Self {
        Self {
            directories: CanonicalDirectories::new(Arc::clone(canonicaliser)),
            seen: HashSet::new(),
        }
    }

    /// `conversations` split by whether their file was seen earlier.
    fn keep_first_of_each_file(&mut self, conversations: Vec<Conversation>) -> FirstOfEachFile {
        let (first, listed_elsewhere) = conversations.into_iter().partition(|conversation| {
            self.insert(&conversation.path, conversation.cache_address.as_ref())
        });
        FirstOfEachFile {
            first,
            listed_elsewhere,
        }
    }

    /// True when no earlier file had the identity of the file at `path`:
    /// its identity below the roots of `address`, the session's address in
    /// the cache, or for a file outside them all, `path` with its directory
    /// canonical.
    pub(crate) fn insert(&mut self, path: &Path, address: Option<&SessionAddress>) -> bool {
        let identity = address
            .and_then(|address| address.file_identity(path))
            .unwrap_or_else(|| self.directories.file_identity(path));
        self.seen.insert(identity)
    }
}

/// One progress report per interval, plus the ones that announce a total and
/// complete it: the status line shows where a source started and that it
/// finished, however fast it loaded.
struct ProgressThrottle {
    interval: Duration,
    last_sent: Option<Moment>,
}

impl ProgressThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_sent: None,
        }
    }

    fn admit(&mut self, done: usize, total: usize, now: Moment) -> bool {
        let due = match self.last_sent {
            None => true,
            Some(last) => {
                done == 0 || done == total || now.saturating_duration_since(last) >= self.interval
            }
        };
        if due {
            self.last_sent = Some(now);
        }
        due
    }
}

/// Every provider's conversations read with `options`, streamed to `tx` as
/// the list shows them, ending with [`LoaderMessage::Done`] or
/// [`LoaderMessage::Fatal`]. `meter` records what the load read and what
/// it waits for. Once `cancellation` is set, the load doesn't parse any more
/// transcripts.
pub fn stream_all_conversations(
    tx: &Sender<LoaderMessage>,
    environment: &Environment,
    options: RefreshOptions,
    meter: &LoadMeter,
    cancellation: &Cancellation,
) {
    let operation = OperationScope::new(
        environment.cache_base(),
        Patience::UntilAcquired,
        Arc::clone(meter.wait_status()),
    )
    .cancelled_by(cancellation);
    let (loaded, stale) = if is_behind_another_refresh(environment) {
        // The refresh after the cached list carries each row's next step.
        let loaded = stream_cache_then_refresh(tx, environment, options, meter, &operation);
        (loaded, Vec::new())
    } else {
        let loaded =
            stream_history(tx, environment, options, meter, &operation).map(|(history, _)| history);
        let stale = loaded.as_ref().map_or_else(|_| Vec::new(), stale_sessions);
        (loaded, stale)
    };
    let finished = loaded.and_then(|history| {
        let end = operation.finish();
        let lost_write_permission = end.lost_write_permission;
        end.fail_if_low_space()
            .map(|()| (history, lost_write_permission))
    });
    let (history, lost_write_permission) = match finished {
        Ok(finished) => finished,
        Err(error) => {
            let _ = tx.send(LoaderMessage::Fatal(error));
            return;
        }
    };
    if !history.usable {
        let _ = tx.send(LoaderMessage::Fatal(history.into_fatal_error()));
        return;
    }
    for report in history.failure_reports() {
        debug::warn(options.debug_level, &report);
        let _ = tx.send(LoaderMessage::ProviderError);
    }
    if lost_write_permission {
        let _ = tx.send(LoaderMessage::CacheWritesStopped(stale));
    }
    let _ = tx.send(LoaderMessage::Done);
}

/// Every session `history` read from a copy older than its transcripts, or
/// left unlisted because it is not in the session cache.
fn stale_sessions(history: &ProviderHistory) -> Vec<StaleSession> {
    history
        .discovered
        .iter()
        .flat_map(|(source, sessions)| {
            sessions
                .iter()
                .filter(|session| session.stale.is_some())
                .map(move |session| StaleSession {
                    source: *source,
                    path: session.stub.locator.clone(),
                })
        })
        .collect()
}

/// True when another rearview's refresh owns `environment`'s cache now and
/// committed within the takeover window.
fn is_behind_another_refresh(environment: &Environment) -> bool {
    matches!(
        super::sqlite_cache::Coordinator::of(environment.cache_base())
            .observe()
            .map(Observation::awaited),
        Ok(Some(AwaitedRefresh::AnotherRearview(
            OtherRearview::Refreshing
        )))
    )
}

/// Behind another rearview's ordinary refresh: stream the cache as it is,
/// under that wait, then wait for `operation`'s refresh ownership and send
/// the changes on disk since, read as a list refresh reads them.
fn stream_cache_then_refresh(
    tx: &Sender<LoaderMessage>,
    environment: &Environment,
    options: RefreshOptions,
    meter: &LoadMeter,
    operation: &OperationScope,
) -> Result<ProviderHistory> {
    meter.wait_status().set(Some(OtherRearview::Refreshing));
    let as_is = OperationScope::as_is(environment.cache_base(), Arc::clone(meter.wait_status()));
    let (history, known) = stream_history(tx, environment, options, meter, &as_is)?;
    let _ = tx.send(LoaderMessage::Listed);
    let changes = super::refresh_sessions(environment, &known, options, operation)?;
    let _ = tx.send(LoaderMessage::Changes(changes));
    Ok(history)
}

/// Every provider's sessions loaded through `operation`, streamed to `tx` as
/// the list shows them, and what the stream listed and skipped for a refresh
/// to compare discovery against.
fn stream_history(
    tx: &Sender<LoaderMessage>,
    environment: &Environment,
    options: RefreshOptions,
    meter: &LoadMeter,
    operation: &OperationScope,
) -> Result<(ProviderHistory, KnownSessions)> {
    let clock = environment.clock().as_ref();
    let mut throttle = ProgressThrottle::new(PROGRESS_INTERVAL);
    let mut known = KnownSessions::default();
    let history = ProviderHistory::load(
        environment,
        options.show_last,
        options.debug_level,
        Some(meter),
        LeftOutRows::NONE,
        operation,
        &mut |message| {
            let message = match message {
                LoaderMessage::Batch(conversations) => {
                    let (listed, unlisted): (Vec<_>, Vec<_>) =
                        conversations.into_iter().partition(|conversation| {
                            listing::is_listed(
                                SessionOrigin::Discovered,
                                SessionTimes::Messages(&conversation.message_times),
                                &options.time,
                            )
                        });
                    if !unlisted.is_empty() {
                        let skipped = SkippedSessions {
                            unlisted: unlisted
                                .iter()
                                .map(|row| (row.path.clone(), FoundSession::of(row)))
                                .collect(),
                            unreadable: HashMap::new(),
                        };
                        known.skipped.extend(skipped.clone());
                        let _ = tx.send(LoaderMessage::SkippedSessions(skipped));
                    }
                    if listed.is_empty() {
                        return;
                    }
                    known.listed.extend(
                        listed
                            .iter()
                            .map(|row| (row.path.clone(), FoundSession::of(row))),
                    );
                    LoaderMessage::Batch(listed)
                }
                LoaderMessage::SkippedSessions(skipped) => {
                    known.skipped.extend(skipped.clone());
                    LoaderMessage::SkippedSessions(skipped)
                }
                LoaderMessage::Progress(progress) => {
                    if !throttle.admit(progress.done, progress.total, clock.now()) {
                        return;
                    }
                    LoaderMessage::Progress(progress)
                }
                message => message,
            };
            let _ = tx.send(message);
        },
    )?;
    Ok((history, known))
}

/// Every session that was started and never answered, newest first, loaded
/// under `operation`.
///
/// Loads the whole corpus. Emptiness is a property of the parsed session, and
/// one rule read there covers every agent.
fn find_empty_sessions(
    environment: &Environment,
    scope: DeleteEmptyScope,
    operation: &OperationScope,
) -> Result<Vec<EmptySession>> {
    let workspace = match scope {
        DeleteEmptyScope::All => None,
        DeleteEmptyScope::Local => Some(environment.workspace()?),
    };

    let mut empty = load_history(environment, false, None, None, LeftOutRows::NONE, operation)?
        .conversations
        .into_iter()
        .filter(|conversation| conversation.assistant_messages == 0)
        .filter(|conversation| {
            workspace
                .as_ref()
                .is_none_or(|workspace| workspace.contains(conversation))
        })
        .map(EmptySession::from)
        .collect::<Vec<_>>();

    empty.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then(a.path.cmp(&b.path)));
    Ok(empty)
}

/// Remove every empty session `scope` covers, or list them when `delete` is
/// false.
///
/// Each goes through the agent that recorded it, which also deletes what the
/// agent stores beside the session, such as a Codex thread's earlier rollouts.
/// The load and the deletes run as one refresh owner of the session cache:
/// the providers read the transcripts they check before they delete them.
pub fn delete_empty_sessions(
    environment: &Environment,
    scope: DeleteEmptyScope,
    delete: bool,
) -> Result<DeleteEmptySummary> {
    let operation = OperationScope::new(
        environment.cache_base(),
        Patience::UntilAcquired,
        Arc::default(),
    );
    let candidates = find_empty_sessions(environment, scope, &operation)?;
    let summary = if delete {
        operation.wait_to_parse_as_owner(|permit| {
            delete_each(candidates, |session| {
                super::provider::delete_session(permit, session.source, &session.path)
            })
        })??
    } else {
        DeleteEmptySummary {
            candidates,
            ..DeleteEmptySummary::default()
        }
    };
    operation.finish().fail_if_low_space()?;
    Ok(summary)
}

/// Record a refused delete with its reason and carry on; stop at any other
/// failure.
fn delete_each(
    candidates: Vec<EmptySession>,
    mut delete_session: impl FnMut(&EmptySession) -> Result<Deleted>,
) -> Result<DeleteEmptySummary> {
    let mut summary = DeleteEmptySummary::default();
    for session in candidates {
        match delete_session(&session) {
            Ok(_) => {
                summary.deleted += 1;
                summary.candidates.push(session);
            }
            Err(AppError::DeleteRefused(reason)) => {
                summary.refused.push(RefusedDelete { session, reason });
            }
            Err(error) => return Err(error),
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, TestClock};
    use crate::error::SessionDatabaseFailure;
    use crate::history::provider::{ParseWatch, READ_BATCH_LENGTH};
    use crate::history::sqlite_cache::{FREE_SPACE_FLOOR, recorded_cache_bytes};

    fn conversation_at(name: &str) -> Conversation {
        Conversation {
            source: Source::Pi,
            path: PathBuf::from(name),
            ..crate::search::test_fixtures::one_message_conversation(
                "",
                TestClock::default().wall().with_timezone(&chrono::Local),
                None,
                None,
                None,
            )
        }
    }

    fn file_names(conversations: &[Conversation]) -> Vec<String> {
        conversations
            .iter()
            .map(|conversation| {
                conversation
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// A provider whose session list could not be read joins the terms the
    /// list shows, under its own name; any other failure stays on `--debug`
    /// alone.
    #[test]
    fn provider_whose_session_list_is_unreadable_reports_term() {
        let unreadable = AppError::SessionListUnreadable {
            reason: SessionDatabaseFailure::Locked,
            detail: "state_5.sqlite: database is locked".to_owned(),
        };
        let other = AppError::ConfigError("no home directory".to_owned());

        assert_eq!(
            sessions_not_loaded_term(Source::Codex, &unreadable),
            Some(FilterTerm::new(
                "Codex",
                "session database locked: sessions not loaded"
            ))
        );
        assert_eq!(
            sessions_not_loaded_term(Source::OpenCode, &unreadable),
            Some(FilterTerm::new(
                "OpenCode",
                "session database locked: sessions not loaded"
            ))
        );
        assert_eq!(sessions_not_loaded_term(Source::Codex, &other), None);
    }

    #[test]
    fn progress_goes_out_first_last_and_once_per_interval() {
        let clock = TestClock::default();
        let mut throttle = ProgressThrottle::new(PROGRESS_INTERVAL);
        let mut admit = |done, total| throttle.admit(done, total, clock.now());

        assert!(admit(0, 10), "the throttle admits a new total");
        assert!(!admit(1, 10));
        clock.advance(PROGRESS_INTERVAL);
        assert!(
            admit(2, 10),
            "the throttle admits a report once the interval has passed"
        );
        assert!(!admit(3, 10));
        assert!(admit(10, 10), "the throttle admits the last report");
        assert!(admit(0, 5), "the throttle admits the next source's total");
    }

    /// Providers stream one batch each, so a session two of them reach must be
    /// dropped from the later batch, not only within one.
    #[test]
    fn path_seen_in_earlier_batch_is_dropped_from_later_one() {
        let canonicaliser = super::super::provider::walk::SystemCanonicaliser::shared();
        let mut seen = SeenPaths::new(&canonicaliser);
        let first = vec![
            conversation_at("first.jsonl"),
            conversation_at("shared.jsonl"),
        ];
        let second = vec![
            conversation_at("shared.jsonl"),
            conversation_at("second.jsonl"),
        ];

        let first = seen.keep_first_of_each_file(first);
        let second = seen.keep_first_of_each_file(second);

        assert_eq!(file_names(&first.first), ["first.jsonl", "shared.jsonl"]);
        assert_eq!(file_names(&second.first), ["second.jsonl"]);
        assert_eq!(file_names(&second.listed_elsewhere), ["shared.jsonl"]);
    }

    fn empty_session(session_id: &str) -> EmptySession {
        EmptySession {
            source: Source::Codex,
            path: PathBuf::from(format!("{session_id}.jsonl")),
            session_id: session_id.to_owned(),
            project_name: "project".to_owned(),
            timestamp: crate::clock::TestClock::start_local(),
            preview: None,
            user_messages: 1,
        }
    }

    fn session_ids(sessions: &[EmptySession]) -> Vec<&str> {
        sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect()
    }

    #[test]
    fn delete_empty_records_refused_delete_with_its_reason_and_carries_on() {
        let reason = "The fork fork-id shows turns from this session. Delete the fork first.";
        let candidates = vec![empty_session("refused"), empty_session("deletable")];

        let summary = delete_each(candidates, |session| match session.session_id.as_str() {
            "refused" => Err(AppError::DeleteRefused(reason.to_owned())),
            _ => Ok(Deleted::just_the_session()),
        })
        .unwrap();

        assert_eq!(summary.deleted, 1);
        assert_eq!(session_ids(&summary.candidates), ["deletable"]);
        let [refused] = summary.refused.as_slice() else {
            panic!("one refused delete: {:?}", summary.refused);
        };
        assert_eq!(refused.session.session_id, "refused");
        assert_eq!(refused.reason, reason);
    }

    #[test]
    fn delete_empty_stops_at_failure_other_than_refused_delete() {
        let candidates = vec![empty_session("failing"), empty_session("deletable")];
        let mut attempted = Vec::new();

        let failure = delete_each(candidates, |session| {
            attempted.push(session.session_id.clone());
            Err(AppError::Io(std::io::Error::other("disk full")))
        })
        .unwrap_err();

        assert!(matches!(failure, AppError::Io(_)), "{failure:?}");
        assert_eq!(attempted, ["failing"]);
    }

    /// A cache write that finds less than 1 GB free on the cache's drive
    /// stops the command. Its report prints the free space and deletes the
    /// cache database.
    #[test]
    fn load_whose_cache_write_finds_less_than_gigabyte_free_deletes_cache_and_fails() {
        use crate::tui::claude_home::ClaudeHome;
        let home = ClaudeHome::new();
        home.write("first", 5, &["hello"]);
        let cache = tempfile::tempdir().unwrap();
        let environment = home
            .environment_with_cache(
                cache.path(),
                super::super::ProcessIdentity::default(),
                Arc::new(TestClock::default()),
            )
            .with_free_space(950_000_000);

        let Err(error) = load_all_conversations(&environment, false, None) else {
            panic!("the load fails");
        };
        let mut report = Vec::new();
        let (failed, written) =
            crate::finish_command(Err(error), Some(environment.cache_base()), &mut report);
        written.unwrap();

        assert!(failed, "rearview exits with failure");
        assert_eq!(
            String::from_utf8(report).unwrap(),
            "rearview: not enough disk space for the session cache (0.9 GB free, needs at least 1 GB). \
             The session cache was deleted. Free some space and run rearview again.\n"
        );
        assert!(
            super::super::sqlite_cache::is_emptied(cache.path()),
            "the cache database's contents are deleted"
        );
    }

    /// A CLI load over `environment`, finished as rearview finishes a
    /// command: whether rearview exits with failure, and what it writes to
    /// stderr.
    fn cli_load(environment: &Environment) -> (bool, String) {
        let loaded = load_all_conversations(environment, false, None).map(|_| ());
        let mut report = Vec::new();
        let (failed, written) =
            crate::finish_command(loaded, Some(environment.cache_base()), &mut report);
        written.unwrap();
        (failed, String::from_utf8(report).unwrap())
    }

    /// The report of a load whose cache write found less than 1 GB free.
    const DELETION_REPORT_START: &str = "rearview: not enough disk space for the session cache (";

    #[test]
    fn run_after_low_space_deletion_doesnt_parse_while_drive_doesnt_have_room_for_deleted_cache() {
        use crate::tui::claude_home::CacheOutgrowingDrive;
        let sessions = CacheOutgrowingDrive::new();
        let (_, first_report) = cli_load(&sessions.environment());
        assert!(
            first_report.starts_with(DELETION_REPORT_START)
                && first_report.contains("The session cache was deleted."),
            "the first run runs out of space and deletes the cache: {first_report}"
        );
        sessions.home.watch().mark();

        let (failed, report) = cli_load(&sessions.environment());

        assert_eq!(
            sessions.home.watch().parses_after_mark(),
            0,
            "the run doesn't parse any session"
        );
        assert!(failed, "rearview exits with failure");
        assert_eq!(
            report,
            "rearview: not enough disk space to rebuild the session cache (1.0 GB free, needs \
             at least 1.1 GB). Free at least 0.1 GB and run rearview again.\n"
        );
    }

    /// Once space is freed, the run after a low-space deletion fills the
    /// cache and clears the deletion's record. Here the user also deleted
    /// most transcripts, so the full cache is smaller than the record: a
    /// later drive below the floor is found by the floor check, which
    /// deletes the cache, not refused by the record.
    #[test]
    fn run_after_low_space_deletion_fills_cache_once_space_is_freed_and_clears_record() {
        use crate::tui::claude_home::CacheOutgrowingDrive;
        let sessions = CacheOutgrowingDrive::new();
        cli_load(&sessions.environment());
        for transcript in std::fs::read_dir(sessions.home.project()).unwrap() {
            let transcript = transcript.unwrap().path();
            if !transcript.ends_with("session-00.jsonl") {
                std::fs::remove_file(transcript).unwrap();
            }
        }
        sessions.free_space();

        let filled = load_all_conversations(&sessions.environment(), false, None);

        let filled = filled.unwrap_or_else(|error| panic!("the run fills the cache: {error}"));
        assert_eq!(filled.len(), 1, "the run lists the remaining session");
        sessions.drive.set_capacity(0);
        sessions.home.append(
            &sessions.home.transcript("session-00"),
            40,
            "a newer question",
        );
        let (failed, report) = cli_load(&sessions.environment());
        assert!(failed, "rearview exits with failure");
        assert_eq!(
            report,
            "rearview: not enough disk space for the session cache (0.0 GB free, needs at least \
             1 GB). The session cache was deleted. Free some space and run rearview again.\n"
        );
    }

    #[test]
    fn run_after_low_space_deletion_on_drive_without_free_space_report_fills_cache() {
        use crate::history::sqlite_cache::UnreportedFreeSpace;
        use crate::tui::claude_home::CacheOutgrowingDrive;
        let sessions = CacheOutgrowingDrive::new();
        cli_load(&sessions.environment());
        sessions.home.watch().mark();
        let environment = sessions
            .environment()
            .with_disk_space(Arc::new(UnreportedFreeSpace));

        let filled = load_all_conversations(&environment, false, None);

        if let Err(error) = filled {
            panic!("the run fills the cache: {error}");
        }
        assert!(
            sessions.home.watch().parses_after_mark() > 0,
            "the run parses the sessions"
        );
    }

    /// A TUI launch over `environment` that the user cancels as the parse
    /// after the first `parses` begins.
    fn launch_cancelled_after(environment: &Environment, watch: &ParseWatch, parses: usize) {
        let cancellation = Cancellation::default();
        let begun = std::sync::atomic::AtomicUsize::new(0);
        watch.run_as_each_parse_begins({
            let cancellation = cancellation.clone();
            move || {
                if begun.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == parses {
                    cancellation.cancel();
                }
            }
        });
        let (messages, _received) = std::sync::mpsc::channel();
        stream_all_conversations(
            &messages,
            environment,
            RefreshOptions::default(),
            &LoadMeter::default(),
            &cancellation,
        );
        watch.run_as_each_parse_begins(|| {});
    }

    #[test]
    fn cancelled_fill_after_low_space_deletion_keeps_record() {
        use crate::tui::claude_home::CacheOutgrowingDrive;
        let sessions = CacheOutgrowingDrive::new();
        cli_load(&sessions.environment());
        let recorded = recorded_cache_bytes(sessions.cache.path())
            .expect("the deletion records the cache's size");
        sessions.free_space();

        launch_cancelled_after(
            &sessions.environment(),
            sessions.home.watch(),
            2 * READ_BATCH_LENGTH,
        );

        assert_eq!(
            recorded_cache_bytes(sessions.cache.path()),
            Some(recorded),
            "the cancelled fill keeps the record"
        );
    }

    /// After a low-space deletion and a fill the user cancelled part way,
    /// the refill check counts the cache the cancelled fill wrote. A run on
    /// a drive with the floor free is refused and keeps the cached sessions.
    /// A run on a drive a byte short of room for the whole record and the
    /// floor has room for the rest of the record, and fills the cache.
    #[test]
    fn run_after_cancelled_fill_needs_room_for_rest_of_record() {
        use crate::history::sqlite_cache::DriveFilledByCache;
        use crate::tui::claude_home::CacheOutgrowingDrive;
        let sessions = CacheOutgrowingDrive::new();
        sessions.leave_room_for_most_of_cache();
        let (_, first_report) = cli_load(&sessions.environment());
        assert!(
            first_report.contains("The session cache was deleted."),
            "the first run runs out of space and deletes the cache: {first_report}"
        );
        let recorded = recorded_cache_bytes(sessions.cache.path())
            .expect("the deletion records the cache's size");
        let emptied = DriveFilledByCache::database_and_side_file_bytes(sessions.cache.path());
        sessions.free_space();
        launch_cancelled_after(
            &sessions.environment(),
            sessions.home.watch(),
            4 * READ_BATCH_LENGTH,
        );
        let partial = DriveFilledByCache::database_and_side_file_bytes(sessions.cache.path());
        assert!(
            emptied < partial && partial < recorded,
            "the cancelled fill writes part of the record's size: {emptied} < {partial} < {recorded}"
        );
        sessions.drive.set_capacity(partial + FREE_SPACE_FLOOR);
        let (refused, refusal) = cli_load(&sessions.environment());
        assert!(
            refused
                && refusal
                    .starts_with("rearview: not enough disk space to rebuild the session cache"),
            "the run on the drive with the floor free is refused: {refusal}"
        );
        let cached = DriveFilledByCache::database_and_side_file_bytes(sessions.cache.path());
        sessions
            .drive
            .set_capacity(cached + recorded + FREE_SPACE_FLOOR - 1);
        sessions.home.watch().mark();

        let (failed, report) = cli_load(&sessions.environment());

        assert!(!failed, "the run fills the cache: {report}");
        let parsed = sessions.home.watch().parses_after_mark();
        assert!(
            parsed > 0 && parsed < CacheOutgrowingDrive::SESSIONS as usize,
            "the run parses only the sessions the cancelled fill left out, which the refused \
             run kept cached: {parsed} parsed"
        );
        assert_eq!(
            recorded_cache_bytes(sessions.cache.path()),
            None,
            "the full load clears the record"
        );
    }

    #[test]
    fn later_deletion_of_smaller_cache_keeps_larger_recorded_size() {
        use crate::tui::claude_home::CacheOutgrowingDrive;
        let sessions = CacheOutgrowingDrive::new();
        cli_load(&sessions.environment());
        let recorded = recorded_cache_bytes(sessions.cache.path())
            .expect("the deletion records the cache's size");
        sessions.free_space();
        let drive = Arc::clone(&sessions.drive);
        sessions
            .home
            .watch()
            .run_as_each_parse_begins(move || drive.set_capacity(0));

        let (_, report) = cli_load(&sessions.environment());

        assert!(
            report.starts_with(DELETION_REPORT_START)
                && report.contains("The session cache was deleted."),
            "the run runs out of space as it begins to parse and deletes the cache: {report}"
        );
        assert_eq!(
            recorded_cache_bytes(sessions.cache.path()),
            Some(recorded),
            "the record keeps the first deletion's size"
        );
    }

    /// A low-space deletion another rearview defers, while it has the
    /// cache open, leaves the cache in place and doesn't record its size:
    /// the next run on the drive still below the floor deletes the cache,
    /// as the first run tried to.
    #[test]
    fn run_after_deferred_low_space_deletion_deletes_cache() {
        use crate::tui::claude_home::{CacheOutgrowingDrive, held_open_by_another_rearview};
        let sessions = CacheOutgrowingDrive::new();
        let first = sessions
            .environment()
            .with_low_space_wait(Duration::from_millis(300));
        let opened_elsewhere = {
            let first_rows = load_all_conversations(&first, false, None);
            assert!(first_rows.is_err(), "the first run runs out of space");
            held_open_by_another_rearview(sessions.cache.path())
        };
        let mut first_report = Vec::new();
        crate::finish_command(Ok(()), Some(first.cache_base()), &mut first_report)
            .1
            .unwrap();
        let first_report = String::from_utf8(first_report).unwrap();
        assert!(
            first_report
                .contains("The session cache was not deleted: another rearview has it open."),
            "the first run's deletion is deferred: {first_report}"
        );
        drop(opened_elsewhere);
        assert_eq!(
            recorded_cache_bytes(sessions.cache.path()),
            None,
            "the deferred deletion doesn't record the cache's size"
        );

        let (failed, report) = cli_load(&sessions.environment());

        assert!(failed, "rearview exits with failure");
        assert!(
            report.starts_with(DELETION_REPORT_START)
                && report.ends_with(
                    "The session cache was deleted. Free some space and run rearview again.\n"
                ),
            "the next run deletes the cache: {report}"
        );
    }

    /// The TUI's launch over `environment`: its last message.
    fn launch_ending(environment: &Environment) -> LoaderMessage {
        let (messages, received) = std::sync::mpsc::channel();
        stream_all_conversations(
            &messages,
            environment,
            RefreshOptions::default(),
            &LoadMeter::default(),
            &Cancellation::default(),
        );
        received.try_iter().last().expect("the launch reports")
    }

    /// A cache write that finds the drive low on space, at the first, the
    /// middle or the last write, stops the TUI's launch before its next
    /// parse.
    #[test]
    fn launch_whose_cache_write_finds_drive_low_on_space_doesnt_parse_after_it() {
        use crate::history::sqlite_cache::DriveRunningOut;
        use crate::tui::claude_home::ChangedSessionsTemplate;
        let template = ChangedSessionsTemplate::new();
        let checks = {
            let sessions = template.case();
            let drive = Arc::new(DriveRunningOut::after(usize::MAX, || {}));
            let ending = launch_ending(&sessions.environment().with_disk_space(drive.clone()));
            assert!(matches!(ending, LoaderMessage::Done), "the launch succeeds");
            drive.answers()
        };
        assert!(checks > 0, "the launch checks free space");

        for roomy_checks in DriveRunningOut::check_points(checks) {
            let sessions = template.case();
            let watch = sessions.watch.clone();
            let drive = DriveRunningOut::after(roomy_checks, move || watch.mark());

            let ending = launch_ending(&sessions.environment().with_disk_space(Arc::new(drive)));

            assert!(
                matches!(
                    ending,
                    LoaderMessage::Fatal(AppError::SessionCacheLowSpace { .. })
                ),
                "running out after {roomy_checks} checks stops the launch"
            );
            assert_eq!(
                sessions.watch.parses_after_mark(),
                0,
                "running out after {roomy_checks} checks stops parsing"
            );
        }
    }
}
