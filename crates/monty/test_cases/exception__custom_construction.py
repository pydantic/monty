from copy import deepcopy


class Problem(ValueError):
    pass


new = BaseException.__new__
init = BaseException.__init__

problem = new(Problem, 'first', 'second', 'third')
assert type(problem) is Problem
assert problem.args == ('first', 'second', 'third')
init(problem, 1, 2, 3)
assert problem.args == (1, 2, 3)

native = new(ValueError, 'original')
assert type(native) is ValueError
init(native, 'replacement')
assert native.args == ('replacement',)
assert str(native) == 'replacement'

for method, args in [(new, ()), (init, ()), (new, (list,)), (init, ([],)), (object.__new__, (Problem,))]:
    try:
        method(*args)
    except TypeError:
        pass
    else:
        assert False, 'invalid exception constructor call succeeded'


class Plain:
    pass


try:
    problem.__class__ = Plain
except TypeError:
    assert type(problem) is Problem
    assert problem.args == (1, 2, 3)
else:
    assert False, 'exception changed to an incompatible class'


class Finished(StopIteration):
    pass


payload = ['done']
stop = Finished(payload)
copy = deepcopy(stop)
assert type(copy) is Finished
assert copy.value == payload and copy.value is not payload
assert copy.value is copy.args[0]
stop.value = 'updated'
assert stop.value == 'updated'
assert stop.args == (payload,)

outer = Problem('outer')
inner = Problem('inner')
try:
    raise outer
except Problem:
    try:
        raise inner
    except Problem:
        assert inner.__context__ is outer
        try:
            raise outer
        except Problem:
            assert outer.__context__ is inner
            assert inner.__context__ is None
