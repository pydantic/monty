# /// monty
# [bench]
# limits = true
# ///

text = 'ab' * 2048
expected = 'xb' * 2048
for _ in range(1000):
    result = text.replace('a', 'x')
assert result == expected
