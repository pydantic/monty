SOURCES = [
    "def f():\n    lazy import json",
    "try:\n    lazy import json\nexcept ImportError:\n    pass",
    "lazy from json import *",
    "lazy from json import dumps",
]
for src in SOURCES:
    try:
        compile(src, '<src>', 'exec')
        print('ok')
    except SyntaxError as e:
        print('SyntaxError')
