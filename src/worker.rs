use crate::broker::{Broker, QueueAdmission};
use crate::task::{Progress, Task, TaskError, TaskKind, TaskOutcome, TaskStatus};
use pyo3::prelude::*;
use std::cell::{Cell, RefCell};
use std::sync::atomic::Ordering;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

thread_local! {
    static IN_PROCESS_WORKER: Cell<bool> = const { Cell::new(false) };
    static CURRENT_TASK: RefCell<Option<Arc<Task>>> = const { RefCell::new(None) };
}

/// Makes a task visible to the code it runs on this thread.
struct CurrentTask;

impl CurrentTask {
    fn enter(task: &Arc<Task>) -> Self {
        CURRENT_TASK.set(Some(Arc::clone(task)));
        Self
    }
}

impl Drop for CurrentTask {
    fn drop(&mut self) {
        CURRENT_TASK.set(None);
    }
}

/// The in-process task that runs on this thread.
pub(crate) fn current_task() -> Option<Arc<Task>> {
    CURRENT_TASK.with_borrow(Clone::clone)
}

/// Whether the in-process task running on this thread was asked to stop.
pub(crate) fn current_task_cancel_requested() -> bool {
    CURRENT_TASK.with_borrow(|task| {
        task.as_ref()
            .is_some_and(|task| task.cancel_requested.load(Ordering::Acquire))
    })
}

struct WorkerContext;

impl WorkerContext {
    fn enter() -> Self {
        IN_PROCESS_WORKER.set(true);
        Self
    }
}

impl Drop for WorkerContext {
    fn drop(&mut self) {
        IN_PROCESS_WORKER.set(false);
    }
}

/// A worker's reference to its current task.
///
/// The caller may free a task before the worker lets go of it. The worker then
/// drops the last reference, and needs the GIL to release the Python objects now
/// instead of at the next Pyroxide call.
struct TaskLease(Option<Arc<Task>>);

impl TaskLease {
    fn acquire(broker: &Broker, task_id: usize) -> Option<Self> {
        let entry = broker.tasks.get(task_id)?;
        Some(Self(Some(Arc::clone(&*entry))))
    }
}

impl std::ops::Deref for TaskLease {
    type Target = Arc<Task>;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("a lease holds its task until drop")
    }
}

impl Drop for TaskLease {
    fn drop(&mut self) {
        if let Some(task) = self.0.take().and_then(Arc::into_inner) {
            Python::try_attach(|_| drop(task));
        }
    }
}

pub(crate) fn is_in_process_worker() -> bool {
    IN_PROCESS_WORKER.get()
}

fn record_shutdown_cancellation(broker: &Broker, task_id: usize, task: &Arc<Task>) {
    task.cancelled.store(true, Ordering::Release);
    broker.cancelled_count.fetch_add(1, Ordering::Relaxed);
    *task
        .result
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(Err(TaskError::Cancelled));
    task.finish(task_id);
}

