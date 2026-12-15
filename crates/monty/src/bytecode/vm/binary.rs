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
    pub(super) fn unary_neg(&mut self) -> Result<(), RunError> {
        self.unary_op(PyTrait::py_neg_impl, "-")
    }

    /// Unary plus (`+x`) — an identity for numbers, but not for `bool`
    /// (`+True` is `1`) or a `Counter` (which drops its non-positive counts).
    pub(super) fn unary_pos(&mut self) -> Result<(), RunError> {
        self.unary_op(PyTrait::py_pos_impl, "+")
    }

    /// Bitwise inversion (`~x`).
    pub(super) fn unary_invert(&mut self) -> Result<(), RunError> {
        self.unary_op(PyTrait::py_invert_impl, "~")
    }

    /// Binary addition.
    pub(super) fn binary_add(&mut self) -> RunResult<()> {
        self.numeric_add(|vm| vm.binary_op(Value::py_add))
    }

    /// In-place addition, including mutable sequence extension.
    pub(super) fn inplace_add(&mut self) -> RunResult<()> {
        self.numeric_add(|vm| vm.inplace_op("__iadd__", "+=", PyTrait::py_iadd_impl, Value::py_add_result))
    }

    /// Shared fast path for `+` and `+=`.
    fn numeric_add(&mut self, fallback: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        self.binary_numeric(i64::checked_add, |lhs, rhs| lhs + rhs, |lhs, rhs| lhs + rhs, fallback)
    }

    /// Binary subtraction.
    pub(super) fn binary_sub(&mut self) -> RunResult<()> {
        self.numeric_sub(|vm| vm.binary_op(Value::py_sub))
    }

    /// In-place subtraction.
    pub(super) fn inplace_sub(&mut self) -> RunResult<()> {
        self.numeric_sub(|vm| vm.inplace_op("__isub__", "-=", PyTrait::py_isub_impl, Value::py_sub_result))
    }

    /// Shared fast path for `-` and `-=`.
    fn numeric_sub(&mut self, fallback: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        self.binary_numeric(i64::checked_sub, |lhs, rhs| lhs - rhs, |lhs, rhs| lhs - rhs, fallback)
    }

    /// Binary multiplication.
    pub(super) fn binary_mult(&mut self) -> RunResult<()> {
        self.numeric_mult(|vm| vm.binary_op(Value::py_mul))
    }

    /// In-place multiplication, including mutable sequence repetition.
    pub(super) fn inplace_mult(&mut self) -> RunResult<()> {
        self.numeric_mult(|vm| vm.inplace_op("__imul__", "*=", PyTrait::py_imul_impl, Value::py_mul_result))
    }

    /// Shared fast path for `*` and `*=`.
    fn numeric_mult(&mut self, fallback: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        self.binary_numeric(i64::checked_mul, |lhs, rhs| lhs * rhs, |lhs, rhs| lhs * rhs, fallback)
    }

    /// Binary division.
    pub(super) fn binary_div(&mut self) -> RunResult<()> {
        self.numeric_div(|vm| vm.binary_op(Value::py_truediv))
    }

    /// In-place division.
    pub(super) fn inplace_div(&mut self) -> RunResult<()> {
        self.numeric_div(|vm| vm.inplace_binary("__itruediv__", "/=", Value::py_truediv_result))
    }

    /// Shared fast path for `/` and `/=`.
    fn numeric_div(&mut self, fallback: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        self.binary_numeric_division(
            |lhs, rhs| {
                // Larger integers need exact division before rounding to a float.
                (lhs.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS && rhs.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS)
                    .then(|| Value::Float(lhs as f64 / rhs as f64))
            },
            |lhs, rhs| lhs / rhs,
            fallback,
        )
    }

    /// Binary floor division.
    pub(super) fn binary_floordiv(&mut self) -> RunResult<()> {
        self.numeric_floordiv(|vm| vm.binary_op(Value::py_floordiv))
    }

    /// In-place floor division.
    pub(super) fn inplace_floordiv(&mut self) -> RunResult<()> {
        self.numeric_floordiv(|vm| vm.inplace_binary("__ifloordiv__", "//=", Value::py_floordiv_result))
    }

    /// Shared fast path for `//` and `//=`.
    fn numeric_floordiv(&mut self, fallback: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        self.binary_numeric_division(
            |lhs, rhs| floor_divmod(lhs, rhs).map(|(quotient, _)| Value::Int(quotient)),
            |lhs, rhs| py_float_divmod(lhs, rhs).0,
            fallback,
        )
    }

    /// Binary modulo.
    pub(super) fn binary_mod(&mut self) -> RunResult<()> {
        self.numeric_mod(|vm| vm.binary_op(Value::py_mod))
    }

    /// In-place modulo.
    pub(super) fn inplace_mod(&mut self) -> RunResult<()> {
        self.numeric_mod(|vm| vm.inplace_binary("__imod__", "%=", Value::py_mod_result))
    }

    /// Shared fast path for `%` and `%=`.
    fn numeric_mod(&mut self, fallback: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        self.binary_numeric_division(
            // MIN % -1 is zero even though the quotient overflows i64.
            |lhs, rhs| Some(Value::Int(floor_divmod(lhs, rhs).map_or(0, |(_, remainder)| remainder))),
            py_float_mod,
            fallback,
        )
    }

    /// Binary power.
    #[inline(never)]
    pub(super) fn binary_pow(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_pow(rhs, None, vm))
    }

    /// Binary `&`.
    pub(super) fn binary_and(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_and(rhs, vm))
    }

    /// Binary `|`.
    pub(super) fn binary_or(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_or(rhs, vm))
    }

    /// Binary `^`.
    pub(super) fn binary_xor(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_xor(rhs, vm))
    }

    /// Set symmetric difference mutates the left operand before binary fallback.
    pub(super) fn inplace_xor(&mut self) -> Result<(), RunError> {
        self.inplace_op("__ixor__", "^=", PyTrait::py_ixor_impl, Value::py_xor_result)
    }

    /// Binary left shift.
    pub(super) fn binary_lshift(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_lshift(rhs, vm))
    }

    /// Binary right shift.
    pub(super) fn binary_rshift(&mut self) -> Result<(), RunError> {
        self.binary_op(|lhs, rhs, vm| lhs.py_rshift(rhs, vm))
    }

    /// `&=` — an in-place mutation (a `Counter` intersects counts), or binary `&`.
    pub(super) fn inplace_and(&mut self) -> Result<(), RunError> {
        self.inplace_op("__iand__", "&=", PyTrait::py_iand_impl, Value::py_and_result)
    }

    /// `|=` — an in-place mutation (a `Counter` unions counts), or binary `|`.
    pub(super) fn inplace_or(&mut self) -> Result<(), RunError> {
        self.inplace_op("__ior__", "|=", PyTrait::py_ior_impl, Value::py_or_result)
    }

    /// Binary matrix multiplication (`@` operator).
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
        fallback: impl FnOnce(&mut Self) -> RunResult<()>,
    ) -> RunResult<()> {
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

        self.finish_numeric(result, fallback)
    }

    /// Handles immediate numeric division; zero divisors retain the ordinary error path.
    #[inline]
    fn binary_numeric_division(
        &mut self,
        int_op: impl FnOnce(i64, i64) -> Option<Value>,
        float_op: impl FnOnce(f64, f64) -> f64,
        fallback: impl FnOnce(&mut Self) -> RunResult<()>,
    ) -> RunResult<()> {
        let len = self.stack.len();
        let result = match (&self.stack[len - 2], &self.stack[len - 1]) {
            (Value::Int(lhs), Value::Int(rhs)) if *rhs != 0 => int_op(*lhs, *rhs),
            (Value::Float(lhs), Value::Float(rhs)) if *rhs != 0.0 => Some(Value::Float(float_op(*lhs, *rhs))),
            (Value::Int(lhs), Value::Float(rhs)) if *rhs != 0.0 => Some(Value::Float(float_op(*lhs as f64, *rhs))),
            (Value::Float(lhs), Value::Int(rhs)) if *rhs != 0 => Some(Value::Float(float_op(*lhs, *rhs as f64))),
            _ => None,
        };

        self.finish_numeric(result, fallback)
    }

    /// Replace two immediate operands without heap cleanup, or let the fallback consume the untouched stack.
    #[inline]
    fn finish_numeric(
        &mut self,
        result: Option<Value>,
        fallback: impl FnOnce(&mut Self) -> RunResult<()>,
    ) -> RunResult<()> {
        if let Some(result) = result {
            let len = self.stack.len();
            self.stack[len - 2] = result;
            self.stack.truncate(len - 1);
            Ok(())
        } else {
            fallback(self)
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

    /// Augmented assignments without a native mutation hook.
    pub(super) fn inplace_binary(
        &mut self,
        dunder: &'static str,
        symbol: &'static str,
        binary: impl FnOnce(&Value, &Value, &mut Self) -> RunResult<Option<Value>>,
    ) -> RunResult<()> {
        self.inplace_op(dunder, symbol, |_, _, _| Ok(false), binary)
    }

    /// User slots return an owned result, even when it aliases the left operand.
    /// Native hooks mutate the guarded value, which we then move back to the stack.
    fn inplace_op(
        &mut self,
        dunder: &'static str,
        symbol: &'static str,
        inplace: impl FnOnce(&mut Value, &Value, &mut Self) -> RunResult<bool>,
        binary: impl FnOnce(&Value, &Value, &mut Self) -> RunResult<Option<Value>>,
    ) -> RunResult<()> {
        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let mut lhs_guard = DropGuard::new(this.pop(), this);
        let (lhs, this) = lhs_guard.as_parts_mut();

        if inplace(lhs, rhs, this)? {
            let (lhs, this) = lhs_guard.into_parts();
            this.push(lhs);
            return Ok(());
        }

        let result = match lhs.py_inplace_result(dunder, rhs, this)? {
            Some(result) => result,
            None => binary(lhs, rhs, this)?.ok_or_else(|| lhs.unsupported_binary(rhs, this, symbol))?,
        };
        this.push(result);
        Ok(())
    }
}
