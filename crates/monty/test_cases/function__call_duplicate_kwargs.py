# /// monty
# cpython-main-module = true
# ///
def f(**kwargs):
    pass


f(**{'x': 1}, **{'x': 2})
# Raise=TypeError("__main__.f() got multiple values for keyword argument 'x'")
