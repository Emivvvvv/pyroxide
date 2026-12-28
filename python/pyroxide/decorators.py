"""The ``@task`` decorator."""

import functools
import sys
from typing import (
    Any,
    Callable,
    Generic,
    Iterable,
    Optional,
    ParamSpec,
    Protocol,
    TypeVar,
    cast,
    overload,
)

from . import _isolated_runtime
from ._isolated_runtime import CallWithArguments, IsolatedCallable
from ._pyroxide import submit_batch, submit_task
from .config import _get_scoped_queue_timeout_ms
from .types import InlineTaskHandle, TaskHandle

__all__ = ["task"]

P = ParamSpec("P")
R = TypeVar("R")


class TaskFunction(Protocol, Generic[P, R]):
    """A function that submits its call to the engine and returns a handle."""

    __wrapped__: Callable[..., Any]

    def __call__(self, *args: P.args, **kwargs: P.kwargs) -> TaskHandle[R]: ...

    def batch(self, payloads: Iterable[Any]) -> list[TaskHandle[R]]:
        """Submits one call per payload, each with a single argument."""
        ...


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
def task(func_or_none: Callable[P, R]) -> TaskFunction[P, R]: ...


@overload
def task(
    func_or_none: Callable[P, R], *, isolated: bool = False
) -> TaskFunction[P, R]: ...


@overload
def task(
    func_or_none: None = None, *, isolated: bool = False
) -> Callable[[Callable[P, R]], TaskFunction[P, R]]: ...


def task(func_or_none: Optional[Callable] = None, *, isolated: bool = False) -> Any:
    """
    Decorator to offload a Python function to the Rust background worker pool.

    Call the decorated function with its normal arguments. It returns a
    ``TaskHandle`` immediately, and the function runs on a background OS thread.
    On a free-threaded CPython build, in-process Python work can execute across
    CPU cores. On regular CPython, ``isolated=True`` uses a separate interpreter
    process and serialized IPC; large serialized frames may use shared memory.

    ``function.batch(payloads)`` submits one single-argument call per payload.

    Inside an isolated worker, calling a task runs it immediately and returns a
    finished handle, because workers do not start engines of their own.

    Args:
        func_or_none: The Python callable to execute.
        isolated: Set to True to run the task in an isolated worker process.
    """

    def decorator(func: Callable) -> Any:
        def picklable_function() -> Callable:
            return func if _registered_original(func) else wrapper

        @functools.wraps(func)
        def wrapper(*args: Any, **kwargs: Any) -> TaskHandle:
            if _isolated_runtime.in_worker:
                return InlineTaskHandle(func, args, kwargs)

            target: Any
            payload: Any
            if len(args) == 1 and not kwargs:
                payload = args[0]
                target = IsolatedCallable(picklable_function()) if isolated else func
            else:
                payload = (args, kwargs)
                target = CallWithArguments(picklable_function() if isolated else func)
            return TaskHandle(
                submit_task(
                    target,
                    payload,
                    isolated=isolated,
                    queue_timeout_ms=_get_scoped_queue_timeout_ms(),
                )
            )

        def batch(payloads: Iterable[Any]) -> list[TaskHandle]:
            payloads = list(payloads)
            if _isolated_runtime.in_worker:
                return [InlineTaskHandle(func, (item,), {}) for item in payloads]

            target: Any = IsolatedCallable(picklable_function()) if isolated else func
            task_ids = submit_batch(
                target,
                payloads,
                isolated=isolated,
                queue_timeout_ms=_get_scoped_queue_timeout_ms(),
            )
            return [TaskHandle(task_id) for task_id in task_ids]

        setattr(wrapper, "__pyroxide_function__", func)
        setattr(wrapper, "batch", batch)
        return wrapper

    return (
        decorator if func_or_none is None else decorator(cast(Callable, func_or_none))
    )
