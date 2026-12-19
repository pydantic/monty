def check(e):
    try:
        raise e
    except KeyError, IndexError:
        return 'lookup'
    except ValueError, TypeError:
        return 'value/type'
    except Exception:
        return 'other'


print([check(e) for e in (KeyError(), TypeError(), IndexError(), OSError(), UnicodeError())])
