//! A named thread of the app's background work, whose panic resumes on the
//! thread that receives its results.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

pub(super) struct WorkerThread {
    /// `None` once joined.
    thread: Option<JoinHandle<()>>,
}

impl WorkerThread {
    pub(super) fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> Self {
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(body)
            .unwrap_or_else(|error| panic!("failed to spawn the {name} thread: {error}"));
        Self {
            thread: Some(thread),
        }
    }

    /// The next message the thread sent on `receiver`, waiting up to `wait`
    /// for one; `None` once the wait passes. Once `receiver` disconnects,
    /// the thread's panic resumes here; a thread that returned panics here,
    /// as the app still awaits its messages.
    pub(super) fn receive_within<Message>(
        &mut self,
        receiver: &mpsc::Receiver<Message>,
        wait: Duration,
    ) -> Option<Message> {
        if wait.is_zero() {
            match receiver.try_recv() {
                Ok(message) => return Some(message),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
        } else {
            match receiver.recv_timeout(wait) {
                Ok(message) => return Some(message),
                Err(mpsc::RecvTimeoutError::Timeout) => return None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }
        let name = self.name();
        self.join_resuming_panic();
        panic!("the {name} thread ended while the app awaited it")
    }

    /// Waits for the thread to end and resumes its panic on this thread.
    /// Returns once the thread has returned, now or at an earlier call.
    pub(super) fn join_resuming_panic(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }

    fn name(&self) -> String {
        self.thread
            .as_ref()
            .and_then(|thread| thread.thread().name())
            .unwrap_or("worker")
            .to_owned()
    }
}
