# Class and instance reads return the same callable, even through a Python class.
text = 'abc'.maketrans
binary = bytes.maketrans
assert text is str.maketrans
assert binary is b'abc'.maketrans
assert text is not binary
assert type(text) is type(len)
assert text.__self__ is binary.__self__ is None
assert text.__module__ == binary.__module__ == 'builtins'
text_repr = repr(text)
assert text_repr.startswith('<built-in method maketrans of type object at 0x')
assert text_repr.endswith('>')
assert int(text_repr.rsplit(' at ', 1)[1][:-1], 16) == id(str)
assert text.__name__ == 'maketrans'
assert text.__qualname__ == 'str.maketrans'
assert binary.__qualname__ == 'bytes.maketrans'
assert not hasattr(text, '__get__')
assert not hasattr(binary, '__get__')
assert hasattr(list.append, '__get__')
assert not hasattr(text, '__objclass__')
assert text('a', 'b') == {97: 98}
assert b'abc'.translate(binary(b'a', b'b')) == b'bbc'


class Translator:
    make = str.maketrans


class Child(Translator):
    pass


child = Child()
assert child.make is text
assert child.make('a', 'b') == {97: 98}
assert super(Child, child).make is text
assert super(Child, child).make('a', 'b') == {97: 98}

# __new__ always takes an explicit class, including when read through super().
allocate = super(Translator, child).__new__
assert allocate is object.__new__ is object().__new__
assert allocate.__self__ is object
assert type(allocate(Child)) is Child


class Custom:
    def __new__(cls, x):
        obj = super().__new__(cls)
        obj.x = x
        return obj


assert Custom.__new__(Custom, 42).x == 42
