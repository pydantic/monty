# Unicode word characters and boundaries in re

import re


def starts(pattern, string):
    return [m.start() for m in re.finditer(pattern, string)]


# A word character is alphanumeric or underscore. Include marks, join controls,
# a connector other than underscore and a circled letter (a symbol).
chars = 'a_éব٣²½Ⅷ\u0301\u09be\u200c\u200d\u203fⒶ!'
words = [c for c in chars if c.isalnum() or c == '_']
others = [c for c in chars if c not in words]
for pattern in (r'\w', r'[\w]', r'[^\W]'):
    assert re.findall(pattern, chars) == words
for pattern in (r'\W', r'[\W]', r'[^\w]'):
    assert re.findall(pattern, chars) == others

assert re.findall(r'[\w-]+', 'x²-y\u0301z') == ['x²-y', 'z']
assert re.findall(r'[^\W\d_]+', 'ab1²_বা') == ['ab', '²', 'ব']
assert re.findall(r'[\w\b]+', 'a\x08\u0301b') == ['a\x08', 'b']
assert re.findall(r'\w+', 'cafe\u0301s cafés') == ['cafe', 's', 'cafés']

# বাংলা has a letter, two marks, a letter and a final mark.
assert re.findall(r'\b\w+\b', 'বাংলা') == ['ব', 'ল']
assert starts(r'\b', 'বাংলা') == [0, 1, 3, 4]
assert starts(r'\B', 'বাংলা') == [2, 5]
assert starts(r'\b', 'x²y') == [0, 3]
assert starts(r'\B', '') == [0]
assert re.search(r'(\w)\b(\W)', 'e\u0301').groups() == ('e', '\u0301')
assert re.findall(r'(?<=\b\w)\W', 'a\u0301 ab!') == ['\u0301']
assert re.compile(r'\b\w').search('²a', 1) is None
assert re.compile(r'a\b').search('a²', 0, 1).span() == (0, 1)
assert re.split(r'\b', 'a\u0301b') == ['', 'a', '\u0301', 'b', '']

# A compiled pattern can alternate between ASCII and Unicode subjects.
token = re.compile(r'\b\w+\b')
assert token.findall('cat dog') == ['cat', 'dog']
assert token.findall('বাংলা x²y') == ['ব', 'ল', 'x²y']
assert token.findall('dog') == ['dog']

# Scanning a long gap before the first match must stay within the backtracking limit.
assert re.search(r'\b', ' ' * 500000 + 'cat').start() == 500000
assert re.search(r'\btarget\b', 'এটি বাংলা। ' * 40000) is None

# U+0345 folds to iota. IGNORECASE folds literals in a class but leaves categories alone.
assert re.findall(r'\b\w+', 'Ι\u0345ι', re.I) == ['Ι', 'ι']
assert re.findall(r'(?i)[\wι]+', 'Ι\u0345') == ['Ι\u0345']
assert re.findall(r'(?i)[\Wk]+', 'aK\u0345') == ['K\u0345']
assert re.findall(r'(?i)[^\Wk]', 'Ka\u0345') == ['a']
assert re.findall(r'(?i:[\Wk])[\Wk]', 'Kk\u0345KK') == ['Kk']

# Bytes keep ASCII word semantics.
assert re.findall(rb'\w+', b'\xe9\xb2_a') == [b'_a']
assert re.findall(rb'[^\W]', b'a\xb2') == [b'a']
assert starts(rb'\b', b'a\xb2b') == [0, 1, 2, 3]
