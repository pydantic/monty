# difflib is vendored from CPython's own source, with patches; see crates/monty/stdlib/
# Ports the module's doctests, which the CPython suite cannot run on Monty, and covers what that suite skips.
import difflib
import keyword
from difflib import (
    IS_CHARACTER_JUNK,
    IS_LINE_JUNK,
    Differ,
    HtmlDiff,
    Match,
    SequenceMatcher,
    context_diff,
    get_close_matches,
    ndiff,
    restore,
    unified_diff,
)

assert difflib.__all__ == [
    'get_close_matches',
    'ndiff',
    'restore',
    'SequenceMatcher',
    'Differ',
    'IS_CHARACTER_JUNK',
    'IS_LINE_JUNK',
    'context_diff',
    'unified_diff',
    'diff_bytes',
    'HtmlDiff',
    'Match',
]

# === SequenceMatcher ===
s = SequenceMatcher(lambda x: x == ' ', 'private Thread currentThread;', 'private volatile Thread currentThread;')
assert round(s.ratio(), 2) == 0.87
assert s.get_matching_blocks() == [Match(0, 0, 8), Match(8, 17, 21), Match(29, 38, 0)]
assert s.get_opcodes() == [('equal', 0, 8, 0, 8), ('insert', 8, 8, 8, 17), ('equal', 8, 29, 17, 38)]

s = SequenceMatcher(None, 'abxcd', 'abcd')
assert repr(s.get_matching_blocks()) == '[Match(a=0, b=0, size=2), Match(a=3, b=2, size=2), Match(a=5, b=4, size=0)]'
assert s.get_matching_blocks()[0].size == 2

a = 'qabxcd'
b = 'abycdf'
assert SequenceMatcher(None, a, b).get_opcodes() == [
    ('delete', 0, 1, 0, 0),
    ('equal', 1, 3, 0, 2),
    ('replace', 3, 4, 2, 3),
    ('equal', 4, 6, 3, 5),
    ('insert', 6, 6, 5, 6),
]

s = SequenceMatcher(None, 'abcd', 'bcde')
assert s.ratio() == 0.75
assert s.quick_ratio() == 0.75
assert s.real_quick_ratio() == 1.0
s.set_seq1('bcde')
assert s.ratio() == 1.0
s.set_seq2('xyz')
assert s.ratio() == 0.0
s = SequenceMatcher()
s.set_seqs('abcd', 'bcde')
assert s.ratio() == 0.75
assert SequenceMatcher(None, '', '').ratio() == 1.0
assert SequenceMatcher(None, [1, 2, 3], (1, 3)).get_opcodes() == [
    ('equal', 0, 1, 0, 1),
    ('delete', 1, 2, 1, 1),
    ('equal', 2, 3, 1, 2),
]

# find_longest_match, with and without junk
s = SequenceMatcher(None, ' abcd', 'abcd abcd')
assert s.find_longest_match(0, 5, 0, 9) == Match(a=0, b=4, size=5)
assert s.find_longest_match() == Match(a=0, b=4, size=5)
s = SequenceMatcher(lambda x: x == ' ', ' abcd', 'abcd abcd')
assert s.find_longest_match(0, 5, 0, 9) == Match(a=1, b=0, size=4)
assert SequenceMatcher(None, 'ab', 'c').find_longest_match(0, 2, 0, 1) == Match(a=0, b=0, size=0)

# isjunk marks elements of b as junk
s = SequenceMatcher(lambda x: x in ' b', 'a b c', 'ab c d')
assert s.bjunk == {' ', 'b'}
assert s.get_opcodes() == [('equal', 0, 1, 0, 1), ('delete', 1, 2, 1, 1), ('equal', 2, 5, 1, 4), ('insert', 5, 5, 4, 6)]

# get_grouped_opcodes
a = list(map(str, range(1, 40)))
b = a[:]
b[8:8] = ['i']
b[20] += 'x'
b[23:28] = []
b[30] += 'y'
assert list(SequenceMatcher(None, a, b).get_grouped_opcodes()) == [
    [('equal', 5, 8, 5, 8), ('insert', 8, 8, 8, 9), ('equal', 8, 11, 9, 12)],
    [
        ('equal', 16, 19, 17, 20),
        ('replace', 19, 20, 20, 21),
        ('equal', 20, 22, 21, 23),
        ('delete', 22, 27, 23, 23),
        ('equal', 27, 30, 23, 26),
    ],
    [('equal', 31, 34, 27, 30), ('replace', 34, 35, 30, 31), ('equal', 35, 38, 31, 34)],
]
assert list(SequenceMatcher(None, 'ab', 'ab').get_grouped_opcodes(0)) == []

