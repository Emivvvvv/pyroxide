"""Task handle public implementation."""

import asyncio
import math
import sys
import time
from typing import (
    Any,
    Callable,
    Generator,
    Generic,
    Iterable,
    Iterator,
    Optional,
    TypeVar,
)

from ._async_waker import (
    _async_waiters,
    _cleanup_waker,
    _pending_futures,
    _pending_futures_lock,
    ensure_waker_registered,
)
from ._pyroxide import (
    CompletionQueue,
    TaskCancelledError,
    abandon_task,
    get_progress,
    get_status,
    wait_status,
)

__all__ = ["TaskHandle", "as_completed"]

for _waker_callable in (ensure_waker_registered, _cleanup_waker):
    _waker_callable.__module__ = __name__
del _waker_callable


R = TypeVar("R")


class TaskHandle(Generic[R]):
    """A submitted task. Call ``result()`` or ``await`` it for the outcome."""

    def __init__(self, task_id: int) -> None:
        self.task_id: int = task_id
        self._consumed: bool = False
        # A raised exception refers to its caller's frames, and so to this
        # handle. Keeping it here, not in the engine, lets Python collect both.
        self._error: Optional[BaseException] = None

    def __repr__(self) -> str:
        return f"<TaskHandle id={self.task_id}>"

    @property
    def status(self) -> str:
        """Queries the current status from the Rust Slab."""
        if self._error is not None:
            return "Failed"
        return get_status(self.task_id)

    @property
    def progress(self) -> Any:
        """The latest value that the task passed to ``report_progress()``.

        It is None before the first report, and again once ``result()`` or
        ``close()`` has released the task.
        """
        return None if self._consumed else get_progress(self.task_id)

    def cancel(self) -> bool:
        """
        Attempts to prevent or terminate task execution.

        Pending tasks can be cancelled. Running isolated tasks can be
        terminated. Running in-process Python, native, and WASM tasks cannot
        be interrupted safely, so cancellation returns False and their real
        result remains available. Python tasks can notice the attempt with
        ``cancel_requested()`` and stop by themselves.
        """
        if self._error is not None:
            return False
        from ._pyroxide import cancel_task

        return cancel_task(self.task_id)

    def wait(
        self, poll_interval_ms: int = 10, timeout_sec: Optional[float] = None
    ) -> str:
        """
        Blocks the Python runtime until the background Rust worker completes the task.
        Uses native Rust condvar signals, and still responds to Ctrl-C.
        """
        if self._error is not None:
            return "Failed"
        if timeout_sec is not None:
            if timeout_sec < 0:
                raise ValueError("timeout_sec must be non-negative")
            timeout_ms: Optional[int] = int(timeout_sec * 1000)
        else:
            timeout_ms = None
        current_status: str = wait_status(self.task_id, timeout_ms)

        if current_status == "Cancelled":
            raise TaskCancelledError("Task cancelled")

        if timeout_sec is not None and current_status not in ("Completed", "Failed"):
            raise TimeoutError(f"Task {self.task_id} timed out.")

        return current_status

    def result(self, timeout_sec: Optional[float] = None, consume: bool = True) -> R:
        """
        Blocks until the task is complete, then returns the result.
        If the task raised an exception, raises that same exception. Its
        ``__cause__`` holds the worker traceback when the task was isolated.
        A cancelled task raises ``TaskCancelledError``.

        Args:
            timeout_sec: Maximum time in seconds to wait.
            consume: If True, automatically evicts the task from the Rust Slab once retrieved.
        """
        status = self.wait(timeout_sec=timeout_sec)
        if self._error is not None:
            raise self._error
        from ._pyroxide import free_task, get_result

        try:
            res = get_result(self.task_id)
        except Exception as error:
            # An unknown task ID also raises here, but it has no failure to keep.
            if status == "Failed":
                self._error = error
                free_task(self.task_id)
                self._consumed = True
            raise
        if consume:
            free_task(self.task_id)
            self._consumed = True
        return self._convert(res)

    def _convert(self, value: Any) -> R:
        """Converts the engine's value. Typed handles override this."""
        return value

    def __await__(self) -> Generator[Any, None, R]:
        """Supports ``value = await handle``."""
        return self.result_async().__await__()

    async def result_async(
        self, timeout_sec: Optional[float] = None, consume: bool = True
    ) -> R:
        """
        Asynchronously awaits the task result, yielding control to the event loop.

        A task may have only one active asynchronous waiter. A second concurrent
        call raises ``RuntimeError``.
        """
        with _pending_futures_lock:
            if self.task_id in _async_waiters:
                raise RuntimeError(f"Task {self.task_id} is already being awaited")
            _async_waiters.add(self.task_id)

        fut: Optional[asyncio.Future] = None
        try:
            if sys.platform == "win32":
                current_status = self.status
                if current_status in ("Completed", "Failed", "Cancelled"):
                    return self.result(timeout_sec=0, consume=consume)
                loop = asyncio.get_running_loop()
                await loop.run_in_executor(None, self.wait, 10, timeout_sec)
                return self.result(timeout_sec=0, consume=consume)

            loop = asyncio.get_running_loop()
            ensure_waker_registered(loop)

            fut = loop.create_future()
            with _pending_futures_lock:
                _pending_futures[self.task_id] = fut

            current_status = self.status
            if current_status in ("Completed", "Failed", "Cancelled"):
                return self.result(timeout_sec=0, consume=consume)

            try:
                if timeout_sec is not None:
                    await asyncio.wait_for(fut, timeout=timeout_sec)
                else:
                    await fut
            except asyncio.TimeoutError:
                raise TimeoutError(f"Task {self.task_id} timed out.")

            return self.result(timeout_sec=0, consume=consume)
        finally:
            with _pending_futures_lock:
                if fut is not None and _pending_futures.get(self.task_id) is fut:
                    _pending_futures.pop(self.task_id, None)
                _async_waiters.discard(self.task_id)

    def close(self) -> None:
        """
        Gives up the result. The engine frees the task once it has finished.

        Closing also declares that a failure does not matter. If a handle is
        dropped without a look at its result, a failure is logged instead.
        """
        self._release(report_failure=False)

    def _release(self, *, report_failure: bool) -> None:
        if getattr(self, "_consumed", True):
            return
        self._consumed = True
        try:
            abandon_task(self.task_id, report_failure)
        except Exception:
            pass

    def __enter__(self) -> "TaskHandle[R]":
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()

    def __del__(self) -> None:
        """Gives up the task, and has the engine log a failure nobody saw."""
        self._release(report_failure=True)


