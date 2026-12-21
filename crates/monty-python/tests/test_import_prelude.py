from pathlib import Path

import pytest
from inline_snapshot import snapshot

from pydantic_monty import AsyncMonty, Monty, MontyRuntimeError, MontyTypingError, MountDir


def test_import_prelude_names(pool: Monty):
    with pool.checkout() as session:
        assert session.feed_run("json.loads('42')") == snapshot(42)
        assert session.feed_run('def f(): return math.sqrt(9)\nf()') == snapshot(3.0)
        assert session.feed_run("textwrap.dedent('  hello')") == snapshot('hello')
        assert session.feed_run('m = json\nimport json as explicit\nm is explicit') == snapshot(True)
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('pathlib')
        assert str(exc_info.value) == snapshot("NameError: name 'pathlib' is not defined")


def test_import_prelude_disabled(pool: Monty):
    with pool.checkout(import_prelude=False) as session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run("json.loads('42')")
        assert str(exc_info.value) == snapshot(
            "NameError: name 'json' is not defined. Did you forget to import 'json'?"
        )
        assert session.feed_run("import json\njson.loads('42')") == snapshot(42)


def test_import_prelude_is_lazy(pool: Monty):
    with pool.checkout() as session:
        assert session.feed_run("import sys\n'json' in sys.modules, 'json' in sys.lazy_modules") == snapshot(
            (False, True)
        )
        assert session.feed_run("json.loads('42')\n'json' in sys.modules, 'json' in sys.lazy_modules") == snapshot(
            (True, False)
        )


def test_import_prelude_wins_over_external_lookup(pool: Monty):
    with pool.checkout() as session:
        # the prelude bound `time`, so the host is never asked for it
        assert session.feed_run('type(time).__name__', external_lookup={'time': 7}) == snapshot('module')
        # once unbound, the name is looked up as any other
        assert session.feed_run('del time\ntime', external_lookup={'time': 8}) == snapshot(8)
    with pool.checkout(import_prelude=False) as session:
        assert session.feed_run('time', external_lookup={'time': 7}) == snapshot(7)


def test_inputs_and_assignments_shadow_the_import_prelude(pool: Monty):
    with pool.checkout() as session:
        assert session.feed_run('json', inputs={'json': '42'}) == snapshot('42')
        assert session.feed_run('import json as j\nj.loads(json)') == snapshot(42)
        assert session.feed_run('math = 3\nmath + 1') == snapshot(4)


@pytest.mark.parametrize('import_prelude', [True, False])
def test_import_prelude_type_check(pool: Monty, import_prelude: bool):
    with pool.checkout(type_check=True, import_prelude=import_prelude) as session:
        if import_prelude:
            assert session.feed_run("math.sqrt(json.loads('81'))") == snapshot(9.0)
        else:
            with pytest.raises(MontyTypingError) as exc_info:
                session.feed_run("math.sqrt(json.loads('81'))")
            assert str(exc_info.value) == snapshot("""\
error[unresolved-reference]: Name `math` used when not defined
 --> main.py:1:1
  |
1 | math.sqrt(json.loads('81'))
  | ^^^^

error[unresolved-reference]: Name `json` used when not defined
 --> main.py:1:11
  |
1 | math.sqrt(json.loads('81'))
  |           ^^^^

""")


def test_import_prelude_types_earlier_definitions(pool: Monty):
    with pool.checkout(type_check=True, type_check_format='concise') as session:
        session.feed_run("def f(x: datetime.date) -> str:\n    return 'yes'")
        with pytest.raises(MontyTypingError) as exc_info:
            session.feed_run('f(42)')
        assert str(exc_info.value) == snapshot(
            'main.py:1:3: error[invalid-argument-type] Argument to function `f` is incorrect: Expected `date`, found `Literal[42]`\n'
        )


def test_import_prelude_skips_names_the_stubs_declare(pool: Monty):
    def now() -> int:
        return 42

    stubs = 'def time() -> int: ...'
    with pool.checkout(type_check=True, type_check_format='concise', type_check_stubs=stubs) as session:
        # the host declared `time`, so the prelude leaves it to `external_lookup`
        assert session.feed_run('time()', external_lookup={'time': now}) == snapshot(42)
        with pytest.raises(MontyTypingError) as exc_info:
            session.feed_run('time.sleep(0)')
        assert str(exc_info.value) == snapshot(
            'main.py:1:1: error[missing-attribute] Function `time` has no attribute `sleep`\n'
        )
        # the rest of the prelude is still bound
        assert session.feed_run("json.loads('1')") == snapshot(1)


def test_import_prelude_keeps_a_leading_future_import_first(pool: Monty):
    with pool.checkout(type_check=True) as session:
        code = 'from __future__ import annotations  # ty: ignore[import-not-found]\nmath.sqrt(4)'
        assert session.feed_run(code) == snapshot(2.0)


async def test_import_prelude_async():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            assert await session.feed_run("json.loads('42')") == snapshot(42)
        async with pool.checkout(import_prelude=False) as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                await session.feed_run("json.loads('42')")
            assert str(exc_info.value) == snapshot(
                "NameError: name 'json' is not defined. Did you forget to import 'json'?"
            )


def test_file_modules_get_no_import_prelude(pool: Monty, tmp_path: Path):
    (tmp_path / 'helpers.py').write_text('def parse(s):\n    return json.loads(s)\n')
    with MountDir(host_path=str(tmp_path), virtual_path='/proj', mode='read-only') as mount:
        with pool.checkout() as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run("import helpers\nhelpers.parse('1')", mount=mount)
            assert str(exc_info.value) == snapshot(
                "NameError: name 'json' is not defined. Did you forget to import 'json'?"
            )
            assert session.feed_run("json.loads('1')", mount=mount) == snapshot(1)


def test_a_dump_keeps_the_sessions_import_prelude(pool: Monty):
    with pool.checkout(type_check=True) as session:
        session.feed_run('x = 1')
        with_prelude = session.dump()
    with pool.checkout(import_prelude=False) as session:
        session.feed_run('x = 1')
        without_prelude = session.dump()
    # the bindings travel in the dump; the restoring checkout's setting does not apply
    with pool.checkout(import_prelude=False) as session:
        session.load_session(with_prelude)
        assert session.feed_run("json.loads('42') + x") == snapshot(43)
    with pool.checkout() as session:
        session.load_session(without_prelude)
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run("json.loads('42')")
        assert str(exc_info.value) == snapshot(
            "NameError: name 'json' is not defined. Did you forget to import 'json'?"
        )
