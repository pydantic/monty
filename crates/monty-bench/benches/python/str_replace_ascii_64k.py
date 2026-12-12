# /// monty
# [bench]
# limits = true
# ///

text = 'ab' * 32768
expected = 'xb' * 32768
for _ in range(1000):
    result = text.replace('a', 'x')
assert result == expected
