# Concurrency and asyncio

Await a handle when an asyncio application needs a Pyroxide result without
blocking its event loop. Calling `handle.result()` on the event-loop thread
blocks every other coroutine until the task finishes.

```python
import asyncio
from pyroxide import task

@task
def calculate(value: int) -> int:
    return sum(i * i for i in range(value))

async def main() -> None:
    print(await calculate(1_000_000))
    print(await calculate(2_000_000).result_async(timeout_sec=5))

asyncio.run(main())
```

`await handle` is the same as `await handle.result_async()`. Use the longer form to
set a timeout or to keep the result with `consume=False`. Both have the same result
and exception behavior as `result()`.
Timeout only stops waiting; it does not cancel the task.

The same pattern works in an asynchronous web handler without coupling the task
to a web framework:

```python
async def calculate_route(value: int) -> dict[str, int]:
    result = await calculate(value).result_async(timeout_sec=5)
    return {"result": result}
```

## Submit without blocking the loop

Calling a task returns at once while the queue has room. When it is full, the call
waits up to `PYROXIDE_QUEUE_TIMEOUT_MS` and blocks the event loop meanwhile. Under
load, submit with `submit_async()`:

```python
async def main() -> None:
    handles = [await calculate.submit_async(value) for value in range(50_000)]
```

It waits for space for as long as needed and lets other coroutines run. It checks
for room every few milliseconds, and ignores the queue timeout. Use
`asyncio.wait_for()` to set a limit; if that limit passes, nothing was submitted.
Functions made by `@wasm_task` and `@dylib_task`, and proxy methods, have it too.

## Handle results as they finish

Handles are awaitable, so the asyncio tools work with them:

```python
async def main() -> None:
    handles = [calculate(value) for value in (3_000_000, 1_000, 2_000_000)]
    for finished in asyncio.as_completed(handles):
        print(await finished)
```

Without an event loop, use [`pyroxide.as_completed()`](batch_submission.md#results-as-they-finish).

## Async functions as tasks

`@task` accepts an `async def` function. It runs in an event loop of its own on a
worker, and the handle returns its result:

```python
@task
async def fetch(url: str) -> bytes:
    async with client() as session:
        return await session.get(url)
```

This is useful for calling async libraries from synchronous code. Each running task
occupies one worker, so it does not scale like coroutines on a shared loop. Inside
an asyncio application, await such functions directly.

## Context variables

An in-process task runs in a copy of the caller's `contextvars` context. Request
IDs, trace spans, and `pyroxide.scoped()` settings are therefore visible inside it.
Changes that the task makes stay in the task.

Contexts cannot cross a process boundary. Pass what an isolated task needs as an
argument.

## Completion notification

On Unix, Rust writes to a non-blocking completion pipe. A dedicated Python reader
thread scans registered futures and schedules completion on each owning event loop
with `call_soon_threadsafe`. It does not poll task status on a timer.

On Windows, Pyroxide waits on its native condition variable through asyncio's
default executor.

Applications may await different handles from different event loops. A task may
have only one active asynchronous waiter; a second concurrent call raises
`RuntimeError`. A consuming result releases the task record.

See [Getting started](getting_started.md) for handle lifetime and
[Task cancellation](cancellation.md) for the difference between a wait timeout
and stopping work.
