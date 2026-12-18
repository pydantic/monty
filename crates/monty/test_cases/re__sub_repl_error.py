import re


def repl(match):
    raise ValueError(match.group())


re.compile('a').sub(repl, 'xa')
"""
TRACEBACK:
Traceback (most recent call last):
  File "re__sub_repl_error.py", line 8, in <module>
    re.compile('a').sub(repl, 'xa')
    ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
  File "re__sub_repl_error.py", line 5, in repl
    raise ValueError(match.group())
ValueError: a
"""
