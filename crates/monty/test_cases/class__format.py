# === __format__ uses class lookup and receives the original spec ===


class Money:
    def __init__(self, n):
        self.n = n

    def __format__(self, spec):
        return f'${self.n:{spec or ".2f"}}'

    def __str__(self):
        return 'cash'

    def __repr__(self):
        return '€'


class Price(Money):
    pass


price = Price(5)
price.__format__ = lambda spec: 'shadowed'
assert f'{price}' == f'{price:}' == format(price) == '{}'.format(price) == '$5.00'
assert f'{price:.1f}' == format(price, '.1f') == '{:.1f}'.format(price) == '$5.0'
assert f'{price=}' == 'price=€'
assert f'{price=:}' == 'price=$5.00'
assert f'{price!s:>5}' == '{!s:>5}'.format(price) == ' cash'
assert f'{price!r}' == '{!r}'.format(price) == '€'
assert f'{price!a}' == '{!a}'.format(price) == r'\u20ac'


class EchoSpec:
    def __format__(self, spec):
        return spec


echo = EchoSpec()
assert f'{echo:{echo:unit}}' == 'unit'
assert f'{echo:<05}' == '<05'
assert f'{echo:9999999999999999999999d}' == '9999999999999999999999d'
assert f'{echo:hello}' == format(echo, 'hello') == '{:hello}'.format(echo) == 'hello'
assert f'{echo:unit-{3}}' == '{:unit-{}}'.format(echo, 3) == 'unit-3'


class BadFormat:
    def __format__(self, spec):
        return 42


try:
    format(BadFormat())
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'BadFormat.__format__() must return a str, not int'
