from copy import deepcopy


class RequestError(ValueError):
    def __init__(self, path, status):
        self.path = path
        ValueError.__init__(self, status, path)


class Missing(RequestError):
    pass


class Invalid(RequestError):
    pass


record = Missing('/data', 404)
assert record.args == (404, '/data')
assert record.path == '/data'
assert str(record) == "(404, '/data')"
assert repr(record) == "Missing(404, '/data')"
assert type(record) is Missing
assert isinstance(record, (Invalid, RequestError))
assert issubclass(Missing, ValueError)


def fail():
    raise record


try:
    try:
        fail()
    except Invalid:
        assert False
    except (Invalid, RequestError) as caught:
        assert caught is record
        raise
except ValueError as caught:
    assert caught is record

try:
    raise Exception('outer')
except Exception as outer:
    try:
        raise record from KeyError
    except Missing as caught:
        assert isinstance(caught.__cause__, KeyError)
        assert caught.__context__ is outer
        assert caught.__suppress_context__


class Signal(BaseException):
    pass


try:
    raise Signal from Missing('cause', 2)
except Exception:
    assert False
except Signal as signal:
    assert signal.args == ()
    assert signal.__cause__.path == 'cause'
    assert str(signal) == ''
    assert repr(signal) == 'Signal()'


class Manager:
    def __enter__(self):
        pass

    def __exit__(self, kind, value, tb):
        assert kind is Missing and value is record
        return True


with Manager():
    raise record

Dynamic = type('Dynamic', (KeyError,), {})
assert str(Dynamic('key')) == "'key'"
assert Dynamic('key').args == ('key',)
try:
    raise Missing
except TypeError:
    pass
else:
    assert False, 'raising the class must run its initializer'


def bad_key(item):
    raise Missing(item, 5)


try:
    sorted(['alpha'], key=bad_key)
except Missing as caught:
    assert caught.args == (5, 'alpha')
    assert caught.path == 'alpha'


class Raw(Exception):
    pass


details = []
error = Raw(details)
details.append(error)
clone = deepcopy(error)
assert clone.args[0] is not details
assert clone.args[0][0].args[0] is clone.args[0]
error.args = ['changed']
assert error.args == ('changed',)


class Shadow(Exception):
    args = 'class default'


shadow = Shadow('stored')
assert shadow.args == 'class default'
shadow.args = 42
assert shadow.args == 42
assert str(shadow) == 'stored'


class Finished(StopIteration):
    pass


class Empty:
    def __iter__(self):
        return self

    def __next__(self):
        raise Finished(17)


def delegate():
    result = yield from Empty()
    yield result


assert next(delegate()) == 17


class NoMessage(Exception):
    def __str__(self):
        raise ValueError('should only format on demand')


try:
    raise NoMessage
except NoMessage as caught:
    assert caught.args == ()
