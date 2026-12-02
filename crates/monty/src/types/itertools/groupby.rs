//! `itertools.groupby(iterable, key=None)` — runs of equal keys, each as a
//! `(key, group)` pair whose group is a sub-iterator over that run.
//!
//! The two types here are one state machine: [`GroupBy`] owns the source and
//! the item read ahead from it, and each [`Grouper`] it yields draws from that
//! read-ahead through its parent. Only the most recently yielded grouper may
//! do so — advancing the `groupby` spends it, as CPython's `currgrouper` check
//! does, so a group kept from earlier is empty rather than out of order.

use serde::{Deserialize, Serialize};

use crate::{
    args::{ArgValues, FromArgs},
    builtins::BuiltinsFunctions,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, DropWithContext, HeapData, HeapId, HeapObjectRead, HeapRead, HeapReadMut},
    types::{
        Type, allocate_tuple,
        itertools::{
            ItertoolsIter,
            step::next_item,
            suspended::{builtin, helper, type_value},
        },
    },
    value::Value,
};

/// The outer iterator: yields `(key, grouper)` once per run of equal keys.
///
/// Boxed inside [`ItertoolsIter`]: six fields put it well past the family's
/// size budget.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct GroupBy {
    source: Value,
    /// `Value::None` groups by the items themselves, as CPython's absent
    /// `keyfunc` does.
    keyfunc: Value,
    /// The key of the group most recently yielded — CPython's `tgtkey`.
    target_key: Option<Value>,
    /// The key and item read ahead from the source and not yet handed to a
    /// group. Always set and cleared together — [`step`] reads a pair in, and
    /// a grouper takes both as it hands the item out.
    current_key: Option<Value>,
    current_value: Option<Value>,
    /// The grouper most recently yielded, the only one allowed to draw from
    /// the source. Identity only — a borrowed id, never released here. It can
    /// only ever match a live grouper of this `groupby`: a later one replaces
    /// it, so a stale id names no live grouper that would check it.
    current_grouper: Option<HeapId>,
}

impl GroupBy {
    /// Takes ownership of both, with `source` already resolved by `py_iter`.
    pub(crate) fn new(source: Value, keyfunc: Value) -> Self {
        Self {
            source,
            keyfunc,
            target_key: None,
            current_key: None,
            current_value: None,
            current_grouper: None,
        }
    }

    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for value in [&self.source, &self.keyfunc] {
            if let Value::Ref(id) = value {
                on_child(*id);
            }
        }
        for value in [&self.target_key, &self.current_key, &self.current_value] {
            if let Some(Value::Ref(id)) = value {
                on_child(*id);
            }
        }
    }

    /// Releases the refs this iterator owns (mirrors `for_each_child_id`).
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.source.py_dec_ref_ids(stack);
        self.keyfunc.py_dec_ref_ids(stack);
        for value in [&mut self.target_key, &mut self.current_key, &mut self.current_value]
            .into_iter()
            .flatten()
        {
            value.py_dec_ref_ids(stack);
        }
    }
}

/// The inner iterator: the items of one group, drawn through the parent.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Grouper {
    /// The `groupby` this group belongs to — owned, as CPython's `parent` is,
    /// so the group outlives a caller that drops the outer iterator.
    parent: Value,
    /// The key every item of this group must equal.
    target_key: Value,
}

impl Grouper {
    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for value in [&self.parent, &self.target_key] {
            if let Value::Ref(id) = value {
                on_child(*id);
            }
        }
    }

    /// Releases the refs this iterator owns (mirrors `for_each_child_id`).
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.parent.py_dec_ref_ids(stack);
        self.target_key.py_dec_ref_ids(stack);
    }
}

pub(crate) const SOURCE: &str = r"
def __monty_groupby(iterator, parent, source, keyfunc, next_, check, store, stop):
    entering = True
    while True:
        ready = check(iterator, parent, entering)
        if ready is not None:
            return ready[0]
        entering = False
        try:
            item = next_(source)
        except stop:
            raise stop
        key = item if keyfunc is None else keyfunc(item)
        store(parent, item, key)
";

pub(super) fn next_call<'h>(
    iter: &mut HeapObjectRead<'h, ItertoolsIter>,
    vm: &mut VM<'h>,
) -> RunResult<Option<CallResult>> {
    let owner = match iter.get(vm.heap) {
        ItertoolsIter::GroupBy(_) => iter.clone_value(vm.heap),
        ItertoolsIter::Grouper(group) => group.parent.clone_with_heap(vm.heap),
        _ => unreachable!("only groupby iterators share the read-ahead item"),
    };
    let (source, keyfunc) = {
        let read = owner
            .read_as::<ItertoolsIter>(vm.heap)
            .expect("grouper parent is a groupby");
        let parent = groupby_ref(&read, vm);
        (
            parent.source.clone_with_heap(vm.heap),
            parent.keyfunc.clone_with_heap(vm.heap),
        )
    };
    let driver = iter.clone_value(vm.heap);
    vm.call_frozen_exact(
        FrozenFunction::ItertoolsGroupBy,
        [
            driver,
            owner,
            source,
            keyfunc,
            builtin(BuiltinsFunctions::Next),
            helper(FrozenFunctions::ItertoolsGroupByCheck),
            helper(FrozenFunctions::ItertoolsGroupByStore),
            type_value(Type::StopIteration),
        ],
    )
    .map(Some)
}

