//! The selected result's count of stops by origin, on a thread of its own:
//! a large session's count takes longer than a frame, and the drawing
//! thread keeps reading keys while it runs.

#[cfg(test)]
use super::latest_request::HeldResponses;
use super::latest_request::LatestRequestWorker;
use crate::search::SessionSearchTexts;
use crate::search::lexical::stops::StopQuery;
use crate::search::list_line::{self, OriginStopCounts};
use std::sync::Arc;
use std::time::Duration;

/// A count of the stops of a query in a session's texts that ends with
/// `None` once `keep_going` returns false: [`count_stops`] outside tests.
pub(super) type CountStops = Box<
    dyn Fn(&SessionSearchTexts, &StopQuery, &dyn Fn() -> bool) -> Option<OriginStopCounts> + Send,
>;

fn count_stops(
    texts: &SessionSearchTexts,
    query: &StopQuery,
    keep_going: &dyn Fn() -> bool,
) -> Option<OriginStopCounts> {
    list_line::stop_counts(texts, query, keep_going).ok()
}

struct Request {
    texts: Arc<SessionSearchTexts>,
    query: String,
}

/// The app's end of the `stop-counts` thread.
pub(super) struct StopCountsWorker(LatestRequestWorker<Request, OriginStopCounts>);

impl StopCountsWorker {
    pub(super) fn spawn() -> Self {
        Self::spawn_with(Box::new(count_stops))
    }

    /// The worker, counting with `count`.
    pub(super) fn spawn_with(count: CountStops) -> Self {
        Self(LatestRequestWorker::spawn(
            "stop-counts",
            move |request: Request, keep_going| {
                count(
                    &request.texts,
                    &StopQuery::parse(&request.query),
                    keep_going,
                )
            },
        ))
    }

    /// Count the stops of `query` in `texts`, superseding the running count.
    pub(super) fn count(&mut self, texts: Arc<SessionSearchTexts>, query: String) {
        self.0.request(Request { texts, query });
    }

    /// Stop the running count at its next check; its counts aren't received.
    pub(super) fn stop(&self) {
        self.0.stop();
    }

    /// The counts of the newest count, without waiting; `None` when the
    /// counts that arrived are of an earlier or a stopped count. A panic on
    /// the counts' thread resumes here.
    pub(super) fn newest_counted(&mut self) -> Option<OriginStopCounts> {
        self.0.newest_response(Duration::ZERO)
    }

    /// Keeps the counts from the app until the returned [`HeldResponses`]
    /// hands them on. Test-only: a test of the spinner draws the row while
    /// the count runs, and the counts' thread would otherwise finish before
    /// the draw.
    #[cfg(test)]
    pub(super) fn hold_counts(&mut self) -> HeldResponses<OriginStopCounts> {
        self.0.hold_responses()
    }
}
