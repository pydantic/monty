from pathlib import Path

import pytest
from inline_snapshot import snapshot

from pydantic_monty import AsyncMonty, Monty, MontyRuntimeError, MontyTypingError, MountDir


def test_implicit_import_names(pool: Monty):
    with pool.checkout() as session:
        assert session.feed_run("json.loads('42')") == snapshot(42)
        assert session.feed_run('def f(): return math.sqrt(9)\nf()') == snapshot(3.0)
        assert session.feed_run("textwrap.dedent('  hello')") == snapshot('hello')
        assert session.feed_run('m = json\nimport json as explicit\nm is explicit') == snapshot(True)
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('pathlib')
        assert str(exc_info.value) == snapshot("NameError: name 'pathlib' is not defined")


def test_implicit_imports_disabled(pool: Monty):
    with pool.checkout(implicit_imports=False) as session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run("json.loads('42')")
        assert str(exc_info.value) == snapshot(
            "NameError: name 'json' is not defined. Did you forget to import 'json'?"
        )
        assert session.feed_run("import json\njson.loads('42')") == snapshot(42)


def test_external_lookup_wins_over_implicit_import(pool: Monty):
    def now() -> int:
        return 42

    with pool.checkout() as session:
        # a host value, in read position
        assert session.feed_run('time', external_lookup={'time': 7}) == snapshot(7)
        # the lookup's answer is bound for the session, as it always was
        assert session.feed_run('time') == snapshot(7)
    with pool.checkout() as session:
        # a host function, in call position
        assert session.feed_run('time()', external_lookup={'time': now}) == snapshot(42)
        # a name the host leaves undefined falls back to the module
        assert session.feed_run('type(json).__name__', external_lookup={'time': now}) == snapshot('module')


def test_first_binding_lasts_for_the_session(pool: Monty):
    with pool.checkout() as session:
        assert session.feed_run('type(time).__name__') == snapshot('module')
        assert session.feed_run('type(time).__name__', external_lookup={'time': 7}) == snapshot('module')
        assert session.feed_run('time', inputs={'time': 7}) == snapshot(7)
        assert session.feed_run('del time\ntime', external_lookup={'time': 8}) == snapshot(8)


def test_inputs_shadow_implicit_import(pool: Monty):
    with pool.checkout() as session:
        assert session.feed_run('json', inputs={'json': '42'}) == snapshot('42')
        assert session.feed_run('import json as j\nj.loads(json)') == snapshot(42)


@pytest.mark.parametrize('implicit_imports', [True, False])
def test_implicit_imports_type_check(pool: Monty, implicit_imports: bool):
    with pool.checkout(type_check=True, implicit_imports=implicit_imports) as session:
        if implicit_imports:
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


def test_implicit_imports_type_check_stubs_shadow(pool: Monty):
    def now() -> float:
        return 1.5

    stubs = 'def time() -> float: ...'
    with pool.checkout(type_check=True, type_check_stubs=stubs) as session:
        assert session.feed_run('x: float = time()\nx', external_lookup={'time': now}) == snapshot(1.5)
        with pytest.raises(MontyTypingError) as exc_info:
            session.feed_run('time.sleep(0)', external_lookup={'time': now})
        assert str(exc_info.value) == snapshot("""\
error[missing-attribute]: Function `time` has no attribute `sleep`
 --> main.py:1:1
  |
1 | time.sleep(0)
  | ^^^^^^^^^^

""")


async def test_implicit_imports_async():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            assert await session.feed_run("json.loads('42')") == snapshot(42)
        async with pool.checkout(implicit_imports=False) as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                await session.feed_run("json.loads('42')")
            assert str(exc_info.value) == snapshot(
                "NameError: name 'json' is not defined. Did you forget to import 'json'?"
            )


def test_file_modules_get_no_implicit_imports(pool: Monty, tmp_path: Path):
    (tmp_path / 'helpers.py').write_text("def parse(s):\n    return json.loads(s)\n\nroot = 'ok'\n")
    (tmp_path / 'eager.py').write_text('root = math.sqrt(9)\n')
    with MountDir(host_path=str(tmp_path), virtual_path='/proj', mode='read-only') as mount:
        with pool.checkout() as session:
            assert session.feed_run('import helpers\nhelpers.root', mount=mount) == snapshot('ok')
            # a read that runs at import fails the import
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run('import eager', mount=mount)
            assert str(exc_info.value) == snapshot("NameError: name 'math' is not defined")
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run("helpers.parse('1')", mount=mount)
            assert str(exc_info.value) == snapshot(
                "NameError: name 'json' is not defined. Did you forget to import 'json'?"
            )
            # the importing session's own globals still import implicitly
            assert session.feed_run("json.loads('1')", mount=mount) == snapshot(1)
            # and its binding does not leak into the module's namespace
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run("helpers.parse('1')", mount=mount)
            assert str(exc_info.value) == snapshot(
                "NameError: name 'json' is not defined. Did you forget to import 'json'?"
            )
