"""How task functions are called and submitted, whatever engine runs them."""

import asyncio
import contextvars
import logging
import threading
from collections import deque
from types import CoroutineType
from typing import Any, Callable, Iterator, Optional

from ._pyroxide import queue_has_room

_logger = logging.getLogger("pyroxide")


def call_task_function(function: Callable, args: tuple, kwargs: dict) -> Any:
    """Calls a task function, and runs the coroutine if it is ``async def``."""
    outcome = function(*args, **kwargs)
    if not isinstance(outcome, CoroutineType):
        return outcome
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        return asyncio.run(outcome)
    return _run_beside_loop(outcome)


class InProcessCall:
    """Adapts a function to the engine's single-payload call."""

    def __init__(self, function: Callable, spread: bool) -> None:
        self._function = function
        self._spread = spread

    @property
    def task_name(self) -> str:
        return getattr(self._function, "__qualname__", repr(self._function))

    def __call__(self, payload: Any) -> Any:
        args, kwargs = payload if self._spread else ((payload,), {})
        return call_task_function(self._function, args, kwargs)


def _run_beside_loop(coroutine: CoroutineType) -> Any:
    """Runs a coroutine while this thread is already running an event loop.

    This happens when an async task calls another one inside an isolated worker.
    """
    outcome: list = []
    context = contextvars.copy_context()

    def run() -> None:
        try:
            outcome.append((context.run(asyncio.run, coroutine), None))
        except BaseException as error:
            outcome.append((None, error))

    thread = threading.Thread(target=run)
    thread.start()
    thread.join()
    value, error = outcome[0]
    if error is not None:
        raise error
    return value


def log_lost_failure(source: Any, error: BaseException) -> None:
    """Logs the failure of a task whose handle was dropped without a look at it."""
    if not isinstance(source, str):
        source = getattr(source, "task_name", None) or getattr(
            source, "__qualname__", repr(source)
        )
    _logger.error(
        "Background task %s failed, and nothing read its result",
        source,
        exc_info=(type(error), error, error.__traceback__),
    )


# Submissions happen in one call on one thread, so a thread-local is enough. A
# context variable would leak into the task, which copies the caller's context.
_submission = threading.local()


def queue_timeout_override() -> Optional[int]:
    """Returns 0 while ``submit_async`` tries a submission that must not wait."""
    return 0 if getattr(_submission, "must_not_wait", False) else None


def _submit_without_waiting(submit: Callable, args: tuple, kwargs: dict) -> Any:
    _submission.must_not_wait = True
    try:
        return submit(*args, **kwargs)
    finally:
        _submission.must_not_wait = False


def _default_buffersize(isolated: bool) -> int:
    from .config import stats

    return 2 * stats()["max_processes" if isolated else "worker_count"]


def _map(
    submit: Callable, isolated: bool, iterables: tuple, buffersize: Optional[int]
) -> Iterator:
    if not iterables:
        raise TypeError("map() needs at least one iterable")
    if buffersize is None:
        from ._isolated_runtime import in_worker

        buffersize = 1 if in_worker else _default_buffersize(isolated)
    elif type(buffersize) is not int or buffersize < 1:
        raise ValueError("buffersize must be a positive integer")

    calls = zip(*iterables)
    pending: deque = deque()

    def fill() -> None:
        while len(pending) < buffersize:
            try:
                args = next(calls)
            except StopIteration:
                return
            pending.append(submit(*args))

    def discard() -> None:
        for handle in pending:
            handle.cancel()
            handle.close()

    def results() -> Iterator:
        try:
            while pending:
                yield pending.popleft().result()
                fill()
        finally:
            discard()

    # Start now, not when the caller asks for the first result.
    try:
        fill()
    except BaseException:
        discard()
        raise
    return results()


def add_submission_methods(submit: Callable, *, isolated: bool) -> None:
    """Adds ``submit_async`` and ``map`` to a function that returns a handle."""

    async def submit_async(*args: Any, **kwargs: Any) -> Any:
        """Submits the call, and waits for queue space without blocking the loop."""
        pause = 0.001
        while True:
            if queue_has_room():
                try:
                    return _submit_without_waiting(submit, args, kwargs)
                except BufferError:
                    pass  # Another thread took the last slot.
            await asyncio.sleep(pause)
            pause = min(pause * 2, 0.02)

    def map(*iterables: Any, buffersize: Optional[int] = None) -> Iterator:
        """Yields the results of calls with items from the iterables, in order.

        Like the built-in ``map()``, but at most ``buffersize`` calls are
        submitted ahead of the result you are reading. The input can therefore
        be larger than the task queue, or endless. The default is twice the
        number of workers. Closing the iterator cancels the calls ahead.
        """
        return _map(submit, isolated, iterables, buffersize)

    setattr(submit, "submit_async", submit_async)
    setattr(submit, "map", map)
