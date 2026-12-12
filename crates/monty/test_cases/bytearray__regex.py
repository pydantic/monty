import re

data = bytearray(b'abc')
match = re.search(b'(bc)', data)
assert match is not None and match.string is data
assert re.findall(b'[ab]', data) == [b'a', b'b']
assert re.sub(b'b', bytearray(b'x'), data) == b'axc'
assert type(re.sub(b'x', b'y', data)) is bytes
assert type(re.escape(data)) is bytes
data[1] = 68
assert match.group() == b'Dc'
data.clear()
assert match.span() == (1, 3)
assert match.groups() == (b'',)
assert match.group() == b''
assert "match=b''" in repr(match)
data.extend(b'xyz')
assert match.group() == b'yz'
whole = re.fullmatch(b'.+', data)
assert whole is not None and type(whole.group()) is bytes
