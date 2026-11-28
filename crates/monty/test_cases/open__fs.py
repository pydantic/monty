# /// monty
# mount-fs = true
# # CPython on Windows defaults text I/O to cp1252, which can't encode β;
# # Windows-specific coverage lives in open__fs_windows.py.
# skip-cpython-windows = true
# ///
import csv
import json
import sys

is_monty = sys.platform == 'monty'
is_windows = sys.platform == 'win32'

# === Text read ===
text_file = open(root / 'hello.txt')
assert str(type(text_file)) == "<class '_io.TextIOWrapper'>"
assert text_file.mode == 'r'
assert text_file.readable() == True
assert text_file.writable() == False
assert text_file.read() == 'hello world\n'
# Second sequential read should be empty (CPython EOF semantics)
assert text_file.read() == ''
assert text_file.read() == ''
# Both CPython and Monty report readable files as seekable now that Monty
# implements seek()/tell() via on-demand buffering.
assert text_file.seekable() == True
text_file.close()
assert text_file.closed == True

# === Binary read ===
binary_file = open(root / 'data.bin', 'rb')
assert str(type(binary_file)) == "<class '_io.BufferedReader'>"
assert binary_file.mode == 'rb'
assert binary_file.read() == b'\x00\x01\x02\x03'
assert binary_file.read() == b''
binary_file.close()

# === Text write ===
writer = open(root / 'open_write.txt', 'w')
assert str(type(writer)) == "<class '_io.TextIOWrapper'>"
assert writer.readable() == False
assert writer.writable() == True
assert writer.write('alpha') == 5
assert writer.write('\nβ') == 2
writer.flush()
writer.close()
assert (root / 'open_write.txt').read_text() == 'alpha\nβ'

# === Text append ===
append_writer = open(root / 'open_write.txt', 'a')
assert append_writer.write('!') == 1
append_writer.close()
assert (root / 'open_write.txt').read_text() == 'alpha\nβ!'

new_append_writer = open(root / 'open_new_append.txt', 'a')
assert new_append_writer.write('created') == 7
new_append_writer.close()
assert (root / 'open_new_append.txt').read_text() == 'created'

# === Binary write and append ===
binary_writer = open(root / 'open_bytes.bin', 'wb')
assert str(type(binary_writer)) == "<class '_io.BufferedWriter'>"
assert binary_writer.write(b'\x10\x11') == 2
assert binary_writer.write(b'\x12') == 1
binary_writer.close()
assert (root / 'open_bytes.bin').read_bytes() == b'\x10\x11\x12'

binary_append = open(root / 'open_bytes.bin', 'ab')
assert binary_append.write(b'\x13') == 1
binary_append.close()
assert (root / 'open_bytes.bin').read_bytes() == b'\x10\x11\x12\x13'

# === Identity comparison: a file is equal to itself but not to a distinct handle ===
f = open(root / 'hello.txt')
assert f == f
g = open(root / 'hello.txt')
assert f != g
f.close()
g.close()

# === Other update modes remain unsupported ===
if is_monty:
    for mode in ('r+', 'rb+', 'r+b', 'w+', 'a+', 'ab+'):
        try:
            open(root / 'open_bytes.bin', mode)
            assert False, f'expected ValueError for + mode {mode!r}'
        except ValueError as exc:
            assert str(exc) == "update modes ('+') are not yet supported", (
                f'unexpected + mode rejection for {mode!r}: {exc}'
            )

# === Keyword arguments ===
keyword_file = open(file=root / 'hello.txt', mode='r', encoding='utf-8')
assert keyword_file.read() == 'hello world\n'
keyword_file.close()

# === bytes path accepted (matches CPython os.fsdecode semantics) ===
hello_bytes = str(root / 'hello.txt').encode('utf-8')
bytes_path_file = open(hello_bytes)
assert bytes_path_file.read() == 'hello world\n'
bytes_path_file.close()

# === All eight positional args accepted at CPython defaults ===
# Monty honors `file`, `mode`, `errors` and `newline`; the other four must be at their
# CPython defaults (encoding='utf-8' is also accepted as a documented no-op since
# Monty already uses UTF-8).
positional = open(root / 'hello.txt', 'r', -1, 'utf-8', None, None, True, None)
assert positional.read() == 'hello world\n'
positional.close()

# closefd and opener also accepted as kwargs at their defaults
kw_closefd = open(root / 'hello.txt', closefd=True, opener=None)
kw_closefd.close()

# Non-default values for ignored kwargs are rejected on Monty (CPython
# silently honors them).
if is_monty:
    for kwarg_name, kwarg_value in (
        ('buffering', 0),
        ('encoding', 'latin-1'),
        ('closefd', False),
    ):
        try:
            open(root / 'hello.txt', **{kwarg_name: kwarg_value})
            assert False, f'expected non-default {kwarg_name}={kwarg_value!r} to fail'
        except TypeError as exc:
            assert str(exc) == f"'{kwarg_name}' argument is not yet supported", (
                f'unexpected message for {kwarg_name}={kwarg_value!r}: {exc}'
            )

# === Open-time truncation / creation (CPython truncates/creates on open) ===
# w truncates an existing file immediately, before (and even without) any write
(root / 'open_trunc.txt').write_text('previous contents')
trunc = open(root / 'open_trunc.txt', 'w')
assert (root / 'open_trunc.txt').read_text() == ''
trunc.close()
assert (root / 'open_trunc.txt').read_text() == ''

# w creates a missing file immediately, even with no write
opened_w = open(root / 'open_created_w.txt', 'w')
opened_w.close()
assert (root / 'open_created_w.txt').read_text() == ''

