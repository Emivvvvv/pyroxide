# -*- coding: utf-8 -*-
import traceback

from pyroxide import task


@task
def divide(numerator: float, denominator: float) -> float:
    return numerator / denominator


if __name__ == "__main__":
    print("--- 4. Traceback Propagation Example ---")

    handle = divide(10, denominator=0)
    try:
        handle.result()
    except ZeroDivisionError as error:
        # The original exception arrives with the frames of the background thread.
        print(f"Caught {type(error).__name__} in the main thread: {error}")
        traceback.print_exception(type(error), error, error.__traceback__)
