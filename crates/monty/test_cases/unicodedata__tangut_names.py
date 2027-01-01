import re
import unicodedata

# Tangut ideograph names are derived from the code point, in two blocks.
for code in (0x17000, 0x187FF, 0x18D00, 0x18D1E):
    name = f'TANGUT IDEOGRAPH-{code:X}'
    assert unicodedata.name(chr(code)) == name
    assert unicodedata.lookup(name) == chr(code)

assert unicodedata.lookup('tangut ideograph-18d00') == chr(0x18D00)

# outside the blocks, or not spelled as `name()` returns it
for bad in (
    'TANGUT IDEOGRAPH-16FFF',
    'TANGUT IDEOGRAPH-18800',
    'TANGUT IDEOGRAPH-18D1F',
    'TANGUT IDEOGRAPH-017000',
    'TANGUT IDEOGRAPH-+7000',
    'TANGUT IDEOGRAPH-',
    'TANGUT IDEOGRAPH-1700é',
):
    try:
        unicodedata.lookup(bad)
        assert False, f'expected KeyError for {bad!r}'
    except KeyError as exc:
        assert exc.args[0] == f"undefined character name '{bad}'"

# the `namereplace` error handler and regex `\N{...}` use the same names
assert chr(0x17000).encode('ascii', 'namereplace') == b'\\N{TANGUT IDEOGRAPH-17000}'
assert re.match(r'\N{TANGUT IDEOGRAPH-17000}', chr(0x17000))