# a creates a missing file immediately, even with no write
opened_a = open(root / 'open_created_a.txt', 'a')
opened_a.close()
assert (root / 'open_created_a.txt').read_text() == ''

# a must NOT truncate existing content on open
(root / 'open_keep_a.txt').write_text('keep me')
keep = open(root / 'open_keep_a.txt', 'a')
assert (root / 'open_keep_a.txt').read_text() == 'keep me'
keep.write('!')
keep.close()
assert (root / 'open_keep_a.txt').read_text() == 'keep me!'

# binary w truncates on open too
(root / 'open_trunc.bin').write_bytes(b'\xff\xfe')
btrunc = open(root / 'open_trunc.bin', 'wb')
assert (root / 'open_trunc.bin').read_bytes() == b''
btrunc.close()

# === Open-time existence checks for read modes ===
# r on a missing file raises FileNotFoundError at open time (not on first read)
try:
    open(root / 'open_missing.txt', 'r')
    assert False, 'expected FileNotFoundError opening a missing file for read'
except FileNotFoundError as exc:
    if is_monty:
        assert str(exc) == "[Errno 2] No such file or directory: '/mnt/open_missing.txt'", (
            f'unexpected missing-file message: {exc}'
        )
    elif not is_windows:
        assert str(exc).startswith("[Errno 2] No such file or directory: '"), f'exc message: {exc}'

# opening a directory for read raises IsADirectoryError at open time
try:
    open(root, 'r')
    assert False, 'expected IsADirectoryError opening a directory for read'
except IsADirectoryError as exc:
    if is_monty:
        assert str(exc) == "[Errno 21] Is a directory: '/mnt'", f'unexpected is-a-directory message: {exc}'
    elif not is_windows:
        assert str(exc).startswith('[Errno 21] Is a directory: '), f'exc message: {exc}'

# === Operation errors ===
try:
    text_file.read()
    assert False, 'expected read after close to fail'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.', f'unexpected closed-file message: {exc}'

# write() to a closed file must not leak its (heap-allocated) data argument
closed_writer = open(root / 'open_closed.txt', 'w')
closed_writer.close()
try:
    closed_writer.write('payload' + str(1))
    assert False, 'expected write after close to fail'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.', f'unexpected closed-write message: {exc}'

# an invalid ignored-kwarg type must not leak the file/mode arguments
try:
    open(root / 'hello.txt', encoding=123)
    assert False, 'expected non-str encoding to fail'
except TypeError as exc:
    assert str(exc) == "open() argument 'encoding' must be str or None, not int", (
        f'unexpected encoding type message: {exc}'
    )

# === Wrong-type `mode` matches CPython's `_PyArg_BadArgument` wording ===
# Driven by `bad_arg_named` on `OpenArgs`. The `None`-vs-`NoneType` special
# case must apply (lone `None` reads as `"not None"`).
for bad, expected_type in ((42, 'int'), (None, 'None'), (b'r', 'bytes')):
    try:
        open(root / 'hello.txt', bad)
        assert False, f'open(mode={bad!r}) should error'
    except TypeError as exc:
        assert str(exc) == f"open() argument 'mode' must be str, not {expected_type}", (
            f'open(mode={bad!r}) wrong type: {exc}'
        )
    try:
        open(root / 'hello.txt', mode=bad)
        assert False, f'open(mode={bad!r} kwarg) should error'
    except TypeError as exc:
        assert str(exc) == f"open() argument 'mode' must be str, not {expected_type}", (
            f'open(mode={bad!r} kwarg) wrong type: {exc}'
        )

try:
    open(root / 'hello.txt', 'r').write('x')
    assert False, 'expected writing to read-only file to fail'
except OSError as exc:
    assert str(exc) == 'not writable', f'unexpected not-writable message: {exc}'
    # Mode-violation errors must surface as io.UnsupportedOperation, not bare
    # OSError.
    assert type(exc).__name__ == 'UnsupportedOperation', f'unexpected type name: {type(exc).__name__}'

try:
    open(root / 'hello.txt', 'rb').write(b'x')
    assert False, 'expected writing to rb file to fail'
except OSError as exc:
    assert str(exc) == 'write', f'unexpected binary not-writable message: {exc}'

try:
    open(root / 'hello.txt', 'w').read()
    assert False, 'expected reading from write-only file to fail'
except OSError as exc:
    assert str(exc) == 'not readable', f'unexpected not-readable message: {exc}'

# io.UnsupportedOperation also inherits from ValueError in CPython; Monty
# matches that behaviour so `except ValueError:` also catches mode violations.
try:
    open(root / 'hello.txt', 'w').read()
    assert False, 'expected reading from write-only file to fail'
except ValueError as exc:
    assert str(exc) == 'not readable', f'unexpected not-readable message: {exc}'

try:
    open(root / 'bad.txt', 'w').write(b'bytes')
    assert False, 'expected bytes write to text file to fail'
except TypeError as exc:
    assert str(exc) == 'write() argument must be str, not bytes', f'unexpected text write type message: {exc}'

try:
    open(root / 'bad.bin', 'wb').write('text')
    assert False, 'expected str write to binary file to fail'
except TypeError as exc:
    assert str(exc) == "a bytes-like object is required, not 'str'", f'unexpected binary write type message: {exc}'

try:
    open(root / 'bad.txt', 'rw')
    assert False, 'expected invalid mode to fail'
except ValueError as exc:
    assert str(exc) == 'must have exactly one of create/read/write/append mode', (
        f'unexpected invalid mode message: {exc}'
    )

