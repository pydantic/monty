# /// monty
# xfail = ['monty']
# ///
# Instance truth tests do not dispatch __bool__ yet (see limitations/classes.md).
import base64


class Casefold:
    def __bool__(self):
        encoded[:] = b'MI======'
        return False


encoded = bytearray(b'ME======')
assert base64.b32decode(encoded, casefold=Casefold()) == b'b'
encoded[:] = b'ME======'
assert base64.b32decode(encoded, casefold=Casefold(), map01=b'I') == b'a'
