from this import d, s

import this
import this as again

assert again is this, 'reimports should return the same module'
assert this.__name__ == 'this'
assert s == this.s
assert s.splitlines()[0] == 'Gur Mra bs Clguba, ol Gvz Crgref'
assert len(d) == 52
assert d['A'] == 'N'
assert d['z'] == 'm'
assert getattr(this, 'c') == 97
assert getattr(this, 'i') == 25