# === Empty mode and unknown-character mode parse errors ===
try:
    open(root / 'hello.txt', '')
    assert False, 'expected empty mode to fail'
except ValueError as exc:
    assert str(exc) == 'Must have exactly one of create/read/write/append mode and at most one plus', (
        f'unexpected empty mode message: {exc}'
    )

try:
    open(root / 'hello.txt', 'z')
    assert False, 'expected unknown mode character to fail'
except ValueError as exc:
    assert str(exc) == "invalid mode: 'z'", f'unexpected unknown mode message: {exc}'

# A `b`/`t` flag alone supplies no r/w/a action and must be rejected, not
# silently treated as a read.
try:
    open(root / 'hello.txt', 'b')
    assert False, 'expected action-less binary mode to fail'
except ValueError as exc:
    assert str(exc) == 'Must have exactly one of create/read/write/append mode and at most one plus', (
        f'unexpected action-less mode message: {exc}'
    )

try:
    open(root / 'hello.txt', 't')
    assert False, 'expected action-less text mode to fail'
except ValueError as exc:
    assert str(exc) == 'Must have exactly one of create/read/write/append mode and at most one plus', (
        f'unexpected action-less mode message: {exc}'
    )

# === Sized read ===
# Set up a multi-line text fixture for the rest of these tests.
(root / 'sized.txt').write_text('hello world')
sized = open(root / 'sized.txt')
assert sized.read(5) == 'hello'
assert sized.read(100) == ' world'
assert sized.read(1) == ''
assert sized.read(0) == ''
sized.close()

read_none = open(root / 'sized.txt')
assert read_none.read(None) == 'hello world'
read_none.close()

read_bool = open(root / 'sized.txt')
assert read_bool.read(True) == 'h'
assert read_bool.read(False) == ''
assert read_bool.read(1) == 'e'
read_bool.close()

# read(-1) and read() (with buffer loaded) return the rest
mixed = open(root / 'sized.txt')
assert mixed.read(5) == 'hello'
assert mixed.read(-1) == ' world'
mixed.close()

mixed2 = open(root / 'sized.txt')
assert mixed2.read(5) == 'hello'
assert mixed2.read() == ' world'
mixed2.close()

# read(0) without prior reads short-circuits without loading
zero = open(root / 'sized.txt')
empty = ''
assert zero.read(0) is empty, 'zero-length text read should reuse the empty string'
assert zero.read(5) == 'hello'
zero.close()

# Binary sized read
(root / 'sized.bin').write_bytes(b'\x10\x11\x12\x13\x14')
sized_b = open(root / 'sized.bin', 'rb')
assert sized_b.read(3) == b'\x10\x11\x12'
assert sized_b.read(10) == b'\x13\x14'
assert sized_b.read(1) == b''
sized_b.close()

# === readline / readlines / tell / seek ===
(root / 'lines.txt').write_text('first\nsecond\nthird')
lf = open(root / 'lines.txt')
assert lf.readline() == 'first\n'
assert lf.readline() == 'second\n'
assert lf.readline() == 'third'
assert lf.readline() == ''
lf.close()

# readline on an empty file
(root / 'empty_lines.txt').write_text('')
empty_lf = open(root / 'empty_lines.txt')
assert empty_lf.readline() == ''
empty_lf.close()

# readlines
all_lines = open(root / 'lines.txt')
assert all_lines.readlines() == ['first\n', 'second\n', 'third']
assert all_lines.readlines() == []
all_lines.close()

# Binary readline / readlines
(root / 'lines.bin').write_bytes(b'a\nb\nc')
bin_lf = open(root / 'lines.bin', 'rb')
assert bin_lf.readline() == b'a\n'
assert bin_lf.readlines() == [b'b\n', b'c']
bin_lf.close()

# tell()
t = open(root / 'sized.txt')
assert t.tell() == 0
t.read(5)
assert t.tell() == 5
t.read(2)
assert t.tell() == 7
t.close()

# seek()
s = open(root / 'sized.txt')
assert s.read(11) == 'hello world'
assert s.tell() == 11
assert s.seek(0) == 0
assert s.tell() == 0
assert s.read(5) == 'hello'
assert s.seek(0, 2) == 11
assert s.read(1) == ''
assert s.seek(6) == 6
assert s.read(5) == 'world'
s.close()

# seek() with no prior reads triggers the buffer load
fresh_seek = open(root / 'sized.txt')
assert fresh_seek.seek(0, 2) == 11
assert fresh_seek.tell() == 11
assert fresh_seek.read(1) == ''
fresh_seek.close()

# seek(offset, 1) — SEEK_CUR — adjusts position relative to current.
# CPython's TextIOWrapper rejects nonzero cur-relative seeks, so the
# text-mode case is restricted to seek(0, 1) (which is a no-op tell()).
cur_t = open(root / 'sized.txt')
assert cur_t.read(4) == 'hell'
assert cur_t.seek(0, 1) == 4
assert cur_t.read(2) == 'o '
cur_t.close()

# Binary SEEK_CUR supports nonzero offsets in both CPython and Monty.
cur_b = open(root / 'sized.bin', 'rb')
assert cur_b.read(2) == b'\x10\x11'
assert cur_b.seek(1, 1) == 3
assert cur_b.read(2) == b'\x13\x14'
assert cur_b.seek(-3, 1) == 2
assert cur_b.read(2) == b'\x12\x13'
cur_b.close()

# Negative seek raises OSError in binary mode (matches CPython's BufferedReader).
ns = open(root / 'sized.bin', 'rb')
ns.read(0)  # no-op
try:
    ns.seek(-1)
    assert False, 'expected OSError for negative seek'
