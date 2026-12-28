import os

from pyroxide import task


@task(isolated=True)
def square_isolated(x: int) -> int:
    return x * x


def functional_square(x: int) -> int:
    return x * x


functional_square_isolated = task(functional_square, isolated=True)


@task(isolated=True)
def crash_task(dummy: int) -> int:
    os._exit(42)


@task(isolated=True)
def echo_large_payload(payload):
    return payload


@task(isolated=True)
def make_large_response(size):
    return "x" * size


@task(isolated=True)
def get_worker_pid(dummy):
    return os.getpid()


@task(isolated=True)
def delayed_worker_pid(delay_seconds):
    import time

    time.sleep(delay_seconds)
    return os.getpid()


@task(isolated=True)
def report_pid_then_sleep(payload):
    import time

    path, delay_seconds = payload
    temporary_path = f"{path}.tmp-{os.getpid()}"
    with open(temporary_path, "w", encoding="utf-8") as pid_file:
        pid_file.write(str(os.getpid()))
        pid_file.flush()
    os.replace(temporary_path, path)
    time.sleep(delay_seconds)
    return os.getpid()


@task(isolated=True)
def long_isolated_task_helper(x):
    import time

    time.sleep(0.5)
    return x


@task(isolated=True)
def large_payload_task_helper(payload):
    return payload[:100]


class UnpicklableError(Exception):
    """Pickles, but cannot be loaded because __init__ needs two arguments."""

    def __init__(self, code: int, detail: str) -> None:
        super().__init__(f"{code}: {detail}")


@task(isolated=True)
def raise_isolated(kind):
    if kind == "key":
        raise KeyError("missing")
    if kind == "unpicklable":
        raise UnpicklableError(7, "detail")
    if kind == "exit":
        raise SystemExit(3)
    return kind


@task(isolated=True)
def combine_isolated(first, second=0, *, scale=1):
    return (first + second) * scale


@task
def plain_double(value):
    return value * 2


@task
def plain_failure(value):
    raise LookupError(value)


@task(isolated=True)
def call_nested_tasks(value):
    single = plain_double(value).result()
    batch = [handle.result() for handle in plain_double.batch([1, 2])]
    failed = plain_failure("inner")
    try:
        failed.result()
    except LookupError:
        return single, batch, failed.status
    return None


@task(isolated=True)
def run_child_python(code):
    import subprocess
    import sys

    child = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    return child.stdout.strip() or child.stderr


@task(isolated=True)
def print_line(value):
    print(f"line-{value}")
