"""Error-mapping tests: MontyRuntimeError / MontySyntaxError shape, display and tracebacks."""

from __future__ import annotations

import asyncio
import binascii
import csv
import json
import statistics
import tomllib

import pytest
from conftest import RunMonty
from inline_snapshot import snapshot

from pydantic_monty import FunctionSnapshot, Monty, MontyComplete, MontyError, MontyRuntimeError, MontySyntaxError

# === MontyRuntimeError tests ===


def test_zero_division_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('1 / 0')
    # Check that it's also a MontyError
    assert isinstance(exc_info.value, MontyError)
    # Check the inner exception
    inner = exc_info.value.exception()
    assert isinstance(inner, ZeroDivisionError)


@pytest.mark.parametrize('args', [(), (None,), (False,), (7,), ('message',)])
def test_host_system_exit(monty_run: RunMonty, args: tuple[object, ...]):
    def stop():
        raise SystemExit(*args)

    code, received = monty_run(
        'try:\n    stop()\nexcept SystemExit as exc:\n    result = exc.code, exc.args\nresult',
        external_lookup={'stop': stop},
    )
    expected = SystemExit(*args)
    assert type(code) is type(expected.code)
    assert (code, received) == (expected.code, expected.args)


@pytest.mark.parametrize('args', [(), (None,), (False,), (0,), (7,), ('7',)])
def test_system_exit_as_value(monty_run: RunMonty, args: tuple[object, ...]):
    expected = SystemExit(*args)
    result = monty_run('SystemExit(*args)', inputs={'args': args})
    assert isinstance(result, SystemExit)
    assert type(result.code) is type(expected.code)
    assert result.code == expected.code
    assert result.args == args

    code = monty_run('get_exit().code', external_lookup={'get_exit': lambda: expected})
    assert type(code) is type(expected.code)
    assert code == expected.code


def test_host_exit_code_str_raises(monty_run: RunMonty):
    class Status:
        def __str__(self):
            raise ValueError('bad status')

    def stop():
        raise SystemExit(Status())

    with pytest.raises(MontyRuntimeError) as caught:
        monty_run('stop()', external_lookup={'stop': stop})
    exc = caught.value.exception()
    assert isinstance(exc, SystemExit)
    assert exc.code == ''


@pytest.mark.parametrize('code', [None, False, 7, 'message'])
def test_reraise_host_system_exit_with_new_code(monty_run: RunMonty, code: object):
    def stop():
        raise SystemExit(code)

    with pytest.raises(MontyRuntimeError) as caught:
        monty_run(
            'try:\n    stop()\nexcept SystemExit as exc:\n    exc.code = 12\n    raise',
            external_lookup={'stop': stop},
        )
    exc = caught.value.exception()
    assert isinstance(exc, SystemExit)
    assert exc.code == 12


def test_system_exit_shares_string_status(pool: Monty):
    with pool.checkout() as session:
        session.feed_run("text = 'status' * 24; first = SystemExit(text); second = SystemExit(); second.code = text")
        assert session.dump().count(b'status' * 24) == 1
        assert session.feed_run('first.code is second.code')
        assert session.feed_run('second').code == 'status' * 24


def test_overflowing_system_exit_code_at_host_boundary(monty_run: RunMonty):
    def stop():
        raise SystemExit(2**100)

    with pytest.raises(MontyRuntimeError) as caught:
        monty_run('stop()', external_lookup={'stop': stop})
    exc = caught.value.exception()
    assert isinstance(exc, SystemExit)
    assert exc.code == -1


def test_system_exit_arguments_survive_dump(pool: Monty):
    with pool.checkout() as session:
        session.feed_run("args = ['old']; status = ['new']; exc = SystemExit(args); exc.code = status")
        dump = session.dump()
    with pool.checkout() as restored:
        restored.load_session(dump)
        assert restored.feed_run('exc.args[0] is args and exc.code is status')


