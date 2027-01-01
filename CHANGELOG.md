# Changelog

This project follows semantic versioning. Release-candidate behavior may still
change before final 1.0 when required to correct a safety or compatibility issue.

## [Unreleased]

### Added

- Tasks accept normal positional and keyword arguments.
- `await handle` returns the result of a task.
- `@task(timeout=...)` and `@task(memory_limit_bytes=...)` stop isolated tasks that
  take too long or use too much memory. `@dylib_task` and `load_dylib()` accept both.
- `@task(max_concurrency=...)` limits how many tasks of a function run at once.
- `@task(retries=..., retry_delay=..., retry_on=...)` runs failed tasks again.
- `report_progress()` in a task, and `TaskHandle.progress` to read it.
- `cancel_requested()` lets a running in-process task notice `cancel()`.
- `as_completed()` yields handles in the order in which their tasks finish.
- `.map()` runs tasks over input that is larger than the queue.
- `.submit_async()` waits for queue space without blocking the event loop.
- `async def` functions work as tasks. Before, `result()` returned a coroutine.
- Isolated tasks can be defined in the script that runs them.
- `TaskTimeoutError`, `TaskMemoryError`, and `WorkerCrashedError`.
- `TaskCancelledError`, a subclass of `RuntimeError`.
- `.batch()` on functions decorated with `@wasm_task`.
- `compile_rust(dependencies=...)` accepts tables such as
  `{"serde": {"version": "1", "features": ["derive"]}}`.

### Changed

- **Breaking:** `result()` raises the exception that the task raised instead of a
  `RuntimeError` with its text. Isolated tasks attach the worker traceback as
  `__cause__`.
- **Breaking:** a `@task` called inside an isolated worker returns a finished handle
  instead of the plain value.
- In-process tasks run in a copy of their caller's `contextvars` context.
- A failure that nobody read is logged to the `pyroxide` logger when its handle is
  dropped.
- Terminating an isolated worker also terminates the programs its task started.
  Workers on Unix run in their own process groups, so Ctrl-C does not reach them.
- A batch larger than the queue is rejected at once, with a hint to use `.map()`.
- **Breaking:** `load_dylib()` raises `ValueError` when a library cannot be loaded.
- Isolated workers exit normally when they are recycled, idle, or shut down, so
  `atexit` handlers run.
- `compile_c()` builds with `-O2`.
- Compiled libraries are cached under a name that includes a hash of their source.

### Fixed

- A task whose handle was dropped at the moment it finished could stay in memory.
- Large byte payloads for isolated WASM and native tasks gained trailing zero bytes
  on macOS. Windows always fell back to the slower pipe for most large payloads.
- Applications that compiled different libraries under one name could run each
  other's code in isolated tasks.
- `compile_rust(dependencies=...)` always failed with a duplicate Cargo table.
- `compile_rust_wasm()` and `compile_zig_wasm()` could build guests that need WASI,
  which Pyroxide does not provide.
- One missing or broken native library stopped every new isolated worker.
- Ctrl-C was ignored while waiting for a result or for shutdown.
- Cancelling an asyncio task inside `async with group(...)` could raise `TypeError`
  or leave the group's tasks running.
- Python programs started by an isolated worker ran their tasks inline.
- Output printed by isolated tasks was lost when a worker was recycled.
- Cancelled pending tasks kept their queue slots.
- Handles of typed native calls were freed only by the cycle collector.
- `scoped()` kept earlier overrides when a later value was invalid.
- A crash during compilation could block later compilations until the lock was
  deleted by hand.
- Cancelling a running isolated task on Windows did not stop its worker.
- `@dylib_task` functions keep their name and docstring.

### Security

- The WASM memory limit covers all memories of a guest together, and its tables.
- Wasmtime 36.0.25 or newer is required, which resolves 21 published advisories.

## [1.0.0rc1] - 2026-07-30

### Added

- Public, idempotent `shutdown()` with drain and pending-cancellation options.
- Fork-use detection with `ForkSafetyError`.
- Queue capacity, queued/running/rejected metrics, and isolated-process limits.
- Python 3.14 free-threaded test and wheel coverage.
- Typed-package marker and Python 3.10 stable-ABI wheels.
- Release tag/version validation and native wheel smoke tests before publishing.

### Changed

- Minimum supported Python is 3.10; minimum Rust for source builds is 1.86.
- Wasmtime was upgraded to a patched release and built without unused WASI,
  component-model, profiling, pooling, or Winch features.
- Batch admission is all-or-nothing and does not leave rejected task records.
- Running in-process cancellation now returns `False` and preserves the real
  result. Running isolated cancellation waits for worker termination.
- Isolated execution uses a bounded coordinator pool.
- Runtime configuration rejects invalid values at startup.
- Native compiler cache publication is atomic and compiler commands have timeouts.
- Fork detection covers broker and WebAssembly initialization.
- `shutdown(wait=True)` rejects calls from a Pyroxide worker to prevent self-join;
  worker tasks may initiate shutdown with `wait=False`.
- License options are now MIT or Apache-2.0.

### Security

- Validated WASM input/output lengths, signed offsets, range overflow, and guest
  memory bounds before host allocation or access.
- Bounded IPC metadata and frame allocations.
- Restricted Unix IPC directories to the current user and improved worker cleanup.
- Added an option to disable runtime source compilation in production.

[Unreleased]: https://github.com/emivvvvv/pyroxide/compare/v1.0.0rc1...main
[1.0.0rc1]: https://github.com/emivvvvv/pyroxide/compare/v0.10.0...v1.0.0rc1
