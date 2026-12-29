# Migrating from 0.10 to 1.0

`1.0.0rc1` is the compatibility preview for 1.0. Test it before upgrading a
production service.

## Runtime requirements

- Minimum Python is now 3.10.
- Source builds require Rust 1.86 or newer.
- Wheels use the CPython 3.10 stable ABI where supported; free-threaded CPython
  uses dedicated wheels.

## Changes since 1.0.0rc1

- **Exceptions:** `result()` raises the exception that the task raised, not a
  `RuntimeError` with its text. Replace `except RuntimeError` with the types your
  tasks raise. The text "Original Background Traceback" is gone; see
  [Exceptions and tracebacks](tracebacks.md).
- **Cancellation:** cancelled tasks raise `TaskCancelledError`. It derives from
  `RuntimeError`, so existing handlers still work.
- **Arguments:** tasks accept normal positional and keyword arguments. A single
  argument works as before, including a tuple.
- **Awaiting:** `await handle` works. `result_async()` remains for timeouts.
- **Nested tasks:** a `@task` called inside an isolated worker returns a handle, not
  the plain value. Add `.result()` to such calls.
- **Failures nobody reads** are logged to the `pyroxide` logger when their handle is
  dropped. Call `handle.close()` where a failure does not matter.
- **Context variables:** in-process tasks see those of their caller, including
  `scoped()` settings.
- **`async def` tasks** return their result. Before, `result()` returned a coroutine
  that never ran.
- **Isolated workers on Unix** run in their own process groups. Ctrl-C no longer
  reaches them directly, and cancelling a task also ends the programs it started.
- **`load_dylib()`** raises `ValueError` for a library that cannot be loaded, instead
  of returning a proxy that fails on its first call.
- **WASM limits** now cover all memories of a guest together, and its tables. Raise
  the limit if a guest with several memories stops loading.
- **Compiled libraries** have new names in the cache. You can delete the old files.

## Behavior changes

### Cancellation

`cancel()` no longer reports success for running in-process work it cannot stop.
Pending work remains cancellable. Running isolated work is cancelled by
terminating its worker. Audit code that assumed `True` meant a Python thread,
native call, or WASM call had been interrupted.

### Bounded admission

Queue capacity applies atomically before task records are created. Batch
submission is all-or-nothing. Handle `BufferError` and choose an explicit
`PYROXIDE_QUEUE_TIMEOUT_MS` for overload behavior.

### Lifecycle and fork

Call `pyroxide.shutdown()` during teardown. The engine rejects new work after
shutdown and cannot restart in that process. Initialize after `fork()`; inherited
engines raise `ForkSafetyError`.

### Isolated workers

Isolated concurrency is bounded by `PYROXIDE_MAX_PROCESSES`, defaulting to at most
eight. Workers are created lazily. `PYROXIDE_MIN_WORKERS` retains already-created
idle workers; it does not prewarm them.

### Validation and limits

Invalid engine environment values now fail at import. IPC frames and WASM guest
input/output ranges are checked before allocation or memory access. If an existing
deployment relied on larger frames, set an intentional limit and validate memory
capacity first.

## Packaging

The license expression is now `MIT OR Apache-2.0`. The Coffeeware option was
removed. The package ships a `py.typed` marker.

## Recommended rollout

1. Run the test suite on `1.0.0rc1` under your oldest and newest Python versions.
2. Load-test bounded admission and record rejection behavior.
3. Exercise cancellation, worker crashes, fork behavior, and graceful shutdown.
4. Canary one service instance and monitor queue, failure, memory, and latency
   metrics.
5. Report RC compatibility problems before adopting final 1.0.
