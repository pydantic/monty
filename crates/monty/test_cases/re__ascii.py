import re

assert re.search('style', 'ſtyle', re.A | re.I) is None
assert re.fullmatch('style', 'STYLE', re.A | re.I) is not None
assert re.fullmatch('style', 'ſtyle', re.I) is not None
assert re.findall(r'(?ai)[a-z]+', 'ſtyle Kelvin') == ['tyle', 'elvin']
assert re.findall(r'(?ai)[^a-z]', 'kKſS') == ['K', 'ſ']
assert re.findall(r'(?ai)[À-Ö]', 'Àà') == ['À']
assert re.findall(r'(?ai)\x6b', 'kKK') == ['k', 'K']
assert re.findall(r'(?ai)é', 'éÉ') == ['é']
assert re.findall(r'\w+', 'café ٣4', re.A) == ['caf', '4']
assert re.findall(r'(?a)[\W_]+', 'abc_é3') == ['_é']
assert re.findall(r'(?a)[^\D]+', '٣4') == ['4']
assert re.findall(r'(?a)\s+', ' \t\u00a0\n') == [' \t', '\n']
assert re.findall(r'(?a)\S+', 'é\u00a0 9') == ['é\u00a0', '9']
assert re.findall(r'(?a)\b\w+\b', 'éabcé') == ['abc']
assert re.findall(r'(?a)\B', '') == ['']
assert re.search(r'[A-Za-z]+\b:', 'a' * 2500 + '.', re.A) is None
assert re.search(r'(?a)(?:[A-Za-z.])+\b:', 'a' * 2500 + '.') is None
assert re.search(r'(?a:\w+\b):', 'a' * 2500 + '.') is None
assert re.search(r'(?a:\w+\b)[:;]', 'a' * 2500 + '.') is None
assert re.findall(r'(?a:\b)(?i:k)', 'aK') == ['K']
assert re.findall(r'(?a:\b)(?i:[k])', 'aK') == ['K']
assert re.compile(r'\w+\B!', re.A).search('a' * 2500 + '.') is None
assert [m.span() for m in re.finditer(r'\B', 'é😀', re.A)] == [(0, 0), (1, 1), (2, 2)]
assert re.findall(r'.\b', 'éa', re.A) == ['é', 'a']
assert re.findall(r'[^a]\b', 'éa', re.A) == ['é']
assert re.findall(r'\W\b', 'éa', re.A) == ['é']
assert re.findall(r'\b(?u:\w+)', 'éaé', re.A) == ['aé']
assert re.findall(r'(?ai)\b\w+\b', 'ſKK') == ['K']
assert re.findall(r'(?a:\w+)|\w+', 'aé') == ['a', 'é']
assert re.findall(r'(?ai)[A-c]', 'aZſK_') == ['a', 'Z', '_']
assert re.fullmatch(r'(?a:\w+)(?u:\w+)\w', 'aéé') is not None
assert re.fullmatch(r'(?a)\w(?u:\w)\w', 'aéé') is None
assert re.fullmatch(r'(?ai:k(?-i:k))', 'Kk') is not None
assert re.fullmatch(r'(?ai:k(?-i:k))', 'KK') is None
assert re.fullmatch(r'(?a).[^a]\D', '😀é٣') is not None
assert re.findall(rb'\w+', b'abc\xff', re.A) == [b'abc']
