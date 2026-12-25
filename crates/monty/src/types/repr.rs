//! Item-formatting helpers shared by container reprs.
//!
//! List, tuple, deque, set, dict, `functools.partial`, generic-alias, union and dataclass reprs
//! use these, so they write items and poll the resource limits between them the same way.

use std::{
    fmt::Write,
    mem::{self, size_of},
};

use monty_types::ResourceError;

use crate::{
    bytecode::VM,
    defer_drop, defer_drop_mut,
    exception_private::RunResult,
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReadOutput, HeapReader},
    string_builder::StringBuilder,
    types::{LazyHeapSet, PyTrait, hash_table::TableScan},
    value::{VALUE_SIZE, Value},
};

/// Formats a repr with shared time checks and tracked buffer growth.
pub(crate) fn repr_string<'h>(value: &(impl PyTrait<'h> + ?Sized), vm: &mut VM<'h>) -> RunResult<String> {
    let mut output = StringBuilder::polling_on_growth(vm.heap.tracker());
    output.push_with(|out| value.py_repr_fmt(out, vm, &mut LazyHeapSet::default()))?;
    output.finish_raw()
}

/// Writes a formatted sequence of values to a formatter.
///
/// This helper function is used to implement `__repr__` for sequence types like
/// lists and tuples. It writes items as comma-separated repr interns.
///
/// There is no length parameter: `get_item` is asked for indices from 0 until
/// it returns `None`. For an immutable sequence (tuple) that is simply its
/// fixed end; for a mutable one (list) it means a user `__repr__` growing or
/// shrinking the sequence mid-format is observed rather than panicking on a
/// stale bound — CPython's list repr re-checks the live length the same way.
///
/// # Arguments
/// * `start` - The opening character (e.g., '[' for lists, '(' for tuples)
/// * `end` - The closing character (e.g., ']' for lists, ')' for tuples)
/// * `get_item` - Returns an owned clone of the i-th value via brief heap access,
///   or `None` once `i` is out of range. The clone keeps the item alive across
///   user `__repr__` calls that may remove it from the container.
/// * `f` - The formatter to write to
/// * `vm` - The VM for resolving value references and looking up interned strings
/// * `heap_ids` - Set of heap IDs being repr'd (for cycle detection)
pub(crate) fn repr_sequence_fmt<'h>(
    start: char,
    end: char,
    get_item: impl Fn(&HeapReader<'h>, usize) -> Option<Value>,
    f: &mut impl Write,
    vm: &mut VM<'h>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<()> {
    // Check depth limit before recursing
    let Ok(mut guard) = vm.recursion_guard() else {
        return Ok(f.write_str("...")?);
    };
    let vm = &mut *guard;

    f.write_char(start)?;
    // The item is fetched before the separator is written so nothing is emitted
    // for an index that turned out to be out of range. `repr_should_truncate` bounds
    // reprs that keep growing the sequence from inside a user `__repr__`.
    for i in 0.. {
        let Some(item) = get_item(vm.heap, i) else { break };
        defer_drop!(item, vm);
        if i > 0 {
            if repr_should_truncate(i, vm)? {
                f.write_str(", ...[timeout]")?;
                break;
            }
            f.write_str(", ")?;
        }
        item.py_repr_fmt(f, vm, heap_ids)?;
    }
    f.write_char(end)?;

    Ok(())
}

/// Writes the comma-separated reprs of an already-snapshotted item slice.
///
/// The slice is a refcount-bumped snapshot owned by the caller (deque, set),
/// so items are formatted by reference with no per-item clone; the caller owns
/// the recursion guard and any surrounding brackets. Live containers must go
/// through [`repr_sequence_fmt`] instead, which re-fetches (and clones) each
/// item so a mutating user `__repr__` is observed safely.
pub(crate) fn repr_items_fmt(
    items: &[Value],
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<()> {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            if repr_should_truncate(i, vm)? {
                f.write_str(", ...[timeout]")?;
                break;
            }
            f.write_str(", ")?;
        }
        item.py_repr_fmt(f, vm, heap_ids)?;
    }
    Ok(())
}

