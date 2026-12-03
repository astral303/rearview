//! A worker thread serving the app's newest request. The app sends requests
//! without waiting, and receives only the response to the newest request it
//! still awaits.

use super::request_generation::RequestGeneration;
use super::worker_thread::WorkerThread;
use std::sync::mpsc;
use std::time::Duration;

/// The app's end of a named worker thread. Dropping it stops the running
/// request at its next check; the thread ends once that request returns.
pub(super) struct LatestRequestWorker<Request, Response> {
    requests: mpsc::Sender<(u64, Request)>,
    responses: mpsc::Receiver<(u64, Response)>,
    generation: RequestGeneration,
    thread: WorkerThread,
}

impl<Request: Send + 'static, Response: Send + 'static> LatestRequestWorker<Request, Response> {
    /// The thread named `name`. It serves one request at a time with
    /// `serve`: the newest request waiting, while the app still awaits it.
    /// `serve` returns `None` once its `keep_going` returns false. A newer
    /// request or [`Self::stop`] makes `keep_going` return false.
    pub(super) fn spawn(
        name: &str,
        mut serve: impl FnMut(Request, &dyn Fn() -> bool) -> Option<Response> + Send + 'static,
    ) -> Self {
        let (requests, waiting) = mpsc::channel::<(u64, Request)>();
        let (responses_to_app, responses) = mpsc::channel();
        let (generation, awaited) = RequestGeneration::start();
        let thread = WorkerThread::spawn(name, move || {
            while let Ok(oldest) = waiting.recv() {
                let (request_generation, request) = waiting.try_iter().last().unwrap_or(oldest);
                let keep_going = || awaited.is_awaited(request_generation);
                if !keep_going() {
                    continue;
                }
                let Some(response) = serve(request, &keep_going) else {
                    continue;
                };
                if responses_to_app
                    .send((request_generation, response))
                    .is_err()
                {
                    return;
                }
            }
        });
        Self {
            requests,
            responses,
            generation,
            thread,
        }
    }

    /// Send `request`, superseding the running one.
    pub(super) fn request(&mut self, request: Request) {
        let generation = self.generation.advance();
        // The send fails only once the thread has panicked; the next
        // `newest_response` resumes that panic.
        let _ = self.requests.send((generation, request));
    }

    /// Stop the running request at its next check. Its response, when it
    /// still sends one, isn't received.
    pub(super) fn stop(&self) {
        self.generation.stop_awaiting();
    }

    /// The response to the newest request, waiting up to `wait` for a
    /// response; `None` when the response that arrived answers an earlier or
    /// a stopped request. A panic on the worker's thread resumes here.
    pub(super) fn newest_response(&mut self, wait: Duration) -> Option<Response> {
        let first = self.thread.receive_within(&self.responses, wait)?;
        let (generation, response) = self.responses.try_iter().last().unwrap_or(first);
        self.generation.is_awaited(generation).then_some(response)
    }

    /// Keeps the thread's responses from the app until the returned
    /// [`HeldResponses`] hands them on. Test-only: a test of a waiting state
    /// draws it while the request runs, and the thread would otherwise answer
    /// before the draw.
    #[cfg(test)]
    pub(super) fn hold_responses(&mut self) -> HeldResponses<Response> {
        let (to_app, app_responses) = mpsc::channel();
        let from_thread = std::mem::replace(&mut self.responses, app_responses);
        HeldResponses {
            from_thread,
            to_app,
        }
    }
}

/// The responses of a [`LatestRequestWorker`]'s thread, kept from the app
/// until a test hands them on. Keep it for as long as the app receives:
/// once it drops, the app's channel disconnects while the thread runs.
#[cfg(test)]
pub(super) struct HeldResponses<Response> {
    from_thread: mpsc::Receiver<(u64, Response)>,
    to_app: mpsc::Sender<(u64, Response)>,
}

/// A response kept from the app, with the request it answers.
#[cfg(test)]
pub(super) struct HeldResponse<Response>((u64, Response));

#[cfg(test)]
impl<Response> HeldResponses<Response> {
    const ARRIVAL_LIMIT: Duration = Duration::from_secs(10);

    /// The thread's next response, kept from the app.
    pub(super) fn take(&self) -> HeldResponse<Response> {
        HeldResponse(
            self.from_thread
                .recv_timeout(Self::ARRIVAL_LIMIT)
                .expect("the worker's thread answers the request"),
        )
    }

    /// Hands `response` on to the app.
    pub(super) fn hand_on(&self, response: HeldResponse<Response>) {
        self.to_app.send(response.0).expect("the app is listening");
    }
}

impl<Request, Response> Drop for LatestRequestWorker<Request, Response> {
    fn drop(&mut self) {
        self.generation.stop_awaiting();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    const RESPONSE_LIMIT: Duration = Duration::from_secs(10);

    #[test]
    fn response_to_superseded_request_isnt_received() {
        let started = Arc::new(Barrier::new(2));
        let finish = Arc::new(Barrier::new(2));
        let mut worker = LatestRequestWorker::spawn("test-worker", {
            let (started, finish) = (Arc::clone(&started), Arc::clone(&finish));
            move |request: u32, _keep_going: &dyn Fn() -> bool| {
                started.wait();
                finish.wait();
                Some(request)
            }
        });
        worker.request(1);
        started.wait();
        worker.request(2);
        finish.wait();

        let first_received = worker.newest_response(RESPONSE_LIMIT);
        started.wait();
        finish.wait();
        let second_received = worker.newest_response(RESPONSE_LIMIT);

        assert_eq!(
            (first_received, second_received),
            (None, Some(2)),
            "the response to the first request, superseded while it ran, isn't received"
        );
    }

    #[test]
    fn response_to_request_stopped_while_it_ran_isnt_received() {
        let started = Arc::new(Barrier::new(2));
        let finish = Arc::new(Barrier::new(2));
        let mut worker = LatestRequestWorker::spawn("test-worker", {
            let (started, finish) = (Arc::clone(&started), Arc::clone(&finish));
            move |request: u32, _keep_going: &dyn Fn() -> bool| {
                started.wait();
                finish.wait();
                Some(request)
            }
        });
        worker.request(1);
        started.wait();

        worker.stop();
        finish.wait();

        assert_eq!(
            worker.newest_response(RESPONSE_LIMIT),
            None,
            "the response sent after the stop isn't received"
        );
    }

    #[test]
    fn panic_on_worker_thread_resumes_where_responses_are_received() {
        let mut worker = LatestRequestWorker::spawn(
            "test-worker",
            |_: u32, _keep_going: &dyn Fn() -> bool| -> Option<u32> {
                panic!("the request panicked")
            },
        );
        worker.request(1);

        let resumed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            worker.newest_response(RESPONSE_LIMIT)
        }));

        let panic = resumed.expect_err("the worker's panic resumes");
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"the request panicked"),
            "the panic that resumes is the request's"
        );
    }
}
