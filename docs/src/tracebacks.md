# Exceptions and tracebacks

When a Python task fails, `result()` raises the exception that the function
raised. Catch it by its own type:

```python
from pyroxide import task

@task
def load(key: str) -> str:
    return {"a": "first"}[key]

try:
    load("missing").result()
except KeyError as error:
    print("No such key:", error)
```

`await handle` and `result_async()` behave the same way. The handle keeps the
failure, so calling `result()` again raises it again.

## Where the traceback is

- **In-process tasks** raise the same exception object. Its traceback includes the
  background frames.
- **Isolated tasks** raise a copy rebuilt from the worker. Traceback objects cannot
  cross a process boundary, so `error.__cause__` holds the worker's formatted
  traceback, and Python prints it with the exception.

Two kinds of exception become a `RuntimeError` that keeps the original text:

- an exception from an isolated task that cannot be pickled and loaded again, for
  example because its `__init__` needs arguments that it did not pass to
  `Exception.__init__`; and
- `SystemExit`, `KeyboardInterrupt`, and other exceptions that do not derive from
  `Exception`, so that a background task cannot end the program that waits for it.

## Failures outside your function

| Situation | Exception |
| --- | --- |
| The task was cancelled | `TaskCancelledError`, a subclass of `RuntimeError` |
| The wait timed out | `TimeoutError` |
| The task ran past its own `timeout` | `TaskTimeoutError`, a subclass of `TimeoutError` |
| The task went over `memory_limit_bytes` | `TaskMemoryError`, a subclass of `MemoryError` |
| The isolated worker crashed | `WorkerCrashedError`, a subclass of `RuntimeError` |
| WASM trap, native call error, or IPC failure | `RuntimeError` |
| Arguments of an isolated task cannot be pickled | The error raised by `pickle` |

A failure that nobody reads is not silent. If a handle is dropped first, the
exception goes to the `pyroxide` logger. See
[Tasks nobody waits for](task_controls.md#tasks-nobody-waits-for).

A native crash in the main process cannot be converted into a Python exception;
use process isolation for crash containment.

Use [isolated workers](isolated_workers.md) when a native crash must not take
down the main application, and inspect [Production operations](operations.md)
for failure and shutdown planning.