/// Polls the time and memory soft limits every 64th item of a container repr.
///
/// `Ok(true)` means the time limit ran out, so the caller writes `", ...[timeout]"`
/// and stops (tested in `resource_limits.rs`). A memory error propagates instead,
/// since a truncated repr would let the feed carry on past `max_memory`.
pub(crate) fn repr_should_truncate(i: usize, vm: &VM<'_>) -> RunResult<bool> {
    match vm.heap.tracker().check_memory_time_every(i) {
        Ok(()) => Ok(false),
        Err(ResourceError::Time { .. }) => Ok(true),
        Err(err) => Err(err.into()),
    }
}

/// Formats a builtin container without charging `max_recursion_depth`.
///
/// Returns `Ok(false)` when `id` is not a list, tuple, plain dict, deque, set or
/// frozenset, so the caller can fall back to the recursive path.
pub(crate) fn repr_builtin_container_fmt(
    id: HeapId,
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
) -> RunResult<bool> {
    if !is_iterative_container(id, vm) {
        return Ok(false);
    }
    // Shallow containers keep the original recursive formatters. The explicit
    // stack is only needed once another `recursion_guard` would fail.
    if !vm.recursion_limit_reached() {
        return Ok(false);
    }
    let mut walk = ReprWalk::default();
    let result = walk_container(id, f, vm, heap_ids, &mut walk);
    walk.release(vm, heap_ids);
    walk.drop_with(vm);
    result.map(|()| true)
}

/// Whether `id` is a builtin container whose repr can be walked iteratively.
fn is_iterative_container(id: HeapId, vm: &VM<'_>) -> bool {
    match vm.heap.get(id) {
        HeapData::List(_) | HeapData::Tuple(_) | HeapData::Deque(_) | HeapData::Set(_) | HeapData::FrozenSet(_) => true,
        HeapData::Dict(dict) => !dict.is_defaultdict() && !dict.is_counter(),
        _ => false,
    }
}

