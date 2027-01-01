# -*- coding: utf-8 -*-
import time

from pyroxide import TaskTimeoutError, as_completed, report_progress, task


@task(isolated=True, timeout=1)
def hang() -> None:
    time.sleep(60)


@task(max_concurrency=2)
def query(number: int) -> int:
    time.sleep(0.1)
    return number


attempts = 0


@task(retries=2, retry_delay=0.1, retry_on=ConnectionError)
def flaky() -> str:
    global attempts
    attempts += 1
    if attempts < 3:
        raise ConnectionError("try again")
    return f"succeeded on attempt {attempts}"


@task(isolated=True)
def count_to(total: int) -> int:
    for number in range(1, total + 1):
        time.sleep(0.05)
        report_progress(f"{number}/{total}")
    return total


if __name__ == "__main__":
    print("--- 11. Limits, Retries, and Progress Example ---")

    try:
        hang().result()
    except TaskTimeoutError as error:
        print(f"Time limit: {error}")

    print(f"Retry: {flaky().result()}")

    counting = count_to(10)
    while counting.status in ("Pending", "Running"):
        print(f"Progress: {counting.progress}")
        time.sleep(0.2)
    print(f"Counted to {counting.result()}")

    # Only two of these run at once.
    handles = [query(number) for number in range(6)]
    print("As completed:", [handle.result() for handle in as_completed(handles)])

    # The input may be larger than the queue.
    print("Sum over a map:", sum(query.map(range(10))))
