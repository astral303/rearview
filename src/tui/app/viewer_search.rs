//! The viewer's search, on a thread of its own: building a large session's
//! search texts and matching them can take a noticeable time, and the
//! drawing thread keeps reading keys while it runs.

use super::request_generation::{AwaitedRequest, RequestGeneration};
use crate::search::lexical::stops::{SessionStops, StopQuery};
use crate::tui::viewer::{ParsedConversation, StopTexts};
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// A match of the texts for the query that ends with `None` once
/// `keep_going` returns false: [`find_stops`] outside tests.
pub(super) type SearchStops =
    Box<dyn Fn(&StopTexts, &str, &dyn Fn() -> bool) -> Option<SessionStops> + Send>;

/// The stops of `query` in `texts`; `None` once `keep_going` returns false.
pub(super) fn find_stops(
    texts: &StopTexts,
    query: &str,
    keep_going: &dyn Fn() -> bool,
) -> Option<SessionStops> {
    StopQuery::parse(query)
        .finder()
        .session_stops(texts.origins_and_texts(), keep_going)
}

/// The list's query an open carries into the viewer, with the texts of the
/// opened conversation and their stops.
pub(super) struct CarriedSearch {
    pub(super) query: String,
    pub(super) texts: Arc<StopTexts>,
    pub(super) stops: SessionStops,
}

impl CarriedSearch {
    /// The stops of `query` in `conversation`, found on the thread that read
    /// it, before its first render.
    pub(super) fn find(conversation: &ParsedConversation, query: String) -> Self {
        let texts = Arc::new(StopTexts::of(conversation));
        let stops = find_stops(&texts, &query, &|| true).expect("a search that keeps going ends");
        Self {
            query,
            texts,
            stops,
        }
    }
}

/// The texts a search reads: built, or to build from a conversation.
pub(super) enum SearchedTexts {
    Built(Arc<StopTexts>),
    /// `texts`, when there are any, with the entries from `first_changed`
    /// on built again from `conversation`: in place, when the search has the
    /// only share of `texts`.
    ToBuild {
        conversation: Arc<ParsedConversation>,
        texts: Option<Arc<StopTexts>>,
        first_changed: usize,
    },
}

impl SearchedTexts {
    fn built(self) -> Arc<StopTexts> {
        match self {
            Self::Built(texts) => texts,
            Self::ToBuild {
                conversation,
                texts,
                first_changed,
            } => Arc::new(match texts {
                Some(texts) => {
                    let mut texts = Arc::unwrap_or_clone(texts);
                    texts.rebuild_from(&conversation, first_changed);
                    texts
                }
                None => StopTexts::of(&conversation),
            }),
        }
    }
}

struct Request {
    texts: SearchedTexts,
    query: String,
    generation: u64,
}

/// The stops a search found in `texts`, and the generation it ran as.
pub(super) struct Found {
    pub(super) generation: u64,
    pub(super) texts: Arc<StopTexts>,
    pub(super) stops: SessionStops,
}

/// The app's end of the `viewer-search` thread. Dropping it stops the
/// running search at its next check; the thread ends once that search
/// returns.
pub(super) struct ViewerSearchWorker {
    requests: mpsc::Sender<Request>,
    found: mpsc::Receiver<Found>,
    generation: RequestGeneration,
    /// `None` once joined after a panic.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ViewerSearchWorker {
    pub(super) fn spawn() -> Self {
        Self::spawn_with(Box::new(find_stops))
    }

    /// The worker, searching with `search`. It runs one search at a time:
    /// the newest request waiting, while the app still awaits its
    /// generation. A search superseded while it runs stops at its next
    /// check of `keep_going`.
    pub(super) fn spawn_with(search: SearchStops) -> Self {
        let (requests, waiting) = mpsc::channel::<Request>();
        let (found_tx, found) = mpsc::channel();
        let (generation, awaited) = RequestGeneration::start();
        let thread = std::thread::Builder::new()
            .name("viewer-search".into())
            .spawn(move || serve(&waiting, &found_tx, &awaited, &search))
            .expect("failed to spawn viewer search thread");
        Self {
            requests,
            found,
            generation,
            thread: Some(thread),
        }
    }

    /// Search `texts` for `query`, superseding the running search. Returns
    /// the new search's generation.
    pub(super) fn search(&mut self, texts: SearchedTexts, query: String) -> u64 {
        let generation = self.generation.advance();
        // The send fails only once the thread has panicked; the next
        // `newest_found` resumes that panic.
        let _ = self.requests.send(Request {
            texts,
            query,
            generation,
        });
        generation
    }

    /// Stop the running search at its next check. A search past its last
    /// check still sends its stops, under a generation the app no longer
    /// awaits.
    pub(super) fn stop(&self) {
        self.generation.stop_awaiting();
    }

    /// The newest search found, waiting up to `wait` for one. A panic on the
    /// search's thread resumes here.
    pub(super) fn newest_found(&mut self, wait: Duration) -> Option<Found> {
        let first = if wait.is_zero() {
            match self.found.try_recv() {
                Ok(found) => found,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => self.resume_thread_panic(),
            }
        } else {
            match self.found.recv_timeout(wait) {
                Ok(found) => found,
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                Err(mpsc::RecvTimeoutError::Disconnected) => self.resume_thread_panic(),
            }
        };
        Some(self.found.try_iter().last().unwrap_or(first))
    }

    /// The search's thread ended: it ends early only by a panic, which
    /// resumes on this thread.
    fn resume_thread_panic(&mut self) -> ! {
        let thread = self
            .thread
            .take()
            .expect("the viewer's search thread is joined once");
        match thread.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("the viewer's search thread ended while the app awaited it"),
        }
    }
}

impl Drop for ViewerSearchWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve(
    waiting: &mpsc::Receiver<Request>,
    found: &mpsc::Sender<Found>,
    awaited: &AwaitedRequest,
    search: &SearchStops,
) {
    while let Ok(oldest) = waiting.recv() {
        let request = waiting.try_iter().last().unwrap_or(oldest);
        let keep_going = || awaited.is_awaited(request.generation);
        if !keep_going() {
            continue;
        }
        let texts = request.texts.built();
        let Some(stops) = search(&texts, &request.query, &keep_going) else {
            continue;
        };
        let sent = found.send(Found {
            generation: request.generation,
            texts,
            stops,
        });
        if sent.is_err() {
            return;
        }
    }
}
