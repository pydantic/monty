def loud(x):
    print('evaluating', x)
    return x


def g(a: loud('A')) -> loud('R'):
    pass


print('defined')
print(g.__annotations__)
print(g.__annotations__)