class InlineTaskHandle(TaskHandle[R]):
    """A finished handle for a task that ran inside an isolated worker."""

    def __init__(self, call: Callable[[], R]) -> None:
        super().__init__(-1)
        self._consumed = True  # The engine holds nothing for this task.
        self._value: Optional[R] = None
        try:
            self._value = call()
        except Exception as error:
            self._error = error

    def __repr__(self) -> str:
        return f"<TaskHandle inline status={self.status}>"

    @property
    def status(self) -> str:
        return "Completed" if self._error is None else "Failed"

    def cancel(self) -> bool:
        return False

    def wait(
        self, poll_interval_ms: int = 10, timeout_sec: Optional[float] = None
    ) -> str:
        return self.status

    def result(self, timeout_sec: Optional[float] = None, consume: bool = True) -> R:
        if self._error is not None:
            raise self._error
        return self._value  # type: ignore[return-value]

    async def result_async(
        self, timeout_sec: Optional[float] = None, consume: bool = True
    ) -> R:
        return self.result()


def as_completed(
    handles: Iterable[TaskHandle[R]], timeout_sec: Optional[float] = None
) -> Iterator[TaskHandle[R]]:
    """
    Yields handles in the order in which their tasks finish.

    Each handle is yielded once, and its ``result()`` returns or raises at once.
    ``TimeoutError`` is raised if a task is still unfinished ``timeout_sec``
    seconds after the call. The tasks themselves keep running.

    This blocks the thread. Use ``asyncio.as_completed(handles)`` in an event loop.
    """
    if timeout_sec is not None and timeout_sec < 0:
        raise ValueError("timeout_sec must be non-negative")
    deadline = None if timeout_sec is None else time.monotonic() + timeout_sec
    finished: list[TaskHandle[R]] = []
    waiting: dict[int, TaskHandle[R]] = {}
    queue = CompletionQueue()
    for handle in dict.fromkeys(handles):
        if handle._error is not None or isinstance(handle, InlineTaskHandle):
            finished.append(handle)
        else:
            queue.watch(handle.task_id)
            waiting[handle.task_id] = handle

    def results() -> Iterator[TaskHandle[R]]:
        yield from finished
        while waiting:
            timeout_ms = None
            if deadline is not None:
                timeout_ms = max(0, math.ceil((deadline - time.monotonic()) * 1000))
            task_id = queue.next(timeout_ms)
            if task_id is None:
                raise TimeoutError(f"{len(waiting)} tasks are unfinished.")
            yield waiting.pop(task_id)

    return results()