#[derive(FromArgs)]
#[from_args(name = "groupby_check")]
struct CheckArgs {
    #[from_args(pos_only)]
    iterator: Value,
    #[from_args(pos_only)]
    owner: Value,
    #[from_args(pos_only)]
    entering: bool,
}

pub(crate) fn check(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let CheckArgs {
        iterator,
        owner,
        entering,
    } = CheckArgs::from_args(args, vm)?;
    defer_drop!(iterator, vm);
    defer_drop!(owner, vm);
    let read = iterator
        .read_as::<ItertoolsIter>(vm.heap)
        .expect("groupby step has a driver");
    let parent = owner
        .read_as::<ItertoolsIter>(vm.heap)
        .expect("groupby step has a parent");
    let item = if let ItertoolsIter::Grouper(group) = read.get(vm.heap) {
        let groupby = groupby_ref(&parent, vm);
        if entering && groupby.current_grouper != Some(read.id()) {
            return Err(ExcType::stop_iteration());
        }
        if groupby.current_value.is_none() {
            return Ok(Value::None);
        }
        let target = group.target_key.clone_with_heap(vm.heap);
        defer_drop!(target, vm);
        Some(take_group_item(&parent, target, vm)?.ok_or_else(ExcType::stop_iteration)?)
    } else {
        if entering {
            groupby_mut(&parent, vm).current_grouper = None;
        }
        ready_to_open(&parent, vm)?.then(|| open_group(&parent, vm))
    };
    Ok(item.map_or(Value::None, |item| {
        allocate_tuple([item].into_iter().collect(), vm.heap)
    }))
}

#[derive(FromArgs)]
#[from_args(name = "groupby_store")]
struct StoreArgs {
    #[from_args(pos_only)]
    owner: Value,
    #[from_args(pos_only)]
    item: Value,
    #[from_args(pos_only)]
    key: Value,
}

pub(crate) fn store(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let StoreArgs { owner, item, key } = StoreArgs::from_args(args, vm)?;
    defer_drop!(owner, vm);
    let parent = owner
        .read_as::<ItertoolsIter>(vm.heap)
        .expect("groupby step has a parent");
    store_pair(&parent, item, key, vm);
    Ok(Value::None)
}

/// Skips whatever is left of the current group, then opens the next one.
///
/// Takes the object read rather than the bare handle because the new grouper
/// needs an owned reference to this `groupby`.
pub(super) fn next<'h>(iter: &mut HeapObjectRead<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    // Spent from here on, whether or not a new group opens: CPython clears
    // `currgrouper` before the skip.
    groupby_mut(iter, vm).current_grouper = None;

    let mut steps = 0usize;
    loop {
        // A native loop discarding items: poll so the time limits still bite
        // on a source whose key never changes (see `chain::next`).
        vm.heap.tracker.check_time_every(steps)?;
        steps += 1;
        if ready_to_open(iter, vm)? {
            break;
        }
        if !step(iter, vm)? {
            return Ok(None);
        }
    }

    Ok(Some(open_group(iter, vm)))
}

fn ready_to_open<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<bool> {
    let groupby = groupby_ref(iter, vm);
    let current = groupby.current_key.as_ref().map(|key| key.clone_with_heap(vm.heap));
    let target = groupby.target_key.as_ref().map(|key| key.clone_with_heap(vm.heap));
    defer_drop!(current, vm);
    defer_drop!(target, vm);
    let same_group = match (current, target) {
        // Nothing read ahead: take the first item of whatever comes next.
        (None, _) => true,
        // Read ahead, and no group opened yet: it starts one.
        (Some(_), None) => false,
        // Read ahead: still the open group's, or the start of the next. The
        // target is the LEFT operand, as CPython's comparison makes it.
        (Some(current), Some(target)) => target.py_eq(current, vm)?,
    };
    // A user `__eq__` can step this same `groupby` and consume the pair
    // that was just compared, so the answer is only usable while a key is
    // still there. CPython re-tests `currkey` at the top of its loop for
    // the same reason; without this the read below has nothing to take.
    Ok(!same_group && groupby_ref(iter, vm).current_key.is_some())
}

