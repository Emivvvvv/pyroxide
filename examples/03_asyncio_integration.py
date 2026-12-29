# -*- coding: utf-8 -*-
import asyncio

from pyroxide import task


@task
def calculate_square(x: int) -> int:
    return x * x


async def main():
    print("--- 3. Asyncio Integration (async/await) Example ---")

    # Await a handle inside asyncio event loops (FastAPI, Tornado, etc.)
    print(f"Async awaited result: {await calculate_square(15)}")

    # Use result_async() to set a deadline
    res = await calculate_square(16).result_async(timeout_sec=2.0)
    print(f"Async result with a deadline: {res}")


if __name__ == "__main__":
    asyncio.run(main())