# autojunk treats elements making up more than 1% of a long b as popular
long_a = 'x' * 50 + 'y' * 200
long_b = 'x' * 100 + 'y' * 200
s = SequenceMatcher(None, long_a, long_b)
assert s.bpopular == {'x', 'y'}
assert s.get_matching_blocks() == [Match(a=0, b=0, size=50), Match(a=250, b=300, size=0)]
s = SequenceMatcher(None, long_a, long_b, autojunk=False)
assert s.bpopular == set()
assert s.get_matching_blocks() == [Match(a=0, b=50, size=250), Match(a=250, b=300, size=0)]

# === get_close_matches ===
assert get_close_matches('appel', ['ape', 'apple', 'peach', 'puppy']) == ['apple', 'ape']
assert get_close_matches('wheel', keyword.kwlist) == ['while']
assert get_close_matches('Apple', keyword.kwlist) == []
assert get_close_matches('accept', keyword.kwlist) == ['except']
assert get_close_matches('ab', ['ab', 'ba', 'ab', 'abc', 'b'], n=4, cutoff=0.5) == ['ab', 'ab', 'abc', 'b']
assert get_close_matches('x', []) == []
try:
    get_close_matches('a', ['a'], n=0)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'n must be > 0: 0'
try:
    get_close_matches('a', ['a'], cutoff=1.5)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'cutoff must be in [0.0, 1.0]: 1.5'

# === Junk predicates ===
assert IS_CHARACTER_JUNK(' ') is True
assert IS_CHARACTER_JUNK('\t') is True
assert IS_CHARACTER_JUNK('\n') is False
assert IS_CHARACTER_JUNK('x') is False
assert IS_LINE_JUNK('\n') is True
assert IS_LINE_JUNK('  #   \n') is True
assert IS_LINE_JUNK('hello\n') is False

# === Differ and ndiff ===
text1 = """  1. Beautiful is better than ugly.
  2. Explicit is better than implicit.
  3. Simple is better than complex.
  4. Complex is better than complicated.
""".splitlines(keepends=True)
text2 = """  1. Beautiful is better than ugly.
  3.   Simple is better than complex.
  4. Complicated is better than complex.
  5. Flat is better than nested.
""".splitlines(keepends=True)
assert list(Differ().compare(text1, text2)) == [
    '    1. Beautiful is better than ugly.\n',
    '-   2. Explicit is better than implicit.\n',
    '-   3. Simple is better than complex.\n',
    '+   3.   Simple is better than complex.\n',
    '?     ++\n',
    '-   4. Complex is better than complicated.\n',
    '?            ^                     ---- ^\n',
    '+   4. Complicated is better than complex.\n',
    '?           ++++ ^                      ^\n',
    '+   5. Flat is better than nested.\n',
]
assert list(Differ()._fancy_replace(['abcDefghiJkl\n'], 0, 1, ['abcdefGhijkl\n'], 0, 1)) == [
    '- abcDefghiJkl\n',
    '?    ^  ^  ^\n',
    '+ abcdefGhijkl\n',
    '?    ^  ^  ^\n',
]
assert list(Differ()._qformat('\tabcDefghiJkl\n', '\tabcdefGhijkl\n', '  ^ ^  ^      ', '  ^ ^  ^      ')) == [
    '- \tabcDefghiJkl\n',
    '? \t ^ ^  ^\n',
    '+ \tabcdefGhijkl\n',
    '? \t ^ ^  ^\n',
]

diff = list(ndiff('one\ntwo\nthree\n'.splitlines(keepends=True), 'ode\ntree\nemu\n'.splitlines(keepends=True)))
assert ''.join(diff) == '- one\n?  ^\n+ ode\n?  ^\n- two\n- three\n?  -\n+ tree\n+ emu\n'
assert ''.join(restore(diff, 1)) == 'one\ntwo\nthree\n'
assert ''.join(restore(diff, 2)) == 'ode\ntree\nemu\n'
try:
    list(restore(diff, 3))
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'unknown delta choice (must be 1 or 2): 3'

# charjunk ignores spaces when scoring near-matches
assert list(ndiff(['a b c\n'], ['abc\n'], charjunk=IS_CHARACTER_JUNK)) == [
    '- a b c\n',
    '?  - -\n',
    '+ abc\n',
]

