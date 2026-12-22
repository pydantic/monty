import json as _json
from unittest import TestCase

class _JSONTestCase(TestCase):
    json = _json
    loads = staticmethod(_json.loads)
    dumps = staticmethod(_json.dumps)
    JSONDecodeError = staticmethod(_json.JSONDecodeError)

class PyTest(_JSONTestCase): ...
class CTest(_JSONTestCase): ...
