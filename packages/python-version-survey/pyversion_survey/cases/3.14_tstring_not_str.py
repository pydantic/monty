x = 1
t = t'{x}'
print(isinstance(t, str), t == t'{x}')
both = t'a{x}' + t'b'
print(both.strings, len(both.interpolations))
try:
    t'a' + 'b'
except TypeError as e:
    print(type(e).__name__)
