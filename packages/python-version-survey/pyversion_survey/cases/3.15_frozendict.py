fd = frozendict(b=2, a=1)
print(fd, fd == {'a': 1, 'b': 2}, hash(fd) == hash(frozendict(a=1, b=2)))
merged = fd | {'c': 3}
print(merged, type(merged).__name__)
try:
    fd['x'] = 1
except TypeError as e:
    print(type(e).__name__)
print(isinstance(fd, dict), {fd: 'key'}[frozendict(a=1, b=2)])
