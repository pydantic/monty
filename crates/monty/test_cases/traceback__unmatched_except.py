# An exception passing through `except` clauses that don't match keeps the
# frames where it was raised, not the last line of the last handler body.
def g():
    raise ValueError('boom')


def f():
    try:
        g()
    except KeyError:
        x = 1
    except TypeError:
        print('never')


f()
"""
TRACEBACK:
Traceback (most recent call last):
  File "traceback__unmatched_except.py", line 16, in <module>
    f()
    ~~~
  File "traceback__unmatched_except.py", line 9, in f
    g()
    ~~~
  File "traceback__unmatched_except.py", line 4, in g
    raise ValueError('boom')
ValueError: boom
"""
