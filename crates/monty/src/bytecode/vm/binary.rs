//! Unary, binary and in-place operation helpers for the VM.

use super::VM;
use crate::{
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::DropGuard,
    types::{PyTrait, long_int::wide_i128_into_value},
    value::{Value, floor_divmod, py_float_divmod, py_float_mod},
};

impl VM<'_> {
    /// Unary minus (`-x`).
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn unary_neg(&mut self) -> Result<(), RunError> {
        self.unary_op(PyTrait::py_neg_impl, "-")
    }

    /// Unary plus (`+x`) — an identity for numbers, but not for `bool`
    /// (`+True` is `1`) or a `Counter` (which drops its non-positive counts).
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn unary_pos(&mut self) -> Result<(), RunError> {
        self.unary_op(PyTrait::py_pos_impl, "+")
    }

    /// Bitwise inversion (`~x`).
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn unary_invert(&mut self) -> Result<(), RunError> {
        self.unary_op(PyTrait::py_invert_impl, "~")
    }

    /// Binary addition.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_add(&mut self) -> Result<(), RunError> {
        if self.binary_numeric(i64::checked_add, |lhs, rhs| lhs + rhs, |lhs, rhs| lhs + rhs) {
            return Ok(());
        }

        self.binary_op(|lhs, rhs, vm| lhs.py_add(rhs, vm))
    }

    /// Binary subtraction.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_sub(&mut self) -> Result<(), RunError> {
        if self.binary_numeric(i64::checked_sub, |lhs, rhs| lhs - rhs, |lhs, rhs| lhs - rhs) {
            return Ok(());
        }

        self.binary_op(|lhs, rhs, vm| lhs.py_sub(rhs, vm))
    }

    /// Binary multiplication.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_mult(&mut self) -> Result<(), RunError> {
        if self.binary_numeric(i64::checked_mul, |lhs, rhs| lhs * rhs, |lhs, rhs| lhs * rhs) {
            return Ok(());
        }

        self.binary_op(|lhs, rhs, vm| lhs.py_mul(rhs, vm))
    }

    /// Tries in-place multiplication, then binary fallback; reflected results may replace the operand.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn inplace_mult(&mut self) -> Result<(), RunError> {
        self.inplace_op(PyTrait::py_imul_impl, |lhs, rhs, vm| lhs.py_mul(rhs, vm))
    }

    /// Binary division.
    pub(super) fn binary_div(&mut self) -> Result<(), RunError> {
        if self.binary_numeric_division(
            |lhs, rhs| {
                // Larger integers need exact division before rounding to a float.
                (lhs.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS && rhs.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS)
                    .then(|| Value::Float(lhs as f64 / rhs as f64))
            },
            |lhs, rhs| lhs / rhs,
        ) {
            return Ok(());
        }

        self.binary_op(|lhs, rhs, vm| lhs.py_truediv(rhs, vm))
    }

    /// Binary floor division.
    pub(super) fn binary_floordiv(&mut self) -> Result<(), RunError> {
        if self.binary_numeric_division(
            |lhs, rhs| floor_divmod(lhs, rhs).map(|(quotient, _)| Value::Int(quotient)),
            |lhs, rhs| py_float_divmod(lhs, rhs).0,
        ) {
            return Ok(());
        }

        self.binary_op(|lhs, rhs, vm| lhs.py_floordiv(rhs, vm))
    }

    /// Binary modulo.
    pub(super) fn binary_mod(&mut self) -> Result<(), RunError> {
        if self.binary_numeric_division(
            // MIN % -1 is zero even though the quotient overflows i64.
            |lhs, rhs| Some(Value::Int(floor_divmod(lhs, rhs).map_or(0, |(_, remainder)| remainder))),
            py_float_mod,
        ) {
            return Ok(());
        }

        self.binary_op(|lhs, rhs, vm| lhs.py_mod(rhs, vm))
    }

    /// Binary power.
    #[inline(never)]
    pub(super) fn binary_pow(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_pow(rhs, None, vm))
    }

    /// Binary `&`.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_and(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_and(rhs, vm))
    }

    /// Binary `|`.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_or(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_or(rhs, vm))
    }

    /// Binary `^`.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_xor(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_xor(rhs, vm))
    }

    /// Set symmetric difference mutates the left operand before binary fallback.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn inplace_xor(&mut self) -> Result<(), RunError> {
        self.inplace_op(PyTrait::py_ixor_impl, |lhs, rhs, vm| lhs.py_xor(rhs, vm))
    }

    /// Binary left shift.
    pub(super) fn binary_lshift(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_lshift(rhs, vm))
    }

    /// Binary right shift.
    pub(super) fn binary_rshift(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_rshift(rhs, vm))
    }

    /// In-place addition.
    ///
    /// Mutable types (a list, a `Counter`, a `deque` whose `+=` is `extend`)
    /// mutate through `py_iadd_impl` and keep their identity, so an alias sees
    /// the update; immutable ones fall back to ordinary addition. Uses lazy type
    /// capture: only calls `py_type()` in error paths.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn inplace_add(&mut self) -> Result<(), RunError> {
        if self.binary_numeric(i64::checked_add, |lhs, rhs| lhs + rhs, |lhs, rhs| lhs + rhs) {
            return Ok(());
        }

        self.inplace_op(PyTrait::py_iadd_impl, |lhs, rhs, vm| {
            if let Some(value) = lhs.py_add_result(rhs, vm)? {
                Ok(value)
            } else {
                let lhs_type = lhs.py_type(vm);
                Err(ExcType::binary_type_error(
                    "+=",
                    lhs_type,
                    lhs.py_type_name(vm),
                    rhs.py_type_name(vm),
                ))
            }
        })
    }

    /// `-=` — an in-place mutation (a `Counter` subtracts counts), or binary `-`.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn inplace_sub(&mut self) -> Result<(), RunError> {
        if self.binary_numeric(i64::checked_sub, |lhs, rhs| lhs - rhs, |lhs, rhs| lhs - rhs) {
            return Ok(());
        }

        self.inplace_op(PyTrait::py_isub_impl, |lhs, rhs, vm| lhs.py_sub(rhs, vm))
    }

    /// `&=` — an in-place mutation (a `Counter` intersects counts), or binary `&`.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn inplace_and(&mut self) -> Result<(), RunError> {
        self.inplace_op(PyTrait::py_iand_impl, |lhs, rhs, vm| lhs.py_and(rhs, vm))
    }

    /// `|=` — an in-place mutation (a `Counter` unions counts), or binary `|`.
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn inplace_or(&mut self) -> Result<(), RunError> {
        self.inplace_op(PyTrait::py_ior_impl, |lhs, rhs, vm| lhs.py_or(rhs, vm))
    }

    /// Binary matrix multiplication (`@` operator).
    #[cfg_attr(
        all(feature = "jit", not(debug_assertions)),
        inline(always),
        expect(
            clippy::inline_always,
            reason = "the JIT is a second caller; keeps it inlined in the dispatch loop"
        )
    )]
    pub(super) fn binary_matmul(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_matmul(rhs, vm))
    }

    /// Applies a unary operation while owning stack-value cleanup, raising
    /// CPython's `TypeError` (naming `symbol`) when the type has no such form.
    fn unary_op(
        &mut self,
        operation: impl FnOnce(&Value, &mut Self) -> RunResult<Option<Value>>,
        symbol: &str,
    ) -> Result<(), RunError> {
        let this = self;

        let value = this.pop();
        defer_drop!(value, this);

        if let Some(result) = operation(value, this)? {
            this.push(result);
            Ok(())
        } else {
            Err(ExcType::unary_type_error(symbol, &value.py_type_name(this)))
        }
    }

    /// Handles immediate int/float pairs without reference-count guards or type dispatch.
    #[inline]
    fn binary_numeric(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> Option<i64>,
        wide_op: impl FnOnce(i128, i128) -> i128,
        float_op: impl FnOnce(f64, f64) -> f64,
    ) -> bool {
        let len = self.stack.len();
        let result = match (&self.stack[len - 2], &self.stack[len - 1]) {
            (Value::Int(lhs), Value::Int(rhs)) => Some(match int_op(*lhs, *rhs) {
                Some(result) => Value::Int(result),
                // Sums, differences and products of two i64 operands fit in i128.
                None => wide_i128_into_value(wide_op(i128::from(*lhs), i128::from(*rhs)), self.heap),
            }),
            (Value::Float(lhs), Value::Float(rhs)) => Some(Value::Float(float_op(*lhs, *rhs))),
            (Value::Int(lhs), Value::Float(rhs)) => Some(Value::Float(float_op(*lhs as f64, *rhs))),
            (Value::Float(lhs), Value::Int(rhs)) => Some(Value::Float(float_op(*lhs, *rhs as f64))),
            _ => None,
        };

        if let Some(result) = result {
            // drop-lint: ignore drop value::Value — Both matched stack operands are immediate.
            self.stack[len - 2] = result;
            // drop-lint: allow Vec::truncate value::Value -- The matched right operand is an immediate int or float.
            self.stack.truncate(len - 1);
            true
        } else {
            false
        }
    }

    /// Handles immediate numeric division; zero divisors retain the ordinary error path.
    #[inline]
    fn binary_numeric_division(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> Option<Value>,
        float_op: impl FnOnce(f64, f64) -> f64,
    ) -> bool {
        let len = self.stack.len();
        let result = match (&self.stack[len - 2], &self.stack[len - 1]) {
            (Value::Int(lhs), Value::Int(rhs)) if *rhs != 0 => int_op(*lhs, *rhs),
            (Value::Float(lhs), Value::Float(rhs)) if *rhs != 0.0 => Some(Value::Float(float_op(*lhs, *rhs))),
            (Value::Int(lhs), Value::Float(rhs)) if *rhs != 0.0 => Some(Value::Float(float_op(*lhs as f64, *rhs))),
            (Value::Float(lhs), Value::Int(rhs)) if *rhs != 0 => Some(Value::Float(float_op(*lhs, *rhs as f64))),
            _ => None,
        };

        if let Some(result) = result {
            // drop-lint: ignore drop value::Value — Both matched stack operands are immediate.
            self.stack[len - 2] = result;
            // drop-lint: allow Vec::truncate value::Value -- The matched divisor is an immediate int or float.
            self.stack.truncate(len - 1);
            true
        } else {
            false
        }
    }

    /// Applies a binary operation while owning stack-value cleanup.
    fn binary_op(
        &mut self,
        operation: impl FnOnce(&Value, &Value, &mut Self) -> RunResult<Value>,
    ) -> Result<(), RunError> {
        let this = self;

        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);

        let result = operation(lhs, rhs, this)?;
        this.push(result);
        Ok(())
    }

    /// Applies an in-place operation, offering the left operand `inplace` (its
    /// `py_i*_impl` hook) first and otherwise falling back to `binary`.
    ///
    /// A handled operation pushes the updated left operand: native mutation keeps
    /// its identity, while reflected arithmetic may replace it. Otherwise the
    /// ordinary binary operator produces the result.
    fn inplace_op(
        &mut self,
        inplace: impl FnOnce(&mut Value, &Value, &mut Self) -> RunResult<bool>,
        binary: impl FnOnce(&Value, &Value, &mut Self) -> RunResult<Value>,
    ) -> Result<(), RunError> {
        let this = self;

        let rhs = this.pop();
        defer_drop!(rhs, this);
        // A `DropGuard` rather than `defer_drop!`: a successful in-place operation
        // reclaims the left operand to push it back onto the stack.
        let mut lhs_guard = DropGuard::new(this.pop(), this);
        let (lhs, this) = lhs_guard.as_parts_mut();

        if inplace(lhs, rhs, this)? {
            let (lhs, this) = lhs_guard.into_parts();
            this.push(lhs);
            Ok(())
        } else {
            let result = binary(lhs, rhs, this)?;
            this.push(result);
            Ok(())
        }
    }
}
