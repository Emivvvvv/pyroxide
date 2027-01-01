"""WebAssembly registration, task decoration, and proxy implementation."""

import functools
from typing import Any

from ._pyroxide import register_wasm_module, submit_wasm_batch, submit_wasm_task
from ._task_calls import add_submission_methods
from .config import (
    _get_scoped_queue_timeout_ms,
    _get_scoped_wasm_memory_limit_bytes,
    _get_scoped_wasm_timeout_ms,
)
from .types import TaskHandle


def register_wasm(module_name: str, wasm_bytes: bytes):
    """
    Registers a pre-compiled WebAssembly module in the global registry.
    """
    register_wasm_module(module_name, wasm_bytes)


def register_wasm_wat(module_name: str, wat_str: str):
    """
    Registers a WebAssembly module from WAT text format.
    """
    from ._pyroxide import register_wasm_wat as reg_wat

    reg_wat(module_name, wat_str)


def _submit_one(
    module_name: str, func_name: str, payload: Any, isolated: bool
) -> TaskHandle:
    task_id = submit_wasm_task(
        module_name,
        func_name,
        payload,
        isolated=isolated,
        wasm_memory_limit_bytes=_get_scoped_wasm_memory_limit_bytes(),
        wasm_timeout_ms=_get_scoped_wasm_timeout_ms(),
        queue_timeout_ms=_get_scoped_queue_timeout_ms(),
    )
    return TaskHandle(task_id)


def _submit_many(
    module_name: str, func_name: str, payloads: list, isolated: bool
) -> list[TaskHandle]:
    task_ids = submit_wasm_batch(
        module_name,
        func_name,
        payloads,
        isolated=isolated,
        wasm_memory_limit_bytes=_get_scoped_wasm_memory_limit_bytes(),
        wasm_timeout_ms=_get_scoped_wasm_timeout_ms(),
        queue_timeout_ms=_get_scoped_queue_timeout_ms(),
    )
    return [TaskHandle(task_id) for task_id in task_ids]


def wasm_task(module_name: str, func_name: str = "run", *, isolated: bool = False):
    """
    Decorator to submit string or byte payloads to be processed by a registered WASM module.

    The decorated function also has ``.batch(payloads)``, ``.map(payloads)``, and
    ``.submit_async(payload)``, like the functions that ``@task`` creates.
    """

    def decorator(func):
        @functools.wraps(func)
        def wrapper(payload) -> TaskHandle:
            return _submit_one(module_name, func_name, payload, isolated)

        def batch(payloads: list) -> list[TaskHandle]:
            return _submit_many(module_name, func_name, payloads, isolated)

        setattr(wrapper, "batch", batch)
        add_submission_methods(wrapper, isolated=isolated)
        return wrapper

    return decorator


class WasmProxy:
    """A proxy representing a registered WebAssembly module."""

    def __init__(self, module_name: str, isolated: bool = False):
        self._module_name = module_name
        self._isolated = isolated

    def __getattr__(self, func_name: str):
        def wasm_method(payload) -> TaskHandle:
            return _submit_one(self._module_name, func_name, payload, self._isolated)

        def wasm_batch(payloads: list) -> list[TaskHandle]:
            return _submit_many(self._module_name, func_name, payloads, self._isolated)

        setattr(wasm_method, "batch", wasm_batch)
        add_submission_methods(wasm_method, isolated=self._isolated)
        return wasm_method


def load_wasm(
    module_name: str,
    *,
    generate_stubs: bool = False,
    isolated: bool = False,
) -> WasmProxy:
    """
    Loads a registered WebAssembly (WASM) module and returns an object-oriented proxy
    allowing direct invocation of any exported WASM function on the background worker pool.
    """
    proxy_class_name = f"{module_name.capitalize()}WasmProxy"
    ProxyClass = type(proxy_class_name, (WasmProxy,), {})
    proxy = ProxyClass(module_name, isolated=isolated)
    if generate_stubs:
        from pyroxide.stubs import generate_stubs as run_gen

        run_gen(module_name, library_type="wasm")
    return proxy

