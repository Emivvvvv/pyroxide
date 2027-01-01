"""Limits, retries, cooperative cancellation, progress, and submission helpers."""

import asyncio
import gc
import itertools
import logging
import os
import subprocess
import sys
import textwrap
import threading
import time

import pyroxide
import pytest
from pyroxide import (
    TaskCancelledError,
    TaskMemoryError,
    TaskTimeoutError,
    WorkerCrashedError,
    as_completed,
    cancel_requested,
    report_progress,
    task,
)

from tests import task_controls_helper as helper

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))


def wait_until(condition, timeout=10.0):
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, "condition was not met in time"
        time.sleep(0.01)


def process_exists(pid):
    if sys.platform == "win32":
        listing = subprocess.run(
            ["tasklist", "/FI", f"PID eq {pid}"], capture_output=True, text=True
        )
        return str(pid) in listing.stdout
    try:
        with open(f"/proc/{pid}/stat") as stat:
            return stat.read().rsplit(")", 1)[1].split()[0] != "Z"
    except FileNotFoundError:
        if sys.platform == "linux":
            return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def run_script(source, **environment):
    return subprocess.run(
        [sys.executable, "-c", textwrap.dedent(source)],
        cwd=ROOT,
        env={**os.environ, "PYTHONPATH": ROOT, **environment},
        capture_output=True,
        text=True,
        timeout=60,
    )


# Time limits


def test_timeout_terminates_the_worker_and_frees_its_place():
    helper.worker_pid(0).result()  # Keep worker startup out of the measurement.
    started = time.monotonic()
    handle = helper.sleep_with_timeout(30)
    with pytest.raises(TaskTimeoutError, match="0.5 seconds"):
        handle.result()
    assert time.monotonic() - started < 10
    assert handle.status == "Failed"
    assert helper.worker_pid(0).result() > 0


def test_task_within_its_timeout_succeeds():
    assert helper.sleep_with_timeout(0).result() > 0


def test_timeout_is_a_timeout_error():
    assert issubclass(TaskTimeoutError, TimeoutError)
    assert issubclass(TaskMemoryError, MemoryError)
    assert issubclass(WorkerCrashedError, RuntimeError)


def test_timeout_terminates_programs_that_the_task_started(tmp_path):
    pid_file = tmp_path / "pid"
    with pytest.raises(TaskTimeoutError):
        helper.start_program_and_hang(str(pid_file)).result()
    pid = int(pid_file.read_text())
    wait_until(lambda: not process_exists(pid))


def test_constant_progress_does_not_postpone_the_timeout():
    with pytest.raises(TaskTimeoutError):
        helper.report_without_pause(0).result(timeout_sec=20)


@pytest.mark.parametrize("option", [{"timeout": 1}, {"memory_limit_bytes": 1}])
def test_worker_limits_need_isolation(option):
    with pytest.raises(ValueError, match="isolated=True"):
        task(**option)
    with pytest.raises(ValueError, match="isolated=True"):
        pyroxide.dylib_task("library", **option)


@pytest.mark.parametrize(
    "option",
    [
        {"timeout": 0},
        {"timeout": -1},
        {"timeout": float("nan")},
        {"timeout": True},
        {"memory_limit_bytes": 0},
        {"memory_limit_bytes": 1.5},
        {"max_concurrency": 0},
        {"retries": -1},
        {"retries": True},
        {"retry_delay": -1},
        {"retry_delay": float("inf")},
    ],
)
def test_invalid_options_are_rejected_when_decorating(option):
    with pytest.raises(ValueError):
        task(isolated=True, **option)


@pytest.mark.parametrize("retry_on", [(), ValueError(), "ValueError", KeyboardInterrupt])
def test_retry_on_must_name_exceptions(retry_on):
    with pytest.raises(TypeError, match="retry_on"):
        task(retries=1, retry_on=retry_on)


# Memory limits


def test_memory_limit_terminates_the_worker():
    handle = helper.use_memory(600)
    with pytest.raises(TaskMemoryError, match=str(300 * 1024 * 1024)):
        handle.result()
    assert helper.worker_pid(0).result() > 0


def test_task_within_its_memory_limit_succeeds():
    assert helper.use_memory(50).result() > 0


