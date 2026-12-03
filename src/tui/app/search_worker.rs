//! The list's search worker and the reader of the rows' search texts. The
//! app reaches the worker through [`SearchCommands`] alone: the text
//! reader's replies and the worker's stop arrive on the commands' channel,
//! as inputs only this module builds.

use super::ListSearchMode;
use super::request_generation::{AwaitedRequest, RequestGeneration};
use crate::clock::Clock;
use crate::history::Conversation;
use crate::search::lexical::stops::{StopQuery, Stopped};
use crate::search::list_line::{self, LineTexts, ListLine, ShownWithResults};
use crate::search::query::ParsedQuery;
use crate::search::{
    self, BatchReply, CopiesToRead, ReadFailure, SearchTextsInMemory, SearchableConversation,
    SessionsWithoutTexts, TextsRead,
};
use chrono::{DateTime, Local};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};

pub(super) enum SearchCommand {
    UpdateData {
        conversations: Arc<Vec<Arc<Conversation>>>,
        searchable: Arc<Vec<SearchableConversation>>,
    },
    Search {
        query: String,
        generation: u64,
        mode: ListSearchMode,
    },
}

/// One input on the search worker's channel.
pub(super) struct WorkerInput(Input);

enum Input {
    Command(SearchCommand),
    /// The reads of one batch of copies, from the text reader.
    TextsRead(Vec<TextsRead>),
    /// The app is gone: the worker stops, whatever reads still run.
    Stop,
}

impl From<SearchCommand> for WorkerInput {
    fn from(command: SearchCommand) -> Self {
        Self(Input::Command(command))
    }
}

#[cfg(test)]
impl WorkerInput {
    pub(super) fn texts_read(reads: Vec<TextsRead>) -> Self {
        Self(Input::TextsRead(reads))
    }

    pub(super) fn into_texts_read(self) -> Option<Vec<TextsRead>> {
        match self.0 {
            Input::TextsRead(reads) => Some(reads),
            Input::Command(_) | Input::Stop => None,
        }
    }
}

/// The app's end of the search worker's channel. Dropping it stops the
/// worker.
pub(super) struct SearchCommands(mpsc::Sender<WorkerInput>);

/// The search worker has ended and did not accept the command.
#[derive(Debug)]
pub(super) struct WorkerGone;

impl SearchCommands {
    /// Hand `command` to the worker. Fails once the worker is gone.
    pub(super) fn send(&self, command: SearchCommand) -> Result<(), WorkerGone> {
        self.0.send(command.into()).map_err(|_| WorkerGone)
    }

    /// Commands for a test to read from the returned receiver, in place of
    /// a worker.
    #[cfg(test)]
    pub(super) fn observed() -> (Self, ObservedCommands) {
        let (input, observed) = mpsc::channel();
        (Self(input), ObservedCommands(observed))
    }
}

impl Drop for SearchCommands {
    fn drop(&mut self) {
        let _ = self.0.send(WorkerInput(Input::Stop));
    }
}

/// The commands sent through [`SearchCommands::observed`].
#[cfg(test)]
pub(super) struct ObservedCommands(mpsc::Receiver<WorkerInput>);

#[cfg(test)]
impl ObservedCommands {
    pub(super) fn try_recv(&self) -> Result<SearchCommand, mpsc::TryRecvError> {
        loop {
            match self.0.try_recv()?.0 {
                Input::Command(command) => return Ok(command),
                Input::TextsRead(_) | Input::Stop => {}
            }
        }
    }
}

pub(super) struct SearchResponse {
    pub(super) filtered: Vec<usize>,
    pub(super) generation: u64,
    pub(super) mode: ListSearchMode,
    /// The evidence of the results without a line in `lines`.
    pub(super) evidence: HashMap<usize, search::LexicalEvidence>,
    pub(super) lines: ResultLines,
    /// True for a semantic query of quoted phrases alone: `filtered` are the
    /// semantic search's results, each an exact match. False for a lexical
    /// search and for the semantic search's lexical fallback.
    pub(super) is_exact_literal: bool,
}