fn cancel_pending_for_shutdown(broker: &Broker, task_id: usize, task: &Arc<Task>) -> bool {
    if task
        .status
        .compare_exchange(
            TaskStatus::Pending as u8,
            TaskStatus::Cancelled as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .is_err()
    {
        return false;
    }

    record_shutdown_cancellation(broker, task_id, task);
    true
}

#[cfg(any(test, debug_assertions))]
struct StartClaimHook {
    reached: std::sync::Barrier,
    resume: std::sync::Barrier,
    reached_isolated_loop: std::sync::Mutex<Option<bool>>,
}

#[cfg(any(test, debug_assertions))]
static START_CLAIM_HOOK: std::sync::OnceLock<std::sync::Mutex<Option<Arc<StartClaimHook>>>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn install_start_claim_hook(hook: Option<Arc<StartClaimHook>>) {
    *START_CLAIM_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = hook;
}

#[cfg(any(test, debug_assertions))]
fn pause_before_start_claim(isolated_loop: bool) {
    let hook = START_CLAIM_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    if let Some(hook) = hook {
        *hook
            .reached_isolated_loop
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(isolated_loop);
        hook.reached.wait();
        hook.resume.wait();
    }
}

#[cfg(debug_assertions)]
pub(crate) fn arm_start_claim_test_hook() -> Result<(), String> {
    let mut installed = START_CLAIM_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if installed.is_some() {
        return Err("start-claim test hook is already armed".to_string());
    }
    *installed = Some(Arc::new(StartClaimHook {
        reached: std::sync::Barrier::new(2),
        resume: std::sync::Barrier::new(2),
        reached_isolated_loop: std::sync::Mutex::new(None),
    }));
    Ok(())
}

#[cfg(debug_assertions)]
pub(crate) fn wait_start_claim_test_hook() -> Result<bool, String> {
    let hook = START_CLAIM_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .ok_or_else(|| "start-claim test hook is not armed".to_string())?;
    hook.reached.wait();
    hook.reached_isolated_loop
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .ok_or_else(|| "start-claim test hook did not record a worker loop".to_string())
}

#[cfg(debug_assertions)]
pub(crate) fn resume_start_claim_test_hook() -> Result<(), String> {
    let hook = START_CLAIM_HOOK
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
        .ok_or_else(|| "start-claim test hook is not armed".to_string())?;
    hook.resume.wait();
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartClaimResult {
    Started,
    CancelledForShutdown,
    Unavailable,
}

fn transition_pending_to_running(
    status: &std::sync::atomic::AtomicU8,
    cancel_pending_on_shutdown: &AtomicBool,
    _isolated_loop: bool,
) -> StartClaimResult {
    #[cfg(any(test, debug_assertions))]
    pause_before_start_claim(_isolated_loop);

    match status.compare_exchange(
        TaskStatus::Pending as u8,
        TaskStatus::Running as u8,
        Ordering::SeqCst,
        Ordering::SeqCst,
    ) {
        Ok(_) => {
            // The claim, shutdown store, and this check have one global order.
            // A shutdown store ordered before the claim is therefore visible
            // here, and the not-yet-executed task is cancelled.
            if cancel_pending_on_shutdown.load(Ordering::SeqCst)
                && status
                    .compare_exchange(
                        TaskStatus::Running as u8,
                        TaskStatus::Cancelled as u8,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    )
                    .is_ok()
            {
                StartClaimResult::CancelledForShutdown
            } else {
                StartClaimResult::Started
            }
        }
        Err(_) => StartClaimResult::Unavailable,
    }
}

fn claim_pending_for_execution(
    broker: &Broker,
    task_id: usize,
    task: &Arc<Task>,
    cancel_pending_on_shutdown: &AtomicBool,
    isolated_loop: bool,
) -> bool {
    if cancel_pending_on_shutdown.load(Ordering::SeqCst)
        && cancel_pending_for_shutdown(broker, task_id, task)
    {
        return false;
    }
    if task.cancelled.load(Ordering::Acquire) {
        return false;
    }

    match transition_pending_to_running(&task.status, cancel_pending_on_shutdown, isolated_loop) {
        StartClaimResult::Started => {
            broker.running_count.fetch_add(1, Ordering::Relaxed);
            true
        }
        StartClaimResult::CancelledForShutdown => {
            record_shutdown_cancellation(broker, task_id, task);
            false
        }
        StartClaimResult::Unavailable => false,
    }
}

pub(crate) enum NativePayload {
    Str(String),
    Bytes(Vec<u8>),
}

pub(crate) use crate::ipc::ShmemGuard;

fn worker_loop(
    broker: Arc<Broker>,
    receiver: crossbeam_channel::Receiver<usize>,
    admission: Arc<QueueAdmission>,
    cancel_pending_on_shutdown: Arc<AtomicBool>,
) {
    let _worker_context = WorkerContext::enter();
    while let Ok(task_id) = receiver.recv() {
        if task_id == crate::broker::STOP_TASK_ID {
            break;
        }

        run_queued_task(
            &broker,
            task_id,
            &admission,
            &cancel_pending_on_shutdown,
            false,
        );
    }
}

/// Runs a task from the queue. If its function has a concurrency limit, the task
/// may be parked instead, and tasks parked earlier may run after it.
fn run_queued_task(
    broker: &Broker,
    task_id: usize,
    admission: &QueueAdmission,
    cancel_pending_on_shutdown: &AtomicBool,
    isolated_loop: bool,
) {
    let run = |task_id: usize, task: TaskLease| {
        crate::broker::release_queue_slot(admission, &task);
        if claim_pending_for_execution(
            broker,
            task_id,
            &task,
            cancel_pending_on_shutdown,
            isolated_loop,
        ) {
            run_task(broker, task_id, &task, cancel_pending_on_shutdown);
        }
    };

    let Some(task) = TaskLease::acquire(broker, task_id) else {
        return;
    };
    let options = Arc::clone(&task.options);
    let Some(limit) = &options.concurrency else {
        return run(task_id, task);
    };
    if !limit.enter_or_park(task_id) {
        return;
    }
    run(task_id, task);
    while let Some(task_id) = limit.next_or_leave() {
        if let Some(task) = TaskLease::acquire(broker, task_id) {
            run(task_id, task);
        }
    }
}

/// Runs a claimed task to its final outcome, including retries.
fn run_task(
    broker: &Broker,
    task_id: usize,
    task: &Arc<Task>,
    cancel_pending_on_shutdown: &AtomicBool,
) {
    let mut retries = 0;
    let outcome = loop {
        let outcome = if task.isolated {
            execute_isolated_task(task)
        } else {
            execute_in_process_task(task)
        };
        match outcome {
            Err(error) if should_retry(task, &error, retries) => {
                if !wait_before_retry(task, retries, cancel_pending_on_shutdown) {
                    break Err(if task.stop_requested() {
                        TaskError::Cancelled
                    } else {
                        error
                    });
                }
                retries += 1;
                Python::attach(|_| drop(error));
            }
            outcome => break outcome,
        }
    };
    settle_task(broker, task_id, task, outcome);
}

fn should_retry(task: &Task, error: &TaskError, retries: u32) -> bool {
    let Some(policy) = &task.options.retry else {
        return false;
    };
    if retries >= policy.retries || matches!(error, TaskError::Cancelled) || task.stop_requested() {
        return false;
    }
    Python::attach(|py| {
        error
            .to_pyerr(py)
            .matches(py, policy.retry_on.bind(py))
            .unwrap_or(false)
    })
}

/// Pauses before a retry. Returns false if the task should give up instead,
/// because it was cancelled or the engine is dropping work that has not started.
fn wait_before_retry(task: &Task, retries: u32, cancel_pending_on_shutdown: &AtomicBool) -> bool {
    const STOP_POLL: Duration = Duration::from_millis(20);

    let delay = task
        .options
        .retry
        .as_ref()
        .map_or(Duration::ZERO, |policy| policy.delay_before(retries));
    let started = Instant::now();
    loop {
        if task.stop_requested() || cancel_pending_on_shutdown.load(Ordering::SeqCst) {
            return false;
        }
        let remaining = delay.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(STOP_POLL));
    }
}

/// Publishes the outcome, then the status, then the end of the task.
fn settle_task(broker: &Broker, task_id: usize, task: &Arc<Task>, outcome: TaskOutcome) {
    let final_status = match &outcome {
        Ok(_) => TaskStatus::Completed as u8,
        Err(TaskError::Cancelled) => TaskStatus::Cancelled as u8,
        Err(_) => TaskStatus::Failed as u8,
    };

    // Store the result FIRST, then update the status. A reader that sees
    // Completed or Failed can then rely on the result. If cancel_task wins the
    // race below, it overwrites the result with its own.
    {
        let mut result = task.result.lock().unwrap_or_else(|e| e.into_inner());
        if task.status.load(Ordering::Acquire) != TaskStatus::Cancelled as u8 {
            *result = Some(outcome);
        }
    }

    let mut current = task.status.load(Ordering::Acquire);
    while current != TaskStatus::Cancelled as u8 {
        match task.status.compare_exchange_weak(
            current,
            final_status,
            Ordering::Release,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                broker.record_task_completion(final_status);
                break;
            }
            Err(actual) => current = actual,
        }
    }
    broker.running_count.fetch_sub(1, Ordering::Release);

    // Signal completion only after all observable task counters are final.
    task.finish(task_id);
}

