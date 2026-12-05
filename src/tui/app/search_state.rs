use super::exact_literal::exact_literal_results;
use super::search_worker::{SearchCommand, SearchResponse};
use super::{App, ListSearchMode, SemanticProgress, SemanticResultMetadata};
use crate::history::Conversation;
use crate::history::listing::SessionOrigin;
use crate::search::query::ParsedQuery;
use crate::search::{self, SearchTextsInMemory};
use crate::semantic::types::SemanticCancellationToken;
use crate::tui::semantic_worker::{
    SemanticSearchMessage, SemanticSearchResponse, SemanticWorkerCommand, spawn_semantic_worker,
};
use chrono::Local;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;

#[allow(dead_code)]
#[derive(Default)]
pub(super) struct SemanticSearchState {
    pub(super) available: bool,
    pub(super) pending_generation: Option<u64>,
    pub(super) pending_status: Option<SemanticProgress>,
    pub(super) prewarm_generation: Option<u64>,
    pub(super) prewarm_status: Option<SemanticProgress>,
    pub(super) last_status: SemanticProgress,
    pub(super) error: Option<String>,
    pub(super) results: HashMap<usize, SemanticResultMetadata>,
    /// The sessions the semantic results on screen searched without semantic
    /// turns, by reason; `None` while semantic results aren't on screen.
    pub(super) without_turns: Option<crate::search::SessionsWithoutTexts>,
    pub(super) worker_tx: Option<mpsc::Sender<SemanticWorkerCommand>>,
    pub(super) worker_rx: Option<mpsc::Receiver<SemanticSearchMessage>>,
    /// Each search sent to a semantic worker carries a child of this token.
    pub(super) sent_requests: SemanticCancellationToken,
}

/// Leaving the TUI cancels the requests sent to the semantic worker.
impl Drop for SemanticSearchState {
    fn drop(&mut self) {
        self.cancel_sent_requests();
    }
}

impl SemanticSearchState {
    /// Cancels every request sent to the semantic worker: a running one stops
    /// at its next check, and a queued one doesn't start. The worker keeps
    /// its model, loading or loaded, for the next request.
    pub(super) fn cancel_sent_requests(&self) {
        self.sent_requests.cancel();
    }

    /// True while the app awaits a semantic search, not its prewarm.
    fn awaits_search(&self) -> bool {
        self.pending_generation
            .is_some_and(|generation| Some(generation) != self.prewarm_generation)
    }

    fn clear_results(&mut self) {
        self.results.clear();
        self.without_turns = None;
    }

    fn show_results(&mut self, response: SemanticSearchResponse) {
        self.last_status = response.progress;
        self.error = response.error;
        self.results = response.metadata;
        self.without_turns = Some(response.without_turns);
    }
}

/// What a query that could name a session turned out to be.
enum SessionLookup {
    Listed(usize),
    /// A session not in the session cache, at this path, until the list
    /// applies its refresh.
    Loading(PathBuf),
    Unresolved,
    NotAnId,
}

/// The query as the session id it named, once the lookup accepted it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SessionIdQuery {
    Listed(String),
    /// The query named the session at `path`. Its row joins the list when
    /// the list applies its refresh.
    Loading {
        query: String,
        path: PathBuf,
    },
    Unresolved(String),
}

impl App {
    /// Stops awaiting the search in flight and clears its results. Cancels
    /// a semantic search the app awaits; an awaited prewarm keeps running,
    /// to have the corpus embedded for the next query.
    pub(super) fn invalidate_search_generation(&mut self) {
        if self.semantic_search.awaits_search() {
            self.semantic_search.cancel_sent_requests();
        }
        self.search_generation.advance();
        self.search_started_at = None;
        self.dispatched_query = None;
        self.shown_results_settled = false;
        self.lexical_evidence.clear();
        self.clear_list_lines();
        self.semantic_search.pending_generation = None;
        self.semantic_search.pending_status = None;
        self.semantic_search.prewarm_generation = None;
        self.semantic_search.prewarm_status = None;
        self.semantic_search.last_status = SemanticProgress::Idle;
        self.semantic_search.error = None;
        self.semantic_search.clear_results();
    }