except OSError as exc:
    assert str(exc) == '[Errno 22] Invalid argument', f'unexpected negative seek message: {exc}'
ns.close()

# Invalid whence
iw = open(root / 'sized.bin', 'rb')
iw.read(0)
try:
    iw.seek(0, 99)
    assert False, 'expected ValueError for invalid whence'
except ValueError as exc:
    assert str(exc) == 'whence value 99 unsupported', f'unexpected invalid whence message: {exc}'
try:
    iw.seek(0, -1)
    assert False, 'expected ValueError for negative whence'
except ValueError as exc:
    assert str(exc) == 'whence value -1 unsupported', f'unexpected negative whence message: {exc}'
try:
    iw.seek(0, 256)
    assert False, 'expected ValueError for large whence'
except ValueError as exc:
    assert str(exc) == 'whence value 256 unsupported', f'unexpected large whence message: {exc}'
iw.close()

# tell / seek on a closed file
closed_t = open(root / 'sized.txt')
closed_t.close()
try:
    closed_t.tell()
    assert False, 'expected tell on closed file to fail'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.'
try:
    closed_t.seek(0)
    assert False, 'expected seek on closed file to fail'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.'

# UTF-8 multi-byte handling: 'β' is 2 bytes, 1 char.
(root / 'utf8.txt').write_text('aβc')
utf = open(root / 'utf8.txt')
assert utf.read(2) == 'aβ'
# Monty's text-mode tell() is a char index (diverges from CPython's opaque
# byte cookie); see limitations/open.md.
if is_monty:
    assert utf.tell() == 2
assert utf.read(1) == 'c'
utf.close()

# tell/seek round-trip
rt = open(root / 'lines.txt')
rt.read(3)
captured = rt.tell()
assert captured == 3
rt.read(5)
assert rt.seek(captured) == 3
assert rt.read(2) == 'st'
rt.close()

# Mixed read() / readline()
mixed_rl = open(root / 'lines.txt')
assert mixed_rl.read(2) == 'fi'
assert mixed_rl.readline() == 'rst\n'
assert mixed_rl.read() == 'second\nthird'
mixed_rl.close()

# read on a 'w' file
try:
    open(root / 'open_write.txt', 'w').read(5)
    assert False, 'expected read on w to fail'
except OSError as exc:
    assert str(exc) == 'not readable'

# read(0) on a write-only file: the open/readable check still happens first
try:
    open(root / 'open_write.txt', 'w').read(0)
    assert False, 'expected read(0) on w to fail'
except OSError as exc:
    assert str(exc) == 'not readable'

# read on a closed write-only file should hit ensure_open before mode check
closed_w = open(root / 'open_write.txt', 'w')
closed_w.close()
try:
    closed_w.read(0)
    assert False, 'expected read(0) on closed file to fail'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.'

# write-only files still expose logical tell/seek state.
write_pos = open(root / 'write_position.txt', 'w')
assert write_pos.seekable() == True
assert write_pos.tell() == 0
assert write_pos.write('abc') == 3
assert write_pos.tell() == 3
assert write_pos.seek(0) == 0
assert write_pos.tell() == 0
assert write_pos.seek(0, 2) == 3
write_pos.close()

write_pos_b = open(root / 'write_position.bin', 'wb')
assert write_pos_b.write(b'\x00\x01\x02\x03') == 4
assert write_pos_b.tell() == 4
write_pos_b.close()

# Regression: binary read after seek-past-end must not panic.
(root / 'past_end.bin').write_bytes(b'12345')
pe = open(root / 'past_end.bin', 'rb')
assert pe.seek(100) == 100
assert pe.tell() == 100
assert pe.read(5) == b''
assert pe.tell() == 100
assert pe.readline() == b''
assert pe.tell() == 100
assert pe.readlines() == []
assert pe.tell() == 100
assert pe.read() == b''
assert pe.tell() == 100
pe.close()

# Same regression in text mode.
(root / 'past_end.txt').write_text('hello')
pet = open(root / 'past_end.txt')
assert pet.seek(100) == 100
assert pet.read(5) == ''
assert pet.tell() == 100
assert pet.readline() == ''
assert pet.tell() == 100
assert pet.readlines() == []
assert pet.tell() == 100
assert pet.read() == ''
assert pet.tell() == 100
pet.close()

# read(N) with non-int arg raises TypeError (exact message diverges from CPython).
nt = open(root / 'sized.txt')
try:
    nt.read('5')
    assert False, 'expected TypeError for non-int read size'
except TypeError as exc:
    msg = str(exc)
    if is_monty:
        assert msg == "'str' object cannot be interpreted as an integer", f'unexpected message: {msg}'
    else:
        assert msg == "argument should be integer or None, not 'str'", f'unexpected CPython message: {msg}'
nt.close()

# === Path.open() — same OsCall as builtin open() with `self` as the file ===
# Mode/kwarg validation, open-time effects, returned wrapper types, and
# context-manager semantics are all shared with `open()` above. The tests
# here focus on what's specific to going through Path: that the implicit
# `self` is used as the file argument, that positional and keyword `mode`
# both work, and that validation still fires when called via Path.
#
# Each test uses its own dedicated file because earlier tests in this file
# truncate `hello.txt` (`open(..., 'w').read()` truncates before raising).
(root / 'path_open_text.txt').write_text('hello via Path.open\n')
(root / 'path_open_bytes.bin').write_bytes(b'\x10\x20\x30')

