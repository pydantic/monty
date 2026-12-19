type Pair = tuple[Item, Item]


class Item:
    pass


print(type(Pair).__name__, Pair.__name__)
print(Pair.__value__)