fn open_group<'h>(iter: &HeapObjectRead<'h, ItertoolsIter>, vm: &mut VM<'h>) -> Value {
    // The read-ahead key is the new group's: yielded, kept as the target, and
    // given to the grouper — three references, all taken before the `&mut`.
    let groupby = groupby_ref(iter, vm);
    let key = groupby
        .current_key
        .as_ref()
        .expect("the skip loop only breaks with a key read ahead");
    let (yielded, target, group_target) = (
        key.clone_with_heap(vm.heap),
        key.clone_with_heap(vm.heap),
        key.clone_with_heap(vm.heap),
    );
    let grouper = Grouper {
        parent: iter.clone_value(vm.heap),
        target_key: group_target,
    };
    let grouper_id = vm.heap.allocate(HeapData::Itertools(ItertoolsIter::Grouper(grouper)));
    let groupby = groupby_mut(iter, vm);
    groupby.current_grouper = Some(grouper_id);
    let previous_target = groupby.target_key.replace(target);
    previous_target.drop_with(vm);
    allocate_tuple([yielded, Value::Ref(grouper_id)].into_iter().collect(), vm.heap)
}

/// Hands out the read-ahead item if it belongs to this group, reading one in
/// first when the parent holds none.
pub(super) fn grouper_next<'h>(
    iter: &mut HeapObjectRead<'h, ItertoolsIter>,
    vm: &mut VM<'h>,
) -> RunResult<Option<Value>> {
    let ItertoolsIter::Grouper(grouper) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Grouper")
    };
    let own_id = iter.id();
    let parent = grouper.parent.clone_with_heap(vm.heap);
    let target = grouper.target_key.clone_with_heap(vm.heap);
    defer_drop!(parent, vm);
    defer_drop!(target, vm);
    let Some(parent) = parent.read_as::<ItertoolsIter>(vm.heap) else {
        unreachable!("a grouper's parent is always a groupby")
    };

    let groupby = groupby_ref(&parent, vm);
    // A group left behind by advancing the parent is spent, not resumed. Only
    // on entry, as CPython's `_grouper_next` tests it: a key function that
    // advances the parent mid-step leaves this group still yielding there, and
    // re-testing afterwards would stop it a round early.
    if groupby.current_grouper != Some(own_id) {
        return Ok(None);
    }
    if groupby.current_value.is_none() && !step(&parent, vm)? {
        return Ok(None);
    }
    take_group_item(&parent, target, vm)
}

fn take_group_item<'h>(
    parent: &HeapReadMut<'h, ItertoolsIter>,
    target: &Value,
    vm: &mut VM<'h>,
) -> RunResult<Option<Value>> {
    let current = groupby_ref(parent, vm)
        .current_key
        .as_ref()
        .expect("there is a key with every value")
        .clone_with_heap(vm.heap);
    defer_drop!(current, vm);
    if !target.py_eq(current, vm)? {
        return Ok(None);
    }
    // The item leaves with the grouper; its key is cleared so the parent reads
    // the next pair in rather than comparing a key whose item is gone.
    let groupby = groupby_mut(parent, vm);
    let value = groupby.current_value.take();
    let key = groupby.current_key.take();
    key.drop_with(vm);
    Ok(value)
}

/// Reads the next item in and keys it, replacing the read-ahead pair.
///
/// `false` means the source is spent; the pair already held is left as it was,
/// as CPython's `groupby_step` leaves `currkey` and `currvalue`.
fn step<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<bool> {
    let groupby = groupby_ref(iter, vm);
    let source = groupby.source.clone_with_heap(vm.heap);
    let keyfunc = groupby.keyfunc.clone_with_heap(vm.heap);
    defer_drop!(keyfunc, vm);
    let Some(item) = next_item(source, vm)? else {
        return Ok(false);
    };
    // Guarded: the key function re-enters the VM and may raise with the item held.
    let mut item_guard = DropGuard::new(item, vm);
    let (item, vm) = item_guard.as_parts_mut();
    let key = if matches!(keyfunc, Value::None) {
        item.clone_with_heap(vm.heap)
    } else {
        let arg = item.clone_with_heap(vm.heap);
        vm.evaluate_function(keyfunc, ArgValues::One(arg))?
    };
    let (item, vm) = item_guard.into_parts();
    store_pair(iter, item, key, vm);
    Ok(true)
}

fn store_pair<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, item: Value, key: Value, vm: &mut VM<'h>) {
    let groupby = groupby_mut(iter, vm);
    let previous_key = groupby.current_key.replace(key);
    let previous_value = groupby.current_value.replace(item);
    previous_key.drop_with(vm);
    previous_value.drop_with(vm);
}

/// The `GroupBy` behind an iterator already dispatched as one.
fn groupby_ref<'r, 'h>(iter: &'r HeapRead<'h, ItertoolsIter>, vm: &'r VM<'h>) -> &'r GroupBy {
    let ItertoolsIter::GroupBy(groupby) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::GroupBy")
    };
    groupby
}

/// Mutable counterpart of [`groupby_ref`].
fn groupby_mut<'r, 'h>(iter: &'r HeapReadMut<'h, ItertoolsIter>, vm: &'r mut VM<'h>) -> &'r mut GroupBy {
    let ItertoolsIter::GroupBy(groupby) = iter.get_mut(vm.heap) else {
        unreachable!("dispatched on Kind::GroupBy")
    };
    groupby
}