path_read = (root / 'path_open_text.txt').open()
assert path_read.read() == 'hello via Path.open\n'
path_read.close()

# Positional mode reaches the same wrapper as `open(..., 'rb')`.
binary_via_path = (root / 'path_open_bytes.bin').open('rb')
assert str(type(binary_via_path)) == "<class '_io.BufferedReader'>"
assert binary_via_path.read() == b'\x10\x20\x30'
binary_via_path.close()

# Keyword-only mode works too (no positional arg).
kw_mode = (root / 'path_open_text.txt').open(mode='r')
assert kw_mode.read() == 'hello via Path.open\n'
kw_mode.close()

# `encoding='utf-8'` accepted as the documented no-op (Monty always uses UTF-8).
enc = (root / 'path_open_text.txt').open('r', encoding='utf-8')
assert enc.read() == 'hello via Path.open\n'
enc.close()

# Context manager works through Path.open() — closes on exit on both paths.
with (root / 'path_open_text.txt').open() as f:
    assert f.read() == 'hello via Path.open\n'
assert f.closed

# Write through Path.open() lands the same content as a direct open().
(root / 'path_open_write.txt').open('w').write('written via Path.open\n')
assert (root / 'path_open_write.txt').read_text() == 'written via Path.open\n'

# Mode validation is shared — Monty rejects '+' modes; CPython would accept
# them, so this is monty-only.
if is_monty:
    try:
        (root / 'path_open_text.txt').open('r+')
        assert False, "expected ValueError for Path.open('r+')"
    except ValueError as exc:
        assert str(exc) == "update modes ('+') are not yet supported", f'unexpected Path.open r+ rejection: {exc}'

    try:
        (root / 'path_open_text.txt').open(buffering=0)
        assert False, 'expected TypeError for Path.open(buffering=0)'
    except TypeError as exc:
        assert str(exc) == "'buffering' argument is not yet supported", (
            f'unexpected Path.open buffering rejection: {exc}'
        )

# Open-time existence check still fires when called via Path.open().
try:
    (root / 'path_open_missing.txt').open()
    assert False, 'expected FileNotFoundError opening a missing file via Path.open'
except FileNotFoundError as exc:
    assert str(exc).startswith("[Errno 2] No such file or directory: '")

# === newline argument ===
# The value is validated after the open, as in CPython: a missing file still raises
# FileNotFoundError, and 'w' still creates the file before the ValueError.
(root / 'nl.txt').write_bytes(b'a\nb\r\nc\rd')
try:
    open(root / 'nl.txt', newline='x')
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'illegal newline value: x'
try:
    open(root / 'nl_missing.txt', newline='x')
    assert False, 'expected FileNotFoundError'
except FileNotFoundError:
    pass
