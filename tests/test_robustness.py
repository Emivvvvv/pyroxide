"""Regressions for cancellation, limits, cleanup, and native tooling."""

import asyncio
import gc
import os
import shutil
import signal
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path

import pytest
from pyroxide import (
    compile_c,
    compile_rust,
    compile_rust_wasm,
    compile_zig_wasm,
    config,
    dylib_task,
    group,
    load_dylib,
    load_wasm,
    register_wasm_wat,
    scoped,
    stats,
    task,
    wasm_task,
)
from pyroxide.plugins import CrossProcessLock

ROOT = Path(__file__).resolve().parents[1]
ADD = {"add": {"args": ["i32", "i32"], "ret": "i32"}}
GUEST = """
  (memory (export "memory") 1)
  (func (export "alloc") (param i32) (result i32) i32.const 0)
  (func (export "dealloc") (param i32 i32))
"""


def run_python(code: str, **overrides: str) -> subprocess.CompletedProcess:
    env = {**os.environ, **overrides}
    env.pop("PYTHONUNBUFFERED", None)
    env["PYTHONPATH"] = os.pathsep.join(
        [str(ROOT / "python"), str(ROOT), env.get("PYTHONPATH", "")]
    )
    return subprocess.run(
        [sys.executable, "-c", textwrap.dedent(code)],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )


@task
def sleep_for(seconds):
    time.sleep(seconds)
    return seconds


@task
def fail(message):
    raise ValueError(message)