def test_memory_left_by_earlier_tasks_is_not_charged_to_the_next_one():
    script = """
        from tests import task_controls_helper as helper

        first = helper.leave_memory_behind(400).result()
        assert helper.worker_pid(0).result() == first
        assert helper.use_memory(50).result() != first
    """
    result = run_script(script, PYROXIDE_MAX_PROCESSES="1")
    assert result.returncode == 0, result.stderr


# Concurrency limits


def test_max_concurrency_limits_one_function_without_blocking_others():
    lock = threading.Lock()
    running = 0
    peak = 0
    release = threading.Event()

    @task(max_concurrency=2)
    def limited(value):
        nonlocal running, peak
        with lock:
            running += 1
            peak = max(peak, running)
        release.wait(10)
        with lock:
            running -= 1
        return value

    @task
    def unlimited(value):
        return value

    handles = limited.batch(range(12))
    wait_until(lambda: running == 2)
    # Four workers exist. Twelve limited tasks must leave two of them free.
    assert unlimited("free").result(timeout_sec=5) == "free"
    release.set()
    assert [handle.result(timeout_sec=10) for handle in handles] == list(range(12))
    assert peak == 2


def test_cancelled_and_abandoned_tasks_do_not_hold_a_permit():
    release = threading.Event()

    @task(max_concurrency=1)
    def limited(value):
        release.wait(10)
        return value

    first = limited(1)
    wait_until(lambda: first.status == "Running")
    cancelled = limited(2)
    abandoned = limited(3)
    last = limited(4)
    assert cancelled.cancel()
    del cancelled
    del abandoned
    gc.collect()
    release.set()
    assert first.result(timeout_sec=5) == 1
    assert last.result(timeout_sec=5) == 4
    assert limited(5).result(timeout_sec=5) == 5


def test_shutdown_drains_parked_tasks():
    script = """
        import time, pyroxide

        done = []

        @pyroxide.task(max_concurrency=1)
        def limited(value):
            time.sleep(0.01)
            done.append(value)

        handles = limited.batch(range(10))
        pyroxide.shutdown()
        assert sorted(done) == list(range(10)), done
    """
    result = run_script(script, PYROXIDE_WORKERS="4")
    assert result.returncode == 0, result.stderr


def test_shutdown_cancels_parked_tasks():
    script = """
        import threading, time, pyroxide

        started, release = threading.Event(), threading.Event()

        @pyroxide.task(max_concurrency=1)
        def limited(value):
            started.set()
            release.wait(10)
            return value

        handles = limited.batch(range(6))
        assert started.wait(5)
        time.sleep(0.2)  # Let the other workers park the rest.
        pyroxide.shutdown(wait=False, cancel_pending=True)
        release.set()
        pyroxide.shutdown()
        statuses = sorted(handle.status for handle in handles)
        assert statuses == ["Cancelled"] * 5 + ["Completed"], statuses
        assert pyroxide.stats()["queued_tasks"] == 0
    """
    result = run_script(script, PYROXIDE_WORKERS="4")
    assert result.returncode == 0, result.stderr


# Retries


def test_retries_until_success():
    attempts = []

    @task(retries=3, retry_on=ConnectionError)
    def flaky(value):
        attempts.append(value)
        if len(attempts) < 3:
            raise ConnectionError("not yet")
        return value

    before = pyroxide.stats()["failed_tasks"]
    assert flaky("ok").result() == "ok"
    assert attempts == ["ok"] * 3
    assert pyroxide.stats()["failed_tasks"] == before


def test_retries_raise_the_last_error_and_skip_other_types():
    attempts = []

    @task(retries=2, retry_on=(ConnectionError, OSError))
    def always(error):
        attempts.append(error)
        raise error(f"attempt {len(attempts)}")

    with pytest.raises(ConnectionError, match="attempt 3"):
        always(ConnectionError).result()
    attempts.clear()
    with pytest.raises(ValueError, match="attempt 1"):
        always(ValueError).result()


