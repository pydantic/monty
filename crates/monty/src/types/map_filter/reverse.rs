use std::mem;

use serde::{Deserialize, Serialize};
use smallvec::smallvec;

use super::MapFilter;
use crate::{
    args::ArgValues,
    builtins::Builtins,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    heap::{DropGuard, HeapData, HeapId, HeapItem, HeapObjectRead},
    modules::ModuleFunctions,
    types::{Deque, Dict, Instance, Range, Type, allocate_tuple, sequence::SequenceItems},
    value::Value,
};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Reverse {
    source: Value,
    cursor: Cursor,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Cursor {
    Sequence {
        remaining: usize,
        ty: Type,
    },
    Text(usize),
    Range {
        remaining: u64,
        ty: Type,
    },
    Dict {
        before: usize,
        // A size change keeps raising even if later mutations restore the original size.
        len: Option<usize>,
        ty: Type,
    },
    Deque {
        remaining: usize,
        state: u64,
    },
    User(usize),
}

impl Reverse {
    pub(super) fn source(&self) -> &Value {
        &self.source
    }

    pub(super) fn py_type(&self) -> Type {
        match self.cursor {
            Cursor::Sequence { ty, .. } | Cursor::Range { ty, .. } | Cursor::Dict { ty, .. } => ty,
            Cursor::Deque { .. } => Type::DequeReverseIterator,
            Cursor::Text(_) | Cursor::User(_) => Type::Reversed,
        }
    }

    pub(super) fn is_native(&self) -> bool {
        !matches!(self.cursor, Cursor::User(_))
    }

    fn allocate(source: Value, cursor: Cursor, vm: &VM<'_>) -> Value {
        MapFilter::Reverse(Self { source, cursor }).allocate(vm)
    }

    fn close(&mut self) -> Value {
        mem::replace(&mut self.source, Value::None)
    }
}

impl HeapItem for Reverse {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.source.py_dec_ref_ids(stack);
    }
}

pub(crate) fn new(source: Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let mut source = DropGuard::new(source, vm);
    let (value, vm) = source.as_parts_mut();
    let data = value.ref_id().map(|id| vm.heap.get(id));
    let cursor = match data {
        Some(HeapData::Instance(_)) => {
            let Some(instance) = value.read_as::<Instance>(vm.heap) else {
                unreachable!("instance payload matches its heap variant")
            };
            return instance.reversed(vm);
        }
        Some(HeapData::Dict(_)) => dict_cursor(value, Type::DictReverseKeyIterator, vm),
        Some(HeapData::DictKeysView(view)) => dict_view_cursor(value, view.dict_id(), Type::DictReverseKeyIterator, vm),
        Some(HeapData::DictItemsView(view)) => {
            dict_view_cursor(value, view.dict_id(), Type::DictReverseItemIterator, vm)
        }
        Some(HeapData::DictValuesView(view)) => {
            dict_view_cursor(value, view.dict_id(), Type::DictReverseValueIterator, vm)
        }
        Some(HeapData::Deque(deque)) => Cursor::Deque {
            remaining: deque.len(),
            state: deque.state(),
        },
        Some(HeapData::Range(range)) => {
            let len = range.len_i128();
            let step = i128::from(range.step);
            let start = i128::from(range.start);
            let ty = if i64::try_from(len).is_ok()
                && i64::try_from(-step).is_ok()
                && i64::try_from(start - step).is_ok()
                && i64::try_from(start + (len - 1) * step).is_ok()
            {
                Type::RangeIterator
            } else {
                Type::LongRangeIterator
            };
            Cursor::Range {
                remaining: u64::try_from(len).expect("range length fits u64"),
                ty,
            }
        }
        _ => {
            if let Some(text) = value.as_either_str(vm.heap) {
                Cursor::Text(text.as_str(vm.interns).len())
            } else if let Some(items) = SequenceItems::from_value(value, vm.heap) {
                let ty = if matches!(data, Some(HeapData::List(_))) {
                    Type::ListReverseIterator
                } else {
                    Type::Reversed
                };
                Cursor::Sequence {
                    remaining: items.len(),
                    ty,
                }
            } else if let Some(bytes) = value.as_bytes(vm) {
                Cursor::Sequence {
                    remaining: bytes.len(),
                    ty: Type::Reversed,
                }
            } else {
                return Err(ExcType::type_error_not_reversible(&value.py_type_name(vm)));
            }
        }
    };
    let (value, vm) = source.into_parts();
    Ok(CallResult::Value(Reverse::allocate(value, cursor, vm)))
}

