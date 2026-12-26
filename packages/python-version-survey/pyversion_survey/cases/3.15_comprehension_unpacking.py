rows = [[1, 2], [], [3, 1]]
print([*r for r in rows])
print(sorted({*r for r in rows}))
ds = [{'a': 1, 'b': 2}, {'b': 3}]
print({**d for d in ds})
print(list((*r for r in rows if r)))