fn execute_in_process_task(task: &Arc<Task>) -> TaskOutcome {
    let _current = CurrentTask::enter(task);

    // Execute the task (Python callable or native execution) with panic safety.
    //
    // NOTE: catch_unwind only catches Rust panics, NOT native crashes (e.g. SIGSEGV
    // from a misbehaving C/Rust FFI plugin). True crash containment for native
    // code requires running in isolated mode (task.isolated = true), which routes
    // execution to a separate child process via the process pool.
    let task_clone = Arc::clone(task);

    let exec_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        // Simulate Rust worker panic for testing catch_unwind.
        // Only active when PYROXIDE_PANIC_TRIGGER env var is set.
        if std::env::var("PYROXIDE_PANIC_TRIGGER").is_ok() {
            let should_panic = Python::attach(|py| {
                let bound_payload = task_clone.payload.bind(py);
                if let Ok(s) = bound_payload.extract::<String>() {
                    s == "TRIGGER_PANIC"
                } else {
                    false
                }
            });
            if should_panic {
                panic!("Simulated Rust worker panic!");
            }
        }

        match &task_clone.kind {
            TaskKind::PythonCall { callable, context } => Python::attach(|py| {
                let bound_cb = callable.bind(py);
                let bound_payload = task_clone.payload.bind(py);
                let outcome = match context {
                    Some(context) => context
                        .bind(py)
                        .call_method1("run", (bound_cb, bound_payload)),
                    None => bound_cb.call1((bound_payload,)),
                };

                match outcome {
                    Ok(val) => Ok(val.into_any().unbind()),
                    // The task noticed the request to stop and gave up.
                    Err(error)
                        if task_clone.cancel_requested.load(Ordering::Acquire)
                            && error.is_instance_of::<crate::py_api::TaskCancelledError>(py) =>
                    {
                        Err(TaskError::Cancelled)
                    }
                    Err(error) => Err(TaskError::from_task_exception(py, error)),
                }
            }),
            TaskKind::Wasm {
                module: module_name,
                function: func_name,
                memory_limit_bytes,
                timeout_ms,
            } => {
                let extracted = Python::attach(|py| {
                    let bound_payload = task_clone.payload.bind(py);
                    if let Ok(s) = bound_payload.extract::<String>() {
                        Ok(NativePayload::Str(s))
                    } else if let Ok(b) = bound_payload.extract::<Vec<u8>>() {
                        Ok(NativePayload::Bytes(b))
                    } else {
                        Err("WASM execution: Unsupported payload type".to_string())
                    }
                });

                let processed = extracted.and_then(|payload| {
                    let input_bytes = match &payload {
                        NativePayload::Str(s) => s.as_bytes(),
                        NativePayload::Bytes(b) => b.as_slice(),
                    };

                    let limit_bytes = memory_limit_bytes
                        .unwrap_or_else(crate::config::get_wasm_memory_limit_bytes);
                    let timeout_ms = timeout_ms.unwrap_or_else(crate::config::get_wasm_timeout_ms);

                    let cancel_checker = || task_clone.cancelled.load(Ordering::Acquire);
                    let output_bytes = crate::backends::wasm::execute_wasm_guest(
                        module_name,
                        func_name,
                        input_bytes,
                        limit_bytes,
                        timeout_ms,
                        Some(&cancel_checker),
                    )?;

                    match payload {
                        NativePayload::Str(_) => {
                            let s = String::from_utf8(output_bytes)
                                .map_err(|e| format!("Invalid UTF-8 output from WASM: {e}"))?;
                            Ok(NativePayload::Str(s))
                        }
                        NativePayload::Bytes(_) => Ok(NativePayload::Bytes(output_bytes)),
                    }
                });

                Python::attach(|py| match processed {
                    Ok(NativePayload::Str(s)) => {
                        let py_str = pyo3::types::PyString::new(py, &s);
                        Ok(py_str.into_any().unbind())
                    }
                    Ok(NativePayload::Bytes(b)) => {
                        let py_bytes = pyo3::types::PyBytes::new(py, &b);
                        Ok(py_bytes.into_any().unbind())
                    }
                    Err(error) => Err(TaskError::Message(error)),
                })
            }
            TaskKind::Dylib {
                plugin: plugin_name,
                symbol: symbol_name,
                ffi_sig,
            } => {
                let extracted = Python::attach(|py| {
                    let bound_payload = task_clone.payload.bind(py);
                    if let Ok(s) = bound_payload.extract::<String>() {
                        Ok(NativePayload::Str(s))
                    } else if let Ok(b) = bound_payload.extract::<Vec<u8>>() {
                        Ok(NativePayload::Bytes(b))
                    } else {
                        Err("Dylib execution: Unsupported payload type".to_string())
                    }
                });

                let processed = extracted.and_then(|payload| {
                    let input_bytes = match &payload {
                        NativePayload::Str(s) => s.as_bytes(),
                        NativePayload::Bytes(b) => b.as_slice(),
                    };

                    if task_clone.cancelled.load(Ordering::Acquire) {
                        return Err("Task cancelled".to_string());
                    }

                    let output_bytes = if let Some(sig) = ffi_sig {
                        crate::backends::dylib::execute_dylib_ffi(
                            plugin_name,
                            symbol_name,
                            &sig.0,
                            &sig.1,
                            input_bytes,
                        )?
                    } else {
                        crate::backends::dylib::execute_dylib(
                            plugin_name,
                            symbol_name,
                            input_bytes,
                        )?
                    };

                    match payload {
                        NativePayload::Str(_) => {
                            let s = String::from_utf8(output_bytes)
                                .map_err(|e| format!("Invalid UTF-8 output from dylib: {e}"))?;
                            Ok(NativePayload::Str(s))
                        }
                        NativePayload::Bytes(_) => Ok(NativePayload::Bytes(output_bytes)),
                    }
                });

                Python::attach(|py| match processed {
                    Ok(NativePayload::Str(s)) => {
                        let py_str = pyo3::types::PyString::new(py, &s);
                        Ok(py_str.into_any().unbind())
                    }
                    Ok(NativePayload::Bytes(b)) => {
                        let py_bytes = pyo3::types::PyBytes::new(py, &b);
                        Ok(py_bytes.into_any().unbind())
                    }
                    Err(error) => Err(TaskError::Message(error)),
                })
            }
        }
    }));

    exec_result.unwrap_or_else(|_| {
        Err(TaskError::Message(
            "Rust worker panicked during task execution".to_string(),
        ))
    })
}