fn dict_view_cursor(value: &mut Value, dict_id: HeapId, ty: Type, vm: &mut VM<'_>) -> Cursor {
    vm.heap.inc_ref(dict_id);
    let view = mem::replace(value, Value::Ref(dict_id));
    view.drop_with(vm);
    dict_cursor(value, ty, vm)
}

fn dict_cursor(value: &Value, ty: Type, vm: &VM<'_>) -> Cursor {
    let dict = value
        .get_as::<Dict>(vm.heap)
        .expect("reverse dict cursor retains a dict");
    Cursor::Dict {
        before: dict.reverse_start(),
        len: Some(dict.len()),
        ty,
    }
}

pub(super) fn next<'h>(adaptor: &HeapObjectRead<'h, MapFilter>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
    let MapFilter::Reverse(reverse) = adaptor.get(vm.heap) else {
        unreachable!("reverse advancement requires a reverse iterator")
    };
    if matches!(reverse.source, Value::None) {
        return Ok(None);
    }
    let mut cursor = reverse.cursor;
    if let Cursor::User(remaining) = cursor
        && let Some(index) = remaining.checked_sub(1)
    {
        let args = [
            adaptor.clone_value(vm.heap),
            reverse.source.clone_with_heap(vm),
            Value::Int(i64::try_from(index).expect("user sequence length fits i64")),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::ReverseGetItem)),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::ReverseAdvance)),
            Value::Builtin(Builtins::Type(Type::StopIteration)),
            Value::Builtin(Builtins::Type(Type::IndexError)),
        ];
        return vm.call_frozen_exact(FrozenFunction::ReverseNext, args).map(Some);
    }
    let result = cursor.step(&reverse.source, vm);
    let MapFilter::Reverse(reverse) = adaptor.get_mut(vm.heap) else {
        unreachable!("reverse storage kind is fixed")
    };
    reverse.cursor = cursor;
    if !matches!(result, Ok(Some(_))) && !matches!(cursor, Cursor::Dict { len: None, .. }) {
        reverse.close().drop_with(vm);
    }
    result.map(|item| item.map(CallResult::Value))
}

