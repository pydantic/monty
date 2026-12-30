//! Fast paths that use the stack, globals and heap without observing the instruction position.
//!
//! For helpers returning `bool`, `true` means the instruction is complete, even when its
//! Python result is false. On failure, leave the operands and their reference counts intact
//! for the VM handler. If dispatch already decoded an operand, pass it to the handler. Dropping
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

/// Rotates the top operands, moving the last item to the bottom of the group.
#[inline]
pub(super) fn rotate(stack: &mut [Value], count: usize) {
    let start = stack.len() - count;
    stack[start..].rotate_right(1);
}

/// Loads a bound local when the stack has space.
#[inline]
pub(super) fn try_load_local(stack: &mut Vec<Value>, heap: &Heap, base: usize, slot: u16) -> bool {
    if stack.len() == stack.capacity() {
        return false;
    }
    let value = match stack[base + usize::from(slot)] {
        Value::Undefined => return false,
        Value::Ref(id) => {
            heap.inc_ref(id);
            Value::Ref(id)
        }
        ref v => v.copy_immediate(),
    };
    stack.push(value);
    true
}

/// Replaces a local unless the previous value requires heap cleanup.
#[inline]
pub(super) fn try_store_local(stack: &mut Vec<Value>, base: usize, slot: u16) -> bool {
    let index = base + usize::from(slot);
    if matches!(stack[index], Value::Ref(_)) {
        return false;
    }
    let value = stack.pop().expect("stack underflow");
    // drop-lint: ignore drop value::Value — The displaced local is immediate.
    stack[index] = value;
    true
}

/// Undefined names and lazy imports need the VM to resolve the binding.
#[inline]
pub(super) fn try_load_global(stack: &mut Vec<Value>, value: &Value, heap: &HeapReader<'_>) -> bool {
    if matches!(value, Value::Undefined | Value::LazyImport(_)) {
        return false;
    }

    stack.push(value.clone_with_heap(heap));
    true
}

/// Leave both operands untouched when the old binding needs heap cleanup.
#[inline]
pub(super) fn try_store_global(stack: &mut Vec<Value>, binding: &mut Value) -> bool {
    if matches!(binding, Value::Ref(_)) {
        return false;
    }
    *binding = stack.pop().expect("stack underflow");
    true
}

/// Pops an operand that needs no heap cleanup.
#[inline]
pub(super) fn pop_immediate(stack: &mut Vec<Value>) -> bool {
    let n = stack.len();
    if matches!(stack[n - 1], Value::Ref(_)) {
        return false;
    }
    // drop-lint: allow Vec::truncate value::Value -- The discarded operand is immediate.
    stack.truncate(n - 1);
    true
}

/// Duplicates immediate operands when the stack has room.
#[inline]
pub(super) fn dup_immediate(stack: &mut Vec<Value>, count: usize) -> bool {
    let n = stack.len();
    if stack.capacity() - n < count || stack[n - count..].iter().any(|v| matches!(v, Value::Ref(_))) {
        return false;
    }
    for i in n - count..n {
        stack.push(stack[i].copy_immediate());
    }
    true
}

/// Reads a boolean without invoking Python's truth protocol.
#[inline]
pub(super) fn top_bool(stack: &[Value]) -> Option<bool> {
    match stack.last() {
        Some(Value::Bool(truth)) => Some(*truth),
        _ => None,
    }
}

/// Negates a boolean in place.
#[inline]
pub(super) fn not_bool(stack: &mut [Value]) -> bool {
    if let Some(Value::Bool(truth)) = stack.last_mut() {
        *truth = !*truth;
        true
    } else {
        false
    }
}

/// Applies the stack effect of a boolean branch and returns whether to jump.
/// Other values need the full truth protocol and stay on the stack.
#[inline]
pub(super) fn branch_bool(stack: &mut Vec<Value>, op: Opcode) -> Option<bool> {
    let (taken, pop) = branch_effect(op, top_bool(stack)?);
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
pub(super) fn add(stack: &mut Vec<Value>) -> bool {
    arithmetic(stack, i64::checked_add, |a, b| a + b)
}

/// Subtracts two immediate numbers.
#[inline]
pub(super) fn sub(stack: &mut Vec<Value>) -> bool {
    arithmetic(stack, i64::checked_sub, |a, b| a - b)
}

/// Multiplies two immediate numbers.
#[inline]
pub(super) fn mul(stack: &mut Vec<Value>) -> bool {
    arithmetic(stack, i64::checked_mul, |a, b| a * b)
}

/// Handles immediate integers and floats, including mixed pairs. Integer overflow leaves
/// the original operands for the VM's arbitrary-precision arithmetic.
#[inline]
fn arithmetic(
    stack: &mut Vec<Value>,
    int: impl FnOnce(i64, i64) -> Option<i64>,
    float: impl FnOnce(f64, f64) -> f64,
) -> bool {
    let n = stack.len();
    let result = match (&stack[n - 2], &stack[n - 1]) {
        (Value::Int(l), Value::Int(r)) => {
            let Some(v) = int(*l, *r) else {
                return false;
            };
            Value::Int(v)
        }
        (Value::Float(l), Value::Float(r)) => Value::Float(float(*l, *r)),
        (Value::Float(l), Value::Int(r)) => Value::Float(float(*l, *r as f64)),
        (Value::Int(l), Value::Float(r)) => Value::Float(float(*l as f64, *r)),
        _ => return false,
    };
    replace_pair(stack, result);
    true
}

/// Compares immediate integers and floats. Mixed pairs need an exact comparison because
/// rounding a large integer to a float could make unequal values compare equal.
#[inline]
pub(super) fn compare(stack: &mut Vec<Value>, op: Opcode) -> bool {
    let n = stack.len();
    let order = match (&stack[n - 2], &stack[n - 1]) {
        (Value::Int(l), Value::Int(r)) => Some(l.cmp(r)),
        (Value::Float(l), Value::Float(r)) => l.partial_cmp(r),
        (Value::Int(l), Value::Float(r)) => i64_cmp_f64(*l, *r),
        (Value::Float(l), Value::Int(r)) => i64_cmp_f64(*r, *l).map(Ordering::reverse),
        _ => return false,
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
    true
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
