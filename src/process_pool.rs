use interprocess::local_socket::{LocalSocketListener, LocalSocketStream};
use pyo3::types::PyAnyMethods;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub(crate) struct IpcWorker {
    pub(crate) child: Child,
    /// `None` once the worker has been asked to exit.
    stream: Option<LocalSocketStream>,
    pub(crate) socket_path: String,
    socket_dir: Option<PathBuf>,
    pub(crate) tasks_run: usize,
    pub(crate) registered_wasms: std::collections::HashMap<String, u64>,
    pub(crate) registered_dylibs: std::collections::HashMap<String, u64>,
    pub(crate) last_used: std::time::Instant,
}

/// How long an idle worker may take to exit after its connection closes.
const RETIRE_TIMEOUT: Duration = Duration::from_secs(1);

impl IpcWorker {
    pub(crate) fn stream(&mut self) -> Result<&mut LocalSocketStream, String> {
        self.stream
            .as_mut()
            .ok_or_else(|| "Worker connection is closed".to_string())
    }

    /// Borrows the process and its connection at the same time.
    #[cfg(not(unix))]
    pub(crate) fn child_and_stream(
        &mut self,
    ) -> Result<(&mut Child, &mut LocalSocketStream), String> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| "Worker connection is closed".to_string())?;
        Ok((&mut self.child, stream))
    }

    /// Kills the process immediately and waits until it is gone.
    /// Also kills the programs that a task started, unless they detached.
    pub(crate) fn terminate(&mut self) {
        terminate_with_descendants(&mut self.child);
        #[cfg(unix)]
        cleanup_worker_shm(self.child.id());
    }

    /// Explains why the worker stopped answering, with its exit status if it is
    /// already gone.
    pub(crate) fn describe_loss(&mut self, reason: &str) -> String {
        // The connection closes shortly before the process can be reaped.
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    return format!("The isolated worker process crashed ({status})");
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                _ => return format!("The isolated worker process crashed: {reason}"),
            }
        }
    }

    /// Closes the connection, which tells an idle worker to exit normally.
    fn request_exit(&mut self) {
        self.stream = None;
    }

    /// Lets an idle worker flush its output and run exit handlers. `Drop`
    /// kills it if it does not finish in time.
    fn retire(mut self) {
        self.request_exit();
        let deadline = std::time::Instant::now() + RETIRE_TIMEOUT;
        while matches!(self.child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for IpcWorker {
    fn drop(&mut self) {
        self.terminate();
        if cfg!(unix) && std::path::Path::new(&self.socket_path).exists() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
        if let Some(socket_dir) = self.socket_dir.take() {
            let _ = std::fs::remove_dir_all(socket_dir);
        }
    }
}

/// Kills a worker and the programs that its task started, and waits for the
/// worker. They can only be found while the worker still exists.
pub(crate) fn terminate_with_descendants(worker: &mut Child) {
    // Once the worker has exited by itself, its process ID may be reused.
    if matches!(worker.try_wait(), Ok(None)) {
        kill_process_tree(worker.id());
    }
    let _ = worker.kill();
    let _ = worker.wait();
}

/// Kills a worker, which leads its own process group, and its descendants.
#[cfg(unix)]
fn kill_process_tree(worker_pid: u32) {
    if let Ok(group) = libc::pid_t::try_from(worker_pid) {
        // SAFETY: the worker is an unreaped child of this process, so its ID
        // and the group it leads cannot belong to anyone else.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

/// Windows has no process groups to kill, so its own tool walks the tree.
#[cfg(windows)]
fn kill_process_tree(worker_pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &worker_pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

struct SocketDirectoryGuard(Option<PathBuf>);

impl SocketDirectoryGuard {
    fn take(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for SocketDirectoryGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(unix)]
fn create_socket_path() -> Result<(String, SocketDirectoryGuard), String> {
    use std::os::unix::fs::PermissionsExt;

    for _ in 0..16 {
        let directory = std::env::temp_dir().join(format!(
            "pyroxide-ipc-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        match std::fs::create_dir(&directory) {
            Ok(()) => {
                std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                    .map_err(|error| {
                        let _ = std::fs::remove_dir(&directory);
                        format!("Failed to secure worker socket directory: {error}")
                    })?;
                let socket_path = directory.join("worker.sock");
                return Ok((
                    socket_path.to_string_lossy().into_owned(),
                    SocketDirectoryGuard(Some(directory)),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!("Failed to create worker socket directory: {error}"));
            }
        }
    }
    Err("Failed to allocate a unique worker socket directory".to_string())
}

#[cfg(not(unix))]
fn create_socket_path() -> Result<(String, SocketDirectoryGuard), String> {
    Ok((
        format!("pyro3_ipc_{}", rand::random::<u32>()),
        SocketDirectoryGuard(None),
    ))
}

pub(crate) struct IsolatedProcessPool {
    workers: Mutex<Vec<IpcWorker>>,
    shutdown: AtomicBool,
}

static PROCESS_POOL: OnceLock<Arc<IsolatedProcessPool>> = OnceLock::new();

#[cfg(unix)]
pub(crate) fn cleanup_worker_shm(pid: u32) {
    if let Ok(entries) = std::fs::read_dir("/dev/shm") {
        let prefix = crate::ipc::shmem::response_name_prefix(pid);
        for entry in entries.flatten() {
            let is_match = entry
                .file_name()
                .into_string()
                .map(|name| name.starts_with(&prefix))
                .unwrap_or(false);
            if is_match {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

pub(crate) fn get_process_pool() -> Arc<IsolatedProcessPool> {
    PROCESS_POOL
        .get_or_init(|| {
            #[cfg(unix)]
            {
                if let Ok(entries) = std::fs::read_dir("/tmp") {
                    for entry in entries.flatten() {
                        let is_stale_socket = entry
                            .file_name()
                            .into_string()
                            .map(|filename| {
                                filename.starts_with("pyro3_ipc_") && filename.ends_with(".sock")
                            })
                            .unwrap_or(false);
                        if is_stale_socket
                            && interprocess::local_socket::LocalSocketStream::connect(entry.path())
                                .is_err()
                        {
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
                if let Ok(entries) = std::fs::read_dir("/dev/shm") {
                    for entry in entries.flatten() {
                        if let Ok(filename) = entry.file_name().into_string() {
                            if filename.starts_with("pyrox_req_")
                                || filename.starts_with("pyrox_res_")
                            {
                                if let Some(pid_str) = filename.split('_').nth(2) {
                                    if let Ok(pid) = pid_str.parse::<i32>() {
                                        // SAFETY: signal zero only probes whether this
                                        // parsed process ID exists.
                                        if unsafe { libc::kill(pid, 0) } != 0 {
                                            let _ = std::fs::remove_file(entry.path());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let pool = Arc::new(IsolatedProcessPool {
                workers: Mutex::new(Vec::new()),
                shutdown: AtomicBool::new(false),
            });
            spawn_idle_reaper(pool.clone());
            pool
        })
        .clone()
}

impl IsolatedProcessPool {
    /// Acquires a warm worker, or spawns a new one if none is available.
    pub fn acquire_worker(&self) -> Result<IpcWorker, String> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err("isolated process pool has been shut down".to_string());
        }
        {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(mut worker) = guard.pop() {
                // Check if worker child is still alive
                if let Ok(None) = worker.child.try_wait() {
                    return Ok(worker);
                }
                // Worker process is dead, drop it and keep checking
            }
        }

        // Spawn a new worker
        self.spawn_new_worker()
    }

    /// Acquires a worker that will hold its next task to a memory limit.
    pub fn acquire_worker_with_memory_limit(&self, bytes: u64) -> Result<IpcWorker, String> {
        let limit = crate::ipc::protocol::RequestMetadata::LimitMemory { bytes };
        let mut worker = self.acquire_worker()?;
        if send_registration_task(worker.stream()?, &limit, &[]).is_ok() {
            return Ok(worker);
        }
        // Earlier tasks left it with too much memory, or it has just died.
        worker.retire();
        let mut worker = self.spawn_new_worker()?;
        send_registration_task(worker.stream()?, &limit, &[])?;
        Ok(worker)
    }

    pub fn release_worker(&self, mut worker: IpcWorker) {
        if self.shutdown.load(Ordering::Acquire)
            || (get_max_tasks_per_worker() > 0 && worker.tasks_run >= get_max_tasks_per_worker())
        {
            worker.retire();
            return;
        }

        // Check if worker child is still alive
        if let Ok(None) = worker.child.try_wait() {
            worker.last_used = std::time::Instant::now();
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            guard.push(worker);
        } else {
            drop(worker);
        }
    }

    fn spawn_new_worker(&self) -> Result<IpcWorker, String> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err("isolated process pool has been shut down".to_string());
        }
        let (python_path, sys_path_items) =
            pyo3::Python::attach(|py| -> Result<(String, Vec<String>), String> {
                let sys = py
                    .import("sys")
                    .map_err(|e| format!("Failed to import sys: {e}"))?;
                let exe = sys
                    .getattr("executable")
                    .map_err(|e| format!("Failed to get sys.executable: {e}"))?;
                let exe_str: String = exe
                    .extract()
                    .map_err(|e| format!("Failed to extract sys.executable: {e}"))?;
                let path_list = sys
                    .getattr("path")
                    .map_err(|e| format!("Failed to get sys.path: {e}"))?;
                let paths: Vec<String> = path_list.extract().unwrap_or_default();
                Ok((exe_str, paths))
            })?;

        let (socket_path, mut socket_dir) = create_socket_path()?;

        let listener = LocalSocketListener::bind(socket_path.as_str())
            .map_err(|e| format!("Failed to bind local socket {socket_path}: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to set non-blocking on listener: {e}"))?;

        let mut cmd = Command::new(&python_path);
        cmd.env("PYROXIDE_PARENT_PID", std::process::id().to_string());

        if let Ok(joined_path) = std::env::join_paths(&sys_path_items) {
            cmd.env("PYTHONPATH", joined_path);
        }

        cmd.args(["-m", "pyroxide.worker", "--socket", &socket_path]);
        // Its own group lets `terminate` reach the programs that tasks start.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn pyroxide worker child process: {e}"))?;

        let mut stream = None;
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(get_startup_timeout_secs());

        while start.elapsed() < timeout {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "Worker child process exited on startup with status: {status}"
                ));
            }

            match listener.accept() {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(ref e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.raw_os_error() == Some(536) =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("Failed to accept local socket connection: {e}"));
                }
            }
        }

        let stream = match stream {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Timeout waiting for worker process to connect".to_string());
            }
        };

        if let Err(error) = stream.set_nonblocking(false) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("Failed to set stream back to blocking: {error}"));
        }

        // Plugins are registered on first use, so one broken library cannot stop
        // workers from running unrelated tasks.
        Ok(IpcWorker {
            child,
            stream: Some(stream),
            socket_path,
            socket_dir: socket_dir.take(),
            tasks_run: 0,
            registered_wasms: std::collections::HashMap::new(),
            registered_dylibs: std::collections::HashMap::new(),
            last_used: std::time::Instant::now(),
        })
    }
}

pub(crate) fn shutdown_process_pool() {
    if let Some(pool) = PROCESS_POOL.get() {
        pool.shutdown.store(true, Ordering::Release);
        let mut workers = {
            let mut workers = pool
                .workers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            std::mem::take(&mut *workers)
        };
        // Ask every worker first so that they exit in parallel.
        workers.iter_mut().for_each(IpcWorker::request_exit);
        workers.into_iter().for_each(IpcWorker::retire);
    }
}

pub(crate) fn send_registration_task(
    stream: &mut LocalSocketStream,
    meta: &crate::ipc::protocol::RequestMetadata,
    payload: &[u8],
) -> Result<(), String> {
    crate::ipc::frame::write_request(
        stream,
        meta,
        crate::ipc::protocol::FrameFlags::inline(),
        payload,
    )?;
    let (header, data) = crate::ipc::frame::read_response(stream)?;
    if header.flags.uses_shared_memory() {
        return Err("Registration response cannot use shared memory".to_string());
    }
    if !header.success {
        return Err(String::from_utf8(data).unwrap_or_else(|_| "Unknown error".to_string()));
    }

    Ok(())
}

fn get_max_tasks_per_worker() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("PYROXIDE_MAX_TASKS_PER_WORKER")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(100)
    })
}

fn get_startup_timeout_secs() -> u64 {
    static VALUE: OnceLock<u64> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("PYROXIDE_WORKER_STARTUP_TIMEOUT_SEC")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5)
    })
}

fn get_idle_timeout_secs() -> u64 {
    static VALUE: OnceLock<u64> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("PYROXIDE_IDLE_TIMEOUT_SEC")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(60)
    })
}

fn get_min_workers() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("PYROXIDE_MIN_WORKERS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    })
}

fn spawn_idle_reaper(pool: Arc<IsolatedProcessPool>) {
    std::thread::spawn(move || {
        loop {
            // Wake up every 2 seconds to check
            std::thread::sleep(Duration::from_secs(2));
            if pool.shutdown.load(Ordering::Acquire) {
                break;
            }

            let idle_timeout = Duration::from_secs(get_idle_timeout_secs());
            let min_workers = get_min_workers();

            let mut victims = Vec::new();

            if let Ok(mut workers_guard) = pool.workers.lock() {
                let now = std::time::Instant::now();
                let mut i = 0;
                while i < workers_guard.len() {
                    if workers_guard.len() > min_workers
                        && now.duration_since(workers_guard[i].last_used) > idle_timeout
                    {
                        let dead_worker = workers_guard.swap_remove(i);
                        victims.push(dead_worker);
                    } else {
                        i += 1;
                    }
                }
            } // Lock is dropped here

            victims.into_iter().for_each(IpcWorker::retire);
        }
    });
}
