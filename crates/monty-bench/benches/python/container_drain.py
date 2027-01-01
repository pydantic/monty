# Draining a dict and a set from the end, which has to stay linear in their size.

d = dict.fromkeys(range(10_000))
s = set(range(10_000))
while d:
    d.popitem()
while s:
    s.pop()
assert (len(d), len(s)) == (0, 0)