/// Cycle placeholder CPython writes when a container is already being formatted.
fn cycle_placeholder(id: HeapId, vm: &VM<'_>) -> &'static str {
    match vm.heap.get(id) {
        HeapData::List(_) | HeapData::Deque(_) => "[...]",
        HeapData::Tuple(_) => "(...)",
        HeapData::Dict(_) => "{...}",
        _ => "...",
    }
}

/// One active container on the iterative repr stack.
enum ReprFrame {
    List {
        id: HeapId,
        index: usize,
        holding: Option<Value>,
    },
    Tuple {
        id: HeapId,
        index: usize,
        len: usize,
        holding: Option<Value>,
    },
    Dict {
        id: HeapId,
        scan: TableScan,
        printed: usize,
        state: DictReprState,
        key: Option<Value>,
        value: Option<Value>,
    },
    Deque {
        id: HeapId,
        items: Vec<Value>,
        index: usize,
        holding: Option<Value>,
        maxlen: Option<usize>,
    },
    Set {
        id: HeapId,
        items: Vec<Value>,
        index: usize,
        holding: Option<Value>,
        frozen: bool,
    },
}

/// Where a dict repr is in the current key/value pair.
enum DictReprState {
    NextPair,
    AfterKey,
    AfterValue,
}

/// What the current frame wants to do next.
enum FrameAction {
    Child(Value),
    Continue,
    Finished,
}

/// Heap-backed stack of containers currently being formatted.
#[derive(Default)]
struct ReprWalk {
    frames: Vec<ReprFrame>,
}

impl ReprWalk {
    /// Drops any values and cycle ids left on the stack after success or failure.
    fn release(&mut self, vm: &mut VM<'_>, heap_ids: &mut LazyHeapSet) {
        while let Some(frame) = self.frames.pop() {
            frame.drop_owned(vm, heap_ids);
        }
    }

    /// Pushes a frame after checking the stack can grow.
    fn push(&mut self, frame: ReprFrame, vm: &mut VM<'_>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        if let Err(err) =
            vm.heap
                .tracker()
                .check_growth(self.frames.len(), self.frames.capacity(), size_of::<ReprFrame>())
        {
            frame.drop_owned(vm, heap_ids);
            return Err(err.into());
        }
        self.frames.push(frame);
        Ok(())
    }
}

impl<C: ContainsHeap> DropWithContext<C> for ReprWalk {
    fn drop_with(self, ctx: &mut C) {
        self.frames.drop_with(ctx);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for ReprFrame {
    fn drop_with(self, ctx: &mut C) {
        match self {
            Self::List { holding, .. } | Self::Tuple { holding, .. } => holding.drop_with(ctx),
            Self::Dict { key, value, .. } => {
                key.drop_with(ctx);
                value.drop_with(ctx);
            }
            Self::Deque { items, holding, .. } | Self::Set { items, holding, .. } => {
                holding.drop_with(ctx);
                items.drop_with(ctx);
            }
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for FrameAction {
    fn drop_with(self, ctx: &mut C) {
        if let Self::Child(child) = self {
            child.drop_with(ctx);
        }
    }
}

impl ReprFrame {
    /// Releases cloned children, snapshots and the cycle id owned by this frame.
    fn drop_owned(self, vm: &mut VM<'_>, heap_ids: &mut LazyHeapSet) {
        match self {
            Self::List { id, holding, .. } | Self::Tuple { id, holding, .. } => {
                holding.drop_with(vm);
                heap_ids.remove(&id);
            }
            Self::Dict { id, key, value, .. } => {
                key.drop_with(vm);
                value.drop_with(vm);
                heap_ids.remove(&id);
            }
            Self::Deque { id, items, holding, .. } | Self::Set { id, items, holding, .. } => {
                holding.drop_with(vm);
                items.drop_with(vm);
                heap_ids.remove(&id);
            }
        }
    }

    /// Drops the child currently being formatted, if any.
    fn drop_holding(&mut self, vm: &mut VM<'_>) {
        match self {
            Self::List { holding, .. }
            | Self::Tuple { holding, .. }
            | Self::Deque { holding, .. }
            | Self::Set { holding, .. } => {
                holding.take().drop_with(vm);
            }
            Self::Dict { state, key, value, .. } => match state {
                DictReprState::AfterKey => key.take().drop_with(vm),
                DictReprState::AfterValue => value.take().drop_with(vm),
                DictReprState::NextPair => {}
            },
        }
    }
}

/// Walks `id` and every nested builtin container on an explicit stack.
fn walk_container(
    id: HeapId,
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
    walk: &mut ReprWalk,
) -> RunResult<()> {
    enter_container(id, f, vm, heap_ids, walk)?;
    while !walk.frames.is_empty() {
        let depth = walk.frames.len();
        let action = walk.frames.last_mut().expect("repr walk frame").next_action(f, vm)?;
        match action {
            FrameAction::Child(child) => {
                defer_drop!(child, vm);
                walk.frames
                    .last_mut()
                    .expect("repr walk frame")
                    .hold_child(child.clone_with_heap(vm.heap), vm);
                format_child(child, f, vm, heap_ids, walk)?;
                if walk.frames.len() == depth {
                    walk.frames.last_mut().expect("repr walk frame").drop_holding(vm);
                }
            }
            FrameAction::Continue => {}
            FrameAction::Finished => {
                let frame = walk.frames.pop().expect("repr walk frame");
                finish_frame(frame, f, vm, heap_ids)?;
                if let Some(parent) = walk.frames.last_mut() {
                    parent.drop_holding(vm);
                }
            }
        }
    }
    Ok(())
}

impl ReprFrame {
    /// Stores the child that is about to be formatted.
    fn hold_child(&mut self, child: Value, vm: &mut VM<'_>) {
        match self {
            Self::List { holding, .. }
            | Self::Tuple { holding, .. }
            | Self::Deque { holding, .. }
            | Self::Set { holding, .. } => {
                holding.replace(child).drop_with(vm);
            }
            Self::Dict { state, key, value, .. } => match state {
                DictReprState::AfterKey => {
                    key.replace(child).drop_with(vm);
                }
                DictReprState::AfterValue => {
                    value.replace(child).drop_with(vm);
                }
                DictReprState::NextPair => child.drop_with(vm),
            },
        }
    }

    /// Advances this frame and returns the next child to format, if any.
    fn next_action(&mut self, f: &mut impl Write, vm: &mut VM<'_>) -> RunResult<FrameAction> {
        match self {
            Self::List { id, index, .. } => sequence_next(*id, index, f, vm, true),
            Self::Tuple { id, index, len, .. } => tuple_next(*id, index, *len, f, vm),
            Self::Dict {
                id,
                scan,
                printed,
                state,
                value,
                ..
            } => dict_next(*id, scan, printed, state, value, f, vm),
            Self::Deque { items, index, .. } | Self::Set { items, index, .. } => snapshot_next(items, index, f, vm),
        }
    }
}

/// Writes the next list or tuple item, or reports that the sequence is done.
fn sequence_next(
    id: HeapId,
    index: &mut usize,
    f: &mut impl Write,
    vm: &mut VM<'_>,
    live: bool,
) -> RunResult<FrameAction> {
    let item = if live {
        list_item(id, *index, vm)
    } else {
        tuple_item(id, *index, vm)
    };
    let Some(item) = item else {
        return Ok(FrameAction::Finished);
    };
    let mut item_guard = DropGuard::new(item, vm);
    if *index > 0 {
        if repr_should_truncate(*index, item_guard.ctx())? {
            f.write_str(", ...[timeout]")?;
            return Ok(FrameAction::Finished);
        }
        f.write_str(", ")?;
    }
    *index += 1;
    Ok(FrameAction::Child(item_guard.into_inner()))
}

/// Writes the next tuple item, including the trailing comma of a one-element tuple.
fn tuple_next(
    id: HeapId,
    index: &mut usize,
    len: usize,
    f: &mut impl Write,
    vm: &mut VM<'_>,
) -> RunResult<FrameAction> {
    if *index >= len {
        if len == 1 {
            f.write_char(',')?;
        }
        return Ok(FrameAction::Finished);
    }
    sequence_next(id, index, f, vm, false)
}

/// Advances a dict repr through the current key, colon and value.
fn dict_next(
    id: HeapId,
    scan: &mut TableScan,
    printed: &mut usize,
    state: &mut DictReprState,
    value: &mut Option<Value>,
    f: &mut impl Write,
    vm: &mut VM<'_>,
) -> RunResult<FrameAction> {
    match state {
        DictReprState::AfterKey => {
            f.write_str(": ")?;
            *state = DictReprState::AfterValue;
            Ok(FrameAction::Child(
                value.as_ref().expect("dict repr value").clone_with_heap(vm.heap),
            ))
        }
        DictReprState::AfterValue => {
            *state = DictReprState::NextPair;
            Ok(FrameAction::Continue)
        }
        DictReprState::NextPair => {
            let Some((next_key, next_value)) = dict_pair(id, scan, vm) else {
                return Ok(FrameAction::Finished);
            };
            let mut pair_guard = DropGuard::new((next_key, next_value), vm);
            if *printed > 0 {
                if repr_should_truncate(*printed, pair_guard.ctx())? {
                    f.write_str(", ...[timeout]")?;
                    return Ok(FrameAction::Finished);
                }
                f.write_str(", ")?;
            }
            *printed += 1;
            let ((next_key, next_value), vm) = pair_guard.into_parts();
            value.replace(next_value).drop_with(vm);
            *state = DictReprState::AfterKey;
            Ok(FrameAction::Child(next_key))
        }
    }
}

/// Writes the next snapshotted deque or set item.
fn snapshot_next(items: &[Value], index: &mut usize, f: &mut impl Write, vm: &mut VM<'_>) -> RunResult<FrameAction> {
    let Some(item) = items.get(*index) else {
        return Ok(FrameAction::Finished);
    };
    if *index > 0 {
        if repr_should_truncate(*index, vm)? {
            f.write_str(", ...[timeout]")?;
            return Ok(FrameAction::Finished);
        }
        f.write_str(", ")?;
    }
    *index += 1;
    Ok(FrameAction::Child(item.clone_with_heap(vm.heap)))
}

/// Opens `id` and either writes an empty container or pushes a walk frame.
fn enter_container(
    id: HeapId,
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
    walk: &mut ReprWalk,
) -> RunResult<()> {
    if heap_ids.contains(&id) {
        return Ok(f.write_str(cycle_placeholder(id, vm))?);
    }
    heap_ids.insert_checked(id, vm.heap.tracker())?;
    match enter_container_body(id, f, vm, heap_ids, walk) {
        Ok(()) => Ok(()),
        Err(err) => {
            heap_ids.remove(&id);
            Err(err)
        }
    }
}

/// Writes the opening of `id` and pushes a walk frame when the container is non-empty.
fn enter_container_body(
    id: HeapId,
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
    walk: &mut ReprWalk,
) -> RunResult<()> {
    match vm.heap.get(id) {
        HeapData::List(_) => {
            f.write_char('[')?;
            walk.push(
                ReprFrame::List {
                    id,
                    index: 0,
                    holding: None,
                },
                vm,
                heap_ids,
            )
        }
        HeapData::Tuple(tuple) => {
            let len = tuple.as_slice().len();
            if len == 0 {
                heap_ids.remove(&id);
                return Ok(f.write_str("()")?);
            }
            f.write_char('(')?;
            walk.push(
                ReprFrame::Tuple {
                    id,
                    index: 0,
                    len,
                    holding: None,
                },
                vm,
                heap_ids,
            )
        }
        HeapData::Dict(dict) => {
            if dict.is_empty() {
                heap_ids.remove(&id);
                return Ok(f.write_str("{}")?);
            }
            f.write_char('{')?;
            walk.push(
                ReprFrame::Dict {
                    id,
                    scan: TableScan::default(),
                    printed: 0,
                    state: DictReprState::NextPair,
                    key: None,
                    value: None,
                },
                vm,
                heap_ids,
            )
        }
        HeapData::Deque(deque) => {
            let maxlen = deque.maxlen();
            f.write_str("deque(")?;
            let HeapReadOutput::Deque(deque) = vm.heap.read(id) else {
                unreachable!("deque heap entry changed type");
            };
            let items = deque.clone_all_items(vm)?;
            let items_guard = DropGuard::new(items, vm);
            f.write_char('[')?;
            let (items, vm) = items_guard.into_parts();
            walk.push(
                ReprFrame::Deque {
                    id,
                    items,
                    index: 0,
                    holding: None,
                    maxlen,
                },
                vm,
                heap_ids,
            )
        }
        HeapData::Set(_) | HeapData::FrozenSet(_) => {
            let (items, frozen) = snapshot_set(id, vm)?;
            let mut items_guard = DropGuard::new(items, vm);
            if items_guard.as_parts().0.is_empty() {
                let (items, vm) = items_guard.into_parts();
                items.drop_with(vm);
                heap_ids.remove(&id);
                return Ok(f.write_str(if frozen { "frozenset()" } else { "set()" })?);
            }
            if frozen {
                f.write_str("frozenset(")?;
            }
            f.write_char('{')?;
            let (items, vm) = items_guard.into_parts();
            walk.push(
                ReprFrame::Set {
                    id,
                    items,
                    index: 0,
                    holding: None,
                    frozen,
                },
                vm,
                heap_ids,
            )
        }
        _ => unreachable!("iterative repr entered a non-container"),
    }
}

/// Closes the current container and releases its cycle id.
fn finish_frame(frame: ReprFrame, f: &mut impl Write, vm: &mut VM<'_>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
    match frame {
        ReprFrame::List { id, holding, .. } => {
            holding.drop_with(vm);
            heap_ids.remove(&id);
            Ok(f.write_char(']')?)
        }
        ReprFrame::Tuple { id, holding, .. } => {
            holding.drop_with(vm);
            heap_ids.remove(&id);
            Ok(f.write_char(')')?)
        }
        ReprFrame::Dict { id, key, value, .. } => {
            key.drop_with(vm);
            value.drop_with(vm);
            heap_ids.remove(&id);
            Ok(f.write_char('}')?)
        }
        ReprFrame::Deque {
            id,
            items,
            holding,
            maxlen,
            ..
        } => {
            holding.drop_with(vm);
            items.drop_with(vm);
            heap_ids.remove(&id);
            f.write_char(']')?;
            if let Some(max) = maxlen {
                write!(f, ", maxlen={max}")?;
            }
            Ok(f.write_char(')')?)
        }
        ReprFrame::Set {
            id,
            items,
            holding,
            frozen,
            ..
        } => {
            holding.drop_with(vm);
            items.drop_with(vm);
            heap_ids.remove(&id);
            f.write_char('}')?;
            if frozen {
                f.write_char(')')?;
            }
            Ok(())
        }
    }
}

/// Formats one child, entering a nested builtin container on the same walk.
fn format_child(
    child: &Value,
    f: &mut impl Write,
    vm: &mut VM<'_>,
    heap_ids: &mut LazyHeapSet,
    walk: &mut ReprWalk,
) -> RunResult<()> {
    if let Some(id) = child.ref_id()
        && is_iterative_container(id, vm)
    {
        enter_container(id, f, vm, heap_ids, walk)
    } else {
        child.py_repr_fmt(f, vm, heap_ids)
    }
}

/// Clones list item `index`, or `None` if the live list is shorter.
fn list_item(id: HeapId, index: usize, vm: &VM<'_>) -> Option<Value> {
    match vm.heap.get(id) {
        HeapData::List(list) => {
            let items = list.items();
            (index < items.len()).then(|| items.clone_item(index, vm.heap))
        }
        _ => None,
    }
}

/// Clones tuple item `index`.
fn tuple_item(id: HeapId, index: usize, vm: &VM<'_>) -> Option<Value> {
    match vm.heap.get(id) {
        HeapData::Tuple(tuple) => tuple.as_slice().get(index).map(|item| item.clone_with_heap(vm.heap)),
        _ => None,
    }
}

/// Clones the next live dict pair.
fn dict_pair(id: HeapId, scan: &mut TableScan, vm: &VM<'_>) -> Option<(Value, Value)> {
    match vm.heap.get(id) {
        HeapData::Dict(dict) => dict
            .scan_next(scan)
            .map(|(key, value)| (key.clone_with_heap(vm.heap), value.clone_with_heap(vm.heap))),
        _ => None,
    }
}

/// Snapshots set or frozenset elements in insertion order.
fn snapshot_set(id: HeapId, vm: &mut VM<'_>) -> RunResult<(Vec<Value>, bool)> {
    let (len, frozen) = match vm.heap.get(id) {
        HeapData::Set(set) => (set.len(), false),
        HeapData::FrozenSet(set) => (set.len(), true),
        _ => unreachable!("set snapshot of a non-set"),
    };
    vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
    let items = Vec::with_capacity(len);
    defer_drop_mut!(items, vm);
    match vm.heap.get(id) {
        HeapData::Set(set) => {
            for (i, value) in set.iter().enumerate() {
                vm.heap.tracker().check_time_every(i)?;
                items.push(value.clone_with_heap(vm.heap));
            }
        }
        HeapData::FrozenSet(set) => {
            for (i, value) in set.storage().iter().enumerate() {
                vm.heap.tracker().check_time_every(i)?;
                items.push(value.clone_with_heap(vm.heap));
            }
        }
        _ => unreachable!("set snapshot of a non-set"),
    }
    Ok((mem::take(items), frozen))
}
