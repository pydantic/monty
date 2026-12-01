# /// monty
# mount-fs = true
# ///
# shlex is vendored from CPython's own source; see crates/monty/stdlib/
import io
import os
import shlex
import shlex as again
import sys
from shlex import join, quote, split

is_monty = sys.platform == 'monty'

# === Module identity and metadata ===
assert shlex is again
assert shlex.__name__ == 'shlex'
assert shlex.__all__ == ['shlex', 'split', 'quote', 'join']
assert (shlex.split, shlex.quote, shlex.join) == (split, quote, join)
if is_monty:
    assert shlex.__file__ == '<stdlib>/shlex.py'

ns = {}
exec('from shlex import *', ns)
assert sorted(k for k in ns if k != '__builtins__') == ['join', 'quote', 'shlex', 'split']

try:
    import shlex.missing

    assert False, 'expected ModuleNotFoundError'
except ModuleNotFoundError as exc:
    assert str(exc) == "No module named 'shlex.missing'; 'shlex' is not a package"

# === quote ===
assert quote('') == "''"
assert quote(None) == "''"
safe = '%+,-./0123456789:=@ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz'
assert quote(safe) == safe
assert quote('hello world') == "'hello world'"
assert quote('a\nb') == "'a\nb'"
for ch in '"`$\\!;<>|&()*?~# \t':
    assert quote(f'x{ch}y') == f"'x{ch}y'"
assert quote("it's") == "'it'\"'\"'s'"
assert quote("'") == "''\"'\"''"
assert quote('café') == "'café'"
assert quote('日本語') == "'日本語'"

for bad, type_name in [(42, 'int'), (b'abc', 'bytes'), (['a'], 'list')]:
    try:
        quote(bad)
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == f'expected string object, got {type_name!r}'

# === join ===
assert join([]) == ''
assert join(['echo', 'hello world', "it's", '--flag=1']) == "echo 'hello world' 'it'\"'\"'s' --flag=1"
assert join(('a ', ' b', '"c"')) == "'a ' ' b' '\"c\"'"
assert join(x.upper() for x in ['ls', '-la', 'my dir']) == "LS -LA 'MY DIR'"

for args in [
    ['cmd', '', 'arg with spaces', "single'quote", 'double"quote', 'back\\slash'],
    ['café', '日本語', '$HOME', 'a#b'],
]:
    assert split(join(args)) == args

# === split (POSIX and non-POSIX) ===
assert split('') == []
assert split('   \t\n  ') == []
assert split('foo   bar\tbaz\nqux') == ['foo', 'bar', 'baz', 'qux']
assert split('a "b c" \'d e\'') == ['a', 'b c', 'd e']
assert split('foo"bar"\'baz\'') == ['foobarbaz']
assert split('foo "" \'\' bar') == ['foo', '', '', 'bar']
assert split('a\\ b "c\\"d\\\\e\\x" \'f\\g\'') == ['a b', 'c"d\\e\\x', 'f\\g']
assert split('a # trailing comment') == ['a', '#', 'trailing', 'comment']
assert split('a # trailing comment', comments=True) == ['a']
assert split('a # line 1\nb # line 2', comments=True) == ['a', 'b']
assert split('héllo café 日本語') == ['héllo', 'café', '日本語']
assert split(io.StringIO('one "two three"')) == ['one', 'two three']

assert split('a "b c" \'d e\'', posix=False) == ['a', '"b c"', "'d e'"]
assert split('foo "" \'\' bar', posix=False) == ['foo', '""', "''", 'bar']
assert split(r'\x bar', posix=False) == ['\\x', 'bar']
assert list(shlex.shlex(r'\x bar', posix=False)) == ['\\', 'x', 'bar']
assert split('a # comment\nb', comments=True, posix=False) == ['a', 'b']

try:
    split(None)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 's argument must not be None'

for bad_input, expected_msg in [
    ('"unterminated', 'No closing quotation'),
    ("'unterminated", 'No closing quotation'),
    ('trailing\\', 'No escaped character'),
]:
    try:
        split(bad_input)
        assert False, 'expected ValueError'
    except ValueError as exc:
        assert str(exc) == expected_msg