fn isolated_worker_loop(
    broker: Arc<Broker>,
    receiver: crossbeam_channel::Receiver<usize>,
    admission: Arc<QueueAdmission>,
    cancel_pending_on_shutdown: Arc<AtomicBool>,
) {
    while let Ok(task_id) = receiver.recv() {
        if task_id == crate::broker::STOP_TASK_ID {
            break;
        }

        run_queued_task(
            &broker,
            task_id,
            &admission,
            &cancel_pending_on_shutdown,
            true,
        );
    }
}

pub(crate) fn spawn_workers(
    count: usize,
    broker: Arc<Broker>,
    receiver: crossbeam_channel::Receiver<usize>,
    admission: Arc<QueueAdmission>,
    cancel_pending_on_shutdown: Arc<AtomicBool>,
) -> Vec<std::thread::JoinHandle<()>> {
    (0..count)
        .map(|_| {
            let broker = broker.clone();
            let receiver = receiver.clone();
            let admission = Arc::clone(&admission);
            let cancel_pending_on_shutdown = Arc::clone(&cancel_pending_on_shutdown);

            std::thread::spawn(move || {
                worker_loop(broker, receiver, admission, cancel_pending_on_shutdown)
            })
        })
        .collect()
}

pub(crate) fn spawn_isolated_workers(
    count: usize,
    broker: Arc<Broker>,
    receiver: crossbeam_channel::Receiver<usize>,
    admission: Arc<QueueAdmission>,
    cancel_pending_on_shutdown: Arc<AtomicBool>,
) -> Vec<std::thread::JoinHandle<()>> {
    (0..count)
        .map(|_| {
            let broker = Arc::clone(&broker);
            let receiver = receiver.clone();
            let admission = Arc::clone(&admission);
            let cancel_pending_on_shutdown = Arc::clone(&cancel_pending_on_shutdown);

            std::thread::spawn(move || {
                isolated_worker_loop(broker, receiver, admission, cancel_pending_on_shutdown)
            })
        })
        .collect()
}

