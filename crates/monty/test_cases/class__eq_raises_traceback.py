class P:
    def __eq__(self, other):
        raise ValueError('eq failed')


def check(a):
    return a == 1


check(P())
"""
TRACEBACK:
Traceback (most recent call last):
  File "class__eq_raises_traceback.py", line 10, in <module>
    check(P())
    ~~~~~~~~~~
  File "class__eq_raises_traceback.py", line 7, in check
    return a == 1
           ~~~~~~
  File "class__eq_raises_traceback.py", line 3, in __eq__
    raise ValueError('eq failed')
ValueError: eq failed
"""
