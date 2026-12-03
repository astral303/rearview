use crate::clock::Clock;
use crate::error::{AppError, Result};
use crate::history::Conversation;
use crate::history::sqlite_cache::{CachedSession, CopyKey, SessionKey};
use crate::search::query::ParsedQuery;
use crate::search::{ReadFailure, SessionsWithoutTexts};
use crate::semantic::embed::SemanticEmbedder;
use crate::semantic::fastembed::FastembedEmbedder;
use crate::semantic::index::{
    SemanticIndexCandidate, SemanticIndexProgress, SemanticIndexRequest, SemanticIndexResponse,
    SemanticIndexState,
};
use crate::semantic::types::{ChunkHits, SemanticCancellationToken};
use crate::time_filter::TimeFilter;
use crate::tui::app::{SemanticProgress, SemanticResultKind, SemanticResultMetadata};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

#[derive(Clone)]
pub enum SemanticWorkerCommand {
    UpdateCorpus {
        corpus_version: u64,
        conversations: Arc<Vec<Arc<Conversation>>>,
    },
    UpdateScope {
        corpus_version: u64,
        scope_version: u64,
        indices: Arc<Vec<usize>>,
    },
    Search {
        generation: u64,
        query: ParsedQuery,
        corpus_version: u64,
        scope_version: u64,
        prewarm: bool,
        /// The list's time window: the search ranks only passages with a
        /// message inside it, as `agent search` does.
        window: TimeFilter,
        /// Cancelled once the app no longer awaits this search: the worker
        /// doesn't start it, or stops it at its next check.
        cancellation: SemanticCancellationToken,
    },
}

#[derive(Clone)]
struct SemanticSearchRequest {
    generation: u64,
    query: ParsedQuery,
    corpus_version: u64,
    scope_version: u64,
    prewarm: bool,
    window: TimeFilter,
    cancellation: SemanticCancellationToken,
}

pub enum SemanticSearchMessage {
    Progress {
        generation: u64,
        progress: SemanticProgress,
    },
    Complete(SemanticSearchResponse),
}

pub struct SemanticSearchResponse {
    pub generation: u64,
    pub filtered: Vec<usize>,
    pub metadata: HashMap<usize, SemanticResultMetadata>,
    pub error: Option<String>,
    pub progress: SemanticProgress,
    pub prewarm: bool,
    /// The listed sessions searched without semantic turns, by reason: their
    /// read missed, and the worker doesn't hold an earlier copy's turns.
    pub without_turns: SessionsWithoutTexts,
}

pub fn spawn_semantic_worker(
    clock: Arc<dyn Clock>,
) -> (
    mpsc::Sender<SemanticWorkerCommand>,
    mpsc::Receiver<SemanticSearchMessage>,
) {
    spawn_semantic_worker_with(clock, Arc::new(load_fastembed))
}

/// [`spawn_semantic_worker`] with the model `load_model` loads.
fn spawn_semantic_worker_with(
    clock: Arc<dyn Clock>,
    load_model: ModelLoader,
) -> (
    mpsc::Sender<SemanticWorkerCommand>,
    mpsc::Receiver<SemanticSearchMessage>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<SemanticWorkerCommand>();
    let (res_tx, res_rx) = mpsc::channel::<SemanticSearchMessage>();

    // Counted before the thread starts, so an exit right after this call
    // sees the worker.
    let counted = MODEL_THREADS.count_thread();
    std::thread::Builder::new()
        .name("semantic-worker".into())
        .spawn(move || {
            run_semantic_worker(counted, cmd_rx, res_tx, clock, load_model);
        })
        .expect("failed to spawn semantic search worker thread");

    (cmd_tx, res_rx)
}

/// `_counted` is the first parameter: it drops after the worker has freed
/// its model.
fn run_semantic_worker(
    _counted: CountedThread,
    cmd_rx: mpsc::Receiver<SemanticWorkerCommand>,
    res_tx: mpsc::Sender<SemanticSearchMessage>,
    clock: Arc<dyn Clock>,
    load_model: ModelLoader,
) {
    let mut worker = SemanticWorker {
        corpus: WorkerCorpus::default(),
        index: SemanticIndexState::new(clock),
        model: Model::new(load_model, &MODEL_THREADS),
        results: res_tx,
    };

    while let Ok(command) = cmd_rx.recv() {
        let mut request = worker.corpus.apply_command(command);
        while let Ok(pending) = cmd_rx.try_recv() {
            if let Some(search) = worker.corpus.apply_command(pending) {
                request = Some(search);
            }
        }
        worker.respond_to(request);
    }
}

/// The worker's state across requests.
struct SemanticWorker {
    /// The corpus and scope the commands set, and the turns read for them.
    corpus: WorkerCorpus,
    index: SemanticIndexState,
    model: Model,
    results: mpsc::Sender<SemanticSearchMessage>,
}

impl SemanticWorker {
    /// Sends the response to `request`, the newest search the commands sent,
    /// once its corpus and scope versions have arrived. Drops the turns and
    /// the index built for an earlier corpus once the corpus is empty.
    fn respond_to(&mut self, request: Option<SemanticSearchRequest>) {
        if self.corpus.rows.is_empty() {
            self.corpus.semantic_turns.clear();
            self.index.clear_corpus();
        }
        let Some(request) = request else {
            return;
        };
        match self.corpus.version_state_for(&request) {
            Some(VersionState::Current) => {}
            Some(VersionState::Future) => {
                self.corpus.pending_search = Some(request);
                return;
            }
            Some(VersionState::Stale) | None => return,
        }
        let response = self.response_to(&request);
        let _ = self.results.send(SemanticSearchMessage::Complete(response));
    }

    /// The response to `request`. A prewarm works on the full corpus, a
    /// search on its scope; when that is empty, or the request was cancelled
    /// before it started, completes without reading turns or loading the
    /// model.
    fn response_to(&mut self, request: &SemanticSearchRequest) -> SemanticSearchResponse {
        if request.cancellation.is_cancelled() {
            return failed_semantic_response(
                request.generation,
                request.prewarm,
                AppError::SemanticSearchCancelled.to_string(),
            );
        }
        if request.query.is_effectively_empty() && !request.prewarm {
            return SemanticSearchResponse {
                generation: request.generation,
                filtered: Vec::new(),
                metadata: HashMap::new(),
                error: None,
                progress: SemanticProgress::Idle,
                prewarm: request.prewarm,
                without_turns: SessionsWithoutTexts::default(),
            };
        }
        let rows_are_empty = if request.prewarm {
            self.corpus.rows.is_empty()
        } else {
            self.corpus.scope.is_empty()
        };
        if rows_are_empty {
            return empty_semantic_response(request.generation, request.prewarm);
        }
        // Start loading the model while the corpus is read.
        self.model.start_loading(request.generation);
        self.read_and_rank(request)
    }

    /// The response to `request` over the corpus's turns, read now: its
    /// ranked rows or its prewarm. Only a request with chunks to work on
    /// waits for the model.
    fn read_and_rank(&mut self, request: &SemanticSearchRequest) -> SemanticSearchResponse {
        let cancellation = &request.cancellation;
        let LoadedCorpus {
            candidates: full_corpus,
            without_turns,
        } = self.corpus.loaded_corpus_candidates();
        let scope = self
            .corpus
            .scope
            .iter()
            .filter_map(|index| full_corpus.get(*index).cloned())
            .collect::<Vec<_>>();
        let index_request = SemanticIndexRequest {
            query: request.query.semantic_text(),
            literal_filters: request.query.literals(),
            full_corpus: &full_corpus,
            scope: &scope,
            prewarm: request.prewarm,
            chunk_hits: ChunkHits::None,
            window: request.window,
        };
        let generation = request.generation;
        let fail = |error: String| failed_semantic_response(generation, request.prewarm, error);
        let results = &self.results;
        let report_wait = || {
            let _ = results.send(SemanticSearchMessage::Progress {
                generation,
                progress: SemanticProgress::InitializingModel,
            });
        };
        let mut response = match self.index.has_chunks(&index_request, cancellation) {
            Ok(true) => match self
                .model
                .wait_for_model(generation, cancellation, report_wait)
            {
                Ok(embedder) => rank_or_prewarm_semantic_request(
                    generation,
                    &index_request,
                    &request.query,
                    &mut self.index,
                    embedder,
                    cancellation,
                    results,
                )
                .unwrap_or_else(|error| fail(error.to_string())),
                Err(error) => fail(error.to_string()),
            },
            Ok(false) => match self.index.clear_empty(&index_request, cancellation) {
                Ok(()) => empty_semantic_response(generation, request.prewarm),
                Err(error) => fail(error.to_string()),
            },
            Err(error) => fail(error.to_string()),
        };
        response.without_turns = without_turns;
        response
    }
}

