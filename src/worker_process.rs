use crate::ipc::ShmemGuard;
use crate::ipc::frame::{read_request, write_response};
use crate::ipc::protocol::{FrameFlags, RequestMetadata};
use crate::ipc::shmem::{decode_reference, encode_reference, response_name};
use interprocess::local_socket::LocalSocketStream;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyModule};
use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
fn cleanup_socket_path(socket_path: &str) {
    let path = std::path::Path::new(socket_path);
    let _ = std::fs::remove_file(path);
    if path.file_name() == Some(std::ffi::OsStr::new("worker.sock")) {
        if let Some(parent) = path.parent() {
            let is_private_directory = parent
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.starts_with("pyroxide-ipc-"));
            if is_private_directory {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
}

#[cfg(target_os = "windows")]
const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
#[cfg(target_os = "windows")]
const WAIT_OBJECT_0: u32 = 0x0000_0000;
#[cfg(target_os = "windows")]
const WAIT_FAILED: u32 = u32::MAX;
#[cfg(target_os = "windows")]
const INFINITE: u32 = u32::MAX;

#[cfg(target_os = "windows")]
// SAFETY: these declarations match the documented Win32 process API
// signatures and are called with handles and pointers checked below.
unsafe extern "system" {
    fn OpenProcess(
        dwDesiredAccess: u32,
        bInheritHandle: i32,
        dwProcessId: u32,
    ) -> *mut std::ffi::c_void;
    fn CloseHandle(hObject: *mut std::ffi::c_void) -> i32;
    fn GetLastError() -> u32;
    fn WaitForSingleObject(hHandle: *mut std::ffi::c_void, dwMilliseconds: u32) -> u32;
}

/// The connection to the broker while a task runs. Only then may code other than
/// the worker loop write to it. The loop takes it back for the response.
static TASK_CONNECTION: Mutex<Option<LocalSocketStream>> = Mutex::new(None);

fn task_connection() -> std::sync::MutexGuard<'static, Option<LocalSocketStream>> {
    TASK_CONNECTION
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Whether this process is an isolated worker that is running a task.
pub(crate) fn is_running_task() -> bool {
    task_connection().is_some()
}

/// Sends a pickled progress value. Does nothing if the task has just ended.
pub(crate) fn send_progress(pickled: &[u8]) -> Result<(), String> {
    match task_connection().as_mut() {
        Some(stream) => write_response(stream, true, FrameFlags::progress(), pickled),
        None => Ok(()),
    }
}

/// Runs `work` while a second thread checks the memory of this process. Over
/// the limit, that thread tells the broker, which then kills this worker.
fn with_memory_limit<T>(limit: Option<u64>, work: impl FnOnce() -> T) -> T {
    const MEMORY_POLL: std::time::Duration = std::time::Duration::from_millis(10);

    let Some(limit) = limit else {
        return work();
    };
    let finished = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                if crate::memory::private_bytes().is_some_and(|used| used > limit) {
                    if let Some(mut stream) = task_connection().take() {
                        let _ =
                            write_response(&mut stream, false, FrameFlags::memory_exceeded(), &[]);
                        // Closing a pipe can discard what the broker has not
                        // read yet, so keep it open until the process is gone.
                        std::mem::forget(stream);
                    }
                    return;
                }
                std::thread::park_timeout(MEMORY_POLL);
            }
        });
        let outcome = work();
        finished.store(true, Ordering::Release);
        watcher.thread().unpark();
        outcome
    })
}

