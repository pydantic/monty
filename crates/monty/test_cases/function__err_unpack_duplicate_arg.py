# /// monty
# cpython-main-module = true
# ///
def f(a, b):
    return a + b


f(a=1, **{'a': 2})
# Raise=TypeError("__main__.f() got multiple values for keyword argument 'a'")
