# `findall`, `sub` and `split` with patterns that match empty, so every empty match takes
# the retry for a non-empty match at the same position; once on a `re.compile` pattern,
# which keeps its retry engine, and once through the module functions, whose cached
# patterns build it per scan.

import re

text = ' '.join('item' + str(i) + 'x' * (i % 4) for i in range(300))

pattern = re.compile(r'x*|\d')
total = 0
for _ in range(5):
    total += len(pattern.findall(text))
    total += len(pattern.sub('-', text))
    total += len(re.findall(r'a?|\w', text))
    total += len(re.sub(r'x*', '-', text))
    total += len(re.split(r'\b', text))
assert total == 93_470