try:
    open(root / 'nl_created.txt', 'w', newline='x')
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'illegal newline value: x'
assert (root / 'nl_created.txt').exists()
try:
    open(root / 'nl.txt', 'rb', newline='')
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == "binary mode doesn't take a newline argument"
try:
    open(root / 'nl.txt', newline=1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "open() argument 'newline' must be str or None, not int"

# Reading: None translates to '\n', '' keeps the terminators, an explicit
# terminator splits only on itself.
newline_reads = {
    None: (['a\n', 'b\n', 'c\n', 'd'], 'a\n', 'b\nc\nd'),
    '': (['a\n', 'b\r\n', 'c\r', 'd'], 'a\n', 'b\r\nc\rd'),
    '\n': (['a\n', 'b\r\n', 'c\rd'], 'a\n', 'b\r\nc\rd'),
    '\r': (['a\nb\r', '\nc\r', 'd'], 'a\nb\r', '\nc\rd'),
    '\r\n': (['a\nb\r\n', 'c\rd'], 'a\nb\r\n', 'c\rd'),
}
for nl, (lines, first, rest) in newline_reads.items():
    with open(root / 'nl.txt', newline=nl) as f:
        assert f.readlines() == lines
    with open(root / 'nl.txt', newline=nl) as f:
        assert f.readline() == first
        assert f.read() == rest
    with open(root / 'nl.txt', newline=nl) as f:
        assert [line for line in f] == lines
with open(root / 'nl.txt') as f:
    assert f.read(3) == 'a\nb'
    assert f.read() == '\nc\nd'
with (root / 'nl.txt').open(newline='') as f:
    assert f.readline() == 'a\n'

# Writing: only '\r' and '\r\n' translate, and write() reports the length as passed.
newline_writes = (
    (None, b'x\ny\r\nz'),
    ('', b'x\ny\r\nz'),
    ('\n', b'x\ny\r\nz'),
    ('\r', b'x\ry\r\rz'),
    ('\r\n', b'x\r\ny\r\r\nz'),
)
for nl, raw in newline_writes:
    with open(root / 'nl_out.txt', 'w', newline=nl) as f:
        assert f.write('x\ny\r\nz') == 6
    assert (root / 'nl_out.txt').read_bytes() == raw
with open(root / 'nl_out.txt', 'w', newline='\r\n') as f:
    assert f.write('one\n') == 4
    assert f.write('two\n') == 4
assert (root / 'nl_out.txt').read_bytes() == b'one\r\ntwo\r\n'

# === Iteration ===
(root / 'iter.txt').write_text('first\nsecond\nthird')
f = open(root / 'iter.txt')
assert iter(f) is f
assert next(f) == 'first\n'
assert f.readline() == 'second\n'
assert next(f) == 'third'
try:
    next(f)
    assert False, 'expected StopIteration'
except StopIteration:
    pass
assert next(f, 'done') == 'done'
f.close()

# next() with a default on an unread file loads it first
f = open(root / 'iter.txt')
assert next(f, 'done') == 'first\n'
f.close()
(root / 'iter_empty.txt').write_text('')
f = open(root / 'iter_empty.txt')
assert next(f, 'done') == 'done'
f.close()
f = open(root / 'iter_empty.txt')
try:
    next(f)
    assert False, 'expected StopIteration'
except StopIteration:
    pass
f.close()

# for loops load an unread file on their first step
collected = []
with open(root / 'iter.txt') as f:
    for line in f:
        collected.append(line)
assert collected == ['first\n', 'second\n', 'third']
with open(root / 'iter.txt') as f:
    for line in f:
        break
    assert line == 'first\n'
    # the position is shared with every other read
    assert [line for line in f] == ['second\n', 'third']
    assert [line for line in f] == []
    assert f.read() == ''
    f.seek(0)
    # once loaded, any consumer can iterate the file
    assert list(f) == ['first\n', 'second\n', 'third']
with open(root / 'iter.txt') as f:
    assert [line.strip() for line in f if line.startswith('s')] == ['second']
with open(root / 'iter.txt') as f:
    assert f.read(3) == 'fir'
    assert list(f) == ['st\n', 'second\n', 'third']
with open(root / 'iter.txt') as f:
    assert [f.readline(), f.readline()] == ['first\n', 'second\n']
    assert sorted(f) == ['third']
collected = []
with open(root / 'lines.bin', 'rb') as f:
    for line in f:
        collected.append(line)
assert collected == [b'a\n', b'b\n', b'c']
with open(root / 'iter_empty.txt') as f:
    for line in f:
        assert False, 'empty file yielded a line'

# Consumers that cannot yield to the host see an unread file as not loaded yet.
if is_monty:
    f = open(root / 'iter.txt')
    try:
        list(f)
        assert False, 'expected NotImplementedError'
    except NotImplementedError as exc:
        assert (
            str(exc)
            == 'iterating an unread _io.TextIOWrapper cannot suspend in this synchronous context; call seek(0) first to load it'
        )
    f.seek(0)
    assert list(f) == ['first\n', 'second\n', 'third']
    f.close()
# Advancing a generator expression with `next()` can suspend to read the file.
with open(root / 'iter.txt') as f:
    lines = (line.strip() for line in f)
    assert next(lines) == 'first'
    assert list(lines) == ['second', 'third']

# Lazy adaptors can load an unread source when consumed by a comprehension.
with open(root / 'iter.txt') as f:
    mapped = map(lambda line: line.strip(), f)
    assert [line for line in mapped] == ['first', 'second', 'third']
with open(root / 'iter.txt') as f:
    filtered = filter(lambda line: line.startswith('s'), f)
    assert next(filtered) == 'second\n'
    assert next(filtered, None) is None
with open(root / 'iter_empty.txt') as f:
    assert [line for line in map(str, f)] == []

# closed and write-only files
f = open(root / 'iter.txt')
f.close()
try:
    iter(f)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.'
try:
    for line in f:
        pass
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'I/O operation on closed file.'
w = open(root / 'iter_w.txt', 'w')
assert iter(w) is w
try:
    next(w)
    assert False, 'expected UnsupportedOperation'
except OSError as exc:
    assert str(exc) == 'not readable'
try:
    for line in w:
        pass
    assert False, 'expected UnsupportedOperation'
except OSError as exc:
    assert str(exc) == 'not readable'
w.close()

# === errors argument and TextIOWrapper.errors ===
(root / 'errors_valid.txt').write_bytes(b'hello\r\nworld\n')
(root / 'errors_bad.txt').write_bytes(b'ab\xffcd\r\nef\xfe\x80gh\n\xc3(')

with open(root / 'errors_valid.txt') as f:
    assert f.errors == 'strict'
assert f.errors == 'strict'

for err_arg, expected_attr in (
    (None, 'strict'),
    ('strict', 'strict'),
    ('replace', 'replace'),
    ('ignore', 'ignore'),
    ('backslashreplace', 'backslashreplace'),
    ('STRICT', 'STRICT'),
    ('bogus', 'bogus'),
    ('', ''),
):
    with open(root / 'errors_valid.txt', 'r', errors=err_arg) as f:
        assert f.errors == expected_attr
        # Valid UTF-8 never consults the error handler, even for unknown names.
        assert f.read() == 'hello\nworld\n'
    assert f.errors == expected_attr

with open(root / 'errors_valid.txt', 'r', -1, 'utf-8', 'replace') as f:
    assert f.errors == 'replace'
    assert f.read() == 'hello\nworld\n'


# Non-interned inline and heap-allocated strings both work.
inline_replace = 'rep' + 'lace'
heap_backslashreplace = 'backslash' + 'replace'
heap_unknown = 'unknown_handler_' + 'x' * 20
with open(root / 'errors_bad.txt', errors=inline_replace) as f:
    assert f.errors == 'replace'
    assert f.read() == 'ab\ufffdcd\nef\ufffd\ufffdgh\n\ufffd('
with open(root / 'errors_bad.txt', errors=heap_backslashreplace) as f:
    assert f.errors == 'backslashreplace'
    assert f.read() == 'ab\\xffcd\nef\\xfe\\x80gh\n\\xc3('
with open(root / 'errors_valid.txt', errors=heap_unknown) as f:
    assert f.errors == heap_unknown
    assert f.read() == 'hello\nworld\n'

# Binary files reject non-None errors and expose no .errors attribute.
with open(root / 'errors_valid.txt', 'rb', errors=None) as bf:
    try:
        bf.errors
        assert False, 'expected AttributeError for BufferedReader.errors'
    except AttributeError as exc:
        assert str(exc) == "'_io.BufferedReader' object has no attribute 'errors'"
with open(root / 'errors_bw.bin', 'wb', errors=None) as bwf:
    try:
        bwf.errors
        assert False, 'expected AttributeError for BufferedWriter.errors'
    except AttributeError as exc:
        assert str(exc) == "'_io.BufferedWriter' object has no attribute 'errors'"
    try:
        bwf.encoding
        assert False, 'expected AttributeError for BufferedWriter.encoding'
    except AttributeError as exc:
        assert str(exc) == "'_io.BufferedWriter' object has no attribute 'encoding'"
with open(root / 'errors_bw.bin', 'wb+', errors=None) as brf:
    try:
        brf.errors
        assert False, 'expected AttributeError for BufferedRandom.errors'
    except AttributeError as exc:
        assert str(exc) == "'_io.BufferedRandom' object has no attribute 'errors'"

(root / 'errors_keep.bin').write_bytes(b'keep')
for err_val in ('strict', 'replace', ''):
    try:
        open(root / 'errors_keep.bin', 'wb', errors=err_val)
        assert False, 'expected ValueError for binary mode with errors'
    except ValueError as exc:
        assert str(exc) == "binary mode doesn't take an errors argument"
assert (root / 'errors_keep.bin').read_bytes() == b'keep'

try:
    open(root / 'errors_missing.bin', 'rb', errors='strict')
    assert False, 'expected ValueError before FileNotFoundError'
except ValueError as exc:
    assert str(exc) == "binary mode doesn't take an errors argument"

# Check order across mode, encoding, errors, newline, embedded NULs, and path type.
try:
    open(root / 'errors_valid.txt', 'rb', encoding='utf-8', errors='strict', newline='\n')
    assert False, 'expected ValueError for encoding first'
except ValueError as exc:
    assert str(exc) == "binary mode doesn't take an encoding argument"

try:
    open(root / 'errors_valid.txt', 'rb', encoding='latin-1', errors='ignore')
    assert False, 'expected binary-mode ValueError before unsupported-encoding TypeError'
except ValueError as exc:
    assert str(exc) == "binary mode doesn't take an encoding argument"

# Embedded NULs in C-string arguments fail during Argument Clinic conversion,
# before opening or truncating an existing file and even in binary mode.
(root / 'errors_keep_nul.txt').write_text('keep')
for nul_call in (
    lambda: open(root / 'errors_missing_nul.txt', 'r', errors='bad\0name'),
    lambda: open(root / 'errors_keep_nul.txt', 'w', errors='bad\0name'),
    lambda: open(root / 'errors_keep_nul.txt', 'rb', errors='bad\0name'),
    lambda: open(root / 'errors_missing_nul.txt', 'r', newline='\n\0'),
    lambda: open(root / 'errors_keep_nul.txt', 'rb', newline='\n\0'),
    lambda: open(root / 'errors_missing_nul.txt', 'r', encoding='utf-8\0'),
    lambda: open(root / 'errors_keep_nul.txt', 'rb', encoding='utf-8\0'),
    lambda: open(root / 'errors_missing_nul.txt', 'r\0'),
    lambda: open(root / 'errors_missing_nul.txt', 'r', encoding='utf-8\0', errors=123),
    lambda: open([], 'r', errors='bad\0name'),
):
    try:
        nul_call()
        assert False, 'expected ValueError for embedded null character'
    except ValueError as exc:
        assert str(exc) == 'embedded null character'
assert (root / 'errors_keep_nul.txt').read_text() == 'keep'

try:
    open(root / 'errors_missing_nul.txt', 'r', encoding=123, errors='bad\0name')
    assert False, 'expected encoding TypeError before errors NUL check'
except TypeError as exc:
    assert str(exc) == "open() argument 'encoding' must be str or None, not int"

try:
    open(root / 'errors_valid.txt', 'rb', errors='strict', newline='\n')
    assert False, 'expected ValueError for errors before newline'
except ValueError as exc:
    assert str(exc) == "binary mode doesn't take an errors argument"

try:
    open(root / 'errors_valid.txt', 'z', errors='strict')
    assert False, 'expected ValueError for invalid mode before binary check'
except ValueError as exc:
    assert str(exc) == "invalid mode: 'z'"
try:
    open(root / 'errors_valid.txt', 'rwb', errors='strict')
    assert False, 'expected ValueError for conflicting mode before binary check'
except ValueError as exc:
    assert str(exc) == 'must have exactly one of create/read/write/append mode'

try:
    open([], 'rb', errors='strict')
    assert False, 'expected TypeError for invalid path type'
except TypeError as exc:
    assert str(exc) == 'expected str, bytes or os.PathLike object, not list'

for bad_errors, expected_type in ((123, 'int'), (b'strict', 'bytes'), (['strict'], 'list'), (True, 'bool')):
    try:
        open(root / 'errors_valid.txt', errors=bad_errors)
        assert False, 'expected TypeError for invalid errors type'
    except TypeError as exc:
        assert str(exc) == f"open() argument 'errors' must be str or None, not {expected_type}"
    try:
        open(root / 'errors_valid.txt', 'rb', -1, None, bad_errors)
        assert False, 'expected TypeError for positional invalid errors type'
    except TypeError as exc:
        assert str(exc) == f"open() argument 'errors' must be str or None, not {expected_type}"

# Unknown handler is not checked at open time: missing file raises FileNotFoundError,
# illegal newline raises ValueError, and UTF-8 text writes succeed.
try:
    open(root / 'errors_missing.txt', 'r', errors='bogus')
    assert False, 'expected FileNotFoundError'
except FileNotFoundError:
    pass

try:
    open(root / 'errors_valid.txt', 'r', errors='bogus', newline='bad')
    assert False, 'expected ValueError for illegal newline'
except ValueError as exc:
    assert str(exc) == 'illegal newline value: bad'

with open(root / 'errors_write.txt', 'w', encoding='utf-8', errors='bogus') as f:
    assert f.errors == 'bogus'
    assert f.write('alpha β') == 7
assert (root / 'errors_write.txt').read_bytes() == b'alpha \xce\xb2'

# Decoding invalid UTF-8 with strict, replace, ignore, and backslashreplace.
for strict_arg in (None, 'strict'):
    with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors=strict_arg) as f:
        assert f.read(0) == ''
        try:
            f.read()
            assert False, 'expected UnicodeDecodeError'
        except UnicodeDecodeError as exc:
            assert str(exc) == "'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"

