# Leak checks for `StringIO` and `BytesIO`: their buffers are plain Rust data, so
# the risk is in the methods that take, build or reject Python values.
# Imports `_io`: `from io import ...` leaves the vendored `io` held only by the import
# cache, which the strict leak check does not count as a root.
import _io
import copy
import csv
import json


class Index:
    def __init__(self, n):
        self.n = n

    def __index__(self):
        return self.n


class BadIndex:
    def __index__(self):
        raise ValueError('bad index')


def expect(exc_type, fn):
    try:
        fn()
    except exc_type:
        return True
    return False


# === construction and re-initialisation ===
text = _io.StringIO('a\r\nb\rc\n', newline=None)
data = _io.BytesIO(b'one\ntwo\nthree\n')
text.__init__('again\n')
data.__init__(b'again\n')
assert expect(TypeError, lambda: _io.StringIO(1))
assert expect(TypeError, lambda: _io.StringIO('', newline=1))
assert expect(TypeError, lambda: _io.BytesIO('str'))

# === writing ===
s = _io.StringIO()
lines = ['x\n', 'y\n']
s.writelines(lines)
s.writelines(iter(lines))
s.write('z')
# A bad item part way through releases the items already taken and the iterator.
mixed = ['ok', 1, 'never']
assert expect(TypeError, lambda: s.writelines(mixed))
assert expect(TypeError, lambda: s.write(b'bytes'))
b = _io.BytesIO()
chunks = [b'p', b'q']
b.writelines(chunks)
bad_chunks = [b'ok', 'str']
assert expect(TypeError, lambda: b.writelines(bad_chunks))
closed = _io.StringIO()
closed.close()
assert expect(ValueError, lambda: closed.writelines(lines))

# === reading ===
data.seek(0)
read_lines = data.readlines()
data.seek(0)
hinted = data.readlines(2)
text.seek(0)
iterated = [line for line in text]
data.seek(Index(1))
partial = data.read(Index(2))
assert expect(ValueError, lambda: data.read(BadIndex()))
assert expect(ValueError, lambda: data.seek(BadIndex()))
assert expect(TypeError, lambda: data.truncate('0'))

# === copying ===
text_copy = copy.copy(text)
data_copy = copy.deepcopy(data)
nested = copy.deepcopy([text, data])

# === streams as file arguments ===
out = _io.StringIO()
doc = {'k': [1, 2]}
json.dump(doc, out)
out.seek(0)
loaded = json.load(out)
assert expect(TypeError, lambda: json.dump(doc, _io.BytesIO()))
rows = [['a', 'b'], ['c', 'd']]
csv_out = _io.StringIO()
csv.writer(csv_out).writerows(rows)
csv_out.seek(0)
csv_rows = list(csv.reader(csv_out))
printed = _io.StringIO()
print('hello', 1, file=printed)
assert expect(TypeError, lambda: print('x', file=_io.BytesIO()))

len(read_lines)
# ref-counts={'_io': 1, 'copy': 1, 'csv': 1, 'json': 1, 'Index': 1, 'BadIndex': 1, 'text': 1, 'data': 1, 's': 1, 'lines': 1, 'mixed': 1, 'b': 1, 'chunks': 1, 'bad_chunks': 1, 'closed': 1, 'read_lines': 1, 'hinted': 1, 'iterated': 1, 'partial': 1, 'text_copy': 1, 'data_copy': 1, 'nested': 1, 'out': 1, 'doc': 1, 'loaded': 1, 'rows': 1, 'csv_out': 1, 'csv_rows': 1, 'printed': 1}