def test_child_exit_survives_dump_during_cleanup(pool: Monty):
    code = """
import asyncio
exit_error = SystemExit('child')
async def child():
    raise exit_error
async def parent():
    try:
        await asyncio.create_task(child())
    finally:
        checkpoint()
try:
    asyncio.run(parent())
except SystemExit as exc:
    same = exc is exit_error
same
"""
    with pool.checkout() as session:
        pending = session.feed_start(code)
        assert isinstance(pending, FunctionSnapshot)
        assert pending.function_name == 'checkpoint'
        dump = pending.dump()

    with pool.checkout() as restored:
        cleanup = restored.load_snapshot(dump)
        assert isinstance(cleanup, FunctionSnapshot)
        result = cleanup.resume({'return_value': None})
        assert isinstance(result, MontyComplete)
        assert result.output is True


def test_value_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise ValueError('bad value')")
    inner = exc_info.value.exception()
    assert isinstance(inner, ValueError)
    assert str(inner) == snapshot('bad value')


def test_asyncio_invalid_state_error(monty_run: RunMonty):
    code = """
import asyncio

async def main():
    task = asyncio.create_task(asyncio.sleep(10))
    task.result()

asyncio.run(main())
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    inner = exc_info.value.exception()
    assert isinstance(inner, asyncio.InvalidStateError)
    assert str(inner) == snapshot('Result is not set.')


def test_unicode_encode_error(monty_run: RunMonty):
    # `str.encode('ascii')` on a non-ascii string raises `UnicodeEncodeError`
    # inside the sandbox; the structured constructor fields travel with the
    # exception so `.exception()` rebuilds the real `UnicodeEncodeError`.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("'café'.encode('ascii')")
    inner = exc_info.value.exception()
    assert isinstance(inner, UnicodeEncodeError)
    assert inner.encoding == snapshot('ascii')
    assert inner.object == snapshot('café')
    assert inner.start == snapshot(3)
    assert inner.end == snapshot(4)
    assert inner.reason == snapshot('ordinal not in range(128)')
    assert str(inner) == snapshot(
        "'ascii' codec can't encode character '\\xe9' in position 3: ordinal not in range(128)"
    )


def test_unicode_decode_error(monty_run: RunMonty):
    # `bytes.decode('ascii')` on non-ascii bytes raises `UnicodeDecodeError`
    # inside the sandbox; as in `test_unicode_encode_error`, `.exception()`
    # rebuilds the real `UnicodeDecodeError` from the structured fields.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("b'\\xe9'.decode('ascii')")
    inner = exc_info.value.exception()
    assert isinstance(inner, UnicodeDecodeError)
    assert inner.encoding == snapshot('ascii')
    assert inner.object == snapshot(b'\xe9')
    assert inner.start == snapshot(0)
    assert inner.end == snapshot(1)
    assert inner.reason == snapshot('ordinal not in range(128)')
    assert str(inner) == snapshot("'ascii' codec can't decode byte 0xe9 in position 0: ordinal not in range(128)")


def test_unicode_error_message_only_fallback(monty_run: RunMonty):
    # A `UnicodeDecodeError` raised manually inside the sandbox has no
    # structured fields (Monty exception constructors are message-only), so
    # `.exception()` falls back to a `ValueError` carrying the message.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise UnicodeDecodeError('nope')")
    inner = exc_info.value.exception()
    assert isinstance(inner, ValueError)
    assert not isinstance(inner, UnicodeDecodeError)
    assert str(inner) == snapshot('nope')


def test_json_decode_error(monty_run: RunMonty):
    # A `json.loads` failure inside the sandbox surfaces as a real
    # `json.JSONDecodeError`: the structured `msg`/`doc`/`pos`/`lineno`/`colno`
    # fields travel with the exception, like unicode errors above.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import json\njson.loads('[1,\\n2,]')")
    inner = exc_info.value.exception()
    assert isinstance(inner, json.JSONDecodeError)
    assert isinstance(inner, ValueError)
    assert str(inner) == snapshot('Illegal trailing comma before end of array: line 2 column 2 (char 5)')
    assert inner.msg == snapshot('Illegal trailing comma before end of array')
    assert inner.lineno == snapshot(2)
    assert inner.colno == snapshot(2)
    assert inner.pos == snapshot(5)
    assert inner.doc == '[1,\n2,]'


def test_json_decode_error_doc_dropped_for_huge_documents(monty_run: RunMonty):
    # Documents over the payload size cap are not carried: `doc` is '' on the
    # surfaced exception. The location attributes and message must still be
    # right — the constructor recomputes them from `doc`, so this exercises
    # the empty-doc overrides (a multi-line document makes wrong recomputed
    # values distinguishable: from '' they would be lineno=1, colno=pos+1).
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import json\njson.loads('[' + '1,\\n' * 30000 + 'x')")
    inner = exc_info.value.exception()
    assert isinstance(inner, json.JSONDecodeError)
    assert str(inner) == snapshot('Expecting value: line 30001 column 1 (char 90001)')
    assert (inner.msg, inner.lineno, inner.colno, inner.pos) == snapshot(('Expecting value', 30001, 1, 90001))
    assert inner.doc == ''


def test_json_decode_error_message_only_fallback(monty_run: RunMonty):
    # A `JSONDecodeError` raised manually inside the sandbox has no location
    # suffix to parse, so `.exception()` falls back to a `ValueError`.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import json\nraise json.JSONDecodeError('nope')")
    inner = exc_info.value.exception()
    assert isinstance(inner, ValueError)
    assert not isinstance(inner, json.JSONDecodeError)
    assert str(inner) == snapshot('nope')


def test_toml_decode_error(monty_run: RunMonty):
    # `tomllib.TOMLDecodeError` carries the same five attributes as
    # `json.JSONDecodeError`, so it surfaces through the same payload.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import tomllib\ntomllib.loads('a = 1\\nb = [1,,]')")
    inner = exc_info.value.exception()
    assert isinstance(inner, tomllib.TOMLDecodeError)
    assert isinstance(inner, ValueError)
    assert str(inner) == snapshot('Invalid value (at line 2, column 8)')
    assert inner.msg == snapshot('Invalid value')
    assert (inner.lineno, inner.colno, inner.pos) == snapshot((2, 8, 13))
    assert inner.doc == 'a = 1\nb = [1,,]'


def test_toml_decode_error_at_end_of_document(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import tomllib\ntomllib.loads('a = \\'x')")
    inner = exc_info.value.exception()
    assert isinstance(inner, tomllib.TOMLDecodeError)
    assert str(inner) == snapshot('Expected "\'" (at end of document)')
    assert (inner.lineno, inner.colno, inner.pos) == snapshot((1, 7, 6))


def test_toml_decode_error_long_key(monty_run: RunMonty):
    # The key repr makes `msg` longer than the 64 KiB document cap; the payload must survive.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import tomllib\nk = 'k' * 70_000\ntomllib.loads(f'[{k}]\\n[{k}]')")
    inner = exc_info.value.exception()
    assert isinstance(inner, tomllib.TOMLDecodeError)
    assert inner.msg == f'Cannot declare ({"k" * 70_000!r},) twice'
    assert inner.doc == ''
    assert (inner.lineno, inner.colno, inner.pos) == snapshot((2, 70002, 140004))


def test_binascii_error(monty_run: RunMonty):
    # A sandbox `base64` failure surfaces as the real stdlib class, not a bare `ValueError`.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import base64\nbase64.b64decode(b'YWJ')")
    inner = exc_info.value.exception()
    assert isinstance(inner, binascii.Error)
    assert isinstance(inner, ValueError)
    assert str(inner) == snapshot('Incorrect padding')


def test_statistics_error(monty_run: RunMonty):
    # A sandbox `statistics` failure surfaces as the real stdlib class, a `ValueError` subclass.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('import statistics\nstatistics.mean([])')
    inner = exc_info.value.exception()
    assert isinstance(inner, statistics.StatisticsError)
    assert isinstance(inner, ValueError)
    assert str(inner) == snapshot('mean requires at least one data point')


def test_csv_error(monty_run: RunMonty):
    # A sandbox `csv` failure surfaces as the real stdlib class, a direct `Exception` subclass.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('import csv\nlist(csv.reader([1]))')
    inner = exc_info.value.exception()
    assert isinstance(inner, csv.Error)
    assert not isinstance(inner, ValueError)
    assert str(inner) == snapshot('iterator should return strings, not int (the file should be opened in text mode)')


def test_type_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("'string' + 1")
    assert isinstance(exc_info.value.exception(), TypeError)


def test_index_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('[1, 2, 3][10]')
    assert isinstance(exc_info.value.exception(), IndexError)


def test_key_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("{'a': 1}['b']")
    assert isinstance(exc_info.value.exception(), KeyError)


def test_attribute_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise AttributeError('no such attr')")
    inner = exc_info.value.exception()
    assert isinstance(inner, AttributeError)
    assert str(inner) == snapshot('no such attr')


def test_name_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('undefined_variable')
    assert isinstance(exc_info.value.exception(), NameError)


def test_assertion_error(monty_run: RunMonty):
    # `assert False` adds no information, so no pytest-style detail is added.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('assert False')
    inner = exc_info.value.exception()
    assert isinstance(inner, AssertionError)
    assert str(inner) == snapshot('')


def test_assertion_error_comparison(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('assert 1 == 2')
    inner = exc_info.value.exception()
    assert isinstance(inner, AssertionError)
    assert str(inner) == snapshot('assert 1 == 2')


def test_assertion_error_annotations_disabled(pool: Monty):
    # `assert_message_annotations=False` restores CPython's empty AssertionError.
    with pool.checkout(assert_message_annotations=False) as session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('assert 1 == 2')
    inner = exc_info.value.exception()
    assert isinstance(inner, AssertionError)
    assert str(inner) == snapshot('')


def test_assertion_error_annotations_custom_limit(pool: Monty):
    # An int customizes the per-operand repr truncation length.
    with pool.checkout(assert_message_annotations=6) as session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run("assert 'abcdefghij' == ''")
    inner = exc_info.value.exception()
    assert isinstance(inner, AssertionError)
    assert str(inner) == snapshot("assert 'abcde… == ''")


@pytest.mark.parametrize('value', [0, -1, 2**32])
def test_assertion_error_annotations_invalid_limit(pool: Monty, value: int):
    with pytest.raises(ValueError) as exc_info:
        pool.checkout(assert_message_annotations=value)
    assert exc_info.value.args[0] == snapshot('assert_message_annotations int value must be between 1 and 2**32 - 1')


def test_assertion_error_with_message(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("assert False, 'custom message'")
    inner = exc_info.value.exception()
    assert isinstance(inner, AssertionError)
    assert str(inner) == snapshot('custom message')


def test_runtime_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise RuntimeError('runtime error')")
    inner = exc_info.value.exception()
    assert isinstance(inner, RuntimeError)
    assert str(inner) == snapshot('runtime error')


def test_not_implemented_error(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise NotImplementedError('not implemented')")
    inner = exc_info.value.exception()
    assert isinstance(inner, NotImplementedError)
    assert str(inner) == snapshot('not implemented')


# === MontySyntaxError tests ===
# Syntax errors surface at feed_run time, not at construction.


def test_syntax_error_on_feed(monty_run: RunMonty):
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('def')
    # Check that it's also a MontyError
    assert isinstance(exc_info.value, MontyError)
    # Check the inner exception
    inner = exc_info.value.exception()
    assert isinstance(inner, SyntaxError)


def test_syntax_error_unclosed_paren(monty_run: RunMonty):
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('print(1')
    assert isinstance(exc_info.value.exception(), SyntaxError)


def test_syntax_error_invalid_syntax(monty_run: RunMonty):
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('x = = 1')
    assert isinstance(exc_info.value.exception(), SyntaxError)


def test_syntax_error_lone_surrogate(monty_run: RunMonty):
    # Lone surrogates cannot be encoded as UTF-8, so they are not valid Python
    # source. feed_run reports this as MontySyntaxError rather than letting
    # PyO3's raw UnicodeEncodeError bubble out.
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('\ud83d')
    assert str(exc_info.value) == snapshot('source code is not valid UTF-8 (contains lone surrogates)')
    inner = exc_info.value.exception()
    assert isinstance(inner, SyntaxError)


def test_runtime_error_input_value_lone_surrogate(monty_run: RunMonty):
    # An input string containing a lone surrogate fails UTF-8 conversion during
    # `py_to_monty`, raising a real `UnicodeEncodeError` (a `ValueError`
    # subclass). `.exception()` falls back to a plain `ValueError` carrying
    # the same message rather than `UnicodeEncodeError`, since Monty only
    # stores the formatted message and CPython's real `UnicodeEncodeError`
    # constructor requires 5 positional args (`encoding, object, start, end,
    # reason`) that a single string can't satisfy.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('x', inputs={'x': '\ud83d'})
    assert str(exc_info.value) == snapshot(
        "UnicodeEncodeError: 'utf-8' codec can't encode character '\\ud83d' in position 0: surrogates not allowed"
    )
    inner = exc_info.value.exception()
    assert isinstance(inner, ValueError)


def test_runtime_error_input_key_lone_surrogate(monty_run: RunMonty):
    # An input *key* containing a lone surrogate also goes through UTF-8
    # conversion; wrap it the same way.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('x', inputs={'\ud83d': 1})
    assert isinstance(exc_info.value.exception(), ValueError)


def test_syntax_error_stubs_lone_surrogate(pool: Monty):
    # Stubs are parsed as Python source, so invalid UTF-8 is not valid source
    # text. We surface this as `MontySyntaxError` rather than letting PyO3's
    # `UnicodeEncodeError` bubble up.
    with pytest.raises(MontySyntaxError) as exc_info:
        with pool.checkout(type_check=True, type_check_stubs='\ud83d') as session:
            session.feed_run('1')
    assert str(exc_info.value) == snapshot('type_check_stubs is not valid UTF-8')


# === Catching with base class ===


def test_catch_with_base_class(monty_run: RunMonty):
    with pytest.raises(MontyError):
        monty_run('1 / 0')


def test_catch_syntax_error_with_base_class(monty_run: RunMonty):
    with pytest.raises(MontyError):
        monty_run('def')


# === Exception handling within Monty ===


def test_raise_caught_exception(monty_run: RunMonty):
    code = """