with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='replace') as f:
    assert f.read(4) == 'ab\ufffdc'
    pos = f.tell()
    assert f.readline() == 'd\n'
    assert f.readlines() == ['ef\ufffd\ufffdgh\n', '\ufffd(']
    f.seek(pos)
    assert f.read() == 'd\nef\ufffd\ufffdgh\n\ufffd('

with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='replace') as f:
    lines = []
    for line in f:
        lines.append(line)
    assert lines == ['ab\ufffdcd\n', 'ef\ufffd\ufffdgh\n', '\ufffd(']

with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='ignore') as f:
    assert f.read() == 'abcd\nefgh\n('
with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='ignore') as f:
    assert f.readline() == 'abcd\n'
    assert [line for line in f] == ['efgh\n', '(']

with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='backslashreplace') as f:
    assert f.readlines() == ['ab\\xffcd\n', 'ef\\xfe\\x80gh\n', '\\xc3(']

# Universal newline translation runs after error handling.
(root / 'errors_crlf.txt').write_bytes(b'a\r\xff\nb\rc')
with open(root / 'errors_crlf.txt', 'r', encoding='utf-8', errors='ignore', newline=None) as f:
    assert f.read() == 'a\nb\nc'
with open(root / 'errors_crlf.txt', 'r', encoding='utf-8', errors='ignore', newline='') as f:
    assert f.read() == 'a\r\nb\rc'
