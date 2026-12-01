# Only `ref-count-return` catches a missing
# `for_each_child_id` or `py_dec_ref_ids` arm for the io wrappers.
# Imports `_io`: `from io import ...` leaves the vendored `io` held only by the import
# cache, which the strict leak check does not count as a root.
import _io
import copy
import csv
import json

raw = _io.BytesIO(b'abc')
reader = _io.BufferedReader(raw)
text = _io.TextIOWrapper(_io.BytesIO(b'x'))
pair = _io.BufferedRWPair(_io.BytesIO(), _io.BytesIO())


# The cycle collector must trace through each wrapper: the raw stream's
# attribute holds the only reference to the wrapper, which holds the stream.
class Loop:
    closed = False

    def readable(self):
        return True

    def writable(self):
        return True

    def seekable(self):
        return True


looped = Loop()
looped.wrapper = _io.BufferedRandom(looped)
text_loop = Loop()
text_loop.wrapper = _io.TextIOWrapper(text_loop)

# The freeing path: once the only binding goes, the wrapper must release its stream.
dropped = _io.BufferedReader(_io.BytesIO(b'd'))
dropped = None
dropped_text = _io.TextIOWrapper(_io.BytesIO(b'd'))
dropped_text = None


class Failing(Loop):
    def read(self, size=-1):
        raise OSError('read failed')

    def write(self, data):
        raise OSError('write failed')


def expect(exc_type, fn):
    try:
        fn()
    except exc_type:
        return True
    return False


# === error paths release what they took ===
failing = Failing()
assert expect(OSError, lambda: _io.BufferedReader(failing).read(1))
assert expect(OSError, lambda: _io.BufferedWriter(failing, 1).write(b'xx'))
assert expect(OSError, lambda: _io.TextIOWrapper(failing).read())
assert expect(OSError, lambda: _io.TextIOWrapper(failing, write_through=True).write('x'))
mixed = [b'ok', 'str']
assert expect(TypeError, lambda: _io.BufferedWriter(_io.BytesIO()).writelines(mixed))
text_mixed = ['ok', 1]
assert expect(TypeError, lambda: _io.TextIOWrapper(_io.BytesIO()).writelines(text_mixed))
assert expect(TypeError, lambda: copy.copy(reader))
assert expect(TypeError, lambda: copy.deepcopy([text]))

# === reading, detaching and file arguments ===
lines = _io.TextIOWrapper(_io.BytesIO(b'a\nb\n')).readlines()
blines = _io.BufferedReader(_io.BytesIO(b'a\nb\n')).readlines()
detached = _io.BufferedReader(_io.BytesIO(b'raw')).detach()
sink = _io.BytesIO()
out = _io.TextIOWrapper(sink, encoding='utf-8')
doc = {'k': [1, 2]}
json.dump(doc, out)
csv.writer(out).writerow(['a', 'b'])
print('p', file=out)
loaded = json.load(_io.TextIOWrapper(_io.BytesIO(b'[1, 2]')))

len(reader.read())
# ref-counts={'_io': 1, 'copy': 1, 'csv': 1, 'json': 1, 'Failing': 2, 'failing': 1, 'mixed': 1, 'text_mixed': 1, 'lines': 1, 'blines': 1, 'detached': 1, 'sink': 2, 'out': 1, 'doc': 1, 'loaded': 1, 'raw': 2, 'reader': 1, 'text': 1, 'pair': 1, 'Loop': 4, 'looped': 2, 'text_loop': 2}
