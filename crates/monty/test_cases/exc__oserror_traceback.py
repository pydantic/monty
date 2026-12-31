raise PermissionError(13, 'denied', 'a.txt')
"""
TRACEBACK:
Traceback (most recent call last):
  File "exc__oserror_traceback.py", line 1, in <module>
    raise PermissionError(13, 'denied', 'a.txt')
PermissionError: [Errno 13] denied: 'a.txt'
"""
