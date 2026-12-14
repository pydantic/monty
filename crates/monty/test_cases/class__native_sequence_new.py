class Items(list):  # pyright: ignore[reportMissingTypeArgument]  # Exercise the native base directly.
    def __new__(cls, values):
        result = super().__new__(cls, values)
        assert not result
        return result

    def __init__(self, values):
        super().__init__(values)


class Text(str):
    def __new__(cls, text):
        return super().__new__(cls, text.upper())


items = Items([1, 2])
assert type(items) is Items and items == [1, 2]
allocate_list = super(Items, items).__new__
assert allocate_list is list.__new__
empty = allocate_list(Items, [3])
assert type(empty) is Items and not empty

text = Text('abc')
assert type(text) is Text and text == 'ABC'
allocate_str = super(Text, text).__new__
assert allocate_str is str.__new__
original = allocate_str(Text, 'abc')
assert type(original) is Text and original == 'abc'
assert text.maketrans is str.maketrans
