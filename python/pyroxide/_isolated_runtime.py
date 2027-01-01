"""Python side of isolated execution: calls, results, and exceptions."""

import os
import pickle
import runpy
import sys
import traceback
from types import ModuleType
from typing import Any, Callable

from ._task_calls import call_task_function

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


def _main_module_reference() -> tuple[str, str]:
    """Describes how another process can load this program's main module."""
    main = sys.modules["__main__"]
    # A class that a worker sends back belongs to its copy of the main module.
    sys.modules.setdefault("__mp_main__", main)
    spec = getattr(main, "__spec__", None)
    if spec is not None and spec.name:
        return "module", spec.name
    path = getattr(main, "__file__", None)
    if path is None or not os.path.isfile(path):
        raise RuntimeError(
            "An isolated task defined in an interactive session cannot be loaded "
            "by its worker. Define it in a module and import it."
        )
    return "path", os.path.abspath(path)


def _load_main_module(kind: str, location: str) -> Any:
    """Loads the submitting program's main module into this worker, once.

    This follows ``multiprocessing``: the module runs under another name, so code
    below ``if __name__ == "__main__":`` does not run again.
    """
    loaded = sys.modules.get("__mp_main__")
    if loaded is None:
        loaded = ModuleType("__mp_main__")
        if kind == "module":
            content = runpy.run_module(
                location, run_name="__mp_main__", alter_sys=True
            )
        else:
            content = runpy.run_path(location, run_name="__mp_main__")
        loaded.__dict__.update(content)
        sys.modules["__main__"] = sys.modules["__mp_main__"] = loaded
    return loaded


class IsolatedCallable:
    """Picklable call that runs a task's original function in the worker.

    Pickle finds a decorated function by its module-level name, which refers to
    the submitting wrapper. This class unwraps it again on the other side.

    It has no pickling methods of its own on purpose. The engine pickles on a
    thread without a Python frame, and the first frame there is not free.
    """

    def __init__(self, target: Callable, spread: bool) -> None:
        self._target = target
        self._spread = spread

    @property
    def task_name(self) -> str:
        return getattr(self._target, "__qualname__", repr(self._target))

    def __call__(self, payload: Any) -> Any:
        function = getattr(self._target, "__pyroxide_function__", self._target)
        args, kwargs = payload if self._spread else ((payload,), {})
        return call_task_function(function, args, kwargs)


class _MainModuleCallable(IsolatedCallable):
    """A call to a function that the main module defines.

    The worker's own main module is a different one, so it loads the caller's.
    """

    def __reduce__(self) -> tuple:
        name = self._target.__qualname__
        return _load_from_main, (_main_module_reference(), name, self._spread)


def _load_from_main(
    reference: tuple[str, str], qualname: str, spread: bool
) -> IsolatedCallable:
    target: Any = _load_main_module(*reference)
    for component in qualname.split("."):
        target = getattr(target, component)
    return IsolatedCallable(target, spread)


def isolated_callable(target: Callable, spread: bool) -> IsolatedCallable:
    """Wraps a task function for the trip to an isolated worker."""
    if getattr(target, "__module__", None) == "__main__":
        return _MainModuleCallable(target, spread)
    return IsolatedCallable(target, spread)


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
