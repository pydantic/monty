use crate::{
    args::{ArgPosIter, ArgValues},
    bytecode::VM,
    exception_private::RunResult,
    heap::{ContainsHeap, DropWithContext, HeapReader},
    value::Value,
};

/// Extracts positional arguments using the caller's name in binding errors.
pub(crate) trait FromPosArgs: Sized + for<'h> DropWithContext<VM<'h>> {
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self>;
}

pub(crate) struct ZeroOrOne(pub Option<Value>);
pub(crate) struct One(pub Value);
pub(crate) struct OneOrTwo(pub Value, pub Option<Value>);
pub(crate) struct Two(pub Value, pub Value);

impl FromPosArgs for () {
    #[inline]
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self> {
        args.check_zero_args(name, heap)
    }
}

impl FromPosArgs for ZeroOrOne {
    #[inline]
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self> {
        args.reject_kwargs(name, heap)?.get_zero_one_arg(name, heap).map(Self)
    }
}

impl FromPosArgs for One {
    #[inline]
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self> {
        args.get_one_arg(name, heap).map(Self)
    }
}

impl FromPosArgs for OneOrTwo {
    #[inline]
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self> {
        let (first, second) = args.reject_kwargs(name, heap)?.get_one_two_args(name, heap)?;
        Ok(Self(first, second))
    }
}

impl FromPosArgs for Two {
    #[inline]
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self> {
        let (first, second) = args.reject_kwargs(name, heap)?.get_two_args(name, heap)?;
        Ok(Self(first, second))
    }
}

impl FromPosArgs for ArgPosIter {
    #[inline]
    fn from_pos_args(args: ArgValues, name: &str, heap: &mut HeapReader<'_>) -> RunResult<Self> {
        args.into_pos_only(name, heap)
    }
}

impl<C: ContainsHeap> DropWithContext<C> for ZeroOrOne {
    #[inline]
    fn drop_with(self, heap: &mut C) {
        self.0.drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for One {
    #[inline]
    fn drop_with(self, heap: &mut C) {
        self.0.drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for OneOrTwo {
    #[inline]
    fn drop_with(self, heap: &mut C) {
        (self.0, self.1).drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for Two {
    #[inline]
    fn drop_with(self, heap: &mut C) {
        (self.0, self.1).drop_with(heap);
    }
}
