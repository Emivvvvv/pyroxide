"""Native compiler discovery, locking, caching, and invocation."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Dict, Mapping, Optional, Union

from ._pyroxide import register_dylib

__all__ = [
    "CompilerNotFoundError",
    "CrossProcessLock",
    "compile_c",
    "compile_rust",
    "compile_zig",
]

_compile_lock = threading.Lock()

if sys.platform == "win32":
    import msvcrt

    def _try_lock(fd: int) -> bool:
        os.lseek(fd, 0, os.SEEK_SET)
        try:
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
        except OSError:
            return False
        return True

    def _unlock(fd: int) -> None:
        os.lseek(fd, 0, os.SEEK_SET)
        msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)

else:
    import fcntl

    def _try_lock(fd: int) -> bool:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        return True

    def _unlock(fd: int) -> None:
        fcntl.flock(fd, fcntl.LOCK_UN)


def _cache_dir() -> str:
    configured = os.environ.get("PYROXIDE_CACHE_DIR")
    return os.path.abspath(os.path.expanduser(configured or "~/.pyroxide/cache"))


def _compiler_timeout_seconds() -> float:
    try:
        timeout = float(os.environ.get("PYROXIDE_COMPILER_TIMEOUT_SEC", "300"))
    except ValueError:
        timeout = 300.0
    return timeout if timeout > 0 else 300.0


def _acquire_compilation_locks(lock: "CrossProcessLock") -> None:
    _compile_lock.acquire()
    try:
        lock.acquire()
    except BaseException:
        _compile_lock.release()
        raise


def _library_extension() -> str:
    return {"darwin": "dylib", "win32": "dll"}.get(sys.platform, "so")


def _library_name(name: str) -> str:
    prefix = "" if sys.platform == "win32" else "lib"
    return f"{prefix}{name}.{_library_extension()}"


def _publish_library(compiled_path: str, cache_dir: str, name: str, build: object) -> str:
    """Copies a library into the cache under a name unique to its build inputs.

    Applications share the cache, so a name alone could refer to other code.
    """
    digest = hashlib.sha256(repr(build).encode()).hexdigest()[:16]
    lib_name = _library_name(f"{name}-{digest}")
    os.makedirs(cache_dir, exist_ok=True)
    dest_path = os.path.join(cache_dir, lib_name)
    fd, temp_path = tempfile.mkstemp(prefix=f".{lib_name}.", dir=cache_dir)
    os.close(fd)
    try:
        shutil.copy2(compiled_path, temp_path)
        os.replace(temp_path, dest_path)
    finally:
        try:
            os.unlink(temp_path)
        except FileNotFoundError:
            pass
    return dest_path


class CrossProcessLock:
    """An exclusive file lock that the operating system releases on exit.

    Args:
        lock_path: Lock file to create. It is left in place after release.
        timeout: Seconds to wait, or None to wait until the holder finishes.
    """

    def __init__(self, lock_path: str, timeout: Optional[float] = None):
        self.lock_path = lock_path
        self.timeout = timeout
        self._fd: Optional[int] = None

    @property
    def locked(self) -> bool:
        return self._fd is not None

    def acquire(self) -> bool:
        os.makedirs(os.path.dirname(self.lock_path) or ".", exist_ok=True)
        fd = os.open(self.lock_path, os.O_RDWR | os.O_CREAT, 0o600)
        deadline = None if self.timeout is None else time.monotonic() + self.timeout
        try:
            while not _try_lock(fd):
                if deadline is not None and time.monotonic() >= deadline:
                    raise TimeoutError(
                        f"Timeout waiting for compilation lock at {self.lock_path}"
                    )
                time.sleep(0.05)
        except BaseException:
            os.close(fd)
            raise
        self._fd = fd
        return True

    def release(self) -> None:
        if self._fd is not None:
            fd, self._fd = self._fd, None
            _unlock(fd)
            os.close(fd)


class CompilerNotFoundError(RuntimeError):
    """Raised when a required compiler binary (cargo, gcc, clang, zig) is missing from PATH."""

    pass


def _verify_compiler(binary: str) -> None:
    """Checks if the required compiler binary is available on the system PATH."""
    if not shutil.which(binary):
        raise CompilerNotFoundError(
            f"Required compiler system binary '{binary}' is not found on your PATH. "
            "Please install the compiler toolchain or use pre-compiled binaries."
        )


def _check_compilation_enabled() -> None:
    if os.environ.get("PYROXIDE_DISABLE_COMPILATION") in ("1", "true", "TRUE"):
        raise PermissionError("On-the-fly compilation is disabled in this environment.")


def _dependency_spec(spec: Union[str, Dict[str, Any]]) -> str:
    """Formats a version or a table such as ``{"version": "1", "features": [...]}``."""
    if isinstance(spec, dict):
        # JSON scalars and string arrays are also valid TOML values.
        fields = (f"{key} = {json.dumps(value)}" for key, value in spec.items())
        return "{ " + ", ".join(fields) + " }"
    return json.dumps(spec)


def compile_rust(
    name: str,
    source_code: str,
    dependencies: Optional[Mapping[str, Union[str, Dict[str, Any]]]] = None,
) -> str:
    """
    Compiles Rust source code on-the-fly into a dynamic shared library (.so / .dylib / .dll),
    and registers it with the Pyroxide background broker for GIL-free execution.

    The compilation is handled automatically by invoking ``cargo build --release`` inside
    a temporary directory. The user does not need to install or configure anything beyond
    having a working Rust toolchain (``rustc`` + ``cargo``).

    Args:
        name: Unique name for the dylib. Used to reference it in ``@dylib_task``.
        source_code: Raw Rust source code string. Must export two C-compatible symbols:

            - ``pyroxide_plugin_run(ptr, len, out_len) -> *mut u8``
            - ``pyroxide_plugin_free(ptr, len)``
        dependencies: Optional dict of Cargo dependencies, e.g. ``{"serde": "1.0"}`` or
            ``{"serde": {"version": "1.0", "features": ["derive"]}}``.

    Returns:
        Absolute path to the compiled shared library file.

    Raises:
        RuntimeError: If the Cargo compilation fails.
        FileNotFoundError: If the compiled library binary is not found after build.

    Example:
        >>> compile_rust("my_lib", RUST_SOURCE_CODE)
        >>> @dylib_task("my_lib")
        ... def process(payload): pass
        >>> handle = process("hello")
        >>> print(handle.result())
    """
    _check_compilation_enabled()
    _verify_compiler("cargo")

    cache_dir = _cache_dir()
    lock_path = os.path.join(cache_dir, "compile.flock")
    lock = CrossProcessLock(lock_path)
    _acquire_compilation_locks(lock)

    temp_dir = tempfile.mkdtemp(prefix=f"pyroxide_dylib_{name}_")
    try:
        # Run cargo init
        subprocess.run(
            ["cargo", "init", "--lib", "--name", name],
            cwd=temp_dir,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=_compiler_timeout_seconds(),
        )

        cargo_toml_path = os.path.join(temp_dir, "Cargo.toml")
        with open(cargo_toml_path, "r") as f:
            cargo_content = f.read()

        # Force Edition 2021 to prevent newer Rust 2024 edition strict compiler errors
        cargo_content = cargo_content.replace('edition = "2024"', 'edition = "2021"')

        # Add cdylib configuration
        cargo_content += '\n[lib]\ncrate-type = ["cdylib"]\n'

        # Add dependencies
        if dependencies:
            # ``cargo init`` already wrote an empty [dependencies] table.
            entries = "".join(
                f"{crate} = {_dependency_spec(spec)}\n"
                for crate, spec in dependencies.items()
            )
            cargo_content = cargo_content.replace(
                "[dependencies]\n", f"[dependencies]\n{entries}", 1
            )

        with open(cargo_toml_path, "w") as f:
            f.write(cargo_content)

        # Write Rust source code to src/lib.rs
        lib_rs_path = os.path.join(temp_dir, "src", "lib.rs")
        with open(lib_rs_path, "w") as f:
            f.write(source_code)

        # Run cargo build in release mode
        res = subprocess.run(
            ["cargo", "build", "--release"],
            cwd=temp_dir,
            capture_output=True,
            text=True,
            timeout=_compiler_timeout_seconds(),
        )
        if res.returncode != 0:
            raise RuntimeError(f"Cargo build failed:\n{res.stderr}\n{res.stdout}")

        # Find compiled library
        lib_name = _library_name(name)

        compiled_path = os.path.join(temp_dir, "target", "release", lib_name)
        if not os.path.exists(compiled_path):
            raise FileNotFoundError(f"Compiled library not found at: {compiled_path}")

        # Copy to persistent cache directory
        dest_path = _publish_library(
            compiled_path, cache_dir, name, ("rust", source_code, dependencies)
        )

        # Register dylib with the Rust core engine
        register_dylib(name, dest_path)
        return dest_path

    except Exception as e:
        raise RuntimeError(f"Failed to compile dylib '{name}' via Cargo: {e}") from e
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
        lock.release()
        _compile_lock.release()


def compile_c(name: str, source_code: str) -> str:
    """
    Compiles C source code on-the-fly into a dynamic shared library (.so / .dylib / .dll),
    and registers it with the Pyroxide background broker for GIL-free execution.

    Args:
        name: Unique name for the library. Used to reference it in @dylib_task.
        source_code: Raw C source code string. Must export two functions:
            - ``pyroxide_plugin_run(ptr, len, out_len) -> uint8_t*``
            - ``pyroxide_plugin_free(ptr, len)``
    """
    _check_compilation_enabled()
    cc = os.environ.get("CC", "clang" if sys.platform == "darwin" else "gcc")
    _verify_compiler(cc)

    cache_dir = _cache_dir()
    lock_path = os.path.join(cache_dir, "compile.flock")
    lock = CrossProcessLock(lock_path)
    _acquire_compilation_locks(lock)

    temp_dir = tempfile.mkdtemp(prefix=f"pyroxide_c_{name}_")
    try:
        src_path = os.path.join(temp_dir, f"{name}.c")
        with open(src_path, "w") as f:
            f.write(source_code)
        lib_name = _library_name(name)
        compiled_path = os.path.join(temp_dir, lib_name)

        cmd = [cc, "-O2", "-shared", "-o", compiled_path, "-fPIC", src_path]
        res = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=_compiler_timeout_seconds(),
        )
        if res.returncode != 0:
            raise RuntimeError(f"C compilation failed:\n{res.stderr}\n{res.stdout}")

        if not os.path.exists(compiled_path):
            raise FileNotFoundError(f"Compiled C library not found at: {compiled_path}")

        # Copy to persistent cache directory
        dest_path = _publish_library(
            compiled_path, cache_dir, name, ("c", cc, source_code)
        )

        register_dylib(name, dest_path)
        return dest_path

    except Exception as e:
        raise RuntimeError(f"Failed to compile C library '{name}': {e}") from e
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
        lock.release()
        _compile_lock.release()


def compile_zig(name: str, source_code: str) -> str:
    """
    Compiles Zig source code on-the-fly into a dynamic shared library (.so / .dylib / .dll),
    and registers it with the Pyroxide background broker for GIL-free execution.

    Args:
        name: Unique name for the library. Used to reference it in @dylib_task.
        source_code: Raw Zig source code string. Must export two functions:
            - ``pyroxide_plugin_run(ptr, len, out_len) -> [*]u8``
            - ``pyroxide_plugin_free(ptr, len)``
    """
    _check_compilation_enabled()
    _verify_compiler("zig")

    cache_dir = _cache_dir()
    lock_path = os.path.join(cache_dir, "compile.flock")
    lock = CrossProcessLock(lock_path)
    _acquire_compilation_locks(lock)

    temp_dir = tempfile.mkdtemp(prefix=f"pyroxide_zig_{name}_")
    try:
        src_path = os.path.join(temp_dir, f"{name}.zig")
        with open(src_path, "w") as f:
            f.write(source_code)

        # Compiles dynamic library. Zig build-lib generates output in cwd
        cmd = ["zig", "build-lib", "-dynamic", "-O", "ReleaseFast", src_path]
        res = subprocess.run(
            cmd,
            cwd=temp_dir,
            capture_output=True,
            text=True,
            timeout=_compiler_timeout_seconds(),
        )
        if res.returncode != 0:
            raise RuntimeError(f"Zig compilation failed:\n{res.stderr}\n{res.stdout}")

        lib_name = _library_name(name)

        compiled_path = os.path.join(temp_dir, lib_name)
        if not os.path.exists(compiled_path):
            raise FileNotFoundError(
                f"Compiled Zig library not found at: {compiled_path}"
            )

        # Copy to persistent cache directory
        dest_path = _publish_library(
            compiled_path, cache_dir, name, ("zig", source_code)
        )

        register_dylib(name, dest_path)
        return dest_path

    except Exception as e:
        raise RuntimeError(f"Failed to compile Zig library '{name}': {e}") from e
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
        lock.release()
        _compile_lock.release()

