use pyo3::exceptions::{PyException, PyRuntimeError};
use pyo3::prelude::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(u8)]
pub(crate) enum TaskStatus {
    Pending = 0,
    Running = 1,
    Completed = 2,
    Failed = 3,
    Cancelled = 4,
}

impl TaskStatus {
    pub fn to_status_string(val: u8) -> String {
        match val {
            0 => "Pending".to_string(),
            1 => "Running".to_string(),
            2 => "Completed".to_string(),
            3 => "Failed".to_string(),
            4 => "Cancelled".to_string(),
            _ => "Unknown".to_string(),
        }
    }
}

pub(crate) enum TaskKind {
    PythonCall {
        callable: Py<PyAny>,
        /// The submitter's `contextvars.Context`. Isolated tasks have none.
        context: Option<Py<PyAny>>,
    },
    Wasm {
        module: String,
        function: String,
        memory_limit_bytes: Option<usize>,
        timeout_ms: Option<u64>,
    },
    Dylib {
        plugin: String,
        symbol: String,
        ffi_sig: Option<(Vec<String>, String)>,
    },
}

/// Why a task produced no value.
pub(crate) enum TaskError {
    /// An engine, worker, WASM, or native failure described by text.
    Message(String),
    /// An exception raised by Python code.
    Python(PyErr),
    /// The isolated worker process ended before it answered.
    WorkerCrashed(String),
    /// The task ran longer than its own limit, so its worker was terminated.
    TimedOut(Duration),
    /// The worker used more memory than the task may, so it was terminated.
    MemoryExceeded(u64),
    Cancelled,
}

impl TaskError {
    /// Keeps ordinary exceptions as they are. `SystemExit` and similar are
    /// wrapped so that a background task cannot terminate its caller.
    pub(crate) fn from_task_exception(py: Python<'_>, error: PyErr) -> Self {
        if error.is_instance_of::<PyException>(py) {
            return Self::Python(error);
        }
        let wrapped = PyRuntimeError::new_err(format!("Task raised {error}"));
        wrapped.set_cause(py, Some(error));
        Self::Python(wrapped)
    }

    pub(crate) fn to_pyerr(&self, py: Python<'_>) -> PyErr {
        match self {
            Self::Message(message) => PyRuntimeError::new_err(message.clone()),
            Self::Python(error) => error.clone_ref(py),
            Self::WorkerCrashed(message) => {
                crate::py_api::WorkerCrashedError::new_err(message.clone())
            }
            Self::TimedOut(limit) => crate::py_api::TaskTimeoutError::new_err(format!(
                "Task exceeded its timeout of {} seconds",
                limit.as_secs_f64()
            )),
            Self::MemoryExceeded(limit) => crate::py_api::TaskMemoryError::new_err(format!(
                "Task exceeded its memory limit of {limit} bytes"
            )),
            Self::Cancelled => crate::py_api::TaskCancelledError::new_err("Task cancelled"),
        }
    }
}

impl From<String> for TaskError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<PyErr> for TaskError {
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

pub(crate) type TaskOutcome = Result<Py<PyAny>, TaskError>;

/// When and how often a failed Python task runs again.
pub(crate) struct RetryPolicy {
    pub(crate) retries: u32,
    /// Pause before the first retry. It doubles for each further one.
    pub(crate) delay: Duration,
    /// An exception class or a tuple of them.
    pub(crate) retry_on: Py<PyAny>,
}

impl RetryPolicy {
    pub(crate) fn delay_before(&self, retry: u32) -> Duration {
        self.delay.saturating_mul(1u32 << retry.min(31))
    }
}

/// Runs at most `max` tasks of one function at a time. The others wait here
/// without occupying a worker, and keep their queue slots while they do.
pub(crate) struct ConcurrencyLimit {
    max: usize,
    state: Mutex<LimitState>,
}

#[derive(Default)]
struct LimitState {
    running: usize,
    waiting: VecDeque<usize>,
}

impl ConcurrencyLimit {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            max,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LimitState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Takes a permit for the task, or parks it and returns false.
    pub(crate) fn enter_or_park(&self, task_id: usize) -> bool {
        let mut state = self.state();
        if state.running < self.max {
            state.running += 1;
            true
        } else {
            state.waiting.push_back(task_id);
            false
        }
    }

    /// Hands the caller's permit to the longest-parked task, which the caller
    /// must run, or gives the permit back. Parked tasks therefore never depend
    /// on a worker picking them up again, not even during shutdown.
    pub(crate) fn next_or_leave(&self) -> Option<usize> {
        let mut state = self.state();
        let next = state.waiting.pop_front();
        if next.is_none() {
            state.running -= 1;
        }
        next
    }
}

/// Settings that all tasks of one decorated function share.
#[derive(Default)]
pub(crate) struct TaskOptions {
    /// Execution limit for one attempt of an isolated task.
    pub(crate) timeout: Option<Duration>,
    /// Limit for the private memory of the worker that runs an isolated task.
    pub(crate) memory_limit_bytes: Option<u64>,
    pub(crate) retry: Option<RetryPolicy>,
    pub(crate) concurrency: Option<ConcurrencyLimit>,
}

/// The latest value that a running task reported.
pub(crate) enum Progress {
    Value(Py<PyAny>),
    /// Sent by an isolated worker. Unpickled only if somebody looks at it.
    Pickled(Vec<u8>),
}

/// Collects the IDs of finished tasks for one waiter.
#[derive(Default)]
pub(crate) struct FinishedTasks {
    ids: Mutex<VecDeque<usize>>,
    changed: Condvar,
}

impl FinishedTasks {
    fn push(&self, task_id: usize) {
        self.ids
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(task_id);
        self.changed.notify_one();
    }

