"""Arguments, awaiting, original exceptions, and nested tasks."""

import asyncio
import gc
import time
import weakref

import pytest
from pyroxide import TaskCancelledError, stats, task

from tests.isolated_helper import (
    call_nested_tasks,
    combine_isolated,
    raise_isolated,
    run_child_python,
)


@task
def combine(first, second=0, *, scale=1):
    return (first + second) * scale


@task
def no_arguments():
    return "called"


@task
def fail_with(error):
    raise error


@pytest.mark.parametrize("function", [combine, combine_isolated])
def test_normal_arguments(function):
    assert function(2).result() == 2
    assert function(2, 3).result() == 5
    assert function(2, second=3, scale=10).result() == 50
    assert [handle.result() for handle in function.batch([1, 2])] == [1, 2]


def test_no_arguments_and_tuple_argument():
    assert no_arguments().result() == "called"
    assert task(lambda pair: pair)((1, 2)).result() == (1, 2)


def test_wrong_arguments_raise_type_error():
    with pytest.raises(TypeError, match="unexpected keyword"):
        combine(1, unknown=2).result()


def test_handle_is_awaitable():
    async def main():
        assert await combine(1, 2) == 3
        assert await asyncio.gather(*(combine(i) for i in range(5))) == list(range(5))
        assert await asyncio.wait_for(combine(4), timeout=5) == 4
        with pytest.raises(KeyError):
            await fail_with(KeyError("missing"))

    asyncio.run(main())


def test_in_process_failure_raises_the_original_exception():
    original = KeyError("missing")
    handle = fail_with(original)
    for _ in range(2):  # A failure can be read again.
        with pytest.raises(KeyError) as caught:
            handle.result()
        assert caught.value is original
    assert handle.status == "Failed"
    frames = [entry.name for entry in caught.traceback]
    assert "fail_with" in frames


def test_isolated_failure_raises_the_original_type_with_remote_traceback():
    with pytest.raises(KeyError, match="missing") as caught:
        raise_isolated("key").result()
    assert "in raise_isolated" in str(caught.value.__cause__)


def test_isolated_failure_that_cannot_be_rebuilt_keeps_its_text():
    with pytest.raises(RuntimeError, match="UnpicklableError: 7: detail") as caught:
        raise_isolated("unpicklable").result()
    assert "in raise_isolated" in str(caught.value.__cause__)


def test_system_exit_in_a_task_does_not_exit_the_caller():
    with pytest.raises(RuntimeError, match="SystemExit"):
        fail_with(SystemExit(3)).result()
    with pytest.raises(RuntimeError, match="SystemExit"):
        raise_isolated("exit").result()


@pytest.mark.parametrize("consume", [True, False])
def test_failed_tasks_do_not_leak(consume):
    def fail_once():
        handle = fail_with(ValueError("x"))
        with pytest.raises(ValueError):
            handle.result(consume=consume)
        return weakref.ref(handle)

    before = stats()["active_tasks"]
    references = [fail_once() for _ in range(20)]

    # A worker thread may hold the last exception briefly after reporting it.
    deadline = time.monotonic() + 5
    while any(reference() for reference in references) and time.monotonic() < deadline:
        time.sleep(0.01)
        gc.collect()
    assert not any(reference() for reference in references)
    assert stats()["active_tasks"] <= before


def test_nested_tasks_in_a_worker_return_handles():
    assert call_nested_tasks(5).result() == (10, [2, 4], "Failed")


def test_programs_started_by_a_worker_use_a_normal_engine():
    code = "from pyroxide import task; h = task(abs)(-3); print(type(h).__name__, h.result())"
    assert run_child_python(code).result() == "TaskHandle 3"


def test_cancelled_error_is_a_runtime_error():
    assert issubclass(TaskCancelledError, RuntimeError)
