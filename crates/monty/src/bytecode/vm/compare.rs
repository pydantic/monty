//! Comparison operation helpers for the VM.

use std::cmp::Ordering;

use super::{FrameResult, VM};
use crate::{
    bytecode::CallResult,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    expressions::CmpOperator,
    frozen::{FrozenFunction, FrozenFunctions},
    types::{
        PyTrait,
        instance::{plain_function_dunder, subclass_overrides},
        long_int::i64_cmp_f64,
    },
    value::Value,
};

impl VM<'_> {
    /// Evaluates a comparison as a boolean without consuming its operands.
    ///
    /// Shared by fused asserts and comparison helpers that need truth rather
    /// than the arbitrary value a direct `==` expression may produce.
    #[inline]
    pub(crate) fn cmp_values(&mut self, op: CmpOperator, lhs: &Value, rhs: &Value) -> RunResult<bool> {
        match op {
            CmpOperator::Eq | CmpOperator::NotEq => {
                let result = lhs.py_rich_eq(rhs, self)?;
                let is_equal = result.py_bool(self);
                result.drop_with(self);
                let is_equal = is_equal?;
                Ok(if op == CmpOperator::NotEq { !is_equal } else { is_equal })
            }
            CmpOperator::Is => Ok(lhs.is(rhs)),
            CmpOperator::IsNot => Ok(!lhs.is(rhs)),
            // `in` tests membership of the *left* operand in the right one.
            CmpOperator::In => rhs.py_contains(lhs, self),
            CmpOperator::NotIn => Ok(!rhs.py_contains(lhs, self)?),
            CmpOperator::Lt | CmpOperator::LtE | CmpOperator::Gt | CmpOperator::GtE => self.cmp_ordering(op, lhs, rhs),
        }
    }

    /// Executes direct `==`, preserving an arbitrary value returned by `__eq__`.
    pub(super) fn compare_eq(&mut self) -> Result<(), RunError> {
        if self.compare_numeric(|ordering| ordering == Some(Ordering::Equal)) {
            return Ok(());
        }

        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);

        match lhs.py_rich_eq_or_defer(rhs, this)? {
            Some(result) => {
                this.push(result);
                Ok(())
            }
            None => this.compare_eq_frame(lhs, rhs, false, false),
        }
    }

    /// Executes direct `!=`; user `__ne__` dispatch is not yet supported.
    pub(super) fn compare_ne(&mut self) -> Result<(), RunError> {
        if self.compare_numeric(|ordering| ordering != Some(Ordering::Equal)) {
            return Ok(());
        }

        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);

        match this.eq_bool_or_defer(lhs, rhs)? {
            Some(equal) => {
                this.push(Value::Bool(!equal));
                Ok(())
            }
            None => this.compare_eq_frame(lhs, rhs, true, false),
        }
    }

    /// `lhs == rhs` as a bool, or `None` when a class `__eq__` must run in [`Self::compare_eq_frame`].
    pub(super) fn eq_bool_or_defer(&mut self, lhs: &Value, rhs: &Value) -> RunResult<Option<bool>> {
        let this = self;
        let Some(result) = lhs.py_rich_eq_or_defer(rhs, this)? else {
            return Ok(None);
        };
        defer_drop!(result, this);
        result.py_bool(this).map(Some)
    }

    /// Runs `==`, or `!=` when `negate`, in a frozen frame so a class `__eq__` can suspend.
    /// A fused `assert` discards the frame's result and raises from it instead when the comparison is false.
    #[cold]
    #[inline(never)]
    pub(super) fn compare_eq_frame(
        &mut self,
        lhs: &Value,
        rhs: &Value,
        negate: bool,
        is_assert: bool,
    ) -> RunResult<()> {
        let reflected_first = subclass_overrides(lhs, rhs, None, self);
        let first = if reflected_first { rhs } else { lhs };
        let first_eq =
            plain_function_dunder(first, "__eq__", self).unwrap_or_else(|| Value::from(FrozenFunctions::EqSide));
        let assert_failed = if is_assert {
            Value::from(FrozenFunctions::AssertEqFailed)
        } else {
            Value::None
        };
        let CallResult::FramePushed = self.call_frozen_exact(
            FrozenFunction::Eq,
            [
                lhs.clone_with_heap(self.heap),
                rhs.clone_with_heap(self.heap),
                Value::Bool(reflected_first),
                first_eq,
                Value::Bool(negate),
                Value::from(FrozenFunctions::EqSide),
                Value::NotImplemented,
                assert_failed,
            ],
        )?
        else {
            unreachable!("frozen equality installs a frame")
        };
        if is_assert {
            self.current_frame_mut().result = FrameResult::Discard;
        }
        Ok(())
    }

    /// Evaluates an ordering comparison, preserving CPython's behavior for
    /// unordered values such as `NaN` and incomparable operand types.
    #[inline]
    fn cmp_ordering(&mut self, op: CmpOperator, lhs: &Value, rhs: &Value) -> RunResult<bool> {
        if let (Value::Int(a), Value::Int(b)) = (lhs, rhs) {
            return Ok(match op {
                CmpOperator::Lt => a < b,
                CmpOperator::LtE => a <= b,
                CmpOperator::Gt => a > b,
                CmpOperator::GtE => a >= b,
                _ => unreachable!("cmp_ordering reached with a non-ordering operator"),
            });
        }

        // A type whose ordering no `CmpOrder` describes (a `Counter` compares as
        // a multiset) answers the operator itself. Hooked in here rather than at
        // the opcode so the fused-assert path, which calls `cmp_values` directly,
        // gets the same semantics.
        if let Some(result) = lhs.py_cmp_op(rhs, op, self)? {
            return Ok(result);
        }

        // The right operand may handle a comparison the left declines:
        // dict_keys <= set is answered by set >= dict_keys.
        let reflected_op = match op {
            CmpOperator::Lt => CmpOperator::Gt,
            CmpOperator::LtE => CmpOperator::GtE,
            CmpOperator::Gt => CmpOperator::Lt,
            CmpOperator::GtE => CmpOperator::LtE,
            _ => unreachable!("cmp_ordering reached with a non-ordering operator"),
        };
        if let Some(result) = rhs.py_cmp_op(lhs, reflected_op, self)? {
            return Ok(result);
        }

        lhs.py_cmp(rhs, self)?
            .test_order(op)
            .ok_or_else(|| ExcType::type_error_ordering(op.as_str(), &lhs.py_type_name(self), &rhs.py_type_name(self)))
    }

    /// Compares immediate int/float pairs without owning heap references.
    /// The callback receives `None` for NaN operands.
    #[inline]
    fn compare_numeric(&mut self, compare: impl FnOnce(Option<Ordering>) -> bool) -> bool {
        let len = self.stack.len();
        let ordering = match (&self.stack[len - 2], &self.stack[len - 1]) {
            (Value::Int(lhs), Value::Int(rhs)) => Some(lhs.cmp(rhs)),
            (Value::Float(lhs), Value::Float(rhs)) => lhs.partial_cmp(rhs),
            // Casting integers to floats would lose precision above 2**53.
            (Value::Int(lhs), Value::Float(rhs)) => i64_cmp_f64(*lhs, *rhs),
            (Value::Float(lhs), Value::Int(rhs)) => i64_cmp_f64(*rhs, *lhs).map(Ordering::reverse),
            _ => return false,
        };
        let result = compare(ordering);

        self.stack[len - 2] = Value::Bool(result);
        self.stack.truncate(len - 1);
        true
    }

    /// Pops both operands and pushes a boolean comparison result.
    /// The const operator lets dispatch specialize the implementation per opcode.
    fn compare_op<const OP: u8>(&mut self) -> Result<(), RunError> {
        // Rejects a bad `OP` at compile time, which makes the `else` dead.
        const { assert!(CmpOperator::from_repr(OP).is_some(), "invalid CmpOperator operand") };
        let op = CmpOperator::from_repr(OP).expect("invalid CmpOperator operand");
        let handled = match op {
            CmpOperator::Lt => self.compare_numeric(|ordering| ordering.is_some_and(Ordering::is_lt)),
            CmpOperator::LtE => self.compare_numeric(|ordering| ordering.is_some_and(Ordering::is_le)),
            CmpOperator::Gt => self.compare_numeric(|ordering| ordering.is_some_and(Ordering::is_gt)),
            CmpOperator::GtE => self.compare_numeric(|ordering| ordering.is_some_and(Ordering::is_ge)),
            _ => false,
        };
        if handled {
            return Ok(());
        }

        let this = self;

        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);

        let result = this.cmp_values(op, lhs, rhs)?;
        this.push(Value::Bool(result));
        Ok(())
    }
}

/// Defines a specialized entry point for each boolean comparison opcode.
macro_rules! compare_opcodes {
    ($($name:ident => $op:ident,)*) => {
        impl VM<'_> {
            $(
                pub(super) fn $name(&mut self) -> Result<(), RunError> {
                    self.compare_op::<{ CmpOperator::$op.as_operand() }>()
                }
            )*
        }
    };
}

compare_opcodes! {
    compare_lt => Lt,
    compare_le => LtE,
    compare_gt => Gt,
    compare_ge => GtE,
    compare_is => Is,
    compare_is_not => IsNot,
    compare_in => In,
    compare_not_in => NotIn,
}
