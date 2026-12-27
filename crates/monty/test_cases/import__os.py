# /// monty
# call-external = true
# ///
# Tests for os module import and os.getenv()

import os

# === os.getenv() with existing variable ===
assert os.getenv('VIRTUAL_HOME') == '/virtual/home'
assert os.getenv('VIRTUAL_USER') == 'testuser'
assert os.getenv('VIRTUAL_EMPTY') == ''

# === os.getenv() with missing variable ===
assert os.getenv('NONEXISTENT') is None
assert os.getenv('ALSO_MISSING') is None

# === os.getenv() with default value ===
assert os.getenv('NONEXISTENT', 'fallback') == 'fallback'
assert os.getenv('ALSO_MISSING', '') == ''
assert os.getenv('MISSING', None) is None

# === os.getenv() existing var ignores default ===
assert os.getenv('VIRTUAL_HOME', 'ignored') == '/virtual/home'
assert os.getenv('VIRTUAL_USER', 'other') == 'testuser'

# === os.getenv() with empty string existing var ===
assert os.getenv('VIRTUAL_EMPTY', 'not_used') == ''

# === os.getenv() accepts key and default as keyword arguments ===
assert os.getenv(key='VIRTUAL_HOME') == '/virtual/home'
assert os.getenv('NONEXISTENT', default='fallback') == 'fallback'
assert os.getenv(key='NONEXISTENT', default='fallback') == 'fallback'
assert os.getenv(default='fallback', key='VIRTUAL_USER') == 'testuser'
assert os.getenv(**{'key': 'VIRTUAL_HOME'}) == '/virtual/home'
