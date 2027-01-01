"""Tasks for test_task_controls.py that isolated workers must be able to import."""

import asyncio
import contextvars
import os
import subprocess
import sys
import time
from pathlib import Path

import pyroxide
from pyroxide import task

request_id: contextvars.ContextVar = contextvars.ContextVar("request_id", default=None)


@task(isolated=True, timeout=0.5)
def sleep_with_timeout(seconds):
    time.sleep(seconds)
    return os.getpid()


@task(isolated=True, timeout=1.5)
def start_program_and_hang(pid_file):
    program = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(60)"],
    )
    Path(pid_file).write_text(str(program.pid))
    time.sleep(60)


@task(isolated=True, timeout=0.5)
def report_without_pause(_):
    while True:
        pyroxide.report_progress("busy")


@task(isolated=True)
def worker_pid(_):
    return os.getpid()


@task(isolated=True, memory_limit_bytes=300 * 1024 * 1024)
def use_memory(megabytes):
    block = bytearray(megabytes * 1024 * 1024)
    block[::4096] = b"x" * len(block[::4096])
    time.sleep(0.2)
    return os.getpid()


leftovers = []


@task(isolated=True)
def leave_memory_behind(megabytes):
    leftovers.append(b"x" * (megabytes * 1024 * 1024))
    return os.getpid()


@task(isolated=True, retries=2, retry_on=pyroxide.WorkerCrashedError)
def crash_until_third_attempt(path):
    attempts = Path(path)
    with attempts.open("a") as stream:
        stream.write("x")
    if attempts.stat().st_size < 3:
        os._exit(7)
    return attempts.stat().st_size


@task(isolated=True, retries=1)
def nested_retry(path):
    inner = task(fail_once, retries=1)
    return inner(path).result()


def fail_once(path):
    marker = Path(path)
    if not marker.exists():
        marker.touch()
        raise ConnectionError("first attempt")
    return "recovered"


@task(isolated=True)
def isolated_progress(release):
    pyroxide.report_progress({"done": 1, "total": 2})
    while not os.path.exists(release):
        time.sleep(0.01)
    return "finished"


@task(isolated=True)
async def isolated_async(value):
    await asyncio.sleep(0)
    return value + await_nested(value)


def await_nested(value):
    @task
    async def nested(inner):
        await asyncio.sleep(0)
        return inner * 10

    return nested(value).result()


@task(isolated=True)
def isolated_context(_):
    return request_id.get()