impl Cursor {
    fn step(&mut self, source: &Value, vm: &VM<'_>) -> RunResult<Option<Value>> {
        match self {
            Self::Sequence { remaining, .. } => {
                let Some(index) = take_index(remaining) else {
                    return Ok(None);
                };
                if let Some(items) = SequenceItems::from_value(source, vm.heap) {
                    Ok((index < items.len()).then(|| items.clone_item(index, vm.heap)))
                } else {
                    let bytes = source
                        .as_bytes(vm)
                        .expect("reverse sequence retains bytes or sequence items");
                    Ok(bytes.get(index).map(|&item| Value::Int(i64::from(item))))
                }
            }
            Self::Text(end) => {
                let text = source
                    .as_either_str(vm.heap)
                    .expect("reverse text cursor retains a string");
                let Some(character) = text.as_str(vm.interns)[..*end].chars().next_back() else {
                    return Ok(None);
                };
                *end -= character.len_utf8();
                Ok(Some(Value::from_char(character, vm.heap)))
            }
            Self::Range { remaining, .. } => {
                let Some(index) = remaining.checked_sub(1) else {
                    return Ok(None);
                };
                let range = source
                    .get_as::<Range>(vm.heap)
                    .expect("reverse range cursor retains a range");
                let value = i128::from(range.start) + i128::from(index) * i128::from(range.step);
                *remaining = index;
                Ok(Some(Value::Int(i64::try_from(value).expect("range element fits i64"))))
            }
            Self::Dict { before, len, ty } => {
                let dict = source
                    .get_as::<Dict>(vm.heap)
                    .expect("reverse dict cursor retains a dict");
                if *len != Some(dict.len()) {
                    *len = None;
                    return Err(ExcType::runtime_error_dict_changed_size());
                }
                Ok(dict.step_back(before).map(|(key, value)| match ty {
                    Type::DictReverseKeyIterator => key.clone_with_heap(vm),
                    Type::DictReverseValueIterator => value.clone_with_heap(vm),
                    _ => allocate_tuple(smallvec![key.clone_with_heap(vm), value.clone_with_heap(vm)], vm.heap),
                }))
            }
            Self::Deque { remaining, state } => {
                let deque = source
                    .get_as::<Deque>(vm.heap)
                    .expect("reverse deque cursor retains a deque");
                if deque.state() != *state {
                    return Err(ExcType::runtime_error_deque_mutated());
                }
                Ok(take_index(remaining)
                    .and_then(|index| deque.get(index))
                    .map(|item| item.clone_with_heap(vm)))
            }
            Self::User(_) => Ok(None),
        }
    }
}

fn take_index(remaining: &mut usize) -> Option<usize> {
    let index = remaining.checked_sub(1)?;
    *remaining = index;
    Some(index)
}

pub(crate) const REVERSE_INIT_SOURCE: &str = r"
def __monty_reverse_init(source, length, build):
    return build(source, length(source))
";

pub(crate) const REVERSE_NEXT_SOURCE: &str = r"
def __monty_reverse_next(adaptor, source, index, get_item, advance, stop_iteration, index_error):
    try:
        item = get_item(source, index)
    except (stop_iteration, index_error):
        advance(adaptor, None)
    except:
        advance(adaptor, None)
        raise
    else:
        advance(adaptor, index)
        return item
    raise stop_iteration
";

pub(crate) fn call_len(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let source = args.get_one_arg("reverse_len", vm.heap)?;
    call_user_slot(source, "__len__", ArgValues::Empty, vm)
}

pub(crate) fn call_getitem(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let (source, index) = args.get_two_args("reverse_getitem", vm.heap)?;
    call_user_slot(source, "__getitem__", ArgValues::One(index), vm)
}

fn call_user_slot(source: Value, name: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    defer_drop!(source, vm);
    let instance = source
        .read_as::<Instance>(vm.heap)
        .expect("reverse continuation retains an instance");
    instance.call_reverse_slot(name, args, vm)
}

pub(crate) fn build(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (source, length) = args.get_two_args("build_reverse", vm.heap)?;
    let mut source = DropGuard::new(source, vm);
    let length = {
        let vm = source.ctx();
        defer_drop!(length, vm);
        length.as_int(vm)?
    };
    if length < 0 {
        return Err(ExcType::value_error("__len__() should return >= 0"));
    }
    let length = usize::try_from(length).map_err(|_| ExcType::overflow_c_ssize_t())?;
    let (source, vm) = source.into_parts();
    Ok(Reverse::allocate(source, Cursor::User(length), vm))
}

pub(crate) fn advance(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let (adaptor, index) = args.get_two_args("reverse_advance", vm.heap)?;
    defer_drop!(adaptor, vm);
    let adaptor = adaptor
        .read_as::<MapFilter>(vm.heap)
        .expect("reverse continuation retains an iterator");
    let MapFilter::Reverse(reverse) = adaptor.get_mut(vm.heap) else {
        unreachable!("reverse storage kind is fixed")
    };
    match index {
        Value::Int(index) => reverse.cursor = Cursor::User(usize::try_from(index).expect("non-negative index")),
        Value::None => reverse.close().drop_with(vm),
        _ => unreachable!("reverse continuation passes an index or exhaustion"),
    }
    Ok(Value::None)
}