/// The lines under the results of a lexical search, as its results show.
#[derive(Default)]
pub(super) struct ResultLines {
    /// The pass whose results these are: the lines that follow carry it.
    pub(super) pass: SearchPass,
    /// The line of each result with a line containing every term. The lines
    /// of the other results follow in [`FoundLine`]s.
    pub(super) found: HashMap<usize, ListLine>,
    /// The results whose lines follow: their rows wait for their lines. A
    /// result matching in its title, summary or project alone shows its
    /// evidence.
    pub(super) awaited: HashSet<usize>,
    /// True when the worker finds the lines of other results after sending
    /// the results.
    pub(super) finds_more: bool,
}

/// A search the worker runs once it has applied every input waiting.
#[derive(Clone)]
pub(super) struct SearchRequest {
    query: String,
    pub(super) generation: u64,
    mode: ListSearchMode,
}

/// The search worker's corpus: the rows, their search data, and the search
/// texts read into memory so far.
pub(super) struct SearchWorkerState {
    conversations: Arc<Vec<Arc<Conversation>>>,
    searchable: Arc<Vec<SearchableConversation>>,
    pub(super) texts: SearchTextsInMemory,
    copies_to_read: mpsc::Sender<TextsToRead>,
    /// The worker's own channel. The text reader replies on it.
    texts_reply: mpsc::Sender<WorkerInput>,
    /// The search last run, run again when texts arrive while the app awaits
    /// its generation.
    last_search: Option<SearchRequest>,
    awaited_search: AwaitedRequest,
    /// The `UpdateData` commands applied.
    updates_applied: u64,
    /// The searches run.
    passes_run: u64,
}

/// A batch of copies for the text reader, and the channel its reads reply
/// on.
pub(super) struct TextsToRead {
    copies: CopiesToRead,
    reply: mpsc::Sender<WorkerInput>,
}

#[cfg(test)]
impl TextsToRead {
    pub(super) fn new(copies: CopiesToRead, reply: mpsc::Sender<WorkerInput>) -> Self {
        Self { copies, reply }
    }
}

/// The worker's counts of sessions without texts and of sessions being read
/// again, after it applied `updates_applied` `UpdateData` commands.
#[derive(Clone, Copy)]
pub(super) struct TextsHeld {
    pub(super) updates_applied: u64,
    pub(super) sessions_without_texts: SessionsWithoutTexts,
    pub(super) sessions_updating: usize,
}

/// The work the inputs waiting ask the worker for.
#[derive(Default)]
pub(super) struct PendingWork {
    pub(super) search: Option<SearchRequest>,
    /// True when the count of sessions without texts may have changed.
    texts_changed: bool,
    /// True once the app is gone.
    stop: bool,
}

impl SearchWorkerState {
    /// An empty corpus; the copies whose texts are to be read are sent on
    /// `copies_to_read`, and their reads reply on `texts_reply`.
    pub(super) fn new(
        copies_to_read: mpsc::Sender<TextsToRead>,
        texts_reply: mpsc::Sender<WorkerInput>,
        awaited_search: AwaitedRequest,
    ) -> Self {
        Self {
            conversations: Arc::new(Vec::new()),
            searchable: Arc::new(Vec::new()),
            texts: SearchTextsInMemory::default(),
            copies_to_read,
            texts_reply,
            last_search: None,
            awaited_search,
            updates_applied: 0,
            passes_run: 0,
        }
    }

    /// Applies `input`: new rows and texts read change the worker's state
    /// at once, and `pending` collects the search to run and whether to
    /// stop. Texts read run the last search again over them unless a newer
    /// one waits, while the app awaits it.
    pub(super) fn apply(&mut self, input: WorkerInput, pending: &mut PendingWork) {
        match input.0 {
            Input::Command(SearchCommand::UpdateData {
                conversations,
                searchable,
            }) => {
                let copies = self.texts.keep_copies_of(&conversations);
                if !copies.copies().is_empty() {
                    self.send_to_reader(TextsToRead {
                        copies,
                        reply: self.texts_reply.clone(),
                    });
                }
                self.conversations = conversations;
                self.searchable = searchable;
                self.updates_applied += 1;
                pending.texts_changed = true;
            }
            Input::Command(SearchCommand::Search {
                query,
                generation,
                mode,
            }) => {
                pending.search = Some(SearchRequest {
                    query,
                    generation,
                    mode,
                });
            }
            Input::TextsRead(reads) => {
                for (copy, read) in reads {
                    self.texts.finish_read(copy, read);
                }
                pending.texts_changed = true;
                if pending.search.is_none() {
                    pending.search = self
                        .last_search
                        .clone()
                        .filter(|last| self.awaited_search.is_awaited(last.generation));
                }
            }
            Input::Stop => pending.stop = true,
        }
    }