try:
    1 / 0
except ZeroDivisionError as e:
    result = 'caught'
result
"""
    assert monty_run(code) == snapshot('caught')


def test_exception_in_function(monty_run: RunMonty):
    code = """
def fail():
    raise ValueError('from function')

fail()
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    inner = exc_info.value.exception()
    assert isinstance(inner, ValueError)
    assert str(inner) == snapshot('from function')


# === Display and str methods ===


def test_display_traceback(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('1 / 0')
    display = exc_info.value.display()
    assert 'Traceback (most recent call last):' in display
    assert 'ZeroDivisionError' in display


def test_display_type_msg(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise ValueError('test message')")
    assert exc_info.value.display('type-msg') == snapshot('ValueError: test message')


def test_runtime_display(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise ValueError('test message')")
    assert exc_info.value.display('msg') == snapshot('test message')
    assert exc_info.value.display('type-msg') == snapshot('ValueError: test message')
    # traceback filenames are `<python-input-N>` style in the session/REPL model
    assert exc_info.value.display() == snapshot("""\
Traceback (most recent call last):
  File "<python-input-0>", line 1, in <module>
    raise ValueError('test message')
ValueError: test message\
""")


def test_multiline_span_traceback(monty_run: RunMonty):
    # Regression test for #631: a frame spanning multiple lines can end on a
    # lower column than it starts (hanging-indent `)`); the client-side wire
    # validation used to reject the whole exception payload as malformed.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('def f(a):\n    raise ValueError("boom")\n\nr = f(\n    a=1,\n)\n')
    assert exc_info.value.display() == snapshot("""\
Traceback (most recent call last):
  File "<python-input-0>", line 4, in <module>
    r = f(
        a=1,
    )
  File "<python-input-0>", line 2, in f
    raise ValueError("boom")
ValueError: boom\
""")


def test_str_returns_msg(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise ValueError('test message')")
    assert str(exc_info.value) == snapshot('ValueError: test message')


def test_syntax_error_display(monty_run: RunMonty):
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('def')
    assert exc_info.value.display() == snapshot("""\
Traceback (most recent call last):
  File "<python-input-0>", line 1
    def
       ~
SyntaxError: Expected an identifier\
""")
    assert exc_info.value.display('type-msg') == snapshot('SyntaxError: Expected an identifier')
    assert exc_info.value.display('msg') == snapshot('Expected an identifier')


def test_syntax_error_str(monty_run: RunMonty):
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('def')
    # str() returns just the message
    assert 'SyntaxError' not in str(exc_info.value)


# === Traceback tests ===


def test_traceback_frames(monty_run: RunMonty):
    code = """\
def inner():
    raise ValueError('error')

def outer():
    inner()

outer()
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    frames = exc_info.value.traceback()
    assert isinstance(frames, list)
    assert len(frames) >= 2  # At least module level, outer(), and inner()

    assert exc_info.value.display() == snapshot("""\
Traceback (most recent call last):
  File "<python-input-0>", line 7, in <module>
    outer()
    ~~~~~~~
  File "<python-input-0>", line 5, in outer
    inner()
    ~~~~~~~
  File "<python-input-0>", line 2, in inner
    raise ValueError('error')
ValueError: error\
""")

    assert [f.dict() for f in frames] == snapshot(
        [
            {
                'filename': '<python-input-0>',
                'line': 7,
                'column': 1,
                'end_line': 7,
                'end_column': 8,
                'function_name': '<module>',
                'source_line': 'outer()',
            },
            {
                'filename': '<python-input-0>',
                'line': 5,
                'column': 5,
                'end_line': 5,
                'end_column': 12,
                'function_name': 'outer',
                'source_line': '    inner()',
            },
            {
                'filename': '<python-input-0>',
                'line': 2,
                'column': 11,
                'end_line': 2,
                'end_column': 30,
                'function_name': 'inner',
                'source_line': "    raise ValueError('error')",
            },
        ]
    )


def test_frame_properties(monty_run: RunMonty):
    code = """
def foo():
    raise ValueError('test')

foo()
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    frames = exc_info.value.traceback()

    assert [f.dict() for f in frames] == snapshot(
        [
            {
                'filename': '<python-input-0>',
                'line': 5,
                'column': 1,
                'end_line': 5,
                'end_column': 6,
                'function_name': '<module>',
                'source_line': 'foo()',
            },
            {
                'filename': '<python-input-0>',
                'line': 3,
                'column': 11,
                'end_line': 3,
                'end_column': 29,
                'function_name': 'foo',
                'source_line': "    raise ValueError('test')",
            },
        ]
    )


# === Repr tests ===


def test_runtime_error_repr(monty_run: RunMonty):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("raise ValueError('test')")
    assert repr(exc_info.value) == snapshot('MontyRuntimeError(ValueError: test)')


def test_syntax_error_repr(monty_run: RunMonty):
    with pytest.raises(MontySyntaxError) as exc_info:
        monty_run('def')
    assert repr(exc_info.value) == snapshot('MontySyntaxError(Expected an identifier)')


def test_frame_repr(monty_run: RunMonty):
    code = """
def foo():
    raise ValueError('test')

foo()
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    frame = exc_info.value.traceback()[0]
    assert repr(frame) == snapshot("Frame(filename='<python-input-0>', line=5, column=1, function_name='<module>')")


def test_non_ascii_earlier_line_does_not_shift_columns(monty_run: RunMonty):
    # CodeRange stores raw byte offsets and the SourceMap expands them lazily,
    # so a multi-byte character on an earlier line must not shift the column
    # reported for a later line. Columns are characters, not bytes — the non-
    # ASCII slow path in SourceMap::resolve_byte is the interesting code here.
    code = "greeting = 'héllo'\nundefined_name\n"
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    frames = exc_info.value.traceback()
    assert [f.dict() for f in frames] == snapshot(
        [
            {
                'filename': '<python-input-0>',
                'line': 2,
                'column': 1,
                'end_line': 2,
                'end_column': 15,
                'function_name': '<module>',
                'source_line': 'undefined_name',
            }
        ]
    )