def test_cancelled_pending_tasks_free_their_queue_slots():
    result = run_python(
        """
        import time
        from pyroxide import stats, task

        @task
        def run(seconds):
            time.sleep(seconds)
            return seconds

        blocker = run(1.0)
        while blocker.status == "Pending":
            time.sleep(0.001)
        first, second = run(0), run(0)
        assert first.cancel() and second.cancel()
        assert stats()["queued_tasks"] == 0
        replacements = [run(0), run(0)]
        try:
            run(0)
        except BufferError:
            pass
        else:
            raise AssertionError("capacity was not enforced")
        assert [handle.result() for handle in replacements] == [0, 0]
        assert stats()["queued_tasks"] == 0
        """,
        PYROXIDE_WORKERS="1",
        PYROXIDE_QUEUE_CAPACITY="2",
        PYROXIDE_QUEUE_TIMEOUT_MS="0",
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.skipif(os.name != "posix", reason="sends SIGINT to this process")
def test_keyboard_interrupt_stops_waiting():
    handle = sleep_for(3)
    started = time.monotonic()
    timer = threading.Timer(0.2, os.kill, (os.getpid(), signal.SIGINT))
    timer.start()
    with pytest.raises(KeyboardInterrupt):
        handle.result()
    assert time.monotonic() - started < 2


def test_scoped_applies_nothing_when_a_value_is_invalid():
    with pytest.raises(ValueError):
        with scoped(wasm_timeout_ms=5, queue_timeout_ms=-1):
            pass
    assert config._get_scoped_wasm_timeout_ms() is None


def test_group_body_cancellation_wins_over_a_failed_task():
    async def main():
        async def body():
            async with group([fail("x")]):
                await asyncio.sleep(10)

        running = asyncio.create_task(body())
        await asyncio.sleep(0.1)
        running.cancel()
        with pytest.raises(asyncio.CancelledError):
            await running

    asyncio.run(main())


def test_cancelling_group_exit_cancels_its_tasks():
    async def main():
        handles = [sleep_for(0.3) for _ in range((os.cpu_count() or 4) * 2 + 4)]

        async def body():
            async with group(handles):
                pass

        running = asyncio.create_task(body())
        await asyncio.sleep(0.05)
        running.cancel()
        with pytest.raises(asyncio.CancelledError):
            await running
        assert any(handle.status == "Cancelled" for handle in handles)
        assert asyncio.all_tasks() == {asyncio.current_task()}

    asyncio.run(main())


def test_wasm_table_growth_respects_the_memory_limit():
    # The guest traps if it is allowed to grow a table to 10 million references.
    register_wasm_wat(
        "limit_table",
        f"""(module {GUEST} (table $t 0 funcref) (func $f) (elem declare func $f)
        (func (export "run") (param i32 i32) (result i64)
          (if (i32.ne (table.grow $t (ref.func $f) (i32.const 10000000)) (i32.const -1))
            (then unreachable))
          i64.const 0))""",
    )
    with scoped(wasm_memory_limit_bytes=1 << 20):
        assert load_wasm("limit_table").run(b"x").result() == b""


def test_wasm_memories_share_one_limit():
    extra = "".join(f"(memory $m{index} 10)" for index in range(4))
    register_wasm_wat(
        "limit_memories",
        f'(module {GUEST} {extra} (func (export "run") (param i32 i32) (result i64) i64.const 0))',
    )
    run = load_wasm("limit_memories").run
    with scoped(wasm_memory_limit_bytes=1 << 20):
        with pytest.raises(RuntimeError, match="exceeds memory limits"):
            run(b"x").result()
    assert run(b"x").result() == b""


def test_wasm_and_native_decorators_batch_and_keep_metadata():
    register_wasm_wat(
        "decorated",
        f'(module {GUEST} (func (export "run") (param i32 i32) (result i64) i64.const 0))',
    )

    @wasm_task("decorated")
    def guest(payload):
        """Guest docstring."""

    @dylib_task("decorated")
    def native(payload):
        """Native docstring."""

    assert [handle.result() for handle in guest.batch([b"a", b"b"])] == [b"", b""]
    assert (native.__name__, native.__doc__) == ("native", "Native docstring.")


@pytest.mark.parametrize("extra", [0, 1, 7])
def test_large_isolated_bytes_keep_their_exact_length(extra):
    register_wasm_wat(
        "echo_exact",
        """(module (memory (export "memory") 40)
        (func (export "alloc") (param i32) (result i32) i32.const 1024)
        (func (export "dealloc") (param i32 i32))
        (func (export "run") (param i32 i32) (result i64)
          (i64.or (i64.shl (i64.extend_i32_u (local.get 0)) (i64.const 32))
                  (i64.extend_i32_u (local.get 1)))))""",
    )
    payload = b"x" * (1024 * 1024 + extra)
    assert load_wasm("echo_exact", isolated=True).run(payload).result() == payload


def test_broken_library_does_not_stop_unrelated_isolated_tasks(tmp_path):
    result = run_python(
        """
        import os
        import pyroxide
        from tests.isolated_helper import square_isolated

        path = pyroxide.compile_c("broken", "int add(int a, int b) { return a + b; }")
        try:
            os.unlink(path)
        except PermissionError:  # Windows keeps loaded libraries.
            pass
        assert square_isolated(3).result() == 9
        """,
        PYROXIDE_CACHE_DIR=str(tmp_path),
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize("recycle_after", ["2", "100"])
def test_isolated_output_survives_recycling_and_shutdown(recycle_after):
    result = run_python(
        """
        import pyroxide
        from tests.isolated_helper import print_line

        for value in range(5):
            print_line(value).result()
        pyroxide.shutdown()
        """,
        PYROXIDE_MAX_TASKS_PER_WORKER=recycle_after,
        PYROXIDE_MAX_PROCESSES="1",
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.split() == [f"line-{value}" for value in range(5)]


def test_dropped_ffi_handles_are_freed_without_the_cycle_collector():
    compile_c("freed_add", "int add(int a, int b) { return a + b; }")
    add = load_dylib("freed_add", signatures=ADD).add
    gc.collect()
    gc.disable()
    try:
        before = stats()["active_tasks"]
        for _ in range(20):
            handle = add(1, 2)
            handle.wait()
            del handle
        assert stats()["active_tasks"] <= before
    finally:
        gc.enable()


def test_apps_sharing_a_cache_do_not_share_a_library_by_name(tmp_path, monkeypatch):
    monkeypatch.setenv("PYROXIDE_CACHE_DIR", str(tmp_path))
    first = compile_c("shared_name", "int add(int a, int b) { return a + b; }")
    other = run_python(
        """
        import pyroxide
        print(pyroxide.compile_c("shared_name", "int add(int a, int b) { return 0; }"))
        """,
    )
    assert other.returncode == 0, other.stderr
    assert other.stdout.strip() != first
    isolated = load_dylib("shared_name", signatures=ADD, isolated=True)
    assert isolated.add(2, 3).result() == 5


def test_compile_rust_accepts_dependencies(tmp_path):
    # A path dependency keeps the test offline.
    crate = tmp_path / "helper"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "helper"\nversion = "0.1.0"\nedition = "2021"\n'
    )
    (crate / "src" / "lib.rs").write_text("pub fn add(a: i32, b: i32) -> i32 { a + b }\n")
    compile_rust(
        "with_dependency",
        '#[no_mangle] pub extern "C" fn add(a: i32, b: i32) -> i32 { helper::add(a, b) }',
        dependencies={"helper": {"path": str(crate)}},
    )
    assert load_dylib("with_dependency", signatures=ADD).add(2, 3).result() == 5


def test_load_dylib_reports_a_missing_library():
    with pytest.raises(ValueError, match="Failed to load dynamic library"):
        load_dylib("no-such-library")


def test_compile_lock_excludes_and_survives_a_crashed_holder(tmp_path):
    path = str(tmp_path / "test.flock")
    holder = CrossProcessLock(path)
    assert holder.acquire() and holder.locked
    with pytest.raises(TimeoutError):
        CrossProcessLock(path, timeout=0.1).acquire()
    holder.release()

    crashed = run_python(
        f"""
        import os
        from pyroxide.plugins import CrossProcessLock
        CrossProcessLock({path!r}).acquire()
        os._exit(1)
        """
    )
    assert crashed.returncode == 1, crashed.stderr
    survivor = CrossProcessLock(path, timeout=5)
    assert survivor.acquire()
    survivor.release()


def test_compiled_rust_guest_needs_no_host_imports():
    # HashMap needs random numbers, which a WASI build would import.
    try:
        compile_rust_wasm(
            "rust_hash_map",
            """
            use std::collections::HashMap;
            #[no_mangle] pub extern "C" fn alloc(size: i32) -> i32 {
                Box::leak(vec![0u8; size as usize].into_boxed_slice()).as_ptr() as i32
            }
            #[no_mangle] pub extern "C" fn dealloc(_: i32, _: i32) {}
            #[no_mangle] pub extern "C" fn run(ptr: i32, size: i32) -> i64 {
                let input = unsafe {
                    std::slice::from_raw_parts(ptr as *const u8, size as usize)
                };
                let counts: HashMap<u8, ()> = input.iter().map(|b| (*b, ())).collect();
                let out = format!("{}", counts.len()).into_bytes().leak();
                ((out.as_ptr() as i64) << 32) | out.len() as i64
            }
            """,
        )
    except RuntimeError as error:
        if "rustup target add" in str(error) and "can't find crate" in str(error):
            pytest.skip("wasm32-unknown-unknown is not installed")
        raise
    assert load_wasm("rust_hash_map").run(b"aab").result() == b"2"


@pytest.mark.skipif(shutil.which("zig") is None, reason="Zig compiler not found")
def test_compiled_zig_guest_needs_no_host_imports():
    compile_zig_wasm(
        "zig_echo",
        """
        const std = @import("std");
        export fn alloc(size: i32) i32 {
            const memory = std.heap.wasm_allocator.alloc(u8, @intCast(size)) catch return 0;
            return @intCast(@intFromPtr(memory.ptr));
        }
        export fn dealloc(_: i32, _: i32) void {}
        export fn run(ptr: i32, size: i32) i64 {
            return (@as(i64, ptr) << 32) | @as(i64, size);
        }
        """,
    )
    assert load_wasm("zig_echo").run(b"abc").result() == b"abc"
