//! The TUI's one background worker: the launch, the list refresh (`Ctrl+R`),
//! session refreshes, renames, deletes and the read of a file opened directly
//! run on it one at a time, and their messages come back to the runtime
//! through the supervisor.

use super::app::{RefreshFailure, RefreshResult, SessionRefresh};
use super::list_change::{ChangeKind, ListChange, ListChangeOutcome};
use crate::error::{AppError, Result};
use crate::history::load_meter::LoadMeter;
use crate::history::provider::{DirectFileRead, open_direct_file};
use crate::history::sqlite_cache::{Coordinator, SHUTDOWN_RELEASE_WAIT};
use crate::history::{
    Cancellation, Environment, KnownSessions, LoaderMessage, OperationScope, OtherRearview,
    Patience, RefreshOptions, RefreshOutcome, WaitStatus, refresh_sessions,
    stream_all_conversations,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send>;

type RefreshBody = Box<dyn FnOnce(&Environment, &OperationScope) -> RefreshResult + Send>;

/// A job with one outcome, run as one operation on the session cache that
/// waits for refresh ownership as long as another rearview keeps it.
pub(crate) enum JobRequest {
    /// A list or session refresh. Its outcome fails with the low-space error
    /// when [`OperationScope::finish`] reports low space.
    Refresh(RefreshBody),
    /// A rename or delete. Its outcome carries the error of a write that
    /// stopped it, low space included.
    Change(ListChange),
    /// The read of the file at `path`, opened directly, with the preview
    /// `show_last` selects. The read fails with the low-space error when
    /// [`OperationScope::finish`] reports low space.
    DirectFile { path: PathBuf, show_last: bool },
}

impl JobRequest {
    /// The list refresh (`Ctrl+R`): the changes on disk since `known`,
    /// discovered with `options`.
    pub(crate) fn list_refresh(known: KnownSessions, options: RefreshOptions) -> Self {
        Self::Refresh(Box::new(move |environment, operation| {
            refresh_sessions(environment, &known, options, operation)
                .map(|changes| RefreshOutcome::Changes(Box::new(changes)))
                .map_err(RefreshFailure::from)
        }))
    }

    pub(crate) fn session_refresh(sessions: SessionRefresh) -> Self {
        Self::Refresh(Box::new(move |_, operation| sessions.refresh(operation)))
    }

    /// The outcome the job ends with when it stops without one.
    fn stopped(&self) -> JobMessage {
        match self {
            Self::Refresh(_) => JobMessage::Refresh(Err(AppError::RefreshStopped.into())),
            Self::Change(change) => JobMessage::Change(change.stopped()),
            Self::DirectFile { .. } => JobMessage::DirectFile(Err(AppError::RefreshStopped)),
        }
    }

    /// Run the job as `operation` on `environment`'s session cache, and end
    /// the operation.
    fn run(self, environment: &Environment, operation: OperationScope) -> JobMessage {
        match self {
            Self::Refresh(refresh) => {
                let refreshed = refresh(environment, &operation);
                let ended = operation.finish().fail_if_low_space();
                JobMessage::Refresh(ended.map_err(RefreshFailure::from).and(refreshed))
            }
            Self::Change(change) => {
                let changed = change.make(&operation, environment.clock().as_ref());
                // Ignore the operation's end: the change's own outcome
                // carries the error of a write that stopped it.
                let _ = operation.finish();
                JobMessage::Change(changed)
            }
            Self::DirectFile { path, show_last } => {
                let opened = open_direct_file(environment, &path, show_last, &operation);
                JobMessage::DirectFile(operation.finish().fail_if_low_space().and(opened))
            }
        }
    }
}

/// A message of the job the worker runs. A job's last message is its
/// outcome.
pub(crate) enum JobMessage {
    /// One of the launch's messages. The launch is over after
    /// [`LoaderMessage::Done`] or a fatal error.
    Launch(LoaderMessage),
    Refresh(RefreshResult),
    Change(ListChangeOutcome),
    DirectFile(Result<DirectFileRead>),
}

impl JobMessage {
    fn ends_job(&self) -> bool {
        match self {
            Self::Launch(message) => {
                matches!(message, LoaderMessage::Done | LoaderMessage::Fatal(_))
            }
            Self::Refresh(_) | Self::Change(_) | Self::DirectFile(_) => true,
        }
    }
}

/// The job the worker runs, and the channel its messages come through.
enum RunningJob {
    /// A launch that stops without [`LoaderMessage::Done`] or a fatal error
    /// ends with `Done`, so the list shows what it streamed.
    Launch(Receiver<LoaderMessage>),
    /// A job with one outcome, and the outcome it ends with when it stops
    /// without one.
    Request {
        outcome: Receiver<JobMessage>,
        stopped: Box<JobMessage>,
    },
}

impl RunningJob {
    fn stopped(self) -> JobMessage {
        match self {
            Self::Launch(_) => JobMessage::Launch(LoaderMessage::Done),
            Self::Request { stopped, .. } => *stopped,
        }
    }
}

/// One job's operation on `environment`'s session cache: it waits for
/// refresh ownership as long as another rearview keeps it, publishes its
/// wait in `wait`, and stops once `cancellation` is cancelled.
fn job_operation(
    environment: &Environment,
    wait: Arc<WaitStatus>,
    cancellation: &Cancellation,
) -> OperationScope {
    OperationScope::new(environment.cache_base(), Patience::UntilAcquired, wait)
        .cancelled_by(cancellation)
}

/// The worker thread, the running job, and the waits jobs publish. The
/// runtime hands it a job only when [`Self::can_take_job`].
pub(crate) struct TaskSupervisor {
    environment: Environment,
    /// `None` once shut down: the worker ends after its running job.
    worker: Option<Sender<Job>>,
    running: Option<RunningJob>,
    load_meter: Arc<LoadMeter>,
    /// The wait a list or session refresh, a rename, a delete or the read of
    /// a file opened directly publishes.
    refresh_wait: Arc<WaitStatus>,
    /// Set at shutdown: the running job doesn't parse any more transcripts.
    cancellation: Cancellation,
}

impl TaskSupervisor {
    /// The worker for jobs on `environment`'s sessions. A launch records
    /// what it reads in `load_meter`.
    pub(crate) fn start(environment: Environment, load_meter: Arc<LoadMeter>) -> Self {
        let (worker, jobs) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("tui-jobs".into())
            .spawn(move || {
                for job in jobs {
                    // A job that panics drops its channel. The runtime reads a
                    // dropped channel as a job that stopped, and the next job
                    // runs.
                    let _ = catch_unwind(AssertUnwindSafe(job));
                }
            })
            .expect("failed to spawn the TUI job thread");
        Self {
            environment,
            worker: Some(worker),
            running: None,
            load_meter,
            refresh_wait: Arc::default(),
            cancellation: Cancellation::default(),
        }
    }

    /// The session cache this supervisor's jobs read and write.
    pub(crate) fn cache_base(&self) -> &crate::history::CacheBase {
        self.environment.cache_base()
    }

    /// True while the worker doesn't run a job and is not shut down.
    pub(crate) fn can_take_job(&self) -> bool {
        self.worker.is_some() && !self.is_running_a_job()
    }

    /// True while a job runs.
    pub(crate) fn is_running_a_job(&self) -> bool {
        self.running.is_some()
    }

    /// Run the launch, reading sessions with `options`. Its messages come
    /// through [`Self::next_message`].
    pub(crate) fn launch(&mut self, options: RefreshOptions) {
        debug_assert!(
            self.running.is_none(),
            "the launch starts while no job runs"
        );
        let (messages, received) = mpsc::channel();
        let environment = self.environment.clone();
        let meter = Arc::clone(&self.load_meter);
        let cancellation = self.cancellation.clone();
        self.running = Some(RunningJob::Launch(received));
        self.run(Box::new(move || {
            stream_all_conversations(&messages, &environment, options, &meter, &cancellation);
        }));
    }

    /// Run `request`. Its outcome comes through [`Self::next_message`].
    pub(crate) fn start_job(&mut self, request: JobRequest) {
        debug_assert!(self.running.is_none(), "a job starts while no job runs");
        let (outcome_sender, received) = mpsc::channel();
        let environment = self.environment.clone();
        let wait = Arc::clone(&self.refresh_wait);
        let cancellation = self.cancellation.clone();
        self.running = Some(RunningJob::Request {
            outcome: received,
            stopped: Box::new(request.stopped()),
        });
        self.run(Box::new(move || {
            let operation = job_operation(&environment, wait, &cancellation);
            let _ = outcome_sender.send(request.run(&environment, operation));
        }));
    }

    /// Hand `job` to the worker. After shutdown the job is dropped, and its
    /// channel reads as a job that stopped.
    fn run(&self, job: Job) {
        if let Some(worker) = &self.worker {
            let _ = worker.send(job);
        }
    }

    /// The running job's next message; `None` while none waits or no job
    /// runs. A launch that stops early ends with [`LoaderMessage::Done`]; any
    /// other job that stops without its outcome fails with
    /// [`AppError::RefreshStopped`].
    pub(crate) fn next_message(&mut self) -> Option<JobMessage> {
        let running = self.running.take()?;
        let received = match &running {
            RunningJob::Launch(messages) => messages.try_recv().map(JobMessage::Launch),
            RunningJob::Request { outcome, .. } => outcome.try_recv(),
        };
        match received {
            Ok(message) => {
                if !message.ends_job() {
                    self.running = Some(running);
                }
                Some(message)
            }
            Err(TryRecvError::Empty) => {
                self.running = Some(running);
                None
            }
            Err(TryRecvError::Disconnected) => Some(running.stopped()),
        }
    }

    /// The kind of the rename or delete the worker runs; `None` while it
    /// doesn't run one.
    pub(crate) fn running_change(&self) -> Option<ChangeKind> {
        if let Some(RunningJob::Request { stopped, .. }) = &self.running
            && let JobMessage::Change(change) = stopped.as_ref()
        {
            Some(change.kind())
        } else {
            None
        }
    }

    /// The other rearview the running job waits for; `None` while it does
    /// not wait or no job runs.
    pub(crate) fn waiting_for(&self) -> Option<OtherRearview> {
        match self.running.as_ref()? {
            RunningJob::Launch(_) => self.load_meter.waiting_for(),
            RunningJob::Request { .. } => self.refresh_wait.current(),
        }
    }

    /// Stop taking jobs, stop the running one before its next parse, and
    /// release this rearview's refresh ownership of the session cache: the
    /// running job doesn't write anything more, and a job waiting for
    /// ownership fails instead of acquiring it.
    pub(crate) fn shutdown(&mut self) {
        self.shutdown_releasing_within(SHUTDOWN_RELEASE_WAIT);
    }

    /// [`Self::shutdown`], waiting at most `busy_lock_wait` to release each
    /// ownership while another connection holds SQLite's writer lock.
    fn shutdown_releasing_within(&mut self, busy_lock_wait: Duration) {
        self.worker = None;
        self.cancellation.cancel();
        Coordinator::of(self.environment.cache_base()).shutdown(busy_lock_wait);
    }
}

/// The longest the supervisor's drop waits for a free-space check begun
/// before the shutdown.
const SPACE_CHECK_WAIT: Duration = Duration::from_secs(1);

impl Drop for TaskSupervisor {
    /// Shut the worker down, then wait up to [`SPACE_CHECK_WAIT`] for a
    /// free-space check begun before the shutdown, so the cache base's
    /// low-space latch is final when rearview reads it; a check still
    /// running then can no longer set it. Each release is tried once,
    /// without a wait: the exit tick's shutdown, when one ran, already
    /// waited.
    ///
    /// The running job is not joined, because a parse group can run for
    /// seconds. After a resume or a select, its parse group keeps using CPU
    /// until it ends; it doesn't write anything.
    fn drop(&mut self) {
        self.shutdown_releasing_within(Duration::ZERO);
        self.environment
            .cache_base()
            .low_space()
            .wait_for_checks(SPACE_CHECK_WAIT);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// The outcome of `request` run on `environment` as the worker runs it,
    /// on a thread of its own: the test's thread is the drawing thread,
    /// which refuses refresh ownership. A panic in the job resumes here.
    pub(crate) fn run_job_and_wait(environment: &Environment, request: JobRequest) -> JobMessage {
        let environment = environment.clone();
        std::thread::spawn(move || {
            let operation = job_operation(&environment, Arc::default(), &Cancellation::default());
            request.run(&environment, operation)
        })
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    impl JobMessage {
        pub(crate) fn into_refresh(self) -> RefreshResult {
            let Self::Refresh(outcome) = self else {
                panic!("the job is a refresh")
            };
            outcome
        }

        pub(crate) fn into_change(self) -> ListChangeOutcome {
            let Self::Change(outcome) = self else {
                panic!("the job is a rename or delete")
            };
            outcome
        }

        pub(crate) fn into_direct_file_read(self) -> Result<DirectFileRead> {
            let Self::DirectFile(read) = self else {
                panic!("the job reads a file opened directly")
            };
            read
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::environment::test_support::test_environment;
    use std::time::Instant;

    const JOB_LIMIT: Duration = Duration::from_secs(60);

    #[test]
    fn refresh_job_that_panics_fails_as_stopped_and_the_next_job_runs() {
        let mut supervisor =
            TaskSupervisor::start(test_environment(Vec::new(), None), Arc::default());

        supervisor.start_job(JobRequest::Refresh(Box::new(|_, _| {
            panic!("the refresh job panics")
        })));

        assert!(
            matches!(
                finished_refresh_of(&mut supervisor),
                Err(RefreshFailure {
                    error: AppError::RefreshStopped,
                    ..
                })
            ),
            "the panicked refresh fails as one that stopped before finishing"
        );
        assert!(
            supervisor.can_take_job(),
            "the worker takes a job after the one that panicked"
        );
        supervisor.start_job(JobRequest::Refresh(Box::new(|_, _| {
            Ok(RefreshOutcome::Cached(Vec::new()))
        })));
        assert!(
            matches!(
                finished_refresh_of(&mut supervisor),
                Ok(RefreshOutcome::Cached(sessions)) if sessions.is_empty()
            ),
            "the worker runs the refresh after the one that panicked"
        );
    }

    fn finished_refresh_of(supervisor: &mut TaskSupervisor) -> RefreshResult {
        let started = Instant::now();
        loop {
            match supervisor.next_message() {
                Some(JobMessage::Refresh(outcome)) => return outcome,
                Some(_) => panic!("the running job is a refresh"),
                None => {}
            }
            assert!(started.elapsed() < JOB_LIMIT, "the refresh job ends");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
