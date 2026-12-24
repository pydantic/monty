# === popitem() stores its message unquoted, so str() quotes it once ===
try:
    {}.popitem()
    assert False, 'expected KeyError'
except KeyError as e:
    assert str(e) == "'popitem(): dictionary is empty'"
    assert e.args == ('popitem(): dictionary is empty',)

# === set.pop() message is quoted once ===
try:
    set().pop()
    assert False, 'expected KeyError'
except KeyError as e:
    assert str(e) == "'pop from an empty set'"
    assert e.args == ('pop from an empty set',)

# === string key errors keep their repr quoting in str() ===
try:
    {}['missing']
    assert False, 'expected KeyError'
except KeyError as e:
    assert str(e) == "'missing'"
    assert e.args == ('missing',)