    /// Sends `batch` to the text reader. When the reader has stopped, the
    /// batch's copies are recorded as failed reads instead of staying
    /// marked as being read.
    fn send_to_reader(&mut self, batch: TextsToRead) {
        if let Err(mpsc::SendError(unsent)) = self.copies_to_read.send(batch) {
            let failure = ReadFailure::Error("the search text reader stopped".into());
            for (copy, read) in unsent.copies.failed(&failure) {
                self.texts.finish_read(copy, read);
            }
        }
    }

    /// The results of `request`, and the results of a lexical search whose
    /// lines are found after the results show.
    pub(super) fn search(
        &mut self,
        request: SearchRequest,
        now: DateTime<Local>,
    ) -> (SearchResponse, LinesToFind) {
        let conversations = self.conversations.as_slice();
        let results = search::search_list(
            conversations,
            &self.searchable,
            &self.texts,
            &request.query,
            now,
        );
        let filtered = results
            .iter()
            .map(|result| result.index)
            .collect::<Vec<_>>();
        let parsed = ParsedQuery::parse(&request.query);
        let shown = match request.mode {
            ListSearchMode::Lexical => list_line::lines_and_evidence(
                conversations,
                &self.searchable,
                &self.texts,
                &results,
                &request.query,
            ),
            ListSearchMode::Semantic => ShownWithResults {
                evidence: list_line::evidence_without_lines(
                    conversations,
                    &self.texts,
                    &results,
                    &HashMap::new(),
                    &parsed,
                ),
                lines: HashMap::new(),
                lines_to_find: Vec::new(),
            },
        };
        self.passes_run += 1;
        let pass = SearchPass(self.passes_run);
        let to_find = LinesToFind {
            generation: request.generation,
            pass,
            query: StopQuery::parse(&request.query),
            rows: shown
                .lines_to_find
                .into_iter()
                .map(|(result, texts)| (result.index, texts))
                .collect(),
        };
        let response = SearchResponse {
            filtered,
            generation: request.generation,
            mode: request.mode,
            evidence: shown.evidence,
            lines: ResultLines {
                pass,
                found: shown.lines,
                awaited: to_find.rows.iter().map(|&(index, _)| index).collect(),
                finds_more: !to_find.is_empty(),
            },
            is_exact_literal: request.mode == ListSearchMode::Semantic && parsed.is_quoted_only(),
        };
        self.last_search = Some(request);
        (response, to_find)
    }
}

/// One run of a search by the worker. A search runs again over texts read
/// with the generation it had: each run is another pass, and the lines one
/// pass finds belong to its results alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SearchPass(u64);

/// A line the worker found after its search's results showed, or the end of
/// those finds.
pub(super) enum FoundLine {
    Line {
        pass: SearchPass,
        conversation: usize,
        line: ListLine,
    },
    /// The search for the lines of the search `pass` ended.
    Ended { pass: SearchPass },
}

/// The results of a search whose lines the worker finds after sending the
/// results: those without a line containing every term whose texts contain
/// a term.
pub(super) struct LinesToFind {
    generation: u64,
    pass: SearchPass,
    query: StopQuery,
    /// Each result's conversation index and texts, in rank order.
    rows: Vec<(usize, LineTexts)>,
}

impl LinesToFind {
    /// True when no row's line is left to find.
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Finds each row's line in rank order and hands it to `found`, then
    /// the end, while the app awaits the search's generation, `keep_going`
    /// returns true and `found` accepts each. Returns the rows left once
    /// `keep_going` returned false, for a later call to find.
    pub(super) fn find(
        mut self,
        awaited: &AwaitedRequest,
        keep_going: &dyn Fn() -> bool,
        found: impl Fn(FoundLine) -> bool,
    ) -> Option<Self> {
        if self.is_empty() {
            return None;
        }
        let is_awaited = || awaited.is_awaited(self.generation);
        let keeps_going = || is_awaited() && keep_going();
        for (row, (conversation, texts)) in self.rows.iter().enumerate() {
            match list_line::most_terms_line(texts, &self.query, &keeps_going) {
                Err(Stopped) if is_awaited() => {
                    self.rows.drain(..row);
                    return Some(self);
                }
                Err(Stopped) => return None,
                Ok(None) => {}
                Ok(Some(line)) => {
                    let sent = found(FoundLine::Line {
                        pass: self.pass,
                        conversation: *conversation,
                        line,
                    });
                    if !sent {
                        return None;
                    }
                }
            }
        }
        found(FoundLine::Ended { pass: self.pass });
        None
    }
}