def test_retry_delay_doubles():
    times = []

    @task(retries=2, retry_delay=0.1)
    def failing():
        times.append(time.perf_counter())  # Fine-grained on Windows too.
        raise ValueError

    with pytest.raises(ValueError):
        failing().result()
    first, second = times[1] - times[0], times[2] - times[1]
    assert first >= 0.1
    assert second >= 0.2


def test_worker_crash_is_retried(tmp_path):
    path = tmp_path / "attempts"
    path.touch()
    assert helper.crash_until_third_attempt(str(path)).result() == 3


def test_retries_apply_to_nested_tasks(tmp_path):
    assert helper.nested_retry(str(tmp_path / "marker")).result() == "recovered"


def test_cancel_ends_the_pause_before_a_retry():
    failed = threading.Event()

    @task(retries=1, retry_delay=60)
    def failing():
        failed.set()
        raise ValueError

    handle = failing()
    assert failed.wait(5)
    time.sleep(0.2)  # Let the attempt end and the pause begin.
    handle.cancel()
    with pytest.raises(TaskCancelledError):
        handle.result(timeout_sec=5)


# Cooperative cancellation


def test_running_task_can_notice_cancellation():
    started = threading.Event()

    @task
    def cooperative():
        started.set()
        while not cancel_requested():
            time.sleep(0.005)
        raise TaskCancelledError("stopped")

    before = pyroxide.stats()["cancelled_tasks"]
    handle = cooperative()
    assert started.wait(5)
    assert handle.cancel() is False
    with pytest.raises(TaskCancelledError):
        handle.result(timeout_sec=5)
    assert pyroxide.stats()["cancelled_tasks"] == before + 1


def test_running_task_can_return_early_after_cancellation():
    started = threading.Event()

    @task
    def partial():
        started.set()
        while not cancel_requested():
            time.sleep(0.005)
        return "partial result"

    handle = partial()
    assert started.wait(5)
    handle.cancel()
    assert handle.result(timeout_sec=5) == "partial result"


def test_cancel_request_does_not_leak_to_other_code():
    assert cancel_requested() is False

    @task
    def check():
        return cancel_requested()

    assert [handle.result() for handle in check_many(check)] == [False] * 8


def check_many(function):
    return [function() for _ in range(8)]


def test_unrequested_cancelled_error_is_an_ordinary_failure():
    @task
    def confused():
        raise TaskCancelledError("nobody asked")

    handle = confused()
    with pytest.raises(TaskCancelledError, match="nobody asked"):
        handle.result()
    assert handle.status == "Failed"


# Progress


def test_progress_of_an_in_process_task():
    release = threading.Event()

    @task
    def work():
        report_progress(0.5)
        release.wait(5)
        return "done"

    handle = work()
    wait_until(lambda: handle.progress == 0.5)
    release.set()
    assert handle.result() == "done"
    assert handle.progress is None


def test_progress_of_an_isolated_task(tmp_path):
    release = tmp_path / "release"
    handle = helper.isolated_progress(str(release))
    wait_until(lambda: handle.progress == {"done": 1, "total": 2})
    release.touch()
    assert handle.result(timeout_sec=10) == "finished"


def test_progress_outside_a_task_does_nothing():
    assert report_progress(1) is None


# Context variables


def test_in_process_tasks_see_the_callers_context():
    @task
    def read(_):
        return helper.request_id.get()

    @task
    def write(value):
        helper.request_id.set(value)

    token = helper.request_id.set("request-1")
    try:
        assert read(0).result() == "request-1"
        assert [h.result() for h in read.batch([1, 2, 3])] == ["request-1"] * 3
        write("changed").result()
        assert helper.request_id.get() == "request-1"
        assert read(0).result() == "request-1"
        assert helper.isolated_context(0).result() is None
    finally:
        helper.request_id.reset(token)
    assert read(0).result() is None


# Lost failures


def test_failure_without_a_handle_is_logged(caplog):
    @task
    def lost_after():
        raise ValueError("lost after")

    release = threading.Event()

    @task
    def lost_before(value):
        release.wait(5)
        raise ValueError(value)

    with caplog.at_level(logging.ERROR, logger="pyroxide"):
        failed = pyroxide.stats()["failed_tasks"]
        handles = [lost_after()]
        wait_until(lambda: pyroxide.stats()["failed_tasks"] == failed + 1)
        handles.clear()
        lost_before("lost before")
        gc.collect()
        release.set()
        wait_until(lambda: len(caplog.records) == 2)

    messages = [record.getMessage() for record in caplog.records]
    assert "lost_after" in messages[0]
    assert "lost_before" in messages[1]
    assert str(caplog.records[1].exc_info[1]) == "lost before"


