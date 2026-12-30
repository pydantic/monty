//! Fast paths that may access the operand stack and heap but cannot observe the instruction position.

use std::cmp::Ordering;

use super::{Opcode, Runtime};
use crate::{heap::ContainsHeap, types::long_int::i64_cmp_f64, value::Value};

impl Runtime<'_> {
    /// Loads a bound local when the stack has space.
    #[inline]
    pub(super) fn try_load_local(&mut self, base: usize, slot: u16) -> bool {
        if self.stack.len() == self.stack.capacity() {
            return false;
        }
        let value = match self.stack[base + usize::from(slot)] {
            Value::Undefined => return false,
            Value::Ref(id) => {
                self.heap.heap().inc_ref(id);
                Value::Ref(id)
            }
            ref v => v.copy_immediate(),
        };
        self.stack.push(value);
        true
    }

    /// Replaces a local unless the previous value requires heap cleanup.
    #[inline]
    pub(super) fn try_store_local(&mut self, base: usize, slot: u16) -> bool {
        let index = base + usize::from(slot);
        if matches!(self.stack[index], Value::Ref(_)) {
            return false;
        }
        let value = self.stack.pop().expect("stack underflow");
        // drop-lint: ignore drop value::Value — The displaced local is immediate.
        self.stack[index] = value;
        true
    }

    /// Pops an operand that needs no heap cleanup.
    #[inline]
    pub(super) fn pop_immediate(&mut self) -> bool {
        let n = self.stack.len();
        if matches!(self.stack[n - 1], Value::Ref(_)) {
            return false;
        }
        // drop-lint: allow Vec::truncate value::Value -- The discarded operand is immediate.
        self.stack.truncate(n - 1);
        true
    }

    /// Duplicates immediate operands when the stack has room.
    #[inline]
    pub(super) fn dup_immediate(&mut self, count: usize) -> bool {
        let n = self.stack.len();
        if self.stack.capacity() - n < count || self.stack[n - count..].iter().any(|v| matches!(v, Value::Ref(_))) {
            return false;
        }
        for i in n - count..n {
            self.stack.push(self.stack[i].copy_immediate());
        }
        true
    }

    /// Overflow leaves the original integers for the general arbitrary-precision path.
    #[inline]
    pub(super) fn arithmetic(
        &mut self,
        int: impl FnOnce(i64, i64) -> Option<i64>,
        float: impl FnOnce(f64, f64) -> f64,
    ) -> bool {
        let n = self.stack.len();
        let result = match (&self.stack[n - 2], &self.stack[n - 1]) {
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
        replace_pair(&mut self.stack, result);
        true
    }

    /// Compares two immediate numbers without invoking Python.
    #[inline]
    pub(super) fn compare(&mut self, op: Opcode) -> bool {
        let n = self.stack.len();
        let order = match (&self.stack[n - 2], &self.stack[n - 1]) {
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
        replace_pair(&mut self.stack, Value::Bool(result));
        true
    }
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
