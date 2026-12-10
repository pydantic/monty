import asyncio
import types
from types import get_original_bases, new_class, prepare_class, resolve_bases


def generate():
    yield 1


async def result():
    return 1


assert types.FunctionType is type(generate)
assert types.FunctionType is types.LambdaType
assert types.GeneratorType is type(generate())
coro = result()
assert types.CoroutineType is type(coro)
assert asyncio.run(coro) == 1
assert types.BuiltinFunctionType is type(len)
assert types.BuiltinMethodType is type([].append)
assert types.BuiltinMethodType is types.BuiltinFunctionType
assert types.ModuleType is type(types)
assert types.GenericAlias is type(list[int])
assert types.UnionType is type(int | str)
assert types.EllipsisType is type(...)
assert types.NoneType is type(None)
assert types.NotImplementedType is type(NotImplemented)


class Base:
    pass


class Other:
    pass


class Entries:
    def __mro_entries__(self, bases):
        return (Base, Other)


def body(ns):
    ns['value'] = 42


bases = (Entries(),)
assert resolve_bases(bases) == (Base, Other)
unchanged = (Base,)
assert resolve_bases(unchanged) is unchanged
assert prepare_class('Child', (Base,)) == (type, {}, {})
child = new_class('Child', bases, exec_body=body)
assert child.__bases__ == (Base, Other)
assert child.value == 42
assert get_original_bases(child) == bases
assert get_original_bases(Base) == (object,)
