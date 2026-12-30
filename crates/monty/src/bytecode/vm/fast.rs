//! Fast paths that use the stack, globals and heap without observing the instruction position.
//!
//! On fallback, leave the operands and their reference counts intact for the VM
//! handler. If dispatch already decoded an operand, pass it to the handler. Dropping
//! the cursor saves the next unread byte, so fetching the operand again would skip bytecode.
//!
//! Growing the stack is safe while dispatch holds the cursor. The cursor stores the frame's
//! stack base as an index, so reallocation cannot invalidate it. The capacity checks in
//! `try_load_local` and `dup_immediate` keep those paths allocation-free.

use std::cmp::Ordering;

use super::Opcode;
use crate::{
    heap::{Heap, HeapReader},
    types::long_int::i64_cmp_f64,
    value::Value,
};

/// Whether dispatch needs to run the general handler for this instruction.
#[must_use]
pub(super) enum FastPath {
    /// The VM must complete the operation with the original operands.
    Fallback,
    /// The instruction is complete.
    Handled,
}

/// Rotates the top operands, moving the last item to the bottom of the group.
#[inline]
pub(super) fn rotate(stack: &mut [Value], count: usize) {
    let start = stack.len() - count;
    stack[start..].rotate_right(1);
}

/// Loads any bound local, including a heap reference, into a spare stack slot.
/// The VM grows a full stack or raises `UnboundLocalError` for an unbound local.
#[inline]
pub(super) fn try_load_local(stack: &mut Vec<Value>, heap: &Heap, base: usize, slot: u16) -> FastPath {
    if stack.len() == stack.capacity() {
        return FastPath::Fallback;
    }

    let value = match stack[base + usize::from(slot)] {
        Value::Undefined => return FastPath::Fallback,
        Value::Ref(id) => {
            heap.inc_ref(id);
            Value::Ref(id)
        }
        ref v => v.copy_immediate(),
    };
    stack.push(value);
    FastPath::Handled
}

/// Moves any value into the local unless the VM must release the previous reference.
#[inline]
pub(super) fn try_store_local(stack: &mut Vec<Value>, base: usize, slot: u16) -> FastPath {
    let index = base + usize::from(slot);
    if matches!(stack[index], Value::Ref(_)) {
        return FastPath::Fallback;
    }

    let value = stack.pop().expect("stack underflow");
    // drop-lint: ignore drop value::Value — The displaced local is immediate.
    stack[index] = value;
    FastPath::Handled
}

/// Copies an already resolved global, including a heap reference.
#[inline]
pub(super) fn try_load_global(stack: &mut Vec<Value>, value: &Value, heap: &HeapReader<'_>) -> FastPath {
    // An undefined slot can still resolve to a builtin, a name like `__name__` or a host binding.
    // A lazy import holds a resolver that the VM must run before pushing the value.
    if matches!(value, Value::Undefined | Value::LazyImport(_)) {
        return FastPath::Fallback;
    }

    stack.push(value.clone_with_heap(heap));
    FastPath::Handled
}

/// Stores any value unless the VM must release a reference held by the old binding.
#[inline]
pub(super) fn try_store_global(stack: &mut Vec<Value>, binding: &mut Value) -> FastPath {
    if matches!(binding, Value::Ref(_)) {
        return FastPath::Fallback;
    }

    *binding = stack.pop().expect("stack underflow");
    FastPath::Handled
}

/// Discards an immediate value. Popping a reference can free the object and its children.
#[inline]
pub(super) fn pop_immediate(stack: &mut Vec<Value>) -> FastPath {
    let n = stack.len();
    if matches!(stack[n - 1], Value::Ref(_)) {
        return FastPath::Fallback;
    }

    // drop-lint: allow Vec::truncate value::Value -- The discarded operand is immediate.
    stack.truncate(n - 1);
    FastPath::Handled
}

/// Copies immediate operands into spare slots. The VM handles stack growth and
/// increments reference counts if any operand is a heap reference.
#[inline]
pub(super) fn dup_immediate(stack: &mut Vec<Value>, count: usize) -> FastPath {
    let n = stack.len();
    if stack.capacity() - n < count || stack[n - count..].iter().any(|v| matches!(v, Value::Ref(_))) {
        return FastPath::Fallback;
    }

    for i in n - count..n {
        stack.push(stack[i].copy_immediate());
    }
    FastPath::Handled
}

/// A boolean is already converted. Other values may invoke `__bool__` or `__len__`.
#[inline]
pub(super) fn to_bool(stack: &[Value]) -> FastPath {
    match stack.last() {
        Some(Value::Bool(_)) => FastPath::Handled,
        _ => FastPath::Fallback,
    }
}