/// The search worker's state, its channels to the app, and the lines of its
/// last search an input stopped it finding.
pub(super) struct SearchWorkerLoop {
    pub(super) state: SearchWorkerState,
    results: mpsc::Sender<SearchResponse>,
    lines: mpsc::Sender<FoundLine>,
    texts_held: mpsc::Sender<TextsHeld>,
    lines_to_find: Option<LinesToFind>,
}

impl SearchWorkerLoop {
    /// The worker over `state`, replying on the other channels.
    pub(super) fn new(
        state: SearchWorkerState,
        results: mpsc::Sender<SearchResponse>,
        lines: mpsc::Sender<FoundLine>,
        texts_held: mpsc::Sender<TextsHeld>,
    ) -> Self {
        Self {
            state,
            results,
            lines,
            texts_held,
            lines_to_find: None,
        }
    }

    /// Runs `pending`'s search at `now` and sends its results, sends the
    /// counts of sessions without texts when they may have changed, then
    /// finds the lines left to find until `next_input` returns an input.
    /// Returns that input, for the next run; `Break` once the app is gone.
    pub(super) fn run(
        &mut self,
        pending: PendingWork,
        now: DateTime<Local>,
        next_input: &dyn Fn() -> Option<WorkerInput>,
    ) -> ControlFlow<(), Option<WorkerInput>> {
        // Send the results first: once the app's count of sessions loading
        // reaches zero, the results over every session's texts are on their
        // channel.
        if let Some(request) = pending.search {
            let (response, to_find) = self.state.search(request, now);
            if self.results.send(response).is_err() {
                return ControlFlow::Break(());
            }
            self.lines_to_find = Some(to_find);
        }
        let held = TextsHeld {
            updates_applied: self.state.updates_applied,
            sessions_without_texts: self.state.texts.sessions_without_texts(),
            sessions_updating: self.state.texts.sessions_updating(),
        };
        if pending.texts_changed && self.texts_held.send(held).is_err() {
            return ControlFlow::Break(());
        }
        let waiting = RefCell::new(None);
        if let Some(to_find) = self.lines_to_find.take() {
            let no_input_waiting = || {
                let mut waiting = waiting.borrow_mut();
                if waiting.is_none() {
                    *waiting = next_input();
                }
                waiting.is_none()
            };
            self.lines_to_find =
                to_find.find(&self.state.awaited_search, &no_input_waiting, |found| {
                    self.lines.send(found).is_ok()
                });
        }
        ControlFlow::Continue(waiting.into_inner())
    }
}

/// Start the search worker, ranking freshness against `clock`'s time. The
/// rows' search texts are read into memory on a reader thread of its own;
/// a session's search reads its title, summary and project name alone until
/// its texts arrive, and the last search runs again when they do.
pub(super) fn spawn_search_worker(clock: Arc<dyn Clock>) -> SearchWorker {
    let (input_tx, input_rx) = mpsc::channel::<WorkerInput>();
    let (res_tx, res_rx) = mpsc::channel::<SearchResponse>();
    let (lines_tx, lines_rx) = mpsc::channel::<FoundLine>();
    let (texts_held_tx, texts_held_rx) = mpsc::channel::<TextsHeld>();
    let (generation, awaited_search) = RequestGeneration::start();
    let texts_reply = input_tx.clone();

    std::thread::Builder::new()
        .name("search-worker".into())
        .spawn(move || {
            let mut worker = SearchWorkerLoop::new(
                SearchWorkerState::new(
                    spawn_text_reader(CopiesToRead::read_in_batches, text_reader_pool),
                    texts_reply,
                    awaited_search,
                ),
                res_tx,
                lines_tx,
                texts_held_tx,
            );
            let mut stopped_for = None;
            loop {
                let Some(input) = stopped_for.take().or_else(|| input_rx.recv().ok()) else {
                    return;
                };
                let mut pending = PendingWork::default();
                worker.state.apply(input, &mut pending);
                while let Ok(waiting) = input_rx.try_recv() {
                    worker.state.apply(waiting, &mut pending);
                }
                if pending.stop {
                    return;
                }
                let now = clock.wall().with_timezone(&Local);
                match worker.run(pending, now, &|| input_rx.try_recv().ok()) {
                    ControlFlow::Break(()) => return,
                    ControlFlow::Continue(input) => stopped_for = input,
                }
            }
        })
        .expect("failed to spawn search worker thread");

    SearchWorker {
        commands: SearchCommands(input_tx),
        results: res_rx,
        lines: lines_rx,
        texts_held: texts_held_rx,
        generation,
    }
}

