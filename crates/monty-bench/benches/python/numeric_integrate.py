# Integrates x**3 - 2x over [0, 2] with the midpoint rule, calling `f` once per step.
# The loop is float arithmetic and one call to a small Python function, which is what inlining would remove.


def f(x):
    return x**3 - 2.0 * x


def integrate_f(a, b, n):
    s = 0.0
    dx = (b - a) / n
    for i in range(n):
        s += f(a + (i + 0.5) * dx)
    return s * dx


assert abs(integrate_f(0.0, 2.0, 200_000)) < 1e-9