/// Negates a boolean in place. Older bytecode can still require truth conversion here.
#[inline]
pub(super) fn not_bool(stack: &mut [Value]) -> FastPath {
    if let Some(Value::Bool(truth)) = stack.last_mut() {
        *truth = !*truth;
        FastPath::Handled
    } else {
        FastPath::Fallback
    }
}

/// For a boolean, applies the stack effect and returns `Some(taken)`.
/// Other operands stay on the stack for the VM's truth test and return `None`.
#[inline]
pub(super) fn branch_bool(stack: &mut Vec<Value>, op: Opcode) -> Option<bool> {
    let Value::Bool(truth) = stack.last()? else {
        return None;
    };

    let (taken, pop) = branch_effect(op, *truth);
    if pop {
        // drop-lint: allow Vec::truncate value::Value -- The discarded operand is a boolean.
        stack.truncate(stack.len() - 1);
    }
    Some(taken)
}

/// Returns whether to jump and whether to pop. Only taken short-circuit jumps keep the operand.
#[inline]
pub(super) fn branch_effect(op: Opcode, truth: bool) -> (bool, bool) {
    let taken = truth == matches!(op, Opcode::JumpIfTrue | Opcode::JumpIfTrueOrPop);
    let pop = !taken || matches!(op, Opcode::JumpIfTrue | Opcode::JumpIfFalse);
    (taken, pop)
}

/// Adds two immediate numbers.
#[inline]
pub(super) fn add(stack: &mut Vec<Value>) -> FastPath {
    arithmetic(stack, i64::checked_add, |a, b| a + b)
}

/// Subtracts two immediate numbers.
#[inline]
pub(super) fn sub(stack: &mut Vec<Value>) -> FastPath {
    arithmetic(stack, i64::checked_sub, |a, b| a - b)
}

/// Multiplies two immediate numbers.
#[inline]
pub(super) fn mul(stack: &mut Vec<Value>) -> FastPath {
    arithmetic(stack, i64::checked_mul, |a, b| a * b)
}

/// Handles immediate integers and floats, including mixed pairs. The VM handles
/// integer overflow with arbitrary precision and dispatches operators for other types.
#[inline]
fn arithmetic(
    stack: &mut Vec<Value>,
    int: impl FnOnce(i64, i64) -> Option<i64>,
    float: impl FnOnce(f64, f64) -> f64,
) -> FastPath {
    let n = stack.len();
    let result = match (&stack[n - 2], &stack[n - 1]) {
        (Value::Int(l), Value::Int(r)) => {
            let Some(v) = int(*l, *r) else {
                return FastPath::Fallback;
            };
            Value::Int(v)
        }
        (Value::Float(l), Value::Float(r)) => Value::Float(float(*l, *r)),
        (Value::Float(l), Value::Int(r)) => Value::Float(float(*l, *r as f64)),
        (Value::Int(l), Value::Float(r)) => Value::Float(float(*l as f64, *r)),
        _ => return FastPath::Fallback,
    };
    replace_pair(stack, result);
    FastPath::Handled
}

/// Compares immediate integers and floats. Other types may define their own comparisons.
/// Mixed pairs need an exact comparison because rounding a large integer to a float
/// could make unequal values compare equal.
#[inline]
pub(super) fn compare(stack: &mut Vec<Value>, op: Opcode) -> FastPath {
    let n = stack.len();
    let order = match (&stack[n - 2], &stack[n - 1]) {
        (Value::Int(l), Value::Int(r)) => Some(l.cmp(r)),
        (Value::Float(l), Value::Float(r)) => l.partial_cmp(r),
        (Value::Int(l), Value::Float(r)) => i64_cmp_f64(*l, *r),
        (Value::Float(l), Value::Int(r)) => i64_cmp_f64(*r, *l).map(Ordering::reverse),
        _ => return FastPath::Fallback,
    };
    let result = match op {
        Opcode::CompareEq => order == Some(Ordering::Equal),
        Opcode::CompareNe => order != Some(Ordering::Equal),
        Opcode::CompareLt => order.is_some_and(Ordering::is_lt),
        Opcode::CompareLe => order.is_some_and(Ordering::is_le),
        Opcode::CompareGt => order.is_some_and(Ordering::is_gt),
        Opcode::CompareGe => order.is_some_and(Ordering::is_ge),
        _ => unreachable!(),
    };
    replace_pair(stack, Value::Bool(result));
    FastPath::Handled
}

/// Replaces two immediate operands with their result.
#[inline]
fn replace_pair(stack: &mut Vec<Value>, result: Value) {
    let n = stack.len();
    // drop-lint: ignore drop value::Value — Both matched operands are immediate.
    stack[n - 2] = result;
    // drop-lint: allow Vec::truncate value::Value -- The right operand is an immediate number.
    stack.truncate(n - 1);
}