with open(root / 'errors_crlf.txt', 'r', encoding='utf-8', errors='replace', newline='') as f:
    assert f.readlines() == ['a\r', '\ufffd\n', 'b\r', 'c']

# Encode-only handlers and unknown handlers fail on decode error.
for encode_only in ('xmlcharrefreplace', 'namereplace'):
    with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors=encode_only) as f:
        try:
            f.read()
            assert False, 'expected TypeError for encode-only handler'
        except TypeError as exc:
            assert str(exc) == "don't know how to handle UnicodeDecodeError in error callback"

for unknown_name in ('bogus', 'STRICT', ''):
    with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors=unknown_name) as f:
        try:
            f.read()
            assert False, 'expected LookupError for unknown handler'
        except LookupError as exc:
            assert str(exc) == f"unknown error handler name '{unknown_name}'"

# surrogatepass re-raises UnicodeDecodeError on non-surrogate invalid UTF-8 in both.
with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='surrogatepass') as f:
    try:
        f.read()
        assert False, 'expected UnicodeDecodeError for non-surrogate invalid byte'
    except UnicodeDecodeError as exc:
        assert str(exc) == "'utf-8' codec can't decode byte 0xff in position 2: invalid start byte"

# Monty strings cannot hold lone surrogates, so surrogateescape and CESU-8 surrogatepass raise NotImplementedError.
if is_monty:
    with open(root / 'errors_bad.txt', 'r', encoding='utf-8', errors='surrogateescape') as f:
        try:
            f.read()
            assert False, 'expected NotImplementedError for surrogateescape'
        except NotImplementedError as exc:
            assert (
                str(exc)
                == "the 'surrogateescape' error handler is not supported by Monty for decoding: Monty strings cannot contain the lone surrogate characters it produces"
            )
    (root / 'errors_cesu8.txt').write_bytes(b'x\xed\xa0\x80y')
    with open(root / 'errors_cesu8.txt', 'r', encoding='utf-8', errors='surrogatepass') as f:
        try:
            f.read()
            assert False, 'expected NotImplementedError for surrogatepass on CESU-8 surrogate'
        except NotImplementedError as exc:
            assert (
                str(exc)
                == "the 'surrogatepass' error handler is not supported by Monty for decoding: Monty strings cannot contain the lone surrogate characters it produces"
            )

# Path.open(), csv.reader(), and json.load() share the same errors decoding path.
with (root / 'errors_bad.txt').open('r', encoding='utf-8', errors='replace') as f:
    assert f.errors == 'replace'
    assert f.readline() == 'ab\ufffdcd\n'

(root / 'errors_data.csv').write_bytes(b'k,v\r\na,b\xffc\r\n')
with open(root / 'errors_data.csv', 'r', encoding='utf-8', errors='replace', newline='') as f:
    assert list(csv.reader(f)) == [['k', 'v'], ['a', 'b\ufffdc']]

(root / 'errors_data.json').write_bytes(b'{"msg": "hi\xff"}')
with open(root / 'errors_data.json', 'r', encoding='utf-8', errors='ignore') as f:
    assert json.load(f) == {'msg': 'hi'}
