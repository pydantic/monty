names = ['a', 'b']
print(f"{', '.join(f'{n!r}' for n in names)}")
print(f'{'\n'.join(names)}')
print(f'{f'{f'{1 + 1}'}'}')
