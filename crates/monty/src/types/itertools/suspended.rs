//! Continuations for adaptors that may enter Python when they advance.

use serde::{Deserialize, Serialize};

use super::ItertoolsIter;
use crate::{
    args::ArgValues,
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropWithContext, HeapId},
    modules::ModuleFunctions,
    types::{List, Type},
    value::Value,
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Adaptor {
    pub(super) type_: Type,
    /// The private list created by `itertools::finish_setup`, shared across steps.
    pub(super) state: Value,
}

impl Adaptor {
    pub(crate) fn allocate(type_: Type, state: Vec<Value>, vm: &mut VM<'_>) -> Value {
        let state = Value::allocate(List::new(state), vm.heap);
        Value::allocate(ItertoolsIter::Suspended(Self { type_, state }), vm.heap)
    }

    pub(super) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Value::Ref(id) = self.state {
            on_child(id);
        }
    }

    pub(super) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.state.py_dec_ref_ids(stack);
    }

    pub(super) fn next(type_: Type, state: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let next = builtin(BuiltinsFunctions::Next);
        let stop = type_value(Type::StopIteration);
        let exception = type_value(Type::BaseException);
        let tuple = type_value(Type::Tuple);
        let len = builtin(BuiltinsFunctions::Len);
        let truth = helper(FrozenFunctions::TruthTest);
        match type_ {
            Type::ItertoolsPairwise => {
                vm.call_frozen_exact(FrozenFunction::ItertoolsPairwise, [state, next, stop, exception])
            }
            Type::ItertoolsCompress => vm.call_frozen_exact(FrozenFunction::ItertoolsCompress, [state, next, truth]),
            Type::ItertoolsIslice => {
                vm.call_frozen_exact(FrozenFunction::ItertoolsIslice, [state, next, stop, exception])
            }
            Type::ItertoolsChain => vm.call_frozen_exact(
                FrozenFunction::ItertoolsChain,
                [state, next, stop, exception, type_value(Type::Iterator)],
            ),
            Type::ItertoolsCycle => vm.call_frozen_exact(FrozenFunction::ItertoolsCycle, [state, next, stop, len]),
            Type::ItertoolsTakeWhile | Type::ItertoolsDropWhile | Type::ItertoolsFilterFalse => {
                vm.call_frozen_exact(FrozenFunction::ItertoolsPredicate, [state, next, stop, truth])
            }
            Type::ItertoolsStarMap => vm.call_frozen_exact(FrozenFunction::ItertoolsStarMap, [state, next, tuple]),
            Type::ItertoolsAccumulate => vm.call_frozen_exact(FrozenFunction::ItertoolsAccumulate, [state, next]),
            Type::ItertoolsBatched => vm.call_frozen_exact(
                FrozenFunction::ItertoolsBatched,
                [
                    state,
                    next,
                    stop,
                    exception,
                    tuple,
                    len,
                    helper(FrozenFunctions::ItertoolsIncompleteBatch),
                ],
            ),
            Type::ItertoolsZipLongest => vm.call_frozen_exact(
                FrozenFunction::ItertoolsZipLongest,
                [state, next, stop, exception, tuple, len, type_value(Type::Range)],
            ),
            _ => unreachable!("adaptor has no frozen step"),
        }
    }
}

pub(crate) const fn helper(function: FrozenFunctions) -> Value {
    Value::ModuleFunction(ModuleFunctions::Frozen(function))
}

pub(crate) const fn builtin(function: BuiltinsFunctions) -> Value {
    Value::Builtin(Builtins::Function(function))
}

pub(crate) const fn type_value(type_: Type) -> Value {
    Value::Builtin(Builtins::Type(type_))
}

pub(crate) fn incomplete_batch(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    args.drop_with(vm);
    Err(ExcType::batched_incomplete())
}

