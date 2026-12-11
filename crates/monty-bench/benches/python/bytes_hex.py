# /// monty
# [bench]
# limits = true
# ///

data = bytes(range(256)) * 16
for _ in range(1000):
    result = data.hex()
assert bytes.fromhex(result) == data
