"""Python side of isolated execution: calls, results, and exceptions."""

import pickle
import sys
import traceback
from typing import Any, Callable

# Set by the worker entry point. Only that process runs tasks inline; programs
# it starts are ordinary Pyroxide hosts.
in_worker = False


class RemoteTraceback(Exception):
    """Carries a worker's formatted traceback as the cause of an exception."""

    def __init__(self, text: str) -> None:
        super().__init__(text)
        self.text = text

    def __str__(self) -> str:
        return f'\n"""\n{self.text}"""'


class IsolatedCallable:
    """Picklable call that runs a task's original function in the worker.

    Pickle finds a decorated function by its module-level name, which refers to
    the submitting wrapper. This class unwraps it again on the other side.
    """

    def __init__(self, target: Callable) -> None:
        self._target = target

    def __call__(self, payload: Any) -> Any:
        return getattr(self._target, "__pyroxide_function__", self._target)(payload)


class CallWithArguments:
    """Adapts a function to the engine's single-payload call."""

    def __init__(self, function: Callable) -> None:
        self._function = function

    def __call__(self, payload: tuple[tuple, dict]) -> Any:
        args, kwargs = payload
        function = getattr(self._function, "__pyroxide_function__", self._function)
        return function(*args, **kwargs)


def _describe(error: BaseException) -> str:
    try:
        return f"{type(error).__name__}: {error}"
    except Exception:
        return type(error).__name__


def dump_exception(error: BaseException) -> bytes:
    """Serializes an exception, keeping its text if it cannot be pickled."""
    text = "".join(traceback.format_exception(type(error), error, error.__traceback__))
    pickled = None
    if isinstance(error, Exception):
        try:
            pickled = pickle.dumps(error)
            # Some exceptions pickle but fail to load, for example when their
            # __init__ needs more arguments than Exception recorded.
            pickle.loads(pickled)
        except Exception:
            pickled = None
    return pickle.dumps((pickled, _describe(error), text))


def load_exception(data: bytes) -> Exception:
    """Rebuilds an exception from ``dump_exception``."""
    pickled, description, text = pickle.loads(data)
    error = None
    if pickled is not None:
        try:
            error = pickle.loads(pickled)
        except Exception:
            error = None
    if not isinstance(error, Exception):
        error = RuntimeError(description)
    error.__cause__ = RemoteTraceback(text)
    return error


def _flush_output() -> None:
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except Exception:
            pass


def run_task(request: bytes) -> tuple[bool, bytes]:
    """Runs one pickled ``(callable, payload)`` pair and pickles its outcome."""
    try:
        function, payload = pickle.loads(request)
        return True, pickle.dumps(function(payload))
    except BaseException as error:
        return False, dump_exception(error)
    finally:
        # The engine may kill this process later, which would lose the output.
        _flush_output()