def test_handled_failures_are_not_logged(caplog):
    @task
    def failing():
        raise ValueError("expected")

    with caplog.at_level(logging.ERROR, logger="pyroxide"):
        with pytest.raises(ValueError):
            failing().result()
        closed = failing()
        wait_until(lambda: closed.status == "Failed")
        closed.close()
        failing().close()

        @task
        def pending():
            time.sleep(0.05)

        pending().cancel()
        gc.collect()
        time.sleep(0.2)
    assert caplog.records == []


# async def tasks


def test_async_function_runs_to_its_result():
    @task
    async def double(value, *, extra=0):
        await asyncio.sleep(0.001)
        return value * 2 + extra

    assert double(4).result() == 8
    assert double(4, extra=1).result() == 9
    assert [h.result() for h in double.batch([1, 2])] == [2, 4]


def test_async_function_runs_in_an_isolated_worker():
    assert helper.isolated_async(2).result() == 22


# Completion order


def test_as_completed_yields_in_completion_order():
    gates = {name: threading.Event() for name in "abc"}

    @task
    def wait_for(name):
        gates[name].wait(5)
        return name

    handles = [wait_for(name) for name in "abc"]
    finished = as_completed(handles, timeout_sec=10)
    order = []
    for name in "cab":
        gates[name].set()
        order.append(next(finished).result())
    assert order == list("cab")
    assert list(finished) == []


def test_as_completed_accepts_finished_failed_and_repeated_handles():
    @task
    def maybe(value):
        if value < 0:
            raise ValueError
        return value

    good, bad = maybe(1), maybe(-1)
    with pytest.raises(ValueError):
        bad.result()
    good.wait()
    assert set(as_completed([good, bad, good])) == {good, bad}
    assert list(as_completed([])) == []


def test_as_completed_times_out():
    release = threading.Event()

    @task
    def blocked():
        release.wait(5)

    handle = blocked()
    try:
        with pytest.raises(TimeoutError, match="1 tasks"):
            list(as_completed([handle], timeout_sec=0.05))
    finally:
        release.set()
    handle.result()


# map


def test_map_is_lazy_ordered_and_accepts_endless_input():
    started = []

    @task
    def add(left, right):
        started.append(left)
        return left + right

    results = add.map(itertools.count(), itertools.repeat(10), buffersize=3)
    assert list(itertools.islice(results, 20)) == list(range(10, 30))
    assert max(started) <= 23
    results.close()


def test_map_handles_more_items_than_the_queue():
    script = """
        import pyroxide

        @pyroxide.task
        def square(value):
            return value * value

        try:
            square.batch(range(9))
        except BufferError as error:
            assert ".map()" in str(error)
        else:
            raise AssertionError("a batch above the capacity was accepted")
        assert list(square.map(range(100))) == [n * n for n in range(100)]
    """
    result = run_script(
        script, PYROXIDE_QUEUE_CAPACITY="8", PYROXIDE_WORKERS="2"
    )
    assert result.returncode == 0, result.stderr


def test_map_stops_at_the_first_failure_and_cancels_the_rest():
    release = threading.Event()

    @task
    def work(value):
        if value == 1:
            raise ValueError("stop")
        if value > 1:
            release.wait(5)
        return value

    results = work.map(range(100), buffersize=10)
    assert next(results) == 0
    with pytest.raises(ValueError, match="stop"):
        next(results)
    release.set()
    wait_until(lambda: pyroxide.stats()["queued_tasks"] == 0)


@pytest.mark.parametrize("buffersize", [0, -1, 1.5, True])
def test_map_validates_buffersize(buffersize):
    with pytest.raises(ValueError, match="buffersize"):
        task(abs).map([1], buffersize=buffersize)


# submit_async