# === shlex lexer: POSIX vs non-POSIX, wordchars and punctuation_chars ===
lex_default = shlex.shlex('foo(bar) "baz"')
assert lex_default.eof == ''
assert list(lex_default) == ['foo', '(', 'bar', ')', '"baz"']
assert lex_default.get_token() == ''

lex_posix = shlex.shlex('foo(bar) "baz"', posix=True)
assert lex_posix.eof is None
assert list(lex_posix) == ['foo', '(', 'bar', ')', 'baz']
assert lex_posix.get_token() is None

lex_punct = shlex.shlex('echo hi&&echo bye; (cat <in | tee out)', posix=True, punctuation_chars=True)
assert lex_punct.punctuation_chars == '();<>|&'
assert list(lex_punct) == ['echo', 'hi', '&&', 'echo', 'bye', ';', '(', 'cat', '<', 'in', '|', 'tee', 'out', ')']

try:
    lex_punct.punctuation_chars = '|'
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "property 'punctuation_chars' of 'shlex' object has no setter"

lex_custom = shlex.shlex('a_b__c', punctuation_chars='_')
assert '_' not in lex_custom.wordchars
assert list(lex_custom) == ['a', '_', 'b', '__', 'c']

lex_ws = shlex.shlex('~/a&&b-c --color=auto||d *.py?', punctuation_chars='|')
lex_ws.whitespace_split = True
assert list(lex_ws) == ['~/a&&b-c', '--color=auto', '||', 'd', '*.py?']

# === push_token, push_source, sourcehook, lineno, error_leader ===
lex = shlex.shlex('c')
assert iter(lex) is lex
lex.push_token('b')
lex.push_token('a')
assert [next(lex), next(lex), next(lex)] == ['a', 'b', 'c']
try:
    next(lex)
    assert False, 'expected StopIteration'
except StopIteration:
    pass

lex_src = shlex.shlex('outer1\nouter2', infile='main.sh')
assert lex_src.lineno == 1
assert lex_src.get_token() == 'outer1'
lex_src.push_source(io.StringIO('inner1 inner2'), newfile='sub.sh')
assert lex_src.infile == 'sub.sh'
assert lex_src.lineno == 1
assert [lex_src.get_token(), lex_src.get_token(), lex_src.get_token()] == ['inner1', 'inner2', 'outer2']
assert lex_src.infile == 'main.sh'
assert lex_src.lineno == 2
assert lex_src.error_leader() == '"main.sh", line 2: '
assert lex_src.error_leader('custom.sh', 99) == '"custom.sh", line 99: '

lex_inc = shlex.shlex('source "sub.txt" after')
lex_inc.source = 'source'
lex_inc.sourcehook = lambda name: (name, io.StringIO('from_hook'))
assert list(lex_inc) == ['from_hook', 'after']

# === Filesystem sourcehook and open() streams ===
inc_path = root / 'included.sh'
main_path = root / 'main.sh'
with open(inc_path, 'w') as f:
    f.write('inc_one inc_two\n')
with open(main_path, 'w') as f:
    f.write('before source "included.sh" after\n')

with open(main_path) as f:
    lex_fs = shlex.shlex(f, infile=os.fspath(main_path))
    lex_fs.source = 'source'
    assert [tok for tok in lex_fs] == ['before', 'inc_one', 'inc_two', 'after']

if is_monty:
    lex_stdin = shlex.shlex()
    assert lex_stdin.instream is None
    try:
        lex_stdin.get_token()
        assert False, 'expected AttributeError'
    except AttributeError as exc:
        assert str(exc) == "'NoneType' object has no attribute 'read'"

    with open(inc_path) as f:
        try:
            split(f)
            assert False, 'expected NotImplementedError'
        except NotImplementedError as exc:
            assert str(exc) == "OS function 'Path.read_text' cannot suspend in this synchronous context"
    with open(inc_path) as f:
        assert split(f.read()) == ['inc_one', 'inc_two']
