use pyo3::exceptions::{PyException, PyRuntimeError};
use pyo3::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex};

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

pub(crate) struct Task {
    pub(crate) status: AtomicU8,
    pub(crate) kind: TaskKind,
    pub(crate) payload: Py<PyAny>,
    pub(crate) result: Mutex<Option<TaskOutcome>>,
    pub(crate) completed_cvar: Condvar,
    pub(crate) completed_mutex: Mutex<bool>,
    pub(crate) cancelled: AtomicBool,
    pub(crate) autofree: AtomicBool,
    pub(crate) isolated: bool,
    holds_queue_slot: AtomicBool,
}

impl Task {
    pub(crate) fn new(kind: TaskKind, payload: Py<PyAny>, isolated: bool) -> Self {
        Self {
            status: AtomicU8::new(TaskStatus::Pending as u8),
            kind,
            payload,
            result: Mutex::new(None),
            completed_cvar: Condvar::new(),
            completed_mutex: Mutex::new(false),
            cancelled: AtomicBool::new(false),
            autofree: AtomicBool::new(false),
            isolated,
            holds_queue_slot: AtomicBool::new(true),
        }
    }

    /// Returns true exactly once: to whoever must release the admission slot.
    pub(crate) fn take_queue_slot(&self) -> bool {
        self.holds_queue_slot.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn python(callable: Py<PyAny>, payload: Py<PyAny>, isolated: bool) -> Self {
        Self::new(TaskKind::PythonCall { callable }, payload, isolated)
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
        )
    }

    pub(crate) fn dylib(
        plugin: String,
        symbol: String,
        payload: Py<PyAny>,
        ffi_sig: Option<(Vec<String>, String)>,
        isolated: bool,
    ) -> Self {
        Self::new(
            TaskKind::Dylib {
                plugin,
                symbol,
                ffi_sig,
            },
            payload,
            isolated,
        )
    }
}
