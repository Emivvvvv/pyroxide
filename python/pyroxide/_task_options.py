"""Validation of the settings that task decorators accept."""

import math
import time
from typing import Any, Callable, Optional, Union

from ._pyroxide import TaskOptions

ExceptionTypes = Union[type[Exception], tuple[type[Exception], ...]]


def _milliseconds(value: Any, name: str, *, minimum: int) -> int:
    if (
        isinstance(value, bool)
        or not isinstance(value, (int, float))
        or not math.isfinite(value)
        or value < 0
        or (minimum and value == 0)
    ):
        kind = "positive" if minimum else "non-negative"
        raise ValueError(f"{name} must be a {kind} number of seconds")
    return max(minimum, round(value * 1000))


def _positive_int(value: Any, name: str) -> int:
    if type(value) is not int or value < 1:
        raise ValueError(f"{name} must be a positive integer")
    return value


def _worker_limits(
    isolated: bool, timeout: Optional[float], memory_limit_bytes: Optional[int]
) -> dict[str, int]:
    limits = {}
    if timeout is not None:
        limits["timeout_ms"] = _milliseconds(timeout, "timeout", minimum=1)
    if memory_limit_bytes is not None:
        limits["memory_limit_bytes"] = _positive_int(
            memory_limit_bytes, "memory_limit_bytes"
        )
    if limits and not isolated:
        raise ValueError(
            "timeout and memory_limit_bytes need isolated=True, because only a "
            "separate process can be stopped safely"
        )
    return limits


def worker_limits(
    isolated: bool, timeout: Optional[float], memory_limit_bytes: Optional[int]
) -> Optional[TaskOptions]:
    """Builds the options of a native task, or None if it has no limits."""
    limits = _worker_limits(isolated, timeout, memory_limit_bytes)
    return TaskOptions(**limits) if limits else None


class RetryRule:
    """When a failed Python task runs again."""

    def __init__(self, retries: int, retry_delay: float, retry_on: Any) -> None:
        if type(retries) is not int or not 0 <= retries <= 2**31:
            raise ValueError("retries must be a non-negative integer")
        self.retries = retries
        self.delay_ms = _milliseconds(retry_delay, "retry_delay", minimum=0)
        classes = retry_on if isinstance(retry_on, tuple) else (retry_on,)
        if not classes or not all(
            isinstance(item, type) and issubclass(item, Exception) for item in classes
        ):
            raise TypeError("retry_on must be an exception class or a tuple of them")
        self.retry_on = classes

    def call(self, function: Callable[[], Any]) -> Any:
        """Applies the rule to a call that runs without an engine."""
        for retry in range(self.retries):
            try:
                return function()
            except self.retry_on:
                time.sleep(self.delay_ms / 1000 * 2**retry)
        return function()


def python_task_options(
    isolated: bool,
    timeout: Optional[float],
    memory_limit_bytes: Optional[int],
    max_concurrency: Optional[int],
    retry: RetryRule,
) -> Optional[TaskOptions]:
    """Builds the options of a Python task, or None if all have their defaults."""
    options: dict[str, Any] = dict(_worker_limits(isolated, timeout, memory_limit_bytes))
    if max_concurrency is not None:
        options["max_concurrency"] = _positive_int(max_concurrency, "max_concurrency")
    if retry.retries:
        options["retry"] = (retry.retries, retry.delay_ms, retry.retry_on)
    return TaskOptions(**options) if options else None