    fn ensure_semantic_worker(&mut self) {
        if self.semantic_search.worker_tx.is_none() || self.semantic_search.worker_rx.is_none() {
            let (tx, rx) = spawn_semantic_worker(self.environment.clock().clone());
            self.semantic_search.worker_tx = Some(tx);
            self.semantic_search.worker_rx = Some(rx);
            self.semantic_sent_corpus_version = 0;
            self.semantic_sent_scope_signature = None;
        }
    }

    /// Copy every row into a new snapshot for the workers.
    pub(super) fn rebuild_conversations_snapshot(&mut self) {
        self.replace_conversations_snapshot(Self::conversation_snapshot(&self.conversations));
    }

    /// Hand `snapshot`, the rows in list order, to the workers: the semantic
    /// worker sees a new corpus version, and the search worker gets it with
    /// the search data. Also recount the loaded sessions missing earlier
    /// turns, because every change to the rows reaches this function.
    pub(super) fn replace_conversations_snapshot(&mut self, snapshot: Arc<Vec<Arc<Conversation>>>) {
        self.conversations_snapshot = snapshot;
        self.semantic_corpus_version += 1;
        self.semantic_sent_scope_signature = None;
        self.recount_missing_earlier_turns();
    }

    /// Send the snapshot and the search data to the search worker.
    pub(super) fn send_search_data(&mut self) {
        let sent = self.search_tx.send(SearchCommand::UpdateData {
            conversations: self.conversations_snapshot.clone(),
            searchable: Arc::new(self.searchable.clone()),
        });
        if sent.is_ok() {
            self.search_data_sent += 1;
        }
    }

    /// True until the search worker has counted the sessions of the rows
    /// last sent, and while some of those sessions are read: the list's
    /// search results can still change without a keystroke.
    pub fn is_reading_search_texts(&self) -> bool {
        self.texts_held.updates_applied < self.search_data_sent
            || self.texts_held.sessions_without_texts.loading > 0
            || self.texts_held.sessions_updating > 0
    }

    pub(super) fn semantic_scope_indices(&self) -> Arc<Vec<usize>> {
        Arc::new(self.filter_indices(0..self.conversations.len()))
    }

    pub(super) fn reset_semantic_worker(&mut self) {
        let (tx, rx) = spawn_semantic_worker(self.environment.clock().clone());
        self.semantic_search.worker_tx = Some(tx);
        self.semantic_search.worker_rx = Some(rx);
        self.semantic_sent_corpus_version = 0;
        self.semantic_sent_scope_signature = None;
    }

