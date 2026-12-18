# /// monty
# run-async = true
# ///
async def foo():
    return 1


await asyncio.wait_for(foo(), 1)  # pyright: ignore
"""
TRACEBACK:
Traceback (most recent call last):
  File "async__not_imported.py", line 8, in <module>
    await asyncio.wait_for(foo(), 1)  # pyright: ignore
          ~~~~~~~
NameError: name 'asyncio' is not defined. Did you forget to import 'asyncio'?
"""