type Embedder = Box<dyn SemanticEmbedder + Send>;

/// Loads the semantic model: [`FastembedEmbedder`], or a test's stand-in.
type ModelLoader = Arc<dyn Fn() -> Result<Embedder> + Send + Sync>;

fn load_fastembed() -> Result<Embedder> {
    Ok(Box::new(FastembedEmbedder::new_quiet()?))
}

/// The threads of this process that load, use or free the semantic model:
/// each worker and each load. [`crate::run`] checks them before the process
/// ends.
pub static MODEL_THREADS: ModelThreads = ModelThreads::new();

/// A count of running threads.
pub struct ModelThreads(AtomicUsize);

impl ModelThreads {
    const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// True while a thread counted here runs.
    pub fn any_running(&self) -> bool {
        self.0.load(Ordering::SeqCst) > 0
    }

    /// Counts a thread until the returned value drops.
    fn count_thread(&'static self) -> CountedThread {
        self.0.fetch_add(1, Ordering::SeqCst);
        CountedThread(self)
    }
}

struct CountedThread(&'static ModelThreads);

impl Drop for CountedThread {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The worker's model across requests. A load runs on a thread of its own
/// and keeps running across requests that don't wait for it: those without
/// chunks to work on, and cancelled ones. Nothing joins a load when the
/// worker ends; each load counts in `threads` while it runs.
struct Model {
    loader: ModelLoader,
    threads: &'static ModelThreads,
    state: ModelState,
}

enum ModelState {
    Absent,
    /// Loading, started for the request of generation `started_by`; `ended`
    /// receives once the load ends.
    Loading {
        started_by: u64,
        load: std::thread::JoinHandle<Result<Embedder>>,
        ended: mpsc::Receiver<()>,
    },
    Ready(Embedder),
}

/// The interval between a model wait's checks of its request's
/// cancellation: a cancellation doesn't wake the waiter.
const CANCELLATION_CHECK_EVERY: Duration = Duration::from_millis(50);

impl Model {
    fn new(loader: ModelLoader, threads: &'static ModelThreads) -> Self {
        Self {
            loader,
            threads,
            state: ModelState::Absent,
        }
    }

    /// Starts loading the model for the request of `generation`, unless it
    /// is loading or loaded.
    fn start_loading(&mut self, generation: u64) {
        if !matches!(self.state, ModelState::Absent) {
            return;
        }
        let loader = Arc::clone(&self.loader);
        // Counted before the thread starts, so an exit right after this call
        // sees the load.
        let counted = self.threads.count_thread();
        let (end, ended) = mpsc::channel();
        let load = std::thread::Builder::new()
            .name("model-load".into())
            .spawn(move || {
                let model = loader();
                drop(counted);
                let _ = end.send(());
                model
            })
            .expect("failed to spawn the semantic model load");
        self.state = ModelState::Loading {
            started_by: generation,
            load,
            ended,
        };
    }

    /// The model for the request of `generation`, once its load ends;
    /// `report_wait` runs each time the request waits for an unfinished
    /// load.
    /// - When an earlier request's load failed, a new load starts for this
    ///   one.
    /// - When this request's own load fails, the request fails, and the next
    ///   request loads again.
    /// - Once `cancellation` is cancelled, stops waiting and leaves the load
    ///   running for the next request.
    fn wait_for_model(
        &mut self,
        generation: u64,
        cancellation: &SemanticCancellationToken,
        mut report_wait: impl FnMut(),
    ) -> Result<&mut dyn SemanticEmbedder> {
        loop {
            match std::mem::replace(&mut self.state, ModelState::Absent) {
                ModelState::Ready(model) => {
                    self.state = ModelState::Ready(model);
                    break;
                }
                ModelState::Absent => self.start_loading(generation),
                ModelState::Loading {
                    started_by,
                    load,
                    ended,
                } => {
                    if !load.is_finished() {
                        report_wait();
                    }
                    if let Err(cancelled) = wait_for_end(&ended, cancellation) {
                        self.state = ModelState::Loading {
                            started_by,
                            load,
                            ended,
                        };
                        return Err(cancelled);
                    }
                    match joined(load) {
                        Ok(model) => self.state = ModelState::Ready(model),
                        Err(error) if started_by == generation => return Err(error),
                        Err(_) => {}
                    }
                }
            }
        }
        match &mut self.state {
            ModelState::Ready(model) => Ok(model.as_mut()),
            _ => unreachable!("the loop ends with the model ready"),
        }
    }
}

/// Waits until `ended` receives, or the load holding its sender ends by a
/// panic; `SemanticSearchCancelled` once `cancellation` is cancelled.
fn wait_for_end(
    ended: &mpsc::Receiver<()>,
    cancellation: &SemanticCancellationToken,
) -> Result<()> {
    loop {
        if cancellation.is_cancelled() {
            return Err(AppError::SemanticSearchCancelled);
        }
        match ended.recv_timeout(CANCELLATION_CHECK_EVERY) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// The model `load` loaded; its panic resumes on this thread.
fn joined(load: std::thread::JoinHandle<Result<Embedder>>) -> Result<Embedder> {
    load.join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[derive(Default)]
struct WorkerCorpus {
    corpus_version: u64,
    scope_version: u64,
    scope_corpus_version: u64,
    rows: Arc<Vec<Arc<Conversation>>>,
    scope: Arc<Vec<usize>>,
    pending_search: Option<SemanticSearchRequest>,
    /// The semantic turns read for each session the corpus's rows list.
    semantic_turns: HashMap<SessionKey, HeldTurns>,
}

/// One session's semantic turns, as the semantic stage reads them.
#[derive(Default)]
struct HeldTurns {
    /// The newest turns read; `None` until a read of the session lands.
    turns: Option<TurnsRead>,
    /// The corpus version the last read of the row's copy missed in, and the
    /// reason. Read the copy again once the corpus changes.
    missed: Option<(u64, ReadFailure)>,
}

/// A copy's semantic turns.
struct TurnsRead {
    /// The generation of the copy read: the row's, or a newer copy's that
    /// replaced it.
    generation: i64,
    /// A row with the turns, as the semantic stage reads it. Rows of the same
    /// copy share it: the stage reads the turns, the path and the session ID
    /// alone, each the same for every row of the copy.
    loaded: Arc<Conversation>,
}

impl HeldTurns {
    /// The turns to search for a row of `copy`; `None` when they are not
    /// read, or are of an earlier copy.
    fn of_copy(&self, copy: &CopyKey) -> Option<&TurnsRead> {
        self.turns
            .as_ref()
            .filter(|turns| turns.generation >= copy.generation)
    }

    /// True when `copy`'s turns are to be read in corpus version
    /// `corpus_version`.
    fn needs_read(&self, copy: &CopyKey, corpus_version: u64) -> bool {
        self.of_copy(copy).is_none()
            && self
                .missed
                .as_ref()
                .is_none_or(|(missed_in, _)| *missed_in != corpus_version)
    }

    /// Holds `read`, the read of a row's turns in corpus version
    /// `corpus_version`.
    fn finish_read(&mut self, read: TurnsReadResult, corpus_version: u64) {
        match read {
            Ok(turns) => {
                self.turns = Some(turns);
                self.missed = None;
            }
            Err(failure) => self.missed = Some((corpus_version, failure)),
        }
    }
}

type TurnsReadResult = std::result::Result<TurnsRead, ReadFailure>;

/// Reads the semantic turns of each of `rows`, each a row and its copy, from
/// the copy the cache holds now: one result per row, in order.
fn read_turns(rows: &[(&Conversation, &CachedSession)]) -> Vec<TurnsReadResult> {
    let reads = match Conversation::load_held_semantic_turns_of(rows) {
        Ok(reads) => reads,
        Err(error) => {
            let failure = ReadFailure::of(&error);
            return rows.iter().map(|_| Err(failure.clone())).collect();
        }
    };
    reads
        .into_iter()
        .map(|read| {
            read.map(|copy| TurnsRead {
                generation: copy.generation,
                loaded: Arc::new(copy.row),
            })
            .map_err(ReadFailure::of_miss)
        })
        .collect()
}

/// The corpus's rows as the semantic stage searches them.
struct LoadedCorpus {
    candidates: Vec<SemanticIndexCandidate>,
    /// The cached rows without semantic turns, counted by reason: their read
    /// missed, and the worker doesn't hold an earlier copy's turns.
    without_turns: SessionsWithoutTexts,
}

enum VersionState {
    Current,
    Future,
    Stale,
}

impl WorkerCorpus {
    fn apply_command(&mut self, command: SemanticWorkerCommand) -> Option<SemanticSearchRequest> {
        match command {
            SemanticWorkerCommand::UpdateCorpus {
                corpus_version,
                conversations,
            } => {
                if corpus_version >= self.corpus_version {
                    self.corpus_version = corpus_version;
                    self.rows = conversations;
                }
                self.take_ready_pending()
            }
            SemanticWorkerCommand::UpdateScope {
                corpus_version,
                scope_version,
                indices,
            } => {
                if scope_version >= self.scope_version {
                    self.scope_corpus_version = corpus_version;
                    self.scope_version = scope_version;
                    self.scope = indices;
                }
                self.take_ready_pending()
            }
            SemanticWorkerCommand::Search {
                generation,
                query,
                corpus_version,
                scope_version,
                prewarm,
                window,
                cancellation,
            } => Some(SemanticSearchRequest {
                generation,
                query,
                corpus_version,
                scope_version,
                prewarm,
                window,
                cancellation,
            }),
        }
    }

    fn take_ready_pending(&mut self) -> Option<SemanticSearchRequest> {
        let request = self.pending_search.take()?;
        match self.version_state_for(&request) {
            Some(VersionState::Current) | Some(VersionState::Stale) => Some(request),
            Some(VersionState::Future) | None => {
                self.pending_search = Some(request);
                None
            }
        }
    }

    fn version_state_for(&self, request: &SemanticSearchRequest) -> Option<VersionState> {
        if self.scope_corpus_version != self.corpus_version {
            return Some(VersionState::Future);
        }
        if self.corpus_version == request.corpus_version
            && self.scope_version == request.scope_version
        {
            Some(VersionState::Current)
        } else if self.corpus_version < request.corpus_version
            || self.scope_version < request.scope_version
        {
            Some(VersionState::Future)
        } else {
            Some(VersionState::Stale)
        }
    }

    fn full_corpus_candidates(&self) -> Vec<SemanticIndexCandidate> {
        self.rows
            .iter()
            .enumerate()
            .map(|(index, conversation)| {
                SemanticIndexCandidate::of_session(index, conversation.clone())
            })
            .collect()
    }

    /// The corpus's rows as candidates, each cached row with its semantic
    /// turns. Read each session's turns once for its copy, reading the
    /// sessions not held yet together, and hold them while a row of the
    /// corpus lists the session. A row whose read fails keeps its session's
    /// earlier turns; a row without earlier turns counts as loading while its
    /// cached copy is not ready, and as unreadable otherwise.
    fn loaded_corpus_candidates(&mut self) -> LoadedCorpus {
        let mut held = std::mem::take(&mut self.semantic_turns);
        let mut kept = HashMap::with_capacity(held.len());
        let mut sessions_to_read = Vec::new();
        let mut rows_to_read = Vec::new();
        for row in self.rows.iter() {
            let Some(cached) = &row.cached_session else {
                continue;
            };
            let copy = cached.copy_key();
            if kept.contains_key(&copy.session) {
                continue;
            }
            let turns = held.remove(&copy.session).unwrap_or_default();
            if turns.needs_read(&copy, self.corpus_version) {
                sessions_to_read.push(copy.session.clone());
                rows_to_read.push((row.as_ref(), cached));
            }
            kept.insert(copy.session, turns);
        }
        let reads = sessions_to_read.into_iter().zip(read_turns(&rows_to_read));
        for (session, read) in reads {
            if let Some(turns) = kept.get_mut(&session) {
                turns.finish_read(read, self.corpus_version);
            }
        }
        self.semantic_turns = kept;

        let mut without_turns = SessionsWithoutTexts::default();
        let mut candidates = self.full_corpus_candidates();
        for candidate in &mut candidates {
            let Some(cached) = &candidate.conversation().cached_session else {
                continue;
            };
            let copy = cached.copy_key();
            let held = &self.semantic_turns[&copy.session];
            match (&held.turns, &held.missed) {
                (Some(turns), _) => {
                    *candidate = SemanticIndexCandidate::of_session(
                        candidate.index(),
                        Arc::clone(&turns.loaded),
                    );
                }
                (None, Some((_, failure))) => without_turns.count(failure),
                (None, None) => without_turns.unreadable += 1,
            }
        }
        LoadedCorpus {
            candidates,
            without_turns,
        }
    }

    #[cfg(test)]
    fn semantic_candidates(&self) -> Vec<SemanticIndexCandidate> {
        self.scope
            .iter()
            .filter_map(|&index| {
                self.rows.get(index).map(|conversation| {
                    SemanticIndexCandidate::of_session(index, conversation.clone())
                })
            })
            .collect()
    }
}

/// The candidates the worker embeds and ranks for a session list of `rows`.
#[cfg(test)]
pub(crate) fn session_list_candidates(rows: &[Conversation]) -> Vec<SemanticIndexCandidate> {
    let mut corpus = WorkerCorpus::default();
    corpus.apply_command(SemanticWorkerCommand::UpdateCorpus {
        corpus_version: 1,
        conversations: Arc::new(rows.iter().cloned().map(Arc::new).collect()),
    });
    corpus.loaded_corpus_candidates().candidates
}

fn rank_or_prewarm_semantic_request(
    generation: u64,
    request: &SemanticIndexRequest<'_>,
    parsed: &ParsedQuery,
    state: &mut SemanticIndexState,
    embedder: &mut dyn SemanticEmbedder,
    cancellation: &SemanticCancellationToken,
    res_tx: &mpsc::Sender<SemanticSearchMessage>,
) -> Result<SemanticSearchResponse> {
    let response = state.refresh_or_prewarm(request, embedder, cancellation, |progress| {
        let _ = res_tx.send(SemanticSearchMessage::Progress {
            generation,
            progress: semantic_progress(progress),
        });
    })?;
    Ok(semantic_search_response(
        generation,
        response,
        request.full_corpus,
        parsed,
    ))
}

fn semantic_search_response(
    generation: u64,
    response: SemanticIndexResponse,
    _conversations: &[SemanticIndexCandidate],
    _parsed: &ParsedQuery,
) -> SemanticSearchResponse {
    let filtered = response
        .hits
        .iter()
        .map(|hit| hit.conversation_index)
        .collect::<Vec<_>>();
    let metadata = response
        .hits
        .into_iter()
        .map(|hit| {
            let explanation = hit.explanation;
            (
                hit.conversation_index,
                SemanticResultMetadata {
                    kind: SemanticResultKind::Embedded,
                    score_breakdown: hit.score_breakdown,
                    explanation,
                },
            )
        })
        .collect();

    SemanticSearchResponse {
        generation,
        filtered,
        metadata,
        error: None,
        progress: semantic_progress(response.progress),
        prewarm: response.prewarm,
        without_turns: SessionsWithoutTexts::default(),
    }
}

fn empty_semantic_response(generation: u64, prewarm: bool) -> SemanticSearchResponse {
    SemanticSearchResponse {
        generation,
        filtered: Vec::new(),
        metadata: HashMap::new(),
        error: None,
        progress: SemanticProgress::EmptyCorpus,
        prewarm,
        without_turns: SessionsWithoutTexts::default(),
    }
}

fn failed_semantic_response(
    generation: u64,
    prewarm: bool,
    error: String,
) -> SemanticSearchResponse {
    SemanticSearchResponse {
        generation,
        filtered: Vec::new(),
        metadata: HashMap::new(),
        error: Some(error),
        progress: SemanticProgress::Failed,
        prewarm,
        without_turns: SessionsWithoutTexts::default(),
    }
}

fn semantic_progress(progress: SemanticIndexProgress) -> SemanticProgress {
    match progress {
        SemanticIndexProgress::Embedding { completed, total } => {
            SemanticProgress::Embedding { completed, total }
        }
        SemanticIndexProgress::CacheReady => SemanticProgress::CacheReady,
        SemanticIndexProgress::Ranking => SemanticProgress::Ranking,
        SemanticIndexProgress::Complete => SemanticProgress::Complete,
        SemanticIndexProgress::EmptyCorpus => SemanticProgress::EmptyCorpus,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// The word that makes a passage the nearest to every query for
    /// [`MarkedPassageEmbedder`].
    pub(crate) const NEAREST_PASSAGE_MARK: &str = "lodestar";

    /// A stand-in model: a passage containing [`NEAREST_PASSAGE_MARK`] embeds
    /// as every query does, and every other passage at an angle from them.
    pub(crate) struct MarkedPassageEmbedder;

    impl SemanticEmbedder for MarkedPassageEmbedder {
        fn dimensions(&self) -> usize {
            2
        }

        fn embed_passages(&mut self, passages: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(passages
                .iter()
                .map(|passage| {
                    if passage.contains(NEAREST_PASSAGE_MARK) {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.6, 0.8]
                    }
                })
                .collect())
        }

        fn embed_query(&mut self, _query: &str) -> Result<Option<Vec<f32>>> {
            Ok(Some(vec![1.0, 0.0]))
        }
    }

    /// A semantic worker whose model is [`MarkedPassageEmbedder`].
    pub(crate) fn spawn_marked_passage_worker(
        clock: Arc<dyn Clock>,
    ) -> (
        mpsc::Sender<SemanticWorkerCommand>,
        mpsc::Receiver<SemanticSearchMessage>,
    ) {
        spawn_semantic_worker_with(clock, Arc::new(|| Ok(Box::new(MarkedPassageEmbedder))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Conversation;
    use crate::semantic::test_fixtures::{SemanticConversationFixture, beta_hit_metadata};
    use std::time::Duration;

    /// The longest a test waits for the worker's next message before it
    /// fails. The model's first load doesn't send one, and beside a full test run
    /// it runs many times slower than alone.
    const WORKER_RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

    fn conversation(path: &str, semantic_turns: Vec<&str>) -> Conversation {
        SemanticConversationFixture::new(path, semantic_turns)
            .with_normalized_search_text_lower()
            .build()
    }

    fn corpus(conversations: Vec<Conversation>) -> Arc<Vec<Arc<Conversation>>> {
        Arc::new(conversations.into_iter().map(Arc::new).collect())
    }

    fn send_worker_setup(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        semantic_turns: Vec<&str>,
        query: &str,
        prewarm: bool,
    ) {
        tx.send(SemanticWorkerCommand::UpdateCorpus {
            corpus_version: 1,
            conversations: corpus(vec![conversation(
                "/projects/project-a/session-a.jsonl",
                semantic_turns,
            )]),
        })
        .expect("send corpus");
        tx.send(SemanticWorkerCommand::UpdateScope {
            corpus_version: 1,
            scope_version: 1,
            indices: Arc::new(vec![0]),
        })
        .expect("send scope");
        tx.send(SemanticWorkerCommand::Search {
            generation: 1,
            query: ParsedQuery::parse(query),
            corpus_version: 1,
            scope_version: 1,
            prewarm,
            window: TimeFilter::default(),
            cancellation: SemanticCancellationToken::new(),
        })
        .expect("send semantic request");
    }

    fn recv_empty_complete(rx: &mpsc::Receiver<SemanticSearchMessage>) -> SemanticSearchResponse {
        let message = rx
            .recv_timeout(WORKER_RESPONSE_TIMEOUT)
            .expect("empty response");
        match message {
            SemanticSearchMessage::Complete(response) => {
                assert!(response.filtered.is_empty());
                assert!(response.metadata.is_empty());
                assert_eq!(response.error, None);
                response
            }
            SemanticSearchMessage::Progress { progress, .. } => {
                panic!("unexpected progress before empty response: {progress:?}");
            }
        }
    }

    #[test]
    fn maps_domain_hits_to_original_indices_and_metadata() {
        let (expected_score_breakdown, expected_explanation) = beta_hit_metadata(42, "session-b");
        let response = semantic_search_response(
            7,
            SemanticIndexResponse {
                hits: vec![crate::semantic::types::SemanticHit::new(
                    expected_score_breakdown,
                    expected_explanation.clone(),
                )],
                chunk_hits: Vec::new(),
                indexed_chunk_count: 1,
                missing_chunk_count: 0,
                query_embedding_returned: true,
                progress: SemanticIndexProgress::Complete,
                prewarm: false,
                store_use: None,
            },
            &[],
            &ParsedQuery::parse("beta"),
        );

        assert_eq!(response.generation, 7);
        assert_eq!(response.filtered, vec![42]);
        assert_eq!(response.progress, SemanticProgress::Complete);
        let metadata = &response.metadata[&42];
        assert_eq!(metadata.score_breakdown, expected_score_breakdown);
        assert_eq!(metadata.explanation, expected_explanation);
    }

    #[test]
    fn empty_visible_dialogue_returns_before_embedder_initialization() {
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        send_worker_setup(&tx, vec![], "alpha", false);
        let response = recv_empty_complete(&rx);
        loader.release();
        assert_eq!(response.progress, SemanticProgress::EmptyCorpus);
    }

    #[test]
    fn empty_quoted_search_returns_idle_without_embedding() {
        let (tx, rx) = spawn_semantic_worker(Arc::new(crate::clock::TestClock::default()));
        send_worker_setup(&tx, vec!["visible dialogue"], "\"\"", false);
        let response = recv_empty_complete(&rx);
        assert_eq!(response.progress, SemanticProgress::Idle);
    }

    #[test]
    fn empty_prewarm_search_builds_cache_without_idle_short_circuit() {
        let (tx, rx) = spawn_semantic_worker_with(
            Arc::new(crate::clock::TestClock::default()),
            Arc::new(|| unit_embedder(0)),
        );
        send_worker_setup(&tx, vec!["visible dialogue"], "\"\"", true);

        loop {
            match rx
                .recv_timeout(WORKER_RESPONSE_TIMEOUT)
                .expect("prewarm response")
            {
                SemanticSearchMessage::Progress { .. } => continue,
                SemanticSearchMessage::Complete(response) => {
                    assert!(response.prewarm);
                    assert!(response.filtered.is_empty());
                    assert!(response.metadata.is_empty());
                    assert_eq!(response.error, None);
                    assert_ne!(response.progress, SemanticProgress::Idle);
                    break;
                }
            }
        }
    }

    #[test]
    fn worker_builds_distinct_full_corpus_and_scoped_candidates() {
        let mut worker = WorkerCorpus::default();
        worker.apply_command(SemanticWorkerCommand::UpdateCorpus {
            corpus_version: 1,
            conversations: corpus(vec![
                conversation("/projects/project-a/session-a.jsonl", vec!["hidden"]),
                conversation("/projects/project-a/session-b.jsonl", vec!["visible"]),
            ]),
        });
        worker.apply_command(SemanticWorkerCommand::UpdateScope {
            corpus_version: 1,
            scope_version: 1,
            indices: Arc::new(vec![1]),
        });

        let full_corpus = worker.full_corpus_candidates();
        let candidates = worker.semantic_candidates();

        assert_eq!(full_corpus.len(), 2);
        assert_eq!(full_corpus[0].index(), 0);
        assert_eq!(full_corpus[1].index(), 1);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].index(), 1);
        assert_eq!(candidates[0].conversation().semantic_turns, vec!["visible"]);
    }

    /// `rows`, as the corpus of version `version`.
    fn update_corpus(worker: &mut WorkerCorpus, version: u64, rows: &[Conversation]) {
        worker.apply_command(SemanticWorkerCommand::UpdateCorpus {
            corpus_version: version,
            conversations: Arc::new(rows.iter().cloned().map(Arc::new).collect()),
        });
    }

    fn question(text: &str) -> serde_json::Value {
        crate::search::test_fixtures::claude_user_record(
            text,
            crate::search::test_fixtures::october(20, 9),
        )
    }

    fn turns_of(corpus: &LoadedCorpus) -> Vec<Vec<String>> {
        corpus
            .candidates
            .iter()
            .map(|candidate| candidate.conversation().semantic_turns.clone())
            .collect()
    }

    /// A copy's semantic turns are read once while a row lists its session:
    /// the next search, and a row replaced without a new copy, such as on a
    /// snapshot rebuild or a rename, search the row read for the copy.
    #[test]
    fn cached_rows_semantic_turns_are_read_once_per_copy() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[(
            "turns",
            vec![question("held question")],
        )]);
        let mut worker = WorkerCorpus::default();
        update_corpus(&mut worker, 1, &sessions.rows);

        let first = worker.loaded_corpus_candidates();
        let second = worker.loaded_corpus_candidates();
        let mut renamed = sessions.rows[0].clone();
        renamed.custom_title = Some("renamed".to_owned());
        update_corpus(&mut worker, 2, &[renamed]);
        let after_rename = worker.loaded_corpus_candidates();

        assert_eq!(
            turns_of(&first),
            [["held question"]],
            "the candidate holds the copy's semantic turns"
        );
        for (search, corpus) in [("the next search", second), ("a renamed row", after_rename)] {
            assert!(
                Arc::ptr_eq(
                    first.candidates[0].conversation(),
                    corpus.candidates[0].conversation()
                ),
                "{search} searches the row read for the copy"
            );
        }
    }

    /// A row's copy replaced by another write is searched as the cache holds
    /// it now. A row of a session no longer in the session cache doesn't
    /// have any turns and counts as unreadable.
    #[test]
    fn replaced_copy_is_searched_and_removed_session_counts_unreadable() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[
            ("replaced", vec![question("first wording")]),
            ("removed", vec![question("gone question")]),
            ("kept", vec![question("kept question")]),
        ]);
        let mut worker = WorkerCorpus::default();
        update_corpus(&mut worker, 1, &sessions.rows);
        sessions.rewrite(0, &[question("second wording")]);
        sessions.remove(1);

        let corpus = worker.loaded_corpus_candidates();

        assert_eq!(
            turns_of(&corpus),
            [
                vec!["second wording".to_owned()],
                Vec::new(),
                vec!["kept question".to_owned()]
            ],
            "the replaced row searches the cache's copy; the removed one doesn't search any turns"
        );
        assert_eq!(
            corpus.without_turns.unreadable, 1,
            "the removed session counts unreadable"
        );
    }

    /// A row of a session another rearview is writing doesn't have any turns
    /// and counts as loading, not unreadable.
    #[test]
    fn session_being_written_counts_loading_not_unreadable() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[
            ("written", vec![question("first wording")]),
            ("kept", vec![question("kept question")]),
        ]);
        sessions.mark_writing(0);
        let mut worker = WorkerCorpus::default();
        update_corpus(&mut worker, 1, &sessions.rows);

        let corpus = worker.loaded_corpus_candidates();

        assert_eq!(
            turns_of(&corpus),
            [Vec::new(), vec!["kept question".to_owned()]],
            "the other session's turns are searched"
        );
        assert_eq!(
            corpus.without_turns,
            SessionsWithoutTexts {
                loading: 1,
                unreadable: 0
            },
            "the session being written counts as loading"
        );
    }

    /// When the read of a newer copy fails, its row keeps searching the
    /// session's earlier turns and doesn't count as unreadable.
    #[test]
    fn failed_read_of_newer_copy_keeps_earlier_turns() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[
            ("changed", vec![question("first wording")]),
            ("kept", vec![question("kept question")]),
        ]);
        let mut worker = WorkerCorpus::default();
        update_corpus(&mut worker, 1, &sessions.rows);
        let first = worker.loaded_corpus_candidates();
        sessions.rewrite(0, &[question("second wording")]);
        let newer = sessions.listed_row(0);
        sessions.remove(0);
        update_corpus(&mut worker, 2, &[newer, sessions.rows[1].clone()]);

        let corpus = worker.loaded_corpus_candidates();

        assert_eq!(
            (turns_of(&corpus), corpus.without_turns.unreadable),
            (turns_of(&first), 0),
            "the failed read keeps the session's earlier turns"
        );
        assert!(
            Arc::ptr_eq(
                first.candidates[1].conversation(),
                corpus.candidates[1].conversation()
            ),
            "the other session's turns stay held"
        );
    }

    /// A failed read is not retried in its corpus version, and is retried in
    /// the next one.
    #[test]
    fn failed_read_is_retried_once_the_corpus_changes() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[
            ("returning", vec![question("first wording")]),
            ("kept", vec![question("kept question")]),
        ]);
        let mut worker = WorkerCorpus::default();
        update_corpus(&mut worker, 1, &sessions.rows);
        sessions.remove(0);
        assert_eq!(
            worker.loaded_corpus_candidates().without_turns.unreadable,
            1,
            "the read of the removed session fails"
        );
        sessions.rewrite(0, &[question("written again")]);

        let same_version = worker.loaded_corpus_candidates();
        update_corpus(&mut worker, 2, &sessions.rows);
        let next_version = worker.loaded_corpus_candidates();

        assert_eq!(
            (
                turns_of(&same_version)[0].clone(),
                same_version.without_turns.unreadable
            ),
            (Vec::<String>::new(), 1),
            "the failed read isn't retried in its corpus version"
        );
        assert_eq!(
            (
                turns_of(&next_version)[0].clone(),
                next_version.without_turns.unreadable
            ),
            (vec!["written again".to_owned()], 0),
            "the next corpus version reads the session again"
        );
    }

    /// A read that fails for one session of the scan fails that session
    /// alone: it keeps its earlier turns, isn't read again in its corpus
    /// version, and is read again in the next one.
    #[test]
    fn failed_read_of_one_session_in_scan_keeps_its_earlier_turns_until_next_corpus() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[
            ("failing", vec![question("first wording")]),
            ("read", vec![question("first question")]),
        ]);
        let mut worker = WorkerCorpus::default();
        update_corpus(&mut worker, 1, &sessions.rows);
        let first = worker.loaded_corpus_candidates();
        sessions.rewrite(0, &[question("second wording")]);
        sessions.rewrite(1, &[question("second question")]);
        sessions.store_turns(0, &[0xff]);
        let newer = [sessions.listed_row(0), sessions.listed_row(1)];
        update_corpus(&mut worker, 2, &newer);

        let failed = worker.loaded_corpus_candidates();
        sessions.store_turns(0, b"second wording");
        let same_version = worker.loaded_corpus_candidates();
        update_corpus(&mut worker, 3, &newer);
        let next_version = worker.loaded_corpus_candidates();

        assert_eq!(
            (turns_of(&failed), failed.without_turns.unreadable),
            (
                vec![
                    turns_of(&first)[0].clone(),
                    vec!["second question".to_owned()]
                ],
                0
            ),
            "the failing session keeps its earlier turns; the other reads its new ones"
        );
        assert_eq!(
            turns_of(&same_version)[0],
            turns_of(&first)[0],
            "the failed read isn't retried in its corpus version"
        );
        assert_eq!(
            turns_of(&next_version)[0],
            ["second wording"],
            "the next corpus version reads the session again"
        );
    }

    #[test]
    fn stale_search_is_not_current_after_scope_advances() {
        let mut worker = WorkerCorpus::default();
        worker.apply_command(SemanticWorkerCommand::UpdateCorpus {
            corpus_version: 1,
            conversations: corpus(vec![conversation(
                "/projects/project-a/session-a.jsonl",
                vec!["visible"],
            )]),
        });
        worker.apply_command(SemanticWorkerCommand::UpdateScope {
            corpus_version: 1,
            scope_version: 2,
            indices: Arc::new(vec![0]),
        });
        let request = SemanticSearchRequest {
            generation: 1,
            query: ParsedQuery::parse("visible"),
            corpus_version: 1,
            scope_version: 1,
            prewarm: false,
            window: TimeFilter::default(),
            cancellation: SemanticCancellationToken::new(),
        };

        assert!(matches!(
            worker.version_state_for(&request),
            Some(VersionState::Stale)
        ));
    }

    /// A stand-in model: every passage and query embeds as one vector.
    struct UnitEmbedder;

    impl SemanticEmbedder for UnitEmbedder {
        fn dimensions(&self) -> usize {
            2
        }

        fn embed_passages(&mut self, passages: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(passages.iter().map(|_| vec![1.0, 0.0]).collect())
        }

        fn embed_query(&mut self, _query: &str) -> Result<Option<Vec<f32>>> {
            Ok(Some(vec![1.0, 0.0]))
        }
    }

    /// A model loader whose loads each report their start, then wait for
    /// [`Self::release`]; the load numbered `n`, from 0, gives `outcome(n)`.
    struct GatedLoader {
        loads: Arc<std::sync::atomic::AtomicUsize>,
        started: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
    }

    impl GatedLoader {
        fn new(
            outcome: impl Fn(usize) -> Result<Embedder> + Send + Sync + 'static,
        ) -> (Self, ModelLoader) {
            let loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (started_tx, started) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let release_rx = std::sync::Mutex::new(release_rx);
            let counted = Arc::clone(&loads);
            let loader: ModelLoader = Arc::new(move || {
                let load = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = started_tx.send(());
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(WORKER_RESPONSE_TIMEOUT)
                    .expect("the test releases the load");
                outcome(load)
            });
            (
                Self {
                    loads,
                    started,
                    release,
                },
                loader,
            )
        }

        fn wait_for_start(&self) {
            self.started
                .recv_timeout(WORKER_RESPONSE_TIMEOUT)
                .expect("a model load starts");
        }

        fn release(&self) {
            self.release.send(()).expect("the load waits for release");
        }

        fn loads(&self) -> usize {
            self.loads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn unit_embedder(_load: usize) -> Result<Embedder> {
        Ok(Box::new(UnitEmbedder))
    }

    /// Sends `rows` as the corpus and scope, then a search for `query` of
    /// `generation`.
    fn send_search(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        rows: &[Conversation],
        query: &str,
        generation: u64,
    ) {
        send_search_of_corpus(tx, rows, 1, query, generation);
    }

    /// [`send_search`] with `rows` as the corpus of `corpus_version`.
    fn send_search_of_corpus(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        rows: &[Conversation],
        corpus_version: u64,
        query: &str,
        generation: u64,
    ) {
        let every_row = (0..rows.len()).collect();
        send_search_in_scope(tx, rows, corpus_version, every_row, query, generation);
    }

    /// [`send_search_of_corpus`] over the rows at `scope` alone.
    fn send_search_in_scope(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        rows: &[Conversation],
        corpus_version: u64,
        scope: Vec<usize>,
        query: &str,
        generation: u64,
    ) {
        let search = search_command(
            query,
            generation,
            corpus_version,
            &SemanticCancellationToken::new(),
        );
        send_rows_then(tx, rows, corpus_version, scope, search);
    }

    /// [`send_search`], stopped once `requests` is cancelled.
    fn send_search_stopped_by(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        rows: &[Conversation],
        query: &str,
        generation: u64,
        requests: &SemanticCancellationToken,
    ) {
        let every_row = (0..rows.len()).collect();
        let search = search_command(query, generation, 1, requests);
        send_rows_then(tx, rows, 1, every_row, search);
    }

    /// A search for `query` of `generation` over the corpus and scope of
    /// `corpus_version`, stopped once `requests` is cancelled.
    fn search_command(
        query: &str,
        generation: u64,
        corpus_version: u64,
        requests: &SemanticCancellationToken,
    ) -> SemanticWorkerCommand {
        SemanticWorkerCommand::Search {
            generation,
            query: ParsedQuery::parse(query),
            corpus_version,
            scope_version: corpus_version,
            prewarm: false,
            window: TimeFilter::default(),
            cancellation: requests.child(),
        }
    }

    /// Sends `rows` as the corpus of `corpus_version`, the rows at `scope` as
    /// its scope, then `search`.
    fn send_rows_then(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        rows: &[Conversation],
        corpus_version: u64,
        scope: Vec<usize>,
        search: SemanticWorkerCommand,
    ) {
        tx.send(SemanticWorkerCommand::UpdateCorpus {
            corpus_version,
            conversations: Arc::new(rows.iter().cloned().map(Arc::new).collect()),
        })
        .expect("send corpus");
        tx.send(SemanticWorkerCommand::UpdateScope {
            corpus_version,
            scope_version: corpus_version,
            indices: Arc::new(scope),
        })
        .expect("send scope");
        tx.send(search).expect("send semantic request");
    }

    /// Waits for the worker to report that the search of `generation` waits
    /// for the model: its corpus read has ended.
    fn recv_initializing_model(rx: &mpsc::Receiver<SemanticSearchMessage>, generation: u64) {
        loop {
            match rx
                .recv_timeout(WORKER_RESPONSE_TIMEOUT)
                .expect("the worker waits for the model")
            {
                SemanticSearchMessage::Progress {
                    generation: reported,
                    progress: SemanticProgress::InitializingModel,
                } if reported == generation => return,
                SemanticSearchMessage::Progress { .. } => continue,
                SemanticSearchMessage::Complete(response) => panic!(
                    "the search of generation {} completed before it waited for the model: {:?}",
                    response.generation, response.error
                ),
            }
        }
    }

    /// The worker's next completed response, past its progress messages.
    fn recv_complete(rx: &mpsc::Receiver<SemanticSearchMessage>) -> SemanticSearchResponse {
        loop {
            match rx
                .recv_timeout(WORKER_RESPONSE_TIMEOUT)
                .expect("the worker completes the search")
            {
                SemanticSearchMessage::Progress { .. } => continue,
                SemanticSearchMessage::Complete(response) => return response,
            }
        }
    }

    #[test]
    fn model_load_starts_before_the_corpus_read_ends() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[(
            "read",
            vec![question("alpha question")],
        )]);
        let (started_tx, started_rx) = mpsc::channel();
        let load_model: ModelLoader = Arc::new(move || {
            let _ = started_tx.send(());
            Ok(Box::new(UnitEmbedder) as Embedder)
        });
        let gate =
            crate::tui::app::test_waits::ConnectionGate::closed(sessions.cache_path(), |_| true);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);

        send_search(&tx, &sessions.rows, "alpha", 1);
        let started = started_rx.recv_timeout(WORKER_RESPONSE_TIMEOUT);
        gate.open();
        let response = recv_complete(&rx);

        assert!(
            started.is_ok(),
            "the model load starts while the corpus read waits at the gate"
        );
        assert_eq!(
            (
                response.error,
                response.filtered,
                response.without_turns.unreadable
            ),
            (None, vec![0], 0),
            "the search ranks the session once both end"
        );
    }

    /// A load that fails while the search waits for it, held open past the
    /// corpus read.
    #[test]
    fn failed_model_load_fails_the_search_and_the_next_search_loads_again() {
        let (loader, load_model) = GatedLoader::new(|_| {
            Err(crate::error::AppError::InvalidEmbeddings(
                "the model is unavailable".to_owned(),
            ))
        });
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let rows = [conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )];

        let mut responses = Vec::new();
        for generation in [1, 2] {
            send_search(&tx, &rows, "alpha", generation);
            recv_initializing_model(&rx, generation);
            loader.release();
            responses.push(recv_complete(&rx));
        }

        for response in &responses {
            assert_eq!(
                (
                    &response.progress,
                    response.filtered.is_empty(),
                    response
                        .error
                        .as_deref()
                        .is_some_and(|error| error.contains("the model is unavailable")),
                ),
                (&SemanticProgress::Failed, true, true),
                "the search reports the failed load: {:?}",
                response.error
            );
        }
        assert_eq!(loader.loads(), 2, "the next search loads the model again");
    }

    /// The failed read ends while the model load is held open.
    #[test]
    fn failed_read_of_one_session_during_model_load_ranks_the_others() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[
            ("failing", vec![question("alpha wording")]),
            ("read", vec![question("alpha question")]),
        ]);
        sessions.store_turns(0, &[0xff]);
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);

        send_search(&tx, &sessions.rows, "alpha", 1);
        recv_initializing_model(&rx, 1);
        loader.release();
        let response = recv_complete(&rx);

        assert_eq!(
            (
                response.error,
                response.filtered,
                response.without_turns.unreadable
            ),
            (None, vec![1], 1),
            "the unreadable session is counted and the other is ranked"
        );
        assert_eq!(loader.loads(), 1, "the model loads once");
    }

    #[test]
    fn search_without_chunks_doesnt_wait_for_its_load_and_next_search_uses_that_load() {
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let without_turns = [conversation("/projects/project-a/session-a.jsonl", vec![])];
        let with_turns = [conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )];

        send_search_of_corpus(&tx, &without_turns, 1, "alpha", 1);
        loader.wait_for_start();
        let without_chunks = recv_complete(&rx);
        send_search_of_corpus(&tx, &with_turns, 2, "alpha", 2);
        recv_initializing_model(&rx, 2);
        loader.release();
        let ranked = recv_complete(&rx);

        assert_eq!(
            (without_chunks.error, without_chunks.filtered),
            (None, Vec::new()),
            "the search without chunks completes while its load is held"
        );
        assert_eq!(
            (ranked.error, ranked.filtered, loader.loads()),
            (None, vec![0], 1),
            "the next search ranks with the load the first one started"
        );
    }

    #[test]
    fn search_joining_an_earlier_searchs_failed_load_loads_again_and_ranks() {
        let (loader, load_model) = GatedLoader::new(|load| match load {
            0 => Err(crate::error::AppError::InvalidEmbeddings(
                "the model is unavailable".to_owned(),
            )),
            _ => unit_embedder(load),
        });
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let without_turns = [conversation("/projects/project-a/session-a.jsonl", vec![])];
        let with_turns = [conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )];

        send_search_of_corpus(&tx, &without_turns, 1, "alpha", 1);
        loader.wait_for_start();
        recv_complete(&rx);
        loader.release();
        send_search_of_corpus(&tx, &with_turns, 2, "alpha", 2);
        loader.wait_for_start();
        loader.release();
        let ranked = recv_complete(&rx);

        assert_eq!(
            (ranked.error, ranked.filtered, loader.loads()),
            (None, vec![0], 2),
            "the search loads the model again and ranks with that load"
        );
    }

    /// A corpus with turns in its first row alone.
    fn rows_with_turns_in_the_first() -> [Conversation; 2] {
        [
            conversation(
                "/projects/project-a/session-a.jsonl",
                vec!["alpha question"],
            ),
            conversation("/projects/project-a/session-b.jsonl", vec![]),
        ]
    }

    /// The cache's reads wait at a closed gate throughout.
    #[test]
    fn search_over_an_empty_scope_completes_without_reading_turns_or_loading_the_model() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[(
            "read",
            vec![question("alpha question")],
        )]);
        let gate =
            crate::tui::app::test_waits::ConnectionGate::closed(sessions.cache_path(), |_| true);
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);

        send_search_in_scope(&tx, &sessions.rows, 1, vec![], "alpha", 1);
        let response = recv_complete(&rx);
        gate.open();

        assert_eq!(
            (
                response.error,
                response.filtered,
                response.progress,
                loader.loads()
            ),
            (None, Vec::new(), SemanticProgress::EmptyCorpus, 0),
            "the search completes empty and doesn't load the model"
        );
    }

    #[test]
    fn prewarm_with_an_empty_scope_prewarms_the_full_corpus() {
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let rows = corpus(vec![conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )]);

        send_commands(&tx, 1, rows, Vec::new(), "", true);
        loader.wait_for_start();
        loader.release();
        let prewarmed = recv_complete(&rx);

        assert_eq!(
            (
                prewarmed.prewarm,
                prewarmed.error,
                prewarmed.progress,
                loader.loads()
            ),
            (true, None, SemanticProgress::CacheReady, 1),
            "the prewarm embeds the full corpus's turns"
        );
    }

    /// The rows are the worker's alone once the test drops its own.
    #[test]
    fn emptied_corpus_drops_the_earlier_rows_without_reading_or_loading() {
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let rows = corpus(vec![conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )]);
        let earlier_row = Arc::downgrade(&rows[0]);

        send_commands(&tx, 1, rows, vec![0], "alpha", false);
        loader.wait_for_start();
        loader.release();
        let ranked = recv_complete(&rx);
        send_commands(&tx, 2, corpus(Vec::new()), Vec::new(), "alpha", false);
        let emptied = recv_complete(&rx);

        assert_eq!(ranked.filtered, vec![0], "the first search ranks the row");
        assert_eq!(
            (emptied.progress, loader.loads()),
            (SemanticProgress::EmptyCorpus, 1),
            "the search over the empty corpus completes without loading again"
        );
        assert!(
            earlier_row.upgrade().is_none(),
            "the worker drops the earlier corpus's row"
        );
    }

    /// Sends `rows` as the corpus of `version`, the rows at `scope` as its
    /// scope, and a request for `query`, a prewarm when `prewarm` is set,
    /// of generation `version`.
    fn send_commands(
        tx: &mpsc::Sender<SemanticWorkerCommand>,
        version: u64,
        rows: Arc<Vec<Arc<Conversation>>>,
        scope: Vec<usize>,
        query: &str,
        prewarm: bool,
    ) {
        for command in [
            SemanticWorkerCommand::UpdateCorpus {
                corpus_version: version,
                conversations: rows,
            },
            SemanticWorkerCommand::UpdateScope {
                corpus_version: version,
                scope_version: version,
                indices: Arc::new(scope),
            },
            SemanticWorkerCommand::Search {
                generation: version,
                query: ParsedQuery::parse(query),
                corpus_version: version,
                scope_version: version,
                prewarm,
                window: TimeFilter::default(),
                cancellation: SemanticCancellationToken::new(),
            },
        ] {
            tx.send(command).expect("send command");
        }
    }

    /// Waits until `model`'s load ends.
    fn wait_until_load_ends(model: &Model) {
        let deadline = std::time::Instant::now() + WORKER_RESPONSE_TIMEOUT;
        while !matches!(&model.state, ModelState::Loading { load, .. } if load.is_finished()) {
            assert!(std::time::Instant::now() < deadline, "the model load ends");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The first load fails and ends before the request that loads again;
    /// the second load waits until the request reports its wait.
    #[test]
    fn load_started_again_after_an_earlier_requests_failed_load_reports_its_wait() {
        let (loader, load_model) = GatedLoader::new(|load| match load {
            0 => Err(crate::error::AppError::InvalidEmbeddings(
                "the model is unavailable".to_owned(),
            )),
            _ => unit_embedder(load),
        });
        static THREADS: ModelThreads = ModelThreads::new();
        let mut model = Model::new(load_model, &THREADS);
        model.start_loading(1);
        loader.wait_for_start();
        loader.release();
        wait_until_load_ends(&model);

        let mut waits = 0;
        let loaded = model
            .wait_for_model(2, &SemanticCancellationToken::new(), || {
                waits += 1;
                loader.release();
            })
            .is_ok();

        assert_eq!(
            (loaded, waits, loader.loads()),
            (true, 1, 2),
            "the request reports one wait, for the load started again"
        );
    }

    #[test]
    fn model_load_counts_as_running_until_it_ends() {
        static THREADS: ModelThreads = ModelThreads::new();
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let mut model = Model::new(load_model, &THREADS);

        model.start_loading(1);
        loader.wait_for_start();
        let while_waiting = THREADS.any_running();
        loader.release();
        wait_until_load_ends(&model);

        assert!(while_waiting, "the waiting load counts as running");
        assert!(
            !THREADS.any_running(),
            "the load stops counting once it ends"
        );
    }

    /// One session's two messages, each a passage of its own: the nearest to
    /// every query at 09:00 on 10 October, the other at 14:00.
    fn nearest_passage_before_noon() -> Vec<serde_json::Value> {
        use super::test_support::NEAREST_PASSAGE_MARK;
        use crate::search::test_fixtures::{claude_user_record, october};
        let text = |words: &str| format!("{words} {}", "survey notes ".repeat(100));
        vec![
            claude_user_record(
                &text(&format!("zircon quarry {NEAREST_PASSAGE_MARK} morning")),
                october(10, 9),
            ),
            claude_user_record(&text("zircon quarry afternoon"), october(10, 14)),
        ]
    }

    /// 10 October 2026 from noon on.
    fn from_noon_on_october_10() -> TimeFilter {
        TimeFilter {
            after: Some(
                crate::search::test_fixtures::october(10, 12)
                    .with_timezone(&crate::clock::Zone::System),
            ),
            before: None,
        }
    }

    /// The passage `agent search` ranks first for `query` over `sessions`
    /// under `window`, with [`test_support::MarkedPassageEmbedder`] as the
    /// model.
    fn agent_search_passage(
        sessions: &crate::search::test_fixtures::CachedClaudeSessions,
        query: &str,
        window: TimeFilter,
    ) -> crate::agent::refs::MessageRange {
        use crate::agent::refs::{AgentConversationKey, resolved_conversation_for_key};
        use crate::agent::search::{AgentConversationInput, AgentSearchRequest};
        use crate::agent::service::{AgentService, SemanticEngine, run_agent_semantic_hits};
        let keys = sessions
            .rows
            .iter()
            .map(|row| {
                AgentConversationKey::from_conversation(
                    row,
                    &crate::history::path::CanonicalDirectories::of_system(),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let inputs = sessions
            .rows
            .iter()
            .zip(&keys)
            .enumerate()
            .map(|(index, (row, key))| AgentConversationInput {
                conversation: row,
                resolved: resolved_conversation_for_key(&keys, key),
                original_index: index,
            })
            .collect::<Vec<_>>();
        let service =
            AgentService::new(crate::history::environment::test_support::test_environment(
                Vec::new(),
                Some(sessions.cache_path()),
            ));
        let clock: Arc<dyn Clock> = Arc::new(crate::clock::TestClock::default());
        let engine = SemanticEngine {
            index: SemanticIndexState::with_store(
                crate::semantic::types::ChunkConfig::default(),
                crate::semantic::store::test_support::temporary_store(Arc::clone(&clock)),
                clock,
            ),
            open_embedder: || -> Result<test_support::MarkedPassageEmbedder> {
                Ok(test_support::MarkedPassageEmbedder)
            },
        };
        let request = AgentSearchRequest {
            query: query.to_owned(),
            top: 10,
            cli_mode: Some(crate::search::mode::SearchMode::Semantic),
            config_mode: None,
            tui_semantic_search: None,
            flat: false,
            hits_per_conversation: 3,
            retrieval_hits_per_conversation: None,
            all_hits: false,
            budget: None,
            session_offset: 0,
            window,
        };
        let (semantic, _) = run_agent_semantic_hits(
            &service,
            engine,
            &request,
            &inputs,
            crate::semantic::types::EmbeddingBudget::unbounded(),
        )
        .unwrap();
        semantic.ranked.conversations[0].message_range
    }

    #[test]
    fn search_under_window_ranks_passage_inside_it_as_agent_search_does() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[(
            "windowed",
            nearest_passage_before_noon(),
        )]);
        let window = from_noon_on_october_10();
        let (tx, rx) =
            test_support::spawn_marked_passage_worker(Arc::new(crate::clock::TestClock::default()));
        send_rows_then(
            &tx,
            &sessions.rows,
            1,
            vec![0],
            SemanticWorkerCommand::Search {
                generation: 1,
                query: ParsedQuery::parse("zircon quarry"),
                corpus_version: 1,
                scope_version: 1,
                prewarm: false,
                window,
                cancellation: SemanticCancellationToken::new(),
            },
        );
        let response = recv_complete(&rx);
        assert_eq!(response.error, None);
        let listed = response.metadata[&0].explanation.chunk.message_range;

        let searched = agent_search_passage(&sessions, "zircon quarry", window);

        assert_eq!(
            (listed, searched),
            (
                crate::agent::refs::MessageRange::single(2),
                crate::agent::refs::MessageRange::single(2)
            ),
            "the list and `agent search` rank the session by m2, inside the window, not by m1, \
             nearer the query and before it"
        );
    }

    #[test]
    fn search_whose_scope_doesnt_hold_turns_completes_while_its_load_is_held() {
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let rows = rows_with_turns_in_the_first();

        send_search_in_scope(&tx, &rows, 1, vec![1], "alpha", 1);
        let without_turns = recv_complete(&rx);
        loader.release();
        send_search_in_scope(&tx, &rows, 2, vec![0], "alpha", 2);
        let ranked = recv_complete(&rx);

        assert_eq!(
            (
                without_turns.error,
                without_turns.filtered,
                without_turns.progress
            ),
            (None, Vec::new(), SemanticProgress::EmptyCorpus),
            "the search completes empty without waiting for the model"
        );
        assert_eq!(
            (ranked.error, ranked.filtered),
            (None, vec![0]),
            "the next search ranks the turns outside the first one's scope"
        );
    }

    #[test]
    fn cancelled_search_stops_waiting_for_the_model_and_the_next_search_uses_its_load() {
        let (loader, load_model) = GatedLoader::new(unit_embedder);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let rows = [conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )];
        let requests = SemanticCancellationToken::new();

        send_search_stopped_by(&tx, &rows, "alpha", 1, &requests);
        recv_initializing_model(&rx, 1);
        requests.cancel();
        send_search_stopped_by(&tx, &rows, "", 2, &requests);
        let cancelled = recv_complete(&rx);
        let without_query = recv_complete(&rx);
        loader.release();
        send_search(&tx, &rows, "alpha", 3);
        let ranked = recv_complete(&rx);

        assert_eq!(
            (cancelled.generation, cancelled.progress),
            (1, SemanticProgress::Failed),
            "the cancelled search ends while the load is held: {:?}",
            cancelled.error
        );
        assert_eq!(
            (without_query.generation, without_query.progress),
            (2, SemanticProgress::Idle),
            "the search without a query completes while the load is held"
        );
        assert_eq!(
            (
                ranked.generation,
                ranked.error,
                ranked.filtered,
                loader.loads()
            ),
            (3, None, vec![0], 1),
            "the next search ranks with the load the cancelled one started"
        );
    }

    /// A stand-in model: embeds as [`UnitEmbedder`], and counts its calls
    /// that embed passages or a query.
    struct CountingEmbedder {
        embed_calls: Arc<AtomicUsize>,
    }

    impl SemanticEmbedder for CountingEmbedder {
        fn dimensions(&self) -> usize {
            UnitEmbedder.dimensions()
        }

        fn embed_passages(&mut self, passages: &[String]) -> Result<Vec<Vec<f32>>> {
            self.embed_calls.fetch_add(1, Ordering::SeqCst);
            UnitEmbedder.embed_passages(passages)
        }

        fn embed_query(&mut self, query: &str) -> Result<Option<Vec<f32>>> {
            self.embed_calls.fetch_add(1, Ordering::SeqCst);
            UnitEmbedder.embed_query(query)
        }
    }

    #[test]
    fn search_queued_behind_a_running_search_stops_with_it_and_never_embeds() {
        let embed_calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&embed_calls);
        let (loader, load_model) = GatedLoader::new(move |_load| {
            Ok(Box::new(CountingEmbedder {
                embed_calls: Arc::clone(&counted),
            }))
        });
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let rows = [conversation(
            "/projects/project-a/session-a.jsonl",
            vec!["alpha question"],
        )];
        let requests = SemanticCancellationToken::new();

        send_search_stopped_by(&tx, &rows, "alpha", 1, &requests);
        recv_initializing_model(&rx, 1);
        tx.send(search_command("alpha", 2, 1, &requests))
            .expect("queue a search behind the running one");
        requests.cancel();
        let running = recv_complete(&rx);
        loader.release();
        let queued = recv_complete(&rx);

        let cancelled = Some(AppError::SemanticSearchCancelled.to_string());
        assert_eq!(
            (running.generation, running.progress, running.error),
            (1, SemanticProgress::Failed, cancelled.clone()),
            "the running search stops while the load is held"
        );
        assert_eq!(
            (queued.generation, queued.progress, queued.error),
            (2, SemanticProgress::Failed, cancelled),
            "the queued search stops before it starts"
        );
        assert_eq!(
            embed_calls.load(Ordering::SeqCst),
            0,
            "neither search embeds a passage or the query"
        );
    }

    #[test]
    fn search_cancelled_before_it_starts_doesnt_read_the_corpus_or_load_the_model() {
        let sessions = crate::search::test_fixtures::cached_claude_sessions(&[(
            "read",
            vec![question("alpha question")],
        )]);
        let (load_started_tx, load_started_rx) = mpsc::channel();
        let load_model: ModelLoader = Arc::new(move || {
            let _ = load_started_tx.send(());
            Ok(Box::new(UnitEmbedder) as Embedder)
        });
        let gate =
            crate::tui::app::test_waits::ConnectionGate::closed(sessions.cache_path(), |_| true);
        let (tx, rx) =
            spawn_semantic_worker_with(Arc::new(crate::clock::TestClock::default()), load_model);
        let requests = SemanticCancellationToken::new();
        let search = search_command("alpha", 1, 1, &requests);
        requests.cancel();

        send_rows_then(&tx, &sessions.rows, 1, vec![0], search);
        let response = recv_complete(&rx);
        let load_started = load_started_rx.try_recv().is_ok();
        gate.open();

        assert_eq!(
            (response.generation, response.progress, response.error),
            (
                1,
                SemanticProgress::Failed,
                Some(AppError::SemanticSearchCancelled.to_string())
            ),
            "the search ends while the corpus read would wait at the gate"
        );
        assert!(!load_started, "the search doesn't load the model");
    }
}
