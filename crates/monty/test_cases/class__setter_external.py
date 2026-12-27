# /// monty
# call-external = true
# ///
# Setters that suspend on an external call. An assignment statement calls a plain setter
# directly and drops its result on return, so the result must still be dropped after resuming.


class Field:
    def __get__(self, obj, owner):
        return obj.stored

    def __set__(self, obj, value):
        obj.stored = add_ints(value, 1)
        return 'ignored'


class Model:
    field = Field()

    @property
    def size(self):
        return self._size

    @size.setter
    def size(self, value):
        self._size = add_ints(value, 10)
        return 'ignored'


m = Model()
m.size = 1
assert m.size == 11
m.field = 5
assert m.field == 6

# a setter suspending in a loop leaves nothing behind on the stack
for i in range(3):
    m.size = i
    m.field = i
assert (m.size, m.field) == (12, 3)
assert setattr(m, 'size', 7) is None
assert m.size == 17