# === unified_diff and context_diff ===
assert list(
    unified_diff(
        'one two three four'.split(),
        'zero one tree four'.split(),
        'Original',
        'Current',
        '2005-01-26 23:30:50',
        '2010-04-02 10:20:52',
        lineterm='',
    )
) == [
    '--- Original\t2005-01-26 23:30:50',
    '+++ Current\t2010-04-02 10:20:52',
    '@@ -1,4 +1,4 @@',
    '+zero',
    ' one',
    '-two',
    '-three',
    '+tree',
    ' four',
]
a = 'one\ntwo\nthree\nfour\n'.splitlines(True)
b = 'zero\none\ntree\nfour\n'.splitlines(True)
assert ''.join(context_diff(a, b, 'Original', 'Current')) == (
    '*** Original\n--- Current\n***************\n*** 1,4 ****\n  one\n! two\n! three\n  four\n'
    '--- 1,4 ----\n+ zero\n  one\n! tree\n  four\n'
)
assert ''.join(unified_diff(a, b, n=0)) == '--- \n+++ \n@@ -0,0 +1 @@\n+zero\n@@ -2,2 +3 @@\n-two\n-three\n+tree\n'
assert list(unified_diff(a, a)) == []
assert list(context_diff([], ['x\n'], lineterm='')) == [
    '*** ',
    '--- ',
    '***************',
    '*** 0 ****',
    '--- 1 ----',
    '+ x\n',
]

# diff_bytes with ASCII content
assert list(difflib.diff_bytes(unified_diff, [b'a\n', b'b\n'], [b'a\n', b'c\n'], b'x', b'y')) == [
    b'--- x\n',
    b'+++ y\n',
    b'@@ -1,2 +1,2 @@\n',
    b' a\n',
    b'-b\n',
    b'+c\n',
]

# === HtmlDiff ===
# intraline changes, tab expansion and wrapping
# anchor ids count tables made in the process, and CPython's harness shares one process across tests
HtmlDiff._default_prefix = 0
html = HtmlDiff(tabsize=4, wrapcolumn=10)
table = html.make_table(
    ['same\n', 'a\tline that changes here\n', 'gone\n'],
    ['same\n', 'a\tline that chunges here\n', 'new\n'],
    'from',
    'to',
)
assert (
    table
    == """
    <table class="diff" id="difflib_chg_to0__top"
           cellspacing="0" cellpadding="0" rules="groups" >
        <colgroup></colgroup> <colgroup></colgroup> <colgroup></colgroup>
        <colgroup></colgroup> <colgroup></colgroup> <colgroup></colgroup>
        <thead><tr><th class="diff_next"><br /></th><th colspan="2" class="diff_header">from</th><th class="diff_next"><br /></th><th colspan="2" class="diff_header">to</th></tr></thead>
        <tbody>
            <tr><td class="diff_next" id="difflib_chg_to0__0"><a href="#difflib_chg_to0__0">f</a></td><td class="diff_header" id="from0_1">1</td><td nowrap="nowrap">same</td><td class="diff_next"><a href="#difflib_chg_to0__0">f</a></td><td class="diff_header" id="to0_1">1</td><td nowrap="nowrap">same</td></tr>
            <tr><td class="diff_next"><a href="#difflib_chg_to0__top">t</a></td><td class="diff_header" id="from0_2">2</td><td class="diff_changed" nowrap="nowrap">a&nbsp;&nbsp;&nbsp;line&nbsp;t</td><td class="diff_next"><a href="#difflib_chg_to0__top">t</a></td><td class="diff_header" id="to0_2">2</td><td class="diff_changed" nowrap="nowrap">a&nbsp;&nbsp;&nbsp;line&nbsp;t</td></tr>
            <tr><td class="diff_next"></td><td class="diff_header">></td><td class="diff_changed" nowrap="nowrap">hat&nbsp;ch<span class="diff_chg">a</span>nge</td><td class="diff_next"></td><td class="diff_header">></td><td class="diff_changed" nowrap="nowrap">hat&nbsp;ch<span class="diff_chg">u</span>nge</td></tr>
            <tr><td class="diff_next"></td><td class="diff_header">></td><td class="diff_changed" nowrap="nowrap">s&nbsp;here</td><td class="diff_next"></td><td class="diff_header">></td><td class="diff_changed" nowrap="nowrap">s&nbsp;here</td></tr>
            <tr><td class="diff_next"></td><td class="diff_header" id="from0_3">3</td><td class="diff_changed" nowrap="nowrap"><span class="diff_sub">gone</span></td><td class="diff_next"></td><td class="diff_header" id="to0_3">3</td><td class="diff_changed" nowrap="nowrap"><span class="diff_add">new</span></td></tr>
        </tbody>
    </table>"""
)
context_table = HtmlDiff().make_table(
    [f'{i}\n' for i in range(20)], [f'{i}\n' for i in range(20) if i != 10], context=True, numlines=1
)
assert context_table.count('<tr>') == 3
assert 'No Differences Found' in HtmlDiff().make_table(['x\n'], ['x\n'], context=True)
page = HtmlDiff().make_file(['a\n'], ['b\n'], charset='us-ascii')
assert '    <meta charset="us-ascii">' in page.splitlines()