    fn send_semantic_command(&mut self, command: SemanticWorkerCommand) -> bool {
        self.ensure_semantic_worker();
        self.semantic_search
            .worker_tx
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok())
    }

    fn send_semantic_state(&mut self) -> Option<(u64, u64)> {
        if self.semantic_sent_corpus_version != self.semantic_corpus_version {
            if !self.send_semantic_command(SemanticWorkerCommand::UpdateCorpus {
                corpus_version: self.semantic_corpus_version,
                conversations: self.conversations_snapshot.clone(),
            }) {
                return None;
            }
            self.semantic_sent_corpus_version = self.semantic_corpus_version;
            self.semantic_sent_scope_signature = None;
        }

        let scope = self.semantic_scope_indices();
        let current_signature = (self.semantic_corpus_version, scope.clone());
        let scope_changed =
            self.semantic_sent_scope_signature
                .as_ref()
                .is_none_or(|(corpus_version, previous)| {
                    *corpus_version != self.semantic_corpus_version
                        || previous.as_ref() != scope.as_ref()
                });
        if scope_changed {
            self.semantic_scope_version += 1;
            if !self.send_semantic_command(SemanticWorkerCommand::UpdateScope {
                corpus_version: self.semantic_corpus_version,
                scope_version: self.semantic_scope_version,
                indices: scope,
            }) {
                return None;
            }
            self.semantic_sent_scope_signature = Some(current_signature);
        }

        Some((self.semantic_corpus_version, self.semantic_scope_version))
    }

    pub(super) fn dispatch_search(&mut self) {
        let query = self.query.trim().to_string();

        if ParsedQuery::parse(&query).is_effectively_empty() {
            let prewarm_generation = self.semantic_search.prewarm_generation;
            let prewarm_status = self.semantic_search.prewarm_status.clone();
            self.invalidate_search_generation();
            if self.list_search_mode == ListSearchMode::Semantic {
                self.semantic_search.prewarm_generation = prewarm_generation;
                self.semantic_search.prewarm_status = prewarm_status;
            }
            self.semantic_search.error = None;
            self.semantic_search.clear_results();
            self.update_filter();
            return;
        }

        if self.apply_session_lookup(&query) {
            self.invalidate_search_generation();
            self.semantic_search.error = None;
            return;
        }

        if self.dispatched_query.as_deref() == Some(query.as_str()) {
            return;
        }

        // Those rows are the answer, so the search in flight is abandoned
        // rather than paid for again.
        if self.shown_results_settled
            && self.shown_results_query.as_deref() == Some(query.as_str())
            && self.dispatched_query.is_some()
        {
            self.abandon_search_in_flight();
            self.dispatched_query = Some(query);
            return;
        }

        if self.list_search_mode == ListSearchMode::Semantic {
            self.dispatch_semantic_search(query, false);
            return;
        }

        self.dispatch_lexical_search(query);
    }

    /// Search for `query` on the search worker. The worker reads the rows'
    /// text from the session cache, so the drawing thread does not wait
    /// behind another rearview's rebuild.
    fn dispatch_lexical_search(&mut self, query: String) {
        self.dispatched_query = Some(query.clone());
        self.semantic_search.clear_results();
        let generation = self.search_generation.advance();
        self.search_started_at = Some(self.clock().now());
        self.semantic_search.error = None;
        let _ = self.search_tx.send(SearchCommand::Search {
            query,
            generation,
            mode: self.list_search_mode,
        });
    }

    /// Abandons the search in flight and keeps the results on screen: its late
    /// response fails the generation check, and the semantic worker's
    /// search is cancelled.
    fn abandon_search_in_flight(&mut self) {
        self.search_generation.advance();
        self.search_started_at = None;
        self.semantic_search.pending_generation = None;
        self.semantic_search.pending_status = None;
        self.semantic_search.error = None;
        self.semantic_search.cancel_sent_requests();
    }

    fn dispatch_semantic_search(&mut self, query: String, prewarm: bool) {
        let generation = self.search_generation.advance();
        self.search_started_at = (!prewarm).then(|| self.clock().now());
        if !prewarm {
            self.dispatched_query = Some(query.clone());
        }
        self.semantic_search.pending_generation = Some(generation);
        // Embedding activity remains visible while a replacement query waits for the worker.
        if !matches!(
            self.semantic_search.pending_status,
            Some(SemanticProgress::InitializingModel | SemanticProgress::Embedding { .. })
        ) {
            self.semantic_search.pending_status = None;
        }
        if prewarm {
            self.semantic_search.prewarm_generation = Some(generation);
            self.semantic_search.prewarm_status = None;
        }
        self.semantic_search.last_status = SemanticProgress::Idle;
        self.semantic_search.error = None;
        if prewarm {
            self.semantic_search.clear_results();
        }
        self.semantic_search.cancel_sent_requests();
        if !prewarm && ParsedQuery::parse(&query).is_quoted_only() {
            // The search worker answers it over the texts it holds.
            let _ = self.search_tx.send(SearchCommand::Search {
                query,
                generation,
                mode: ListSearchMode::Semantic,
            });
            return;
        }
        let (corpus_version, scope_version) = match self.send_semantic_state() {
            Some(versions) => versions,
            None => {
                self.reset_semantic_worker();
                let Some(versions) = self.send_semantic_state() else {
                    self.fail_semantic_search();
                    return;
                };
                versions
            }
        };
        if !prewarm {
            let _ = self.search_tx.send(SearchCommand::Search {
                query: query.clone(),
                generation,
                mode: ListSearchMode::Semantic,
            });
        }
        let cancellation = self.semantic_search.sent_requests.child();
        if !self.send_semantic_command(SemanticWorkerCommand::Search {
            generation,
            query: ParsedQuery::parse(&query),
            corpus_version,
            scope_version,
            prewarm,
            window: self.list_window,
            cancellation: cancellation.clone(),
        }) {
            self.reset_semantic_worker();
            let Some((corpus_version, scope_version)) = self.send_semantic_state() else {
                self.fail_semantic_search();
                return;
            };
            if !self.send_semantic_command(SemanticWorkerCommand::Search {
                generation,
                query: ParsedQuery::parse(&query),
                corpus_version,
                scope_version,
                prewarm,
                window: self.list_window,
                cancellation,
            }) {
                self.fail_semantic_search();
            }
        }
    }

    pub(super) fn prewarm_semantic_cache(&mut self) {
        if self.list_search_mode == ListSearchMode::Semantic
            && self.query.trim().is_empty()
            && !self.is_loading()
        {
            self.dispatch_semantic_search(String::new(), true);
        }
    }

    /// Shows the search workers' results that arrived. A panic on the list's
    /// search worker resumes here.
    pub fn receive_search_results(&mut self) -> bool {
        let mut applied = false;
        while let Ok(held) = self.texts_held_rx.try_recv() {
            applied |= self.texts_held.sessions_without_texts != held.sessions_without_texts
                || self.texts_held.sessions_updating != held.sessions_updating;
            self.texts_held = held;
        }
        while let Some(response) = self.next_search_response() {
            if response.is_exact_literal {
                if response.generation == self.search_generation.current()
                    && self.list_search_mode == ListSearchMode::Semantic
                {
                    self.apply_exact_literal_results(response);
                    applied = true;
                }
                continue;
            }
            let semantic_fallback_pending = response.mode == ListSearchMode::Semantic
                && self.semantic_search.pending_generation == Some(response.generation);
            if response.generation == self.search_generation.current()
                && response.mode == self.list_search_mode
                && (response.mode == ListSearchMode::Lexical || semantic_fallback_pending)
            {
                let filtered = self.filter_indices(response.filtered);
                // Keep `self.filtered` until the semantic result replaces it.
                if response.mode == ListSearchMode::Semantic && filtered.is_empty() {
                    continue;
                }
                self.lexical_evidence = response.evidence;
                self.show_list_lines(
                    self.dispatched_query.clone().unwrap_or_default(),
                    response.lines,
                );
                if response.mode == ListSearchMode::Semantic {
                    self.semantic_search.clear_results();
                }
                self.shown_results_query = self.dispatched_query.clone();
                self.shown_results_settled = response.mode == ListSearchMode::Lexical;
                self.apply_filtered(filtered);
                if response.mode == ListSearchMode::Lexical {
                    self.search_started_at = None;
                }
                applied = true;
            }
        }
        applied |= self.receive_found_lines();
        if let Some(rx) = self.semantic_search.worker_rx.take() {
            let active_generation = self.search_generation.current();
            // Dispatched once `rx` is back: a dispatch while it is taken
            // would start another worker.
            let mut search_after_prewarm = None;
            let is_worker_gone = loop {
                let message = match rx.try_recv() {
                    Ok(message) => message,
                    Err(mpsc::TryRecvError::Empty) => break false,
                    Err(mpsc::TryRecvError::Disconnected) => break true,
                };
                match message {
                    SemanticSearchMessage::Progress {
                        generation,
                        progress,
                    } => {
                        if self.list_search_mode == ListSearchMode::Semantic {
                            if Some(generation) == self.semantic_search.prewarm_generation {
                                self.semantic_search.prewarm_status = Some(progress.clone());
                                self.semantic_search.pending_status = Some(progress);
                                applied = true;
                            } else if generation == active_generation {
                                self.semantic_search.prewarm_generation = None;
                                self.semantic_search.prewarm_status = None;
                                self.semantic_search.pending_status = Some(progress);
                                applied = true;
                            }
                        }
                    }
                    SemanticSearchMessage::Complete(mut response) => {
                        if self.list_search_mode == ListSearchMode::Semantic {
                            if response.prewarm
                                && Some(response.generation)
                                    == self.semantic_search.prewarm_generation
                            {
                                self.semantic_search.prewarm_generation = None;
                                self.semantic_search.prewarm_status = None;
                                if response.generation == active_generation {
                                    self.semantic_search.pending_generation = None;
                                    self.semantic_search.pending_status = None;
                                    self.semantic_search.show_results(response);
                                    if !self.query.trim().is_empty() {
                                        search_after_prewarm = Some(self.query.trim().to_string());
                                    }
                                }
                                applied = true;
                            } else if response.generation == active_generation {
                                // Stop texts read from rerunning the lexical
                                // fallback: the semantic results replace it.
                                self.search_generation.stop_awaiting();
                                self.search_started_at = None;
                                self.semantic_search.pending_generation = None;
                                self.semantic_search.pending_status = None;
                                let filtered = std::mem::take(&mut response.filtered);
                                self.semantic_search.show_results(response);
                                let filtered = self.filter_indices(filtered);
                                self.shown_results_query = self.dispatched_query.clone();
                                self.shown_results_settled = true;
                                self.apply_filtered(filtered);
                                applied = true;
                            }
                        }
                    }
                }
            };
            if is_worker_gone {
                applied |= self.drop_ended_semantic_worker();
            } else {
                self.semantic_search.worker_rx = Some(rx);
            }
            if let Some(query) = search_after_prewarm {
                self.dispatch_semantic_search(query, false);
            }
        }
        applied
    }

    /// Drops the semantic worker whose thread has ended while the app held
    /// its commands, and fails the search or prewarm it was running. Returns
    /// true when it was running one. A quoted-only query in flight stays:
    /// the search worker answers it.
    fn drop_ended_semantic_worker(&mut self) -> bool {
        let search = &mut self.semantic_search;
        search.worker_tx = None;
        search.worker_rx = None;
        let is_quoted_only_query = self
            .dispatched_query
            .as_deref()
            .is_some_and(|query| ParsedQuery::parse(query).is_quoted_only());
        let was_running = self.semantic_search.prewarm_generation.is_some()
            || (self.semantic_search.pending_generation.is_some() && !is_quoted_only_query);
        if was_running {
            self.fail_semantic_search();
        }
        was_running
    }

    /// Ends the semantic search and prewarm in flight as failed, as the
    /// worker's failed response does: `sem failed` in the status bar, and
    /// nothing in flight.
    fn fail_semantic_search(&mut self) {
        self.search_generation.stop_awaiting();
        self.search_started_at = None;
        let search = &mut self.semantic_search;
        search.pending_generation = None;
        search.pending_status = None;
        search.prewarm_generation = None;
        search.prewarm_status = None;
        search.last_status = SemanticProgress::Failed;
        search.error = Some("semantic worker unavailable".to_string());
    }

    fn next_search_response(&mut self) -> Option<SearchResponse> {
        match self.search_rx.try_recv() {
            Ok(response) => Some(response),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.search_thread.join_resuming_panic();
                None
            }
        }
    }

    /// Shows the rows of `response`, the answer to a quoted-only semantic
    /// query, that the list's filters keep, as the semantic search's exact
    /// matches.
    fn apply_exact_literal_results(&mut self, response: SearchResponse) {
        let filtered = self.filter_indices(response.filtered);
        let parsed = ParsedQuery::parse(self.dispatched_query.as_deref().unwrap_or_default());
        self.search_started_at = None;
        self.semantic_search.pending_generation = None;
        self.semantic_search.pending_status = None;
        self.semantic_search.last_status = SemanticProgress::Complete;
        self.semantic_search.error = None;
        self.semantic_search.results =
            exact_literal_results(&self.conversations, &response.evidence, &filtered, &parsed);
        self.semantic_search.without_turns = None;
        self.lexical_evidence = response.evidence;
        self.clear_list_lines();
        self.shown_results_query = self.dispatched_query.clone();
        self.shown_results_settled = true;
        self.apply_filtered(filtered);
    }

    pub fn has_search_work_in_flight(&self) -> bool {
        self.search_started_at.is_some()
            || self.is_finding_list_lines()
            || self.semantic_search.pending_generation.is_some()
            || self.semantic_search.prewarm_generation.is_some()
    }

    #[cfg(test)]
    pub(super) fn search_generation(&self) -> u64 {
        self.search_generation.current()
    }

    #[cfg(test)]
    pub(super) fn semantic_search_error(&self) -> Option<&str> {
        self.semantic_search.error.as_deref()
    }

    /// The rows are taken to answer `query`, as they would after its search
    /// landed; a test of the in-flight state overrides that with
    /// [`set_shown_results_query_for_test`](Self::set_shown_results_query_for_test).
    #[cfg(test)]
    pub fn set_query_for_test(&mut self, query: &str) {
        self.query = query.to_string();
        self.cursor_pos = self.query.chars().count();
        let trimmed = query.trim();
        self.shown_results_query = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self.shown_results_settled = true;
    }

    #[cfg(test)]
    pub fn set_shown_results_query_for_test(&mut self, query: &str) {
        self.shown_results_query = (!query.is_empty()).then(|| query.to_string());
        self.shown_results_settled = true;
    }

    #[cfg(test)]
    pub(crate) fn update_filter_for_test(&mut self) {
        self.update_filter();
    }

    /// Apply the search worker's results for the lexical search in flight,
    /// failing after five seconds without them.
    #[cfg(test)]
    pub(crate) fn settle_search_for_test(&mut self) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.search_started_at.is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the search worker answers"
            );
            self.receive_search_results();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[cfg(test)]
    pub fn set_semantic_receiver_for_test(
        &mut self,
        generation: u64,
        worker_rx: mpsc::Receiver<SemanticSearchMessage>,
    ) {
        self.search_generation.advance_to(generation);
        self.dispatched_query = Some(self.query.trim().to_string());
        self.semantic_search.pending_generation = Some(generation);
        self.semantic_search.prewarm_generation = None;
        self.semantic_search.prewarm_status = None;
        self.semantic_search.worker_rx = Some(worker_rx);
    }

    #[cfg(test)]
    pub fn set_semantic_prewarm_generation_for_test(&mut self, generation: u64) {
        self.semantic_search.prewarm_generation = Some(generation);
    }

    pub fn semantic_result_metadata(
        &self,
        conversation_index: usize,
    ) -> Option<&SemanticResultMetadata> {
        self.semantic_search.results.get(&conversation_index)
    }

    pub fn lexical_evidence(&self, conversation_index: usize) -> Option<&search::LexicalEvidence> {
        self.lexical_evidence.get(&conversation_index)
    }

    #[cfg(test)]
    pub fn set_lexical_evidence_for_test(
        &mut self,
        conversation_index: usize,
        evidence: search::LexicalEvidence,
    ) {
        self.lexical_evidence.insert(conversation_index, evidence);
    }

    pub fn semantic_result_metadata_for_selection(&self) -> Option<&SemanticResultMetadata> {
        if self.list_search_mode != ListSearchMode::Semantic {
            return None;
        }
        let selected = self.selected?;
        let conversation_index = *self.filtered.get(selected)?;
        self.semantic_result_metadata(conversation_index)
    }

    pub(super) fn semantic_status_text(&self) -> Option<String> {
        if self.list_search_mode != ListSearchMode::Semantic {
            return None;
        }
        if self.semantic_search.error.is_some() {
            return Some("sem failed".to_string());
        }
        let status = self
            .semantic_search
            .pending_status
            .as_ref()
            .unwrap_or(&self.semantic_search.last_status);
        match status {
            SemanticProgress::EmptyCorpus => Some("sem no text".to_string()),
            SemanticProgress::Failed => Some("sem failed".to_string()),
            _ => None,
        }
    }

    pub(super) fn semantic_activity_status_text(&self) -> Option<String> {
        if self.list_search_mode != ListSearchMode::Semantic || self.semantic_search.error.is_some()
        {
            return None;
        }
        let status = self
            .semantic_search
            .prewarm_status
            .as_ref()
            .or(self.semantic_search.pending_status.as_ref())?;
        match status {
            SemanticProgress::InitializingModel => Some("sem preparing embeddings".to_string()),
            SemanticProgress::Embedding { completed, total } => {
                let percent = if *total == 0 {
                    100
                } else {
                    completed.min(total).saturating_mul(100) / total
                };
                Some(format!(
                    "sem embedding {percent}%  {}/{total} chunks",
                    completed.min(total)
                ))
            }
            _ => None,
        }
    }

    /// Turn the workspace filter on or off. With a query, the rows on screen
    /// narrow at once, and the search runs again on its worker.
    pub(super) fn toggle_workspace_filter(&mut self) {
        if self.list_filters.workspace.is_some() {
            self.list_filters.workspace_filter.toggle();
            self.invalidate_search_generation();
            if !self.query.trim().is_empty() {
                let shown = std::mem::take(&mut self.filtered);
                let narrowed = self.filter_indices(shown);
                self.apply_filtered(narrowed);
            }
            if self.list_search_mode == ListSearchMode::Semantic && !self.query.trim().is_empty() {
                self.dispatch_search();
            } else {
                self.update_filter();
            }
        }
    }

    pub(super) fn toggle_list_search_mode(&mut self) {
        if !self.semantic_search.available {
            return;
        }
        self.list_search_mode = match self.list_search_mode {
            ListSearchMode::Lexical => ListSearchMode::Semantic,
            ListSearchMode::Semantic => ListSearchMode::Lexical,
        };
        if self.list_search_mode == ListSearchMode::Lexical {
            self.semantic_search.cancel_sent_requests();
        }
        self.invalidate_search_generation();
        if self.list_search_mode == ListSearchMode::Semantic && self.query.trim().is_empty() {
            self.prewarm_semantic_cache();
        } else {
            self.dispatch_search();
        }
    }

    /// Answer `query` as a session id, reporting whether it was one. A query
    /// that is not an id is left to ordinary search.
    pub(super) fn apply_session_lookup(&mut self, query: &str) -> bool {
        match self.look_up_session(query) {
            SessionLookup::Listed(index) => {
                self.session_id_query = Some(SessionIdQuery::Listed(query.to_owned()));
                self.shown_results_query = Some(query.to_owned());
                self.shown_results_settled = true;
                self.apply_filtered(vec![index]);
                true
            }
            SessionLookup::Loading(path) => {
                self.session_id_query = Some(SessionIdQuery::Loading {
                    query: query.to_owned(),
                    path,
                });
                self.shown_results_query = Some(query.to_owned());
                self.shown_results_settled = true;
                self.apply_filtered(Vec::new());
                true
            }
            SessionLookup::Unresolved => {
                self.session_id_query = Some(SessionIdQuery::Unresolved(query.to_owned()));
                self.shown_results_query = Some(query.to_owned());
                self.shown_results_settled = true;
                self.apply_filtered(Vec::new());
                true
            }
            SessionLookup::NotAnId => {
                self.session_id_query = None;
                false
            }
        }
    }

    /// Show every row the filters keep, newest first: the list without a
    /// query. Doesn't read the session cache.
    fn show_unsearched_list(&mut self) {
        let now = self.clock().wall().with_timezone(&Local);
        let filtered = search::search_with_texts(
            &self.conversations,
            &self.searchable,
            &SearchTextsInMemory::default(),
            "",
            now,
        );
        let filtered = self.filter_indices(filtered);
        self.clear_list_lines();
        self.shown_results_query = None;
        self.shown_results_settled = true;
        self.apply_filtered(filtered);
    }

    /// Filter the list again with the current query. A lexical query
    /// searches on the search worker; the rows on screen stay until its
    /// results arrive.
    pub(super) fn update_filter(&mut self) {
        let query = self.query.trim().to_string();

        if ParsedQuery::parse(&query).is_effectively_empty() {
            self.semantic_search.error = None;
            self.session_id_query = None;
            self.show_unsearched_list();
            return;
        }

        if self.apply_session_lookup(&query) {
            self.semantic_search.error = None;
            return;
        }

        if self.list_search_mode == ListSearchMode::Semantic {
            return;
        }

        self.dispatch_lexical_search(query);
    }

    fn look_up_session(&mut self, query: &str) -> SessionLookup {
        if let Some(index) = self
            .conversations
            .iter()
            .position(|conversation| search::session_id_matches(&conversation.session_id, query))
        {
            return SessionLookup::Listed(index);
        }
        if let Some(lookup) = self.load_session_by_id(query) {
            return lookup;
        }
        // A miss is reported only for the shape some agent's session ids
        // have. Anything else is likelier text the user meant to search for.
        if crate::history::provider::is_session_id_shape(query) {
            SessionLookup::Unresolved
        } else {
            SessionLookup::NotAnId
        }
    }

    /// Load a session the list does not hold, such as one an active `--since`
    /// window excludes, from whichever agent stores it, as the cache holds its
    /// row. A session not in the session cache is refreshed as an opened one
    /// is, and its row joins the list when the list applies the refresh.
    /// `None` when no agent resolves the ID, its session is gone or empty, or
    /// its read fails.
    fn load_session_by_id(&mut self, session_id: &str) -> Option<SessionLookup> {
        use crate::history::provider::SessionRead;

        let (source, loaded) = crate::history::provider::load_session_by_id(
            &self.environment,
            session_id,
            self.show_last,
        )?;
        let path = loaded.locator().to_path_buf();
        match self.take_read(loaded) {
            SessionRead::Listed(conv) if self.lists(SessionOrigin::FoundById, &conv) => {
                let idx = self.conversations.len();
                self.conversations.push(*conv);
                self.searchable = self.search_data_under_list_window();
                self.rebuild_conversations_snapshot();
                self.send_search_data();
                Some(SessionLookup::Listed(idx))
            }
            SessionRead::NotCached => {
                self.store.track_lookup(source, &path);
                Some(SessionLookup::Loading(path))
            }
            SessionRead::Listed(_)
            | SessionRead::Empty(_)
            | SessionRead::Missing
            | SessionRead::Failed(..) => None,
        }
    }

    /// The session found by ID at `path` doesn't have a row to list: the lookup
    /// that waited for it reports the ID unresolved.
    pub(super) fn report_lookup_unresolved(&mut self, path: &Path) {
        if let Some(SessionIdQuery::Loading {
            query,
            path: awaited,
        }) = &self.session_id_query
            && awaited == path
        {
            self.session_id_query = Some(SessionIdQuery::Unresolved(query.clone()));
        }
    }

    pub(super) fn refresh_search_data(&mut self) {
        self.rebuild_conversations_snapshot();
        self.searchable = self.search_data_under_list_window();
        self.send_search_data();
        self.invalidate_search_generation();
    }
}
