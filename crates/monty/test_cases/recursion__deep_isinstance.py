# /// monty
# gc-interval = 200
# ///

from collections import namedtuple

# Test that isinstance() with deeply-nested classinfo tuples raises
# RecursionError instead of overflowing the Rust stack.

# === Deeply nested classinfo tuple ===
classinfo = (int,)
for _ in range(10000):
    classinfo = (classinfo,)

try:
    result = isinstance(1, classinfo)
    assert result == True
except RecursionError:
    pass  # acceptable when depth guard triggers

# === Mismatch through deep nesting ===
classinfo2 = (str,)
for _ in range(10000):
    classinfo2 = (classinfo2,)

try:
    result2 = isinstance(1, classinfo2)
    assert result2 == False
except RecursionError:
    pass  # acceptable when depth guard triggers

# === Deeply nested named tuples ===
Box = namedtuple('Box', 'item')
classinfo3 = Box(str)
for _ in range(10000):
    classinfo3 = Box(classinfo3)

for check, arg in [(isinstance, 1), (issubclass, int)]:
    try:
        assert check(arg, classinfo3) == False
    except RecursionError:
        pass  # acceptable when depth guard triggers
