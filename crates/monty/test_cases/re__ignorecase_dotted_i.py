# CPython treats i, I, dotted capital I and dotless i as the same letter under re.IGNORECASE.
import re

chars = ['i', 'I', '\u0130', '\u0131']
for pattern in chars:
    for subject in chars:
        assert re.fullmatch(pattern, subject, re.IGNORECASE) is not None

assert re.findall('(?i)i', '\u0130') == ['\u0130']
assert re.findall('(?i:i)', '\u0131') == ['\u0131']
assert re.findall('(?-i:i)', '\u0130', re.IGNORECASE) == []
assert re.findall('[i]', '\u0130\u0131iI', re.IGNORECASE) == ['\u0130', '\u0131', 'i', 'I']
assert re.findall('[^i]', '\u0130\u0131a', re.IGNORECASE) == ['a']
assert re.findall('[a-z]', '\u0130', re.IGNORECASE) == ['\u0130']
assert re.findall('i', '\u0130', re.IGNORECASE | re.ASCII) == []
assert re.findall('i', '\u0130') == []
assert re.findall(b'i', b'iI', re.IGNORECASE) == [b'i', b'I']
