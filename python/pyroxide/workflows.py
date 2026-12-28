# -*- coding: utf-8 -*-
import asyncio
import builtins
from typing import Iterable, List

from pyroxide._pyroxide import TaskCancelledError
from pyroxide.types import TaskHandle

__all__ = ["TaskGroup", "group"]


class FallbackExceptionGroup(Exception):
    def __init__(self, message: str, exceptions: List[Exception]):
        super().__init__(message)
        self.exceptions = exceptions


ExceptionGroup = getattr(builtins, "ExceptionGroup", FallbackExceptionGroup)


class TaskGroup:
    """A collection of tasks that run in parallel and can be managed as a unit."""

    def __init__(self, handles: Iterable[TaskHandle]):
        self.handles = list(handles)

    def __repr__(self) -> str:
        return f"<TaskGroup handles={self.handles} status={self.status}>"

    @property
    def status(self) -> str:
        statuses = [h.status for h in self.handles]
        if "Failed" in statuses:
            return "Failed"
        if "Cancelled" in statuses:
            return "Cancelled"
        if all(s == "Completed" for s in statuses):
            return "Completed"
        return "Running"

    def wait(self):
        """Blocks until all tasks in the group are completed."""
        for h in self.handles:
            h.wait()

    def result(self, consume: bool = True) -> List:
        """Waits for all tasks and returns their results in order."""
        return [h.result(consume=consume) for h in self.handles]

    def cancel(self) -> bool:
        """Cancels all tasks in the group. Returns True if all were successfully cancelled."""
        results = [h.cancel() for h in self.handles]
        return all(results)

    async def __aenter__(self):
        """Enters the asynchronous context manager."""
        return self

    async def __aexit__(self, exc_type, exc_val, exc_tb) -> bool:
        """
        Exits the asynchronous context manager.

        Waits for every task. If the body or a task fails, cancels the other
        tasks and raises the failures as an ``ExceptionGroup``. If the
        surrounding asyncio task is cancelled, cancels the group's tasks and
        lets the cancellation continue without waiting for work that cannot be
        interrupted.
        """
        if exc_val is not None:
            self.cancel()
            if not isinstance(exc_val, Exception):
                return False

        waiters = [
            asyncio.ensure_future(handle.result_async(consume=False))
            for handle in self.handles
        ]
        failures: List[Exception] = []
        cancellations: List[Exception] = []
        pending = set(waiters)
        try:
            while pending:
                done, pending = await asyncio.wait(
                    pending, return_when=asyncio.FIRST_EXCEPTION
                )
                for waiter in done:
                    try:
                        waiter.result()
                    except TaskCancelledError as error:
                        cancellations.append(error)
                    except Exception as error:
                        failures.append(error)
                if failures or cancellations:
                    self.cancel()
        except BaseException:
            self.cancel()
            for waiter in waiters:
                waiter.cancel()
            await asyncio.gather(*waiters, return_exceptions=True)
            raise

        if exc_val is not None:
            if not failures:
                return False
            failures.insert(0, exc_val)

        # Cancelled siblings are a consequence of a failure, not extra failures.
        errors = failures or cancellations
        if errors:
            raise ExceptionGroup("TaskGroup errors", errors)
        return False


def group(handles: Iterable[TaskHandle]) -> TaskGroup:
    """Wraps multiple task handles into a parallel TaskGroup."""
    return TaskGroup(handles)
