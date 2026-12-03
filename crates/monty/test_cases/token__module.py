# token is vendored from CPython's own source; see crates/monty/stdlib/
import sys
import token
import token as again
from token import EXACT_TOKEN_TYPES, ISEOF, ISNONTERMINAL, ISTERMINAL, tok_name

is_monty = sys.platform == 'monty'

# === Module identity and metadata ===
assert token is again
assert token.__name__ == 'token'
if is_monty:
    assert token.__file__ == '<stdlib>/token.py'

try:
    import token.missing

    assert False, 'expected ModuleNotFoundError'
except ModuleNotFoundError as exc:
    assert str(exc) == "No module named 'token.missing'; 'token' is not a package"

# === Constants ===
assert token.ENDMARKER == 0
assert token.NAME == 1
assert token.NUMBER == 2
assert token.STRING == 3
assert token.NEWLINE == 4
assert token.INDENT == 5
assert token.DEDENT == 6
assert token.LPAR == 7
assert token.OP == 55
assert token.TYPE_IGNORE == 56
assert token.SOFT_KEYWORD == 58
assert token.FSTRING_START == 59
assert token.TSTRING_START == 62
assert token.TSTRING_END == 64
assert token.COMMENT == 65
assert token.NL == 66
assert token.ERRORTOKEN == 67
assert token.ENCODING == 68
assert token.N_TOKENS == 69
assert token.NT_OFFSET == 256

# === tok_name ===
# every public int constant maps back to its name
assert len(tok_name) == 71
assert tok_name[0] == 'ENDMARKER'
assert tok_name[token.OP] == 'OP'
assert tok_name[token.N_TOKENS] == 'N_TOKENS'
assert tok_name[token.NT_OFFSET] == 'NT_OFFSET'
for value, name in tok_name.items():
    assert getattr(token, name) == value
assert sorted(tok_name) == list(range(token.N_TOKENS + 1)) + [token.NT_OFFSET]
assert all(isinstance(v, int) for v in tok_name), 'tok_name keys are ints'
assert 'tok_name' not in tok_name.values()

# === __all__ ===
assert token.__all__[:5] == ['tok_name', 'ISTERMINAL', 'ISNONTERMINAL', 'ISEOF', 'EXACT_TOKEN_TYPES']
assert token.__all__[5:] == list(tok_name.values())
assert len(token.__all__) == 76
assert len(set(token.__all__)) == len(token.__all__)

ns = {}
exec('from token import *', ns)
assert sorted(k for k in ns if k != '__builtins__') == sorted(token.__all__)
assert ns['tok_name'] is tok_name

# === EXACT_TOKEN_TYPES ===
assert len(EXACT_TOKEN_TYPES) == 48
assert EXACT_TOKEN_TYPES['('] == token.LPAR
assert EXACT_TOKEN_TYPES['**='] == token.DOUBLESTAREQUAL
assert EXACT_TOKEN_TYPES['->'] == token.RARROW
assert EXACT_TOKEN_TYPES['...'] == token.ELLIPSIS
assert EXACT_TOKEN_TYPES['!'] == token.EXCLAMATION
assert EXACT_TOKEN_TYPES[':='] == token.COLONEQUAL
assert tok_name[EXACT_TOKEN_TYPES['@=']] == 'ATEQUAL'
assert all(token.ISTERMINAL(t) for t in EXACT_TOKEN_TYPES.values()), 'exact types are terminal'
assert len(set(EXACT_TOKEN_TYPES.values())) == len(EXACT_TOKEN_TYPES)

# === IS* helpers ===
assert ISTERMINAL(0), '0 is terminal'
assert ISTERMINAL(token.N_TOKENS), 'N_TOKENS is terminal'
assert ISTERMINAL(255), '255 is terminal'
assert not ISTERMINAL(256), '256 is not terminal'
assert ISTERMINAL(-1), '-1 is terminal'
assert not ISNONTERMINAL(255), '255 is not nonterminal'
assert ISNONTERMINAL(256), '256 is nonterminal'
assert ISNONTERMINAL(1000), '1000 is nonterminal'
assert ISEOF(token.ENDMARKER), 'ENDMARKER is EOF'
assert not ISEOF(token.NAME), 'NAME is not EOF'
assert ISEOF(0.0), '0.0 compares equal to ENDMARKER'
assert ISTERMINAL(True), 'True is terminal'
