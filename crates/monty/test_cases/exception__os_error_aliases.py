# === Builtin type aliases ===
assert IOError is OSError
assert EnvironmentError is OSError
assert IOError.__name__ == 'OSError'
assert EnvironmentError.__name__ == 'OSError'
assert issubclass(FileNotFoundError, IOError)
assert issubclass(PermissionError, EnvironmentError)
assert issubclass(IOError, Exception)
assert issubclass(EnvironmentError, Exception)

# === Constructors ===
assert type(IOError()) is OSError
assert type(EnvironmentError()) is OSError
assert IOError().args == ()
assert EnvironmentError().args == ()
assert type(IOError('read failed')) is OSError
assert type(EnvironmentError('access failed')) is OSError
assert IOError('read failed').args == ('read failed',)
assert EnvironmentError('access failed').args == ('access failed',)
assert repr(EnvironmentError('access failed')) == "OSError('access failed')"

# === Catching and raising ===
try:
    raise FileNotFoundError('missing')
except IOError as exc:
    assert type(exc) is FileNotFoundError
    assert str(exc) == 'missing'

try:
    raise OSError('failed')
except EnvironmentError as exc:
    assert type(exc) is OSError
    assert str(exc) == 'failed'

try:
    raise IOError('read failed')
except OSError as exc:
    assert type(exc) is OSError
    assert str(exc) == 'read failed'

try:
    raise EnvironmentError('access failed')
except OSError as exc:
    assert type(exc) is OSError
    assert str(exc) == 'access failed'


# === Function loads also resolve the builtin aliases ===
def check_builtin_fallback():
    assert IOError is OSError
    try:
        raise IOError('function')
    except EnvironmentError as exc:
        assert type(exc) is OSError
        assert str(exc) == 'function'


check_builtin_fallback()


# === Local names override the builtin fallback ===
def check_local_shadowing(IOError):
    EnvironmentError = ValueError
    assert IOError is KeyError
    assert EnvironmentError is ValueError
    try:
        raise ValueError('local')
    except EnvironmentError as exc:
        assert type(exc) is ValueError


check_local_shadowing(KeyError)
assert IOError is OSError
assert EnvironmentError is OSError

# Keep both builtin types in the REPL snapshot after their names are shadowed.
os_error_aliases = (IOError, EnvironmentError)

# === Global names override the builtin fallback ===
IOError = KeyError
EnvironmentError = ValueError
assert IOError is KeyError
assert EnvironmentError is ValueError
assert type(OSError()) is OSError


def check_global_shadowing():
    try:
        raise KeyError('global')
    except IOError as exc:
        assert type(exc) is KeyError

    try:
        raise ValueError('global')
    except EnvironmentError as exc:
        assert type(exc) is ValueError


check_global_shadowing()