/// Start the high-performance worker IPC loop.
/// This connects to the master socket/pipe and executes incoming tasks.
pub fn start_worker_loop(socket_path: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `getppid` has no pointer arguments or caller preconditions.
        let ppid = unsafe { libc::getppid() };
        let socket_path = socket_path.to_string();
        // SAFETY: the kqueue descriptor and event buffers are initialized in
        // this closure and remain valid for each corresponding system call.
        std::thread::spawn(move || unsafe {
            let kq = libc::kqueue();
            if kq == -1 {
                std::process::exit(1);
            }
            let ke = libc::kevent {
                ident: ppid as usize,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_ENABLE,
                fflags: libc::NOTE_EXIT,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            libc::kevent(kq, &ke, 1, std::ptr::null_mut(), 0, std::ptr::null());
            let mut ke_out: libc::kevent = std::mem::zeroed();
            let res = libc::kevent(kq, std::ptr::null(), 0, &mut ke_out, 1, std::ptr::null());
            if res > 0 {
                cleanup_socket_path(&socket_path);
                std::process::exit(1);
            }
        });
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // SAFETY: `getppid` has no pointer arguments or caller preconditions.
        let ppid = unsafe { libc::getppid() };
        let socket_path = socket_path.to_string();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                // SAFETY: `getppid` has no pointer arguments or caller
                // preconditions.
                if unsafe { libc::getppid() } != ppid {
                    cleanup_socket_path(&socket_path);
                    std::process::exit(1);
                }
            }
        });
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(parent_pid_str) = std::env::var("PYROXIDE_PARENT_PID") {
            if let Ok(parent_pid) = parent_pid_str.parse::<u32>() {
                std::thread::spawn(move || {
                    // Fail open: a broken monitor must never kill a healthy worker.
                    // The IPC stream still provides normal cleanup when the broker
                    // closes its end of the named pipe.
                    unsafe {
                        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid);
                        if handle.is_null() {
                            return;
                        }

                        let wait_result = WaitForSingleObject(handle, INFINITE);
                        let wait_error = if wait_result == WAIT_FAILED {
                            Some(GetLastError())
                        } else {
                            None
                        };
                        CloseHandle(handle);

                        if wait_result == WAIT_OBJECT_0 {
                            std::process::exit(1);
                        }

                        if let Some(error) = wait_error {
                            eprintln!(
                                "Pyroxide parent monitor wait failed for PID {parent_pid}: WinError {error}"
                            );
                        }
                    }
                });
            }
        }
    }

    let start = std::time::Instant::now();
    let stream_res = loop {
        match LocalSocketStream::connect(socket_path) {
            Ok(s) => break Ok(s),
            Err(e) => {
                if start.elapsed() > std::time::Duration::from_secs(5) {
                    break Err(format!(
                        "Failed to connect to local socket {socket_path}: {e}"
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    };
    let mut stream = stream_res?;

    // Keep track of the last response SHM so it stays alive until the broker reads it,
    // and is dropped when we start processing the next task or exit.
    let mut _last_response_shm: Option<ShmemGuard> = None;
    let mut memory_limit = None;
    let mut tasks_run = 0u64;

    loop {
        // Drop the previous response SHM now that the master has definitely finished reading it and started a new task
        _last_response_shm = None;

        let Some((meta, flags, payload_bytes)) = read_request(&mut stream)? else {
            // Stream closed between tasks, so the worker terminates gracefully.
            break;
        };

        if let RequestMetadata::LimitMemory { bytes } = meta {
            let refusal = match crate::memory::private_bytes() {
                None => Some("Memory limits are not supported on this platform"),
                // Earlier tasks left too much behind to judge the next one
                // fairly. The broker replaces this worker.
                Some(used) if tasks_run > 0 && used > bytes / 2 => {
                    Some("The worker already uses too much memory")
                }
                Some(_) => None,
            };
            memory_limit = Some(bytes);
            write_response(
                &mut stream,
                refusal.is_none(),
                FrameFlags::inline(),
                refusal.unwrap_or_default().as_bytes(),
            )?;
            continue;
        }

        let request_shm = if flags.uses_shared_memory() {
            let opened = decode_reference(&payload_bytes)
                .and_then(|(len, name)| ShmemGuard::open(name).map(|guard| (len, guard)))
                .and_then(|(len, guard)| guard.data(len).map(|_| ()).map(|()| (len, guard)));
            match opened {
                Ok(opened) => Some(opened),
                Err(error) => {
                    write_response(
                        &mut stream,
                        false,
                        FrameFlags::inline(),
                        format!("Failed to read request shared memory: {error}").as_bytes(),
                    )?;
                    continue;
                }
            }
        } else {
            None
        };
        let actual_payload_slice: &[u8] = match request_shm.as_ref() {
            Some((len, guard)) => guard.data(*len)?,
            None => &payload_bytes,
        };

        // Process Task
        *task_connection() = Some(stream);
        let (mut success, mut response_flags, mut response_bytes) =
            with_memory_limit(memory_limit.take(), || {
                execute_worker_task(&meta, actual_payload_slice)
            });
        tasks_run += 1;
        let Some(connection) = task_connection().take() else {
            // The task went over its memory limit just before it ended.
            break;
        };
        stream = connection;

        if let Err(error) = crate::config::checked_ipc_len(
            response_bytes.len() as u64,
            crate::config::get_max_ipc_frame_bytes(),
            "response",
        ) {
            success = false;
            response_flags = FrameFlags::inline();
            response_bytes = error.into_bytes();
        }

        let use_shm = success && response_bytes.len() >= crate::config::get_shm_threshold();
        let mut actual_response = response_bytes.clone();
        let mut shm_to_keep: Option<ShmemGuard> = None;

        if use_shm {
            let shm_name = response_name();
            match ShmemGuard::create(response_bytes.len(), &shm_name) {
                Ok(shmem) if shmem.copy_from_slice(&response_bytes).is_ok() => {
                    response_flags = FrameFlags::shared_memory();
                    actual_response = encode_reference(response_bytes.len(), &shm_name);
                    shm_to_keep = Some(shmem);
                }
                Ok(_) | Err(_) => {}
            }
        }

        write_response(&mut stream, success, response_flags, &actual_response)?;

        if shm_to_keep.is_some() {
            // Wait for master's acknowledgment before we continue (so master has read the SHM safely)
            let mut ack = [0u8; 1];
            let _ = stream.read_exact(&mut ack);
            _last_response_shm = shm_to_keep;
        }
    }

    Ok(())
}

fn execute_worker_task(meta: &RequestMetadata, payload: &[u8]) -> (bool, FrameFlags, Vec<u8>) {
    if matches!(meta, RequestMetadata::Python) {
        let result = Python::attach(|py| -> PyResult<(bool, Vec<u8>)> {
            PyModule::import(py, "pyroxide._isolated_runtime")?
                .call_method1("run_task", (PyBytes::new(py, payload),))?
                .extract()
        });
        return match result {
            Ok((true, bytes)) => (true, FrameFlags::inline(), bytes),
            Ok((false, bytes)) => (false, FrameFlags::pickled_exception(), bytes),
            Err(error) => (false, FrameFlags::inline(), error.to_string().into_bytes()),
        };
    }
    let (success, bytes) = execute_plugin_request(meta, payload);
    (success, FrameFlags::inline(), bytes)
}

fn execute_plugin_request(meta: &RequestMetadata, payload: &[u8]) -> (bool, Vec<u8>) {
    match meta {
        RequestMetadata::Python | RequestMetadata::LimitMemory { .. } => {
            (false, b"Not a plugin request".to_vec())
        }
        RequestMetadata::Wasm {
            module,
            function,
            memory_limit,
            timeout_ms,
        } => {
            match crate::backends::wasm::execute_wasm_guest(
                module,
                function,
                payload,
                *memory_limit,
                *timeout_ms,
                None,
            ) {
                Ok(bytes) => (true, bytes),
                Err(err) => (false, err.into_bytes()),
            }
        }
        RequestMetadata::Dylib {
            plugin,
            symbol,
            signature,
        } => {
            let processed = if let Some((args, ret)) = signature {
                crate::backends::dylib::execute_dylib_ffi(
                    plugin,
                    symbol,
                    args,
                    ret.as_str(),
                    payload,
                )
            } else {
                crate::backends::dylib::execute_dylib(plugin, symbol, payload)
            };

            match processed {
                Ok(bytes) => (true, bytes),
                Err(err) => (false, err.into_bytes()),
            }
        }
        RequestMetadata::RegisterWasm { module } => {
            match crate::backends::wasm::register_wasm_module_internal(
                module.clone(),
                payload.to_vec(),
            ) {
                Ok(_) => (true, Vec::new()),
                Err(e) => (false, e.into_bytes()),
            }
        }
        RequestMetadata::RegisterDylib {
            plugin,
            library_path,
            free_fn_name,
        } => {
            match crate::backends::dylib::register_dylib_internal(
                plugin.clone(),
                library_path.clone(),
                free_fn_name.clone(),
            ) {
                Ok(_) => (true, Vec::new()),
                Err(e) => (false, e.into_bytes()),
            }
        }
        RequestMetadata::UnregisterDylib { plugin } => {
            match crate::backends::dylib::unregister_dylib_internal(plugin) {
                Ok(_) => (true, Vec::new()),
                Err(e) => (false, e.into_bytes()),
            }
        }
    }
}