#[cfg(unix)]
fn wait_readable(
    stream: &interprocess::local_socket::LocalSocketStream,
    timeout_ms: i32,
) -> Result<bool, std::io::Error> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut fds = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `fds` points to one initialized `pollfd` for this call.
    let ret = unsafe { libc::poll(&mut fds, 1, timeout_ms) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(ret > 0)
    }
}

type WorkerResponse = (crate::ipc::protocol::ResponseHeader, Vec<u8>);

/// Why a worker's response will not arrive.
#[derive(Debug, PartialEq)]
enum NoResponse {
    Cancelled,
    TimedOut,
    MemoryExceeded,
    Lost(String),
}

/// When to stop waiting for a worker.
struct WaitLimits<'a> {
    cancelled: &'a AtomicBool,
    deadline: Option<Instant>,
}

impl WaitLimits<'_> {
    fn check(&self) -> Result<(), NoResponse> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(NoResponse::Cancelled)
        } else if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            Err(NoResponse::TimedOut)
        } else {
            Ok(())
        }
    }
}

/// Reads one response, or reports why there is none. After an error the worker
/// may still be running and must be terminated.
#[cfg(unix)]
fn read_response(
    worker: &mut crate::process_pool::IpcWorker,
    limits: &WaitLimits<'_>,
    on_progress: impl Fn(Vec<u8>) + Sync,
) -> Result<WorkerResponse, NoResponse> {
    let stream = worker.stream().map_err(NoResponse::Lost)?;
    let _ = stream.set_nonblocking(true);

    let response = receive_response(limits, on_progress, || {
        let mut header = [0u8; crate::ipc::protocol::RESPONSE_HEADER_LEN];
        read_exact_within(stream, &mut header, limits)?;
        let header =
            crate::ipc::protocol::ResponseHeader::decode(header).map_err(NoResponse::Lost)?;
        let mut data = vec![0u8; header.payload_len];
        read_exact_within(stream, &mut data, limits)?;
        Ok((header, data))
    })?;

    let _ = stream.set_nonblocking(false);
    Ok(response)
}

/// Reads frames until one is the response, and passes on the progress reports
/// that come before it.
fn receive_response(
    limits: &WaitLimits<'_>,
    on_progress: impl Fn(Vec<u8>),
    mut read_frame: impl FnMut() -> Result<WorkerResponse, NoResponse>,
) -> Result<WorkerResponse, NoResponse> {
    loop {
        let (header, data) = read_frame()?;
        if header.flags.is_memory_exceeded() {
            return Err(NoResponse::MemoryExceeded);
        }
        if !header.flags.is_progress() {
            return Ok((header, data));
        }
        on_progress(data);
        // A task that reports without a pause must not escape its limits.
        limits.check()?;
    }
}

/// Fills `buffer`. The limits apply only while there is nothing to read, so a
/// response that has already arrived wins over them.
#[cfg(unix)]
fn read_exact_within(
    stream: &mut interprocess::local_socket::LocalSocketStream,
    buffer: &mut [u8],
    limits: &WaitLimits<'_>,
) -> Result<(), NoResponse> {
    use std::io::{ErrorKind, Read};

    let mut filled = 0;
    while filled < buffer.len() {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return Err(NoResponse::Lost("the connection closed".to_string())),
            Ok(count) => filled += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                limits.check()?;
                match wait_readable(stream, 5) {
                    Ok(_) => {}
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(error) => return Err(NoResponse::Lost(format!("poll failed: {error}"))),
                }
            }
            Err(error) => return Err(NoResponse::Lost(format!("read failed: {error}"))),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn read_response(
    worker: &mut crate::process_pool::IpcWorker,
    limits: &WaitLimits<'_>,
    on_progress: impl Fn(Vec<u8>) + Sync,
) -> Result<WorkerResponse, NoResponse> {
    let (child, stream) = worker.child_and_stream().map_err(NoResponse::Lost)?;
    read_blocking_response(child, stream, limits, on_progress)
}

/// Performs a blocking read while a second thread watches the limits. Killing
/// the worker closes its end of the pipe, which ends the read.
#[cfg(any(not(unix), test))]
fn read_blocking_response(
    child: &mut std::process::Child,
    stream: &mut impl std::io::Read,
    limits: &WaitLimits<'_>,
    on_progress: impl Fn(Vec<u8>),
) -> Result<WorkerResponse, NoResponse> {
    const LIMIT_POLL: Duration = Duration::from_millis(5);

    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                if let Err(reason) = limits.check() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(reason);
                }
                std::thread::park_timeout(LIMIT_POLL);
            }
            Ok(())
        });
        let response = receive_response(limits, on_progress, || {
            crate::ipc::frame::read_response(stream).map_err(NoResponse::Lost)
        });
        finished.store(true, Ordering::Release);
        watcher.thread().unpark();
        watcher.join().unwrap_or(Ok(()))?;
        response
    })
}

