# /// monty
# call-external = true
# ///
# A direct method call can suspend while binding a metaclass descriptor.


class Meta(type):
    @property
    def __class_getitem__(cls):
        result = add_ints(40, 2)
        return lambda key: (cls, key, result)


class C(metaclass=Meta):
    pass


hook = C.__class_getitem__
assert hook(1) == (C, 1, 42)
assert C.__class_getitem__(2) == (C, 2, 42)