def test_submit_async_waits_for_space_without_blocking_the_loop():
    script = """
        import asyncio, contextvars, time, pyroxide

        @pyroxide.task
        def work(value):
            time.sleep(0.05)
            return value

        @pyroxide.task
        def queue_timeout():
            return pyroxide.config._get_scoped_queue_timeout_ms()

        async def main():
            longest = 0.0

            async def heartbeat():
                nonlocal longest
                last = time.monotonic()
                while True:
                    await asyncio.sleep(0.001)
                    now = time.monotonic()
                    longest = max(longest, now - last)
                    last = now

            pulse = asyncio.create_task(heartbeat())
            handles = [await work.submit_async(n) for n in range(20)]
            assert [await handle for handle in handles] == list(range(20))
            pulse.cancel()
            assert longest < 0.5, longest
            # The attempt must not wait, but the task itself may.
            assert await (await queue_timeout.submit_async()) is None

            blockers = [await work.submit_async(n) for n in range(4)]
            before = pyroxide.stats()["submitted_tasks"]
            try:
                await asyncio.wait_for(work.submit_async(1), 0.001)
            except asyncio.TimeoutError:
                assert pyroxide.stats()["submitted_tasks"] == before
            for handle in blockers:
                await handle

        asyncio.run(main())
    """
    result = run_script(
        script, PYROXIDE_QUEUE_CAPACITY="2", PYROXIDE_WORKERS="2"
    )
    assert result.returncode == 0, result.stderr


def test_submit_async_reports_shutdown():
    script = """
        import asyncio, pyroxide

        @pyroxide.task
        def work():
            pass

        work().result()
        pyroxide.shutdown()
        try:
            asyncio.run(work.submit_async())
        except RuntimeError as error:
            assert "shut down" in str(error)
        else:
            raise AssertionError("accepted after shutdown")
    """
    result = run_script(script)
    assert result.returncode == 0, result.stderr


def test_wasm_functions_have_the_submission_methods():
    pyroxide.register_wasm_wat(
        "controls_echo",
        """(module
            (memory (export "memory") 2)
            (global $next (mut i32) (i32.const 1024))
            (func (export "alloc") (param $size i32) (result i32)
              (local $start i32)
              (local.set $start (global.get $next))
              (global.set $next (i32.add (global.get $next) (local.get $size)))
              (local.get $start))
            (func (export "dealloc") (param i32 i32))
            (func (export "run") (param $ptr i32) (param $len i32) (result i64)
              (i64.or
                (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
                (i64.extend_i32_u (local.get $len)))))""",
    )
    echo = pyroxide.load_wasm("controls_echo").run

    async def submit():
        return await (await echo.submit_async(b"async"))

    assert list(echo.map([b"a", b"b"])) == [b"a", b"b"]
    assert asyncio.run(submit()) == b"async"


# The main module


def test_isolated_task_can_live_in_the_main_script(tmp_path):
    script = tmp_path / "app.py"
    script.write_text(
        textwrap.dedent(
            """
            import dataclasses
            from pyroxide import task

            @dataclasses.dataclass
            class Point:
                x: int

            @task(isolated=True)
            def move(point, by=0):
                assert isinstance(point, Point)
                return Point(point.x + by)

            if __name__ == "__main__":
                result = move(Point(1), by=2).result()
                assert type(result) is Point, type(result)
                assert result == Point(3)
                assert move(Point(5)).result() == Point(5)
                print("one run")
            """
        )
    )
    environment = {**os.environ, "PYTHONPATH": ROOT}
    commands = [[str(script)], ["-m", "app"]]
    for command in commands:
        result = subprocess.run(
            [sys.executable, *command],
            cwd=tmp_path,
            env=environment,
            capture_output=True,
            text=True,
            timeout=60,
        )
        assert result.returncode == 0, result.stderr
        assert result.stdout.split("\n")[0] == "one run"
        assert result.stdout.count("one run") == 1


def test_isolated_task_from_an_interactive_session_explains_itself():
    script = """
        from pyroxide import task

        @task(isolated=True)
        def work():
            pass

        try:
            work().result()
        except RuntimeError as error:
            assert "interactive session" in str(error)
        else:
            raise AssertionError("the task ran")
    """
    result = run_script(script)
    assert result.returncode == 0, result.stderr