use pyo3::types::PyBytes;

fn execute_isolated_task(task: &Arc<Task>) -> TaskOutcome {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        execute_isolated_task_inner(task)
    }))
    .unwrap_or_else(|_| {
        Err(TaskError::Message(
            "Rust isolated coordinator panicked".to_string(),
        ))
    })
}

fn execute_isolated_task_inner(task: &Arc<Task>) -> TaskOutcome {
    use std::io::Write;

    match &task.kind {
        TaskKind::Wasm {
            module: wasm_module,
            ..
        } => {
            if !crate::registry::has_wasm_registration(wasm_module) {
                return Err(format!("WASM module '{wasm_module}' not found in registry").into());
            }
        }
        TaskKind::Dylib {
            plugin: plugin_name,
            ..
        } => {
            if !crate::registry::has_dylib_registration(plugin_name) {
                return Err(format!("Dylib '{plugin_name}' not found in registry").into());
            }
        }
        TaskKind::PythonCall { .. } => {}
    }

    if std::env::var("PYROXIDE_PANIC_TRIGGER").is_ok() {
        let should_panic = Python::attach(|py| {
            task.payload
                .bind(py)
                .extract::<String>()
                .map(|value| value == "TRIGGER_ISOLATED_PANIC")
                .unwrap_or(false)
        });
        if should_panic {
            panic!("Simulated isolated coordinator panic");
        }
    }

    // 1. Prepare serialization payload based on task type
    use crate::ipc::protocol::RequestMetadata;

    let (meta, payload_bytes) =
        Python::attach(|py| -> Result<(RequestMetadata, Vec<u8>), TaskError> {
            match &task.kind {
                TaskKind::PythonCall { callable: cb, .. } => {
                    let bytes: Vec<u8> = PyModule::import(py, "pickle")?
                        .call_method1("dumps", ((cb.bind(py), task.payload.bind(py)),))?
                        .extract()?;
                    Ok((RequestMetadata::Python, bytes))
                }
                TaskKind::Wasm {
                    module: module_name,
                    function: func_name,
                    memory_limit_bytes,
                    timeout_ms,
                } => {
                    let limit_bytes = memory_limit_bytes
                        .unwrap_or_else(crate::config::get_wasm_memory_limit_bytes);
                    let timeout_ms = timeout_ms.unwrap_or_else(crate::config::get_wasm_timeout_ms);
                    let bound_payload = task.payload.bind(py);
                    let bytes = if let Ok(s) = bound_payload.extract::<String>() {
                        s.into_bytes()
                    } else if let Ok(b) = bound_payload.extract::<Vec<u8>>() {
                        b
                    } else {
                        return Err("Unsupported payload type for WASM".to_string().into());
                    };
                    Ok((
                        RequestMetadata::Wasm {
                            module: module_name.clone(),
                            function: func_name.clone(),
                            memory_limit: limit_bytes,
                            timeout_ms,
                        },
                        bytes,
                    ))
                }
                TaskKind::Dylib {
                    plugin: plugin_name,
                    symbol: symbol_name,
                    ffi_sig,
                } => {
                    let bound_payload = task.payload.bind(py);
                    let bytes = if let Ok(s) = bound_payload.extract::<String>() {
                        s.into_bytes()
                    } else if let Ok(b) = bound_payload.extract::<Vec<u8>>() {
                        b
                    } else {
                        return Err("Unsupported payload type for dynamic library"
                            .to_string()
                            .into());
                    };
                    Ok((
                        RequestMetadata::Dylib {
                            plugin: plugin_name.clone(),
                            symbol: symbol_name.clone(),
                            signature: ffi_sig.clone(),
                        },
                        bytes,
                    ))
                }
            }
        })?;

    // 2. Acquire a process pool worker
    let pool = crate::process_pool::get_process_pool();
    let mut worker = match task.options.memory_limit_bytes {
        Some(bytes) => pool.acquire_worker_with_memory_limit(bytes),
        None => pool.acquire_worker(),
    }
    .map_err(|e| format!("Failed to acquire worker process: {e}"))?;

    // Lazy sync registries to worker if missing
    match &task.kind {
        TaskKind::Wasm {
            module: wasm_module,
            ..
        } => {
            match crate::registry::get_wasm_registration_sync(
                wasm_module,
                worker.registered_wasms.get(wasm_module).copied(),
            ) {
                crate::registry::RegistrySync::Missing => {
                    pool.release_worker(worker);
                    return Err(format!("WASM module '{wasm_module}' not found in registry").into());
                }
                crate::registry::RegistrySync::Current => {}
                crate::registry::RegistrySync::Changed(registration) => {
                    let sync_meta = RequestMetadata::RegisterWasm {
                        module: wasm_module.clone(),
                    };
                    crate::process_pool::send_registration_task(
                        worker.stream()?,
                        &sync_meta,
                        &registration.value,
                    )
                    .map_err(|e| format!("Failed to sync WASM module {wasm_module}: {e}"))?;
                    worker
                        .registered_wasms
                        .insert(wasm_module.clone(), registration.generation);
                }
            }
        }
        TaskKind::Dylib {
            plugin: plugin_name,
            ..
        } => {
            match crate::registry::get_dylib_registration_sync(
                plugin_name,
                worker.registered_dylibs.get(plugin_name).copied(),
            ) {
                crate::registry::RegistrySync::Missing => {
                    pool.release_worker(worker);
                    return Err(format!("Dylib '{plugin_name}' not found in registry").into());
                }
                crate::registry::RegistrySync::Current => {}
                crate::registry::RegistrySync::Changed(registration) => {
                    if worker.registered_dylibs.remove(plugin_name).is_some() {
                        let unreg_meta = RequestMetadata::UnregisterDylib {
                            plugin: plugin_name.clone(),
                        };
                        crate::process_pool::send_registration_task(
                            worker.stream()?,
                            &unreg_meta,
                            &[],
                        )
                        .map_err(|e| format!("Failed to remove stale dylib {plugin_name}: {e}"))?;
                    }

                    let reg_meta = RequestMetadata::RegisterDylib {
                        plugin: plugin_name.clone(),
                        library_path: registration.value.library_path,
                        free_fn_name: registration.value.free_fn_name,
                    };
                    crate::process_pool::send_registration_task(worker.stream()?, &reg_meta, &[])
                        .map_err(|e| format!("Failed to sync dylib {plugin_name}: {e}"))?;
                    worker
                        .registered_dylibs
                        .insert(plugin_name.clone(), registration.generation);
                }
            }
        }
        TaskKind::PythonCall { .. } => {}
    }

    // 3. Write request frame: [Type: 1 byte] [Flags: 1 byte] [Extra Len: 4 bytes] [Payload Len: 8 bytes] [Metadata] [Payload]
    crate::config::checked_ipc_len(
        payload_bytes.len() as u64,
        crate::config::get_max_ipc_frame_bytes(),
        "payload",
    )?;
    let use_shm = payload_bytes.len() >= crate::config::get_shm_threshold();
    let mut flags = crate::ipc::protocol::FrameFlags::inline();
    let mut actual_payload = payload_bytes.clone();
    let mut _created_shm: Option<ShmemGuard> = None;

    if use_shm {
        let shm_name = crate::ipc::shmem::request_name();
        match ShmemGuard::create(payload_bytes.len(), &shm_name) {
            Ok(shmem) if shmem.copy_from_slice(&payload_bytes).is_ok() => {
                flags = crate::ipc::protocol::FrameFlags::shared_memory();
                actual_payload =
                    crate::ipc::shmem::encode_reference(payload_bytes.len(), &shm_name);
                _created_shm = Some(shmem);
            }
            Ok(_) | Err(_) => {}
        }
    }

    // The task may have been cancelled while a worker was starting.
    if task.cancelled.load(Ordering::Acquire) {
        pool.release_worker(worker);
        return Err(TaskError::Cancelled);
    }

    let limits = WaitLimits {
        cancelled: &task.cancelled,
        // An unrepresentable deadline is far enough away to mean "no limit".
        deadline: task
            .options
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout)),
    };
    if let Err(error) =
        crate::ipc::frame::write_request(worker.stream()?, &meta, flags, &actual_payload)
    {
        return Err(TaskError::WorkerCrashed(worker.describe_loss(&error)));
    }

    // 4. Read the response. Dropping the worker on an error terminates it.
    let (response_header, data_bytes) = match read_response(&mut worker, &limits, |pickled| {
        task.set_progress(Progress::Pickled(pickled));
    }) {
        Ok(response) => response,
        Err(NoResponse::Cancelled) => return Err(TaskError::Cancelled),
        Err(NoResponse::TimedOut) => {
            return Err(TaskError::TimedOut(
                task.options.timeout.unwrap_or_default(),
            ));
        }
        Err(NoResponse::MemoryExceeded) => {
            return Err(TaskError::MemoryExceeded(
                task.options.memory_limit_bytes.unwrap_or_default(),
            ));
        }
        Err(NoResponse::Lost(reason)) => {
            return Err(TaskError::WorkerCrashed(worker.describe_loss(&reason)));
        }
    };

    let success = response_header.success;
    let response_flags = response_header.flags;

    fn unpack_worker_response(py: Python<'_>, data: &[u8], task: &Arc<Task>) -> TaskOutcome {
        match &task.kind {
            TaskKind::PythonCall { .. } => {
                let value = PyModule::import(py, "pickle")?
                    .call_method1("loads", (PyBytes::new(py, data),))?;
                Ok(value.unbind())
            }
            _ => {
                let is_str = task.payload.bind(py).extract::<String>().is_ok();
                if is_str {
                    let s = std::str::from_utf8(data)
                        .map_err(|e| format!("Invalid UTF-8 output from worker: {e}"))?;
                    let py_str = pyo3::types::PyString::new(py, s);
                    Ok(py_str.into_any().unbind())
                } else {
                    let py_bytes = pyo3::types::PyBytes::new(py, data);
                    Ok(py_bytes.into_any().unbind())
                }
            }
        }
    }

    let final_res = if success && response_flags.uses_shared_memory() {
        let (len, shm_name) = crate::ipc::shmem::decode_reference(&data_bytes)?;
        let unpacked = ShmemGuard::open(shm_name).map(|shmem| {
            let data = shmem.data(len)?;
            Python::attach(|py| unpack_worker_response(py, data, task))
        });
        let stream = worker.stream()?;
        let _ = stream.write_all(&[u8::from(unpacked.is_ok())]);
        let _ = stream.flush();
        unpacked.unwrap_or_else(|error| {
            Err(format!("Failed to open response SHM {shm_name}: {error}").into())
        })
    } else if success {
        Python::attach(|py| unpack_worker_response(py, &data_bytes, task))
    } else if response_flags.is_pickled_exception() {
        Python::attach(|py| {
            let exception = PyModule::import(py, "pyroxide._isolated_runtime")?
                .call_method1("load_exception", (PyBytes::new(py, &data_bytes),))?;
            Err(TaskError::Python(PyErr::from_value(exception)))
        })
    } else {
        Err(String::from_utf8(data_bytes)
            .unwrap_or_else(|_| "Unknown worker error".to_string())
            .into())
    };

    worker.tasks_run += 1;
    pool.release_worker(worker);

    final_res
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::read_blocking_response;
    use super::{
        NoResponse, StartClaimHook, StartClaimResult, WaitLimits, install_start_claim_hook,
        receive_response, transition_pending_to_running,
    };
    use crate::task::TaskStatus;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{Arc, Barrier, mpsc};
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn cancelling_a_blocking_read_terminates_the_worker() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let cancelled = AtomicBool::new(false);
        let started = std::time::Instant::now();

        let response = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                cancelled.store(true, Ordering::Release);
            });
            let limits = WaitLimits {
                cancelled: &cancelled,
                deadline: None,
            };
            read_blocking_response(&mut child, &mut stdout, &limits, |_| {})
        });

        assert_eq!(response.unwrap_err(), NoResponse::Cancelled);
        assert!(child.try_wait().unwrap().is_some());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn a_deadline_ends_a_blocking_read() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let started = std::time::Instant::now();
        let limits = WaitLimits {
            cancelled: &AtomicBool::new(false),
            deadline: Some(started + Duration::from_millis(50)),
        };

        let response = read_blocking_response(&mut child, &mut stdout, &limits, |_| {});

        assert_eq!(response.unwrap_err(), NoResponse::TimedOut);
        assert!(child.try_wait().unwrap().is_some());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn progress_frames_precede_the_response() {
        use crate::ipc::frame::{read_response, write_response};
        use crate::ipc::protocol::FrameFlags;

        let mut frames = Vec::new();
        write_response(&mut frames, true, FrameFlags::progress(), b"1").unwrap();
        write_response(&mut frames, true, FrameFlags::progress(), b"2").unwrap();
        write_response(&mut frames, true, FrameFlags::inline(), b"done").unwrap();
        let mut frames = std::io::Cursor::new(frames);
        let seen = std::sync::Mutex::new(Vec::new());
        let limits = WaitLimits {
            cancelled: &AtomicBool::new(false),
            deadline: None,
        };

        let (header, data) = receive_response(
            &limits,
            |report| seen.lock().unwrap().push(report),
            || read_response(&mut frames).map_err(NoResponse::Lost),
        )
        .unwrap();

        assert!(header.success);
        assert_eq!(data, b"done");
        assert_eq!(*seen.lock().unwrap(), [b"1".to_vec(), b"2".to_vec()]);
    }

    #[test]
    fn shutdown_wins_the_claim_gap_in_both_execution_modes() {
        let mut observations = Vec::new();

        for isolated in [false, true] {
            let status = Arc::new(AtomicU8::new(TaskStatus::Pending as u8));
            let cancel_pending = Arc::new(AtomicBool::new(false));
            let hook = Arc::new(StartClaimHook {
                reached: Barrier::new(2),
                resume: Barrier::new(2),
                reached_isolated_loop: std::sync::Mutex::new(None),
            });
            install_start_claim_hook(Some(Arc::clone(&hook)));

            let (outcome_tx, outcome_rx) = mpsc::channel();
            let claiming_status = Arc::clone(&status);
            let claiming_cancel_pending = Arc::clone(&cancel_pending);
            let claimant = std::thread::spawn(move || {
                let result = transition_pending_to_running(
                    &claiming_status,
                    &claiming_cancel_pending,
                    isolated,
                );
                outcome_tx.send(result).unwrap();
            });

            hook.reached.wait();
            cancel_pending.store(true, Ordering::SeqCst);
            hook.resume.wait();

            let result = outcome_rx.recv_timeout(Duration::from_secs(1)).unwrap();
            claimant.join().unwrap();
            install_start_claim_hook(None);
            observations.push((isolated, result, status.load(Ordering::Acquire)));
        }

        assert_eq!(
            observations,
            vec![
                (
                    false,
                    StartClaimResult::CancelledForShutdown,
                    TaskStatus::Cancelled as u8,
                ),
                (
                    true,
                    StartClaimResult::CancelledForShutdown,
                    TaskStatus::Cancelled as u8,
                ),
            ]
        );
    }
}
