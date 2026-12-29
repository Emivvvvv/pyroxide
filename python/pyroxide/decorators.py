"""The ``@task`` decorator."""

import functools
import inspect
import sys
from typing import (
    Any,
    Callable,
    Coroutine,
    Generic,
    Iterable,
    Iterator,
    Optional,
    ParamSpec,
    Protocol,
    TypeVar,
    cast,
    overload,
)

from . import _isolated_runtime
from ._isolated_runtime import isolated_callable
from ._pyroxide import submit_batch, submit_task
from ._task_calls import InProcessCall, add_submission_methods, call_task_function
from ._task_options import ExceptionTypes, RetryRule, python_task_options
from .config import _get_scoped_queue_timeout_ms
from .types import InlineTaskHandle, TaskHandle

__all__ = ["task"]

P = ParamSpec("P")
R = TypeVar("R")


class TaskFunction(Protocol, Generic[P, R]):
    """A function that submits its call to the engine and returns a handle."""

    __wrapped__: Callable[..., Any]

    def __call__(self, *args: P.args, **kwargs: P.kwargs) -> TaskHandle[R]: ...

    async def submit_async(self, *args: P.args, **kwargs: P.kwargs) -> TaskHandle[R]:
        """Submits the call, and waits for queue space without blocking the loop."""
        ...

    def batch(self, payloads: Iterable[Any]) -> list[TaskHandle[R]]:
        """Submits one call per payload, each with a single argument."""
        ...

    def map(
        self, *iterables: Iterable[Any], buffersize: Optional[int] = None
    ) -> Iterator[R]:
        """Yields results in order, with at most ``buffersize`` calls ahead."""
        ...


class TaskDecorator(Protocol):
    """What ``task(...)`` with settings returns."""

    @overload
    def __call__(
        self, func: Callable[P, Coroutine[Any, Any, R]]
    ) -> TaskFunction[P, R]: ...

    @overload
    def __call__(self, func: Callable[P, R]) -> TaskFunction[P, R]: ...


def _registered_original(func: Callable) -> bool:
    """Return whether pickle can resolve the undecorated function by reference."""
    target = sys.modules.get(func.__module__)
    if target is None:
        return False
    for component in func.__qualname__.split("."):
        if component == "<locals>" or not hasattr(target, component):
            return False
        target = getattr(target, component)
    return target is func


@overload
def task(
    func_or_none: Callable[P, Coroutine[Any, Any, R]],
) -> TaskFunction[P, R]: ...


@overload
def task(func_or_none: Callable[P, R]) -> TaskFunction[P, R]: ...


@overload
def task(
    func_or_none: None = None,
    *,
    isolated: bool = False,
    timeout: Optional[float] = None,
    memory_limit_bytes: Optional[int] = None,
    max_concurrency: Optional[int] = None,
    retries: int = 0,
    retry_delay: float = 0.0,
    retry_on: ExceptionTypes = Exception,
) -> TaskDecorator: ...


def task(
    func_or_none: Optional[Callable] = None,
    *,
    isolated: bool = False,
    timeout: Optional[float] = None,
    memory_limit_bytes: Optional[int] = None,
    max_concurrency: Optional[int] = None,
    retries: int = 0,
    retry_delay: float = 0.0,
    retry_on: ExceptionTypes = Exception,
) -> Any:
    """
    Decorator to offload a Python function to the Rust background worker pool.

    Call the decorated function with its normal arguments. It returns a
    ``TaskHandle`` immediately, and the function runs on a background OS thread.
    On a free-threaded CPython build, in-process Python work can execute across
    CPU cores. On regular CPython, ``isolated=True`` uses a separate interpreter
    process and serialized IPC; large serialized frames may use shared memory.

    In-process tasks see the context variables of their caller. An ``async def``
    function runs in an event loop of its own, and occupies one worker.

    The decorated function also has these methods:

    - ``await function.submit_async(...)`` submits a call from an event loop, and
      waits for queue space without blocking the loop.
    - ``function.batch(payloads)`` submits one single-argument call per payload.
    - ``function.map(*iterables)`` yields results in order and submits only a few
      calls ahead, so the input can be larger than the queue.

    Inside an isolated worker, calling a task runs it immediately and returns a
    finished handle, because workers do not start engines of their own. Its limits
    do not apply there, but its retries do.

    Args:
        func_or_none: The Python callable to execute.
        isolated: Set to True to run the task in an isolated worker process.
        timeout: Seconds that one attempt may run. After that, the isolated
            worker and the programs it started are terminated, and the attempt
            fails with ``TaskTimeoutError``. Waiting in the queue does not count.
        memory_limit_bytes: Private memory that the isolated worker may use. Over
            that, it is terminated and the attempt fails with ``TaskMemoryError``.
            Usage is sampled, so a fast allocation can briefly go higher.
        max_concurrency: How many tasks of this function may run at once. Others
            wait in the queue without occupying a worker.
        retries: How many times a failed task runs again.
        retry_delay: Seconds before the first retry. The pause doubles each time,
            and the task keeps its worker during it.
        retry_on: Exception class, or tuple of classes, worth a retry. For isolated
            tasks this can include ``WorkerCrashedError`` and ``TaskTimeoutError``.
    """
    retry = RetryRule(retries, retry_delay, retry_on)
    options = python_task_options(
        isolated, timeout, memory_limit_bytes, max_concurrency, retry
    )

    def decorator(func: Callable) -> Any:
        is_async = inspect.iscoroutinefunction(func)

        def target(spread: bool) -> Callable:
            if isolated:
                picklable = func if _registered_original(func) else wrapper
                return isolated_callable(picklable, spread)
            return InProcessCall(func, spread) if spread or is_async else func

        def run_inline(args: tuple, kwargs: dict) -> TaskHandle:
            return InlineTaskHandle(
                lambda: retry.call(lambda: call_task_function(func, args, kwargs))
            )

        @functools.wraps(func)
        def wrapper(*args: Any, **kwargs: Any) -> TaskHandle:
            if _isolated_runtime.in_worker:
                return run_inline(args, kwargs)

            spread = len(args) != 1 or bool(kwargs)
            return TaskHandle(
                submit_task(
                    target(spread),
                    (args, kwargs) if spread else args[0],
                    isolated=isolated,
                    queue_timeout_ms=_get_scoped_queue_timeout_ms(),
                    options=options,
                )
            )

        def batch(payloads: Iterable[Any]) -> list[TaskHandle]:
            payloads = list(payloads)
            if _isolated_runtime.in_worker:
                return [run_inline((item,), {}) for item in payloads]

            task_ids = submit_batch(
                target(spread=False),
                payloads,
                isolated=isolated,
                queue_timeout_ms=_get_scoped_queue_timeout_ms(),
                options=options,
            )
            return [TaskHandle(task_id) for task_id in task_ids]

        setattr(wrapper, "__pyroxide_function__", func)
        setattr(wrapper, "batch", batch)
        add_submission_methods(wrapper, isolated=isolated)
        return wrapper

    return (
        decorator if func_or_none is None else decorator(cast(Callable, func_or_none))
    )
