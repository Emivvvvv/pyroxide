# Batch submission and groups

Use `.batch(payloads)` to submit related inputs with one all-or-nothing
admission decision. Functions created by `@task`, `@wasm_task`, and `@dylib_task`
expose the helper directly, and so do proxy methods. Each payload becomes one call
with a single argument.

```python
from pyroxide import task

@task
def square(value: int) -> int:
    return value * value

handles = square.batch([1, 2, 3, 4])
results = [handle.result() for handle in handles]
```

Batch admission reserves capacity for the entire input before creating task
records. If the queue cannot accept the whole batch before the queue timeout,
`.batch()` raises `BufferError` and accepts none of it. An empty input returns an
empty list.

Batching is an API and admission convenience. It does not promise one internal
lock acquisition or a fixed speedup; measure it for your workload.

A proxy method works the same way:

```python
from pyroxide import load_wasm

codec = load_wasm("codec")
handles = codec.run.batch([b"one", b"two"])
```

For Python tasks with several arguments, call the task once per item:

```python
handles = [resize(image, width=200) for image in images]
```

## Task groups

`group()` manages existing handles and preserves their order.

```python
from pyroxide import group

tasks = group(square.batch([1, 2, 3, 4]))
print(tasks.status)
print(tasks.result(consume=False))
print(tasks.status)  # Completed

for handle in tasks.handles:
    handle.close()
```

- `status` reports `Failed` if any task failed, then `Cancelled`, then
  `Completed`; otherwise it reports `Running`.
- `wait()` waits sequentially for every handle.
- `result()` returns results in order.
- `cancel()` returns `True` only if every handle accepted cancellation.

The async context manager waits for all handles. If a task or the body fails, it
cancels the other tasks and raises the original exceptions in an `ExceptionGroup`.
If the surrounding asyncio task is cancelled, the group cancels its tasks and lets
the cancellation continue; it does not wait for in-process work that is already
running. On Python
3.10, Pyroxide exposes a compatible fallback exception container with an
`exceptions` attribute; Python 3.11+ uses built-in `ExceptionGroup`.

Use individual handles when each item needs different admission or cancellation
logic. See [Production operations](operations.md#backpressure) before choosing a
batch size for a bounded queue.
