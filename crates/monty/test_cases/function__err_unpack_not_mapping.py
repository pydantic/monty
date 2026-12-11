def f(a, b):
    return a + b


f(1, **[2])
# Raise=TypeError('Value after ** must be a mapping, not list')
