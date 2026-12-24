import copy

try:
    {}['missing']
except KeyError as e:
    copied = copy.deepcopy(e)

raise copied
"""
TRACEBACK:
Traceback (most recent call last):
  File "keyerror__deepcopy.py", line 8, in <module>
    raise copied
KeyError: 'missing'
"""
