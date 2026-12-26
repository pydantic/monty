name, n = 'Ada', 3.14159
t = t'Hi {name!r}, pi is {n:.2f}!'
print(type(t).__name__)
print(t.strings)
for i in t.interpolations:
    print(i.expression, i.value, i.conversion, repr(i.format_spec))
print([type(part).__name__ for part in t])
