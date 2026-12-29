# Limits, retries, and progress

Settings on the decorator apply to every task of that function. They need no
extra service and end with your process.

```python
from pyroxide import WorkerCrashedError, task

@task(
    isolated=True,
    timeout=30,
    memory_limit_bytes=512 * 1024 * 1024,
    max_concurrency=2,
    retries=3,
    retry_delay=0.5,
    retry_on=(ConnectionError, WorkerCrashedError),
)
def convert(path: str) -> str:
    ...
```

| Setting | Works for | Effect |
| --- | --- | --- |
| `timeout` | isolated | Stops an attempt that runs too long |
| `memory_limit_bytes` | isolated | Stops an attempt that uses too much memory |
| `max_concurrency` | all `@task` functions | Limits how many run at once |
| `retries`, `retry_delay`, `retry_on` | all `@task` functions | Runs a failed task again |

`@dylib_task` and `load_dylib()` accept `timeout` and `memory_limit_bytes` too.
WASM guests have [limits of their own](wasm_engine.md).

## Time limits

`timeout` is the number of seconds that one attempt may run. Time in the queue and
worker startup do not count. After the deadline, Pyroxide terminates the worker and
the task fails with `TaskTimeoutError`, a subclass of `TimeoutError`. Its place in
the pool is free again.

Programs that the task started, for example with `subprocess`, are terminated with
it. A program that detached itself into another session keeps running.

This differs from `result(timeout_sec=...)`, which only stops the wait:

| | `@task(timeout=...)` | `result(timeout_sec=...)` |
| --- | --- | --- |
| Limits | how long the task runs | how long you wait |
| Afterwards the task is | terminated | still running |
| Raises | `TaskTimeoutError` | `TimeoutError` |

An in-process task cannot have a timeout. Python offers no safe way to stop a
thread, so `task(timeout=...)` without `isolated=True` raises `ValueError`.

## Memory limits

`memory_limit_bytes` limits the private memory of the worker process, which includes
the interpreter and imported modules. Over the limit, the worker is terminated and
the task fails with `TaskMemoryError`, a subclass of `MemoryError`.

- Usage is sampled about every 10 milliseconds. A fast allocation can go over the
  limit for a moment, so leave headroom below what the machine can spare.
- Shared memory, file-backed pages, and programs that the task starts do not count.
- If earlier tasks left a worker with more than half of the limit in use, a new
  worker runs the task.
- Linux, macOS, and Windows are supported. Elsewhere the task fails.

## Concurrency limits

`max_concurrency` protects something that the tasks share, such as a database or a
rate-limited API. Tasks over the limit stay `Pending`. They keep their queue slots,
but they do not occupy a worker, so other functions keep running.

The limit belongs to one decorated function in one application process. A task
that waits for another task of the same function can deadlock when the limit is
reached, as it would in any bounded pool.

## Retries

`retries=3` runs a failed task up to three more times. `retry_on` names the
exceptions that are worth another attempt; the default is every `Exception`. The
handle sees only the final outcome.

The first retry waits `retry_delay` seconds, and the pause doubles each time. The
task keeps its worker during the pause, so prefer short delays. Cancelling the task
ends the pause.

A retried function may run its side effects more than once. For isolated tasks,
`retry_on` can include `WorkerCrashedError`, `TaskTimeoutError`, and
`TaskMemoryError`.

Retries live in memory. Use a durable queue if a job must survive a restart.

## Progress

A task can publish how far it is, and the handle shows the latest value:

```python
from pyroxide import report_progress, task

@task(isolated=True)
def import_rows(rows: list) -> int:
    for number, row in enumerate(rows, start=1):
        store(row)
        report_progress({"done": number, "total": len(rows)})
    return len(rows)

handle = import_rows(rows)
print(handle.progress)  # None, or {"done": 40, "total": 200}
```

Any object works. An isolated task pickles the value and sends it to the
application, so report every so often rather than for every byte. Outside a task,
`report_progress()` does nothing. `progress` is `None` once `result()` has released
the task.

## Tasks nobody waits for

If you drop a handle without reading its result and the task fails, Pyroxide logs
the exception with its traceback to the `pyroxide` logger at `ERROR` level. Python
prints it to stderr if logging is not configured. Call `handle.close()` to state
that a failure does not matter.
