# A bare `raise` in a handler re-raises with the original traceback.
def g():
    raise ValueError('boom')


def f():
    try:
        g()
    except ValueError:
        x = 1
        raise


f()
"""
TRACEBACK:
Traceback (most recent call last):
  File "traceback__bare_reraise.py", line 14, in <module>
    f()
    ~~~
  File "traceback__bare_reraise.py", line 8, in f
    g()
    ~~~
  File "traceback__bare_reraise.py", line 3, in g
    raise ValueError('boom')
ValueError: boom
"""
