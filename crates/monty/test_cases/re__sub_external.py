# /// monty
# call-external = true
# ///
# A callable `repl` runs in an ordinary frame, so it can suspend to the host.
import re

# === re.sub with a repl that calls the host ===
assert re.sub(r'\w', lambda m: concat_strings(m.group(), '!'), 'ab c') == 'a!b! c!'


def shout(m):
    return concat_strings(m.group(1).upper(), '!')


assert re.compile(r'(\w+)').sub(shout, 'hi there', 1) == 'HI! there'
assert re.sub(r'\d', lambda m: str(add_ints(int(m.group()), 1)), 'a1b9') == 'a2b10'
