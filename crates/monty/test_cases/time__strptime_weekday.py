import time
from datetime import datetime

for text, format_string, weekday in [
    ('2024-12-31 Mon', '%Y-%m-%d %a', 0),
    ('2024-12-31 Sunday', '%Y-%m-%d %A', 6),
    ('2024-12-31 0', '%Y-%m-%d %w', 6),
    ('2024-12-31 1', '%Y-%m-%d %u', 0),
    ('2024-12-31', '%Y-%m-%d', 1),
]:
    parsed = time.strptime(text, format_string)
    assert parsed[:3] == (2024, 12, 31)
    assert parsed.tm_yday == 366
    assert parsed.tm_wday == weekday

assert datetime.strptime('2024-12-31 Mon', '%Y-%m-%d %a').weekday() == 1