pub(crate) const PAIRWISE: &str = r"
def __monty_pairwise(state, next_, stop, exception):
    source = state[0]
    if source is None:
        raise stop
    try:
        if not state[1]:
            state[2] = next_(source)
            state[1] = True
            source = state[0]
            if source is None:
                state[2] = None
                raise stop
        first = state[2]
        second = next_(source)
    except exception:
        state[0] = state[2] = None
        raise
    state[2] = second
    return (first, second)
";

pub(crate) const COMPRESS: &str = r"
def __monty_compress(state, next_, truth):
    while True:
        item = next_(state[0])
        selector = next_(state[1])
        if truth(selector):
            return item
";

pub(crate) const ISLICE: &str = r"
def __monty_islice(state, next_, stop, exception):
    source, _, limit, step, _ = state
    if source is None:
        raise stop
    try:
        while state[4] < state[1]:
            next_(source)
            state[4] += 1
        if limit is not None and state[4] >= limit:
            raise stop
        item = next_(source)
    except exception:
        state[0] = None
        raise
    state[4] += 1
    target = state[1] + step
    state[1] = limit if limit is not None and target > limit else target
    return item
";

pub(crate) const CHAIN: &str = r"
def __monty_chain(state, next_, stop, exception, iter_):
    while state[0] is not None:
        if state[1] is None:
            try:
                state[1] = iter_(next_(state[0]))
            except stop:
                state[0] = None
                raise stop
            except exception:
                state[0] = None
                raise
        try:
            return next_(state[1])
        except stop:
            state[1] = None
    raise stop
";

pub(crate) const CYCLE: &str = r"
def __monty_cycle(state, next_, stop, len_):
    saved = state[1]
    if state[0] is not None:
        try:
            item = next_(state[0])
        except stop:
            state[0] = None
        else:
            saved.append(item)
            return item
    if not saved:
        raise stop
    index = state[2]
    state[2] = (index + 1) % len_(saved)
    return saved[index]
";

pub(crate) const PREDICATE: &str = r"
def __monty_predicate(state, next_, stop, truth):
    source, predicate, mode = state
    if source is None:
        raise stop
    while True:
        item = next_(source)
        if mode == 3:
            return item
        tested = item if mode == 2 and predicate is None else predicate(item)
        if truth(tested):
            if mode == 0:
                return item
        elif mode == 0:
            state[0] = state[1] = None
            raise stop
        else:
            if mode == 1:
                state[2] = 3
            return item
";

pub(crate) const STARMAP: &str = r"
def __monty_starmap(state, next_, tuple_):
    args = next_(state[0])
    return state[1](*tuple_(args))
";

pub(crate) const ACCUMULATE: &str = r"
def __monty_accumulate(state, next_):
    if state[2] is not None:
        total = state[2]
        state[2] = None
    else:
        item = next_(state[0])
        if not state[3]:
            total = item
        elif state[1] is None:
            total = state[4] + item
        else:
            total = state[1](state[4], item)
    state[3] = True
    state[4] = total
    return total
";

pub(crate) const BATCHED: &str = r"
def __monty_batched(state, next_, stop, exception, tuple_, len_, incomplete):
    source, n, strict = state
    if source is None:
        raise stop
    batch = []
    try:
        while len_(batch) < n:
            batch.append(next_(source))
    except stop:
        if not batch or strict:
            state[0] = None
            if batch:
                incomplete()
            raise stop
    except exception:
        state[0] = None
        raise
    return tuple_(batch)
";

pub(crate) const ZIP_LONGEST: &str = r"
def __monty_zip_longest(state, next_, stop, exception, tuple_, len_, range_):
    sources, fill, active = state
    if not active:
        raise stop
    row = []
    for index in range_(len_(sources)):
        source = sources[index]
        if source is None:
            row.append(fill)
            continue
        try:
            item = next_(source)
        except stop:
            if sources[index] is not None:
                sources[index] = None
                state[2] -= 1
            if not state[2]:
                raise stop
            item = fill
        except exception:
            state[2] = 0
            raise
        row.append(item)
    return tuple_(row)
";
