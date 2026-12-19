class Box[T = int]:
    pass


def f[U]():
    pass


(T,) = Box.__type_params__
print(T.__default__, T.has_default())
(U,) = f.__type_params__
print(U.has_default(), U.__default__)
