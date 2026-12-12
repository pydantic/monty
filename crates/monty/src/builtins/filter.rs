//! Argument binding for the lazy filter iterator.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    exception_private::RunResult,
    types::map_filter::MapFilter,
};

/// Acquires the source iterator at construction, leaving predicate calls until advancement.
pub fn builtin_filter(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let args = args.reject_kwargs("filter", vm.heap)?;
    let (function, iterable) = args.get_two_args("filter", vm.heap)?;
    MapFilter::new_filter(function, iterable, vm)
}

/// Legacy frozen source retained for sessions created before native iterators.
pub(crate) const FILTER_SOURCE: &str = r"
def __monty_filter(function, iterable, iter_, next_):
    class filter:
        def __init__(self, function, iterator):
            self.function = function
            self.iterator = iterator

        def __iter__(self):
            return self

        def __next__(self):
            while True:
                item = next_(self.iterator)
                if self.function is None:
                    keep = item
                else:
                    keep = self.function(item)
                if keep:
                    return item
                item = None
                keep = None

    return filter(function, iter_(iterable))
";