/// The app's ends of the search worker's channels.
pub(super) struct SearchWorker {
    pub(super) commands: SearchCommands,
    pub(super) results: mpsc::Receiver<SearchResponse>,
    /// The lines found after their search's results.
    pub(super) lines: mpsc::Receiver<FoundLine>,
    /// The sessions without texts held, whenever the count may have changed.
    pub(super) texts_held: mpsc::Receiver<TextsHeld>,
    /// The search generation, whose awaited search the worker reads.
    pub(super) generation: RequestGeneration,
}

/// Start the thread reading the search texts of each batch of copies sent
/// to it with `read`, in parallel on the thread pool `build_pool` builds for
/// the first batch. `read` hands its reads to the reply a few copies at a
/// time, and each reply reaches the worker as it is made. When the pool's
/// build fails or the read panics, the reader replies a failure for each
/// copy not yet replied; a failed build is tried again with the next batch.
/// The thread stops once the search worker is gone.
///
/// The read runs on its own pool, not rayon's global one: a job another
/// thread queues on the global pool, such as the drawing thread's
/// `precompute_search_text` after a delete, would otherwise wait until the
/// whole read ends.
pub(super) fn spawn_text_reader(
    read: fn(&CopiesToRead, BatchReply<'_>),
    build_pool: fn() -> Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>,
) -> mpsc::Sender<TextsToRead> {
    let (batches_tx, batches_rx) = mpsc::channel::<TextsToRead>();
    std::thread::Builder::new()
        .name("text-reader".into())
        .spawn(move || {
            let mut pool = None;
            while let Ok(TextsToRead { copies, reply }) = batches_rx.recv() {
                let replied = Mutex::new(HashSet::new());
                let reply_with = |reads: Vec<TextsRead>| {
                    replied
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend(reads.iter().map(|(copy, _)| copy.clone()));
                    let _ = reply.send(WorkerInput(Input::TextsRead(reads)));
                };
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || -> Result<(), rayon::ThreadPoolBuildError> {
                        let pool = match &mut pool {
                            Some(pool) => pool,
                            unbuilt => unbuilt.insert(build_pool()?),
                        };
                        pool.install(|| read(&copies, &reply_with));
                        Ok(())
                    },
                ));
                let cause = match outcome {
                    Ok(Ok(())) => continue,
                    Ok(Err(error)) => {
                        format!("the search text reader's threads didn't start: {error}")
                    }
                    Err(panic) => {
                        let message = panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("a panic without a message");
                        format!("the search text reader panicked: {message}")
                    }
                };
                let replied = replied.into_inner().unwrap_or_else(PoisonError::into_inner);
                let unreplied = copies
                    .failed(&ReadFailure::Error(cause.into()))
                    .into_iter()
                    .filter(|(copy, _)| !replied.contains(copy))
                    .collect();
                let _ = reply.send(WorkerInput(Input::TextsRead(unreplied)));
            }
        })
        .expect("failed to spawn search text reader thread");
    batches_tx
}

/// The text reader's thread pool, as many threads as rayon's global pool:
/// the first read of a cache in the file cache keeps every thread busy, and
/// fewer threads would slow it. The threads sleep between reads.
pub(super) fn text_reader_pool() -> Result<rayon::ThreadPool, rayon::ThreadPoolBuildError> {
    rayon::ThreadPoolBuilder::new()
        .thread_name(|index| format!("text-read-{index}"))
        .build()
}
