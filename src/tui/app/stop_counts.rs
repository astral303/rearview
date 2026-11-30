//! The selected result's count of stops by origin, on a thread of its own:
//! a large session's count takes longer than a frame, and the drawing
//! thread keeps reading keys while it runs.

use super::request_generation::{AwaitedRequest, RequestGeneration};
use crate::search::SessionSearchTexts;
use crate::search::lexical::stops::StopQuery;
use crate::search::list_line::{self, OriginStopCounts};
use std::sync::{Arc, mpsc};

struct Request {
    texts: Arc<SessionSearchTexts>,
    query: String,
    generation: u64,
}

/// The counts a request found, and the generation it ran as.
pub(super) struct Counted {
    pub(super) generation: u64,
    pub(super) counts: OriginStopCounts,
}

/// The app's end of the `stop-counts` thread. Dropping it stops the
/// running count at its next check; the thread ends once that count
/// returns.
pub(super) struct StopCountsWorker {
    requests: mpsc::Sender<Request>,
    counted: mpsc::Receiver<Counted>,
    generation: RequestGeneration,
}

impl StopCountsWorker {
    pub(super) fn spawn() -> Self {
        let (requests, waiting) = mpsc::channel::<Request>();
        let (counted_tx, counted) = mpsc::channel();
        let (generation, awaited) = RequestGeneration::start();
        std::thread::Builder::new()
            .name("stop-counts".into())
            .spawn(move || serve(&waiting, &counted_tx, &awaited))
            .expect("failed to spawn stop counts thread");
        Self {
            requests,
            counted,
            generation,
        }
    }

    /// Count the stops of `query` in `texts`, superseding the running
    /// count. Returns the new count's generation.
    pub(super) fn count(&mut self, texts: Arc<SessionSearchTexts>, query: String) -> u64 {
        let generation = self.generation.advance();
        let _ = self.requests.send(Request {
            texts,
            query,
            generation,
        });
        generation
    }

    /// Stop the running count at its next check.
    pub(super) fn stop(&self) {
        self.generation.stop_awaiting();
    }

    /// The newest counts found, without waiting.
    pub(super) fn newest_counted(&self) -> Option<Counted> {
        self.counted.try_iter().last()
    }

    /// Takes the counts found from now on from `counted` in place of the
    /// thread's channel, and returns the thread's. Test-only: a test of the
    /// spinner draws the row while the count runs, and the counts' thread
    /// would otherwise finish before the draw.
    #[cfg(test)]
    pub(super) fn replace_counted(
        &mut self,
        counted: mpsc::Receiver<Counted>,
    ) -> mpsc::Receiver<Counted> {
        std::mem::replace(&mut self.counted, counted)
    }
}

impl Drop for StopCountsWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn serve(
    waiting: &mpsc::Receiver<Request>,
    counted: &mpsc::Sender<Counted>,
    awaited: &AwaitedRequest,
) {
    while let Ok(oldest) = waiting.recv() {
        let request = waiting.try_iter().last().unwrap_or(oldest);
        let keep_going = || awaited.is_awaited(request.generation);
        let query = StopQuery::parse(&request.query);
        let Ok(counts) = list_line::stop_counts(&request.texts, &query, &keep_going) else {
            continue;
        };
        let sent = counted.send(Counted {
            generation: request.generation,
            counts,
        });
        if sent.is_err() {
            return;
        }
    }
}
