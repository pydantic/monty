class Field:
    def __get__(self, obj, owner):
        return 0

    def __set__(self, obj, value):
        raise ValueError(f'bad {value}')


class Model:
    field = Field()

    @property
    def size(self):
        return 0

    @size.setter
    def size(self, value):
        self.field = value


def assign(model):
    model.size = 3


assign(Model())
"""
TRACEBACK:
Traceback (most recent call last):
  File "class__setter_traceback.py", line 25, in <module>
    assign(Model())
    ~~~~~~~~~~~~~~~
  File "class__setter_traceback.py", line 22, in assign
    model.size = 3
    ~~~~~~~~~~
  File "class__setter_traceback.py", line 18, in size
    self.field = value
    ~~~~~~~~~~
  File "class__setter_traceback.py", line 6, in __set__
    raise ValueError(f'bad {value}')
ValueError: bad 3
"""
