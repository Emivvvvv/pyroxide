# Task cancellation

Call `cancel()` when work is no longer useful, but design for the possibility
that it has already started. Whether Pyroxide can stop it depends on its state
and execution boundary.

| Task state and mode | `cancel()` | Outcome |
| --- | --- | --- |
| Pending, any mode | `True` | Work is skipped and its queue slot is freed; status becomes `Cancelled` |
| Running, isolated | `True` after termination | Worker process is terminated; status becomes `Cancelled` |
| Running, in-process Python | `False` | Callable continues, but it can [notice the request](#cooperative-cancellation) |
| Running, in-process WASM or native | `False` | Guest or native call continues |
| Terminal | `False` | Status and result remain unchanged |

```python
handle = task_function(payload)
if handle.cancel():
    print("Cancellation took effect")
else:
    print("The task may already be running or finished")
```

Calling `result()` on a cancelled task raises `TaskCancelledError`, a subclass of
`RuntimeError`.

Python threads, foreign native calls, and a running WASM invocation cannot be
interrupted safely at an arbitrary instruction. Let the callable cooperate, or use
`isolated=True` when process termination is acceptable. Terminating a worker also
terminates the programs that the task started.

## Cooperative cancellation

`cancel()` cannot stop a running in-process task, but the task can ask whether
somebody tried:

```python
from pyroxide import TaskCancelledError, cancel_requested, task

@task
def index(documents: list) -> int:
    for count, document in enumerate(documents):
        if cancel_requested():
            raise TaskCancelledError(f"stopped after {count} documents")
        add_to_index(document)
    return len(documents)
```

`cancel()` still returns `False`, because the task decides. If it raises
`TaskCancelledError` after a request, its status becomes `Cancelled`. It can also
return early with a partial result, and then it is `Completed`.

`cancel_requested()` answers for the task on the current thread, so call it there
and not in threads that the task starts. It is always `False` in isolated tasks,
which are terminated instead.

## Time limits

WASM execution timeouts are separate from user cancellation. They trap a guest
after its epoch deadline; see [WebAssembly](wasm_engine.md).

A timeout passed to `result()` or `result_async()` also stops only the wait; it
does not cancel the task. To stop the task itself, set a
[`timeout` on the decorator](task_controls.md#time-limits). See [Getting started](getting_started.md) for handle
lifetime after a timeout.