    pub(crate) fn pop(&self, timeout: Duration) -> Option<usize> {
        let ids = self.ids.lock().unwrap_or_else(|error| error.into_inner());
        let (mut ids, _) = self
            .changed
            .wait_timeout_while(ids, timeout, |ids| ids.is_empty())
            .unwrap_or_else(|error| error.into_inner());
        ids.pop_front()
    }
}

/// What must happen when a task finishes. One lock guards all of it, so neither
/// a waiter nor an abandoned task can miss the moment.
#[derive(Default)]
pub(crate) struct Completion {
    pub(crate) finished: bool,
    /// Set once no handle refers to the task.
    pub(crate) abandoned: bool,
    pub(crate) watchers: Vec<Arc<FinishedTasks>>,
}

pub(crate) struct Task {
    pub(crate) status: AtomicU8,
    pub(crate) kind: TaskKind,
    pub(crate) payload: Py<PyAny>,
    pub(crate) result: Mutex<Option<TaskOutcome>>,
    pub(crate) completion: Mutex<Completion>,
    pub(crate) completed_cvar: Condvar,
    pub(crate) cancelled: AtomicBool,
    /// Asks running in-process work, which cannot be stopped, to stop itself.
    pub(crate) cancel_requested: AtomicBool,
    /// Log a failure if the task is released before anyone read it.
    pub(crate) report_failure: AtomicBool,
    pub(crate) isolated: bool,
    pub(crate) options: Arc<TaskOptions>,
    pub(crate) progress: Mutex<Option<Progress>>,
    holds_queue_slot: AtomicBool,
}

impl Task {
    pub(crate) fn new(
        kind: TaskKind,
        payload: Py<PyAny>,
        isolated: bool,
        options: Arc<TaskOptions>,
    ) -> Self {
        Self {
            status: AtomicU8::new(TaskStatus::Pending as u8),
            kind,
            payload,
            result: Mutex::new(None),
            completion: Mutex::new(Completion::default()),
            completed_cvar: Condvar::new(),
            cancelled: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            report_failure: AtomicBool::new(false),
            isolated,
            options,
            progress: Mutex::new(None),
            holds_queue_slot: AtomicBool::new(true),
        }
    }

    pub(crate) fn set_progress(&self, progress: Progress) {
        *self
            .progress
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(progress);
    }

    pub(crate) fn completion(&self) -> std::sync::MutexGuard<'_, Completion> {
        self.completion
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Wakes every waiter, and releases the task if its handle is gone. Call it
    /// once the status, the result, and the counters are final.
    pub(crate) fn finish(&self, task_id: usize) {
        let (watchers, abandoned) = {
            let mut completion = self.completion();
            completion.finished = true;
            (
                std::mem::take(&mut completion.watchers),
                completion.abandoned,
            )
        };
        self.completed_cvar.notify_all();
        for watcher in watchers {
            watcher.push(task_id);
        }
        #[cfg(unix)]
        crate::async_waker::notify_waker(task_id);
        if abandoned {
            crate::broker::release_abandoned_task(task_id);
        }
    }

    /// Adds the task to `finished` as soon as it finishes, or now if it has.
    pub(crate) fn watch(&self, task_id: usize, finished: &Arc<FinishedTasks>) {
        let mut completion = self.completion();
        if completion.finished {
            finished.push(task_id);
        } else {
            completion.watchers.push(Arc::clone(finished));
        }
    }

    /// Whether anyone asked for this task to stop.
    pub(crate) fn stop_requested(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.cancel_requested.load(Ordering::Acquire)
    }

    /// Returns true exactly once: to whoever must release the admission slot.
    pub(crate) fn take_queue_slot(&self) -> bool {
        self.holds_queue_slot.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn python(
        callable: Py<PyAny>,
        payload: Py<PyAny>,
        context: Option<Py<PyAny>>,
        isolated: bool,
        options: Arc<TaskOptions>,
    ) -> Self {
        Self::new(
            TaskKind::PythonCall { callable, context },
            payload,
            isolated,
            options,
        )
    }

    pub(crate) fn wasm(
        module: String,
        function: String,
        payload: Py<PyAny>,
        memory_limit_bytes: Option<usize>,
        timeout_ms: Option<u64>,
        isolated: bool,
    ) -> Self {
        Self::new(
            TaskKind::Wasm {
                module,
                function,
                memory_limit_bytes,
                timeout_ms,
            },
            payload,
            isolated,
            Arc::default(),
        )
    }

    pub(crate) fn dylib(
        plugin: String,
        symbol: String,
        payload: Py<PyAny>,
        ffi_sig: Option<(Vec<String>, String)>,
        isolated: bool,
        options: Arc<TaskOptions>,
    ) -> Self {
        Self::new(
            TaskKind::Dylib {
                plugin,
                symbol,
                ffi_sig,
            },
            payload,
            isolated,
            options,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::ConcurrencyLimit;

    #[test]
    fn a_permit_passes_to_parked_tasks_in_order() {
        let limit = ConcurrencyLimit::new(1);
        assert!(limit.enter_or_park(1));
        assert!(!limit.enter_or_park(2));
        assert!(!limit.enter_or_park(3));

        assert_eq!(limit.next_or_leave(), Some(2));
        assert!(!limit.enter_or_park(4));
        assert_eq!(limit.next_or_leave(), Some(3));
        assert_eq!(limit.next_or_leave(), Some(4));
        assert_eq!(limit.next_or_leave(), None);
        assert!(limit.enter_or_park(5));
    }
}
