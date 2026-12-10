//! Comparison operation helpers for the VM.

use std::cmp::Ordering;

use super::VM;
use crate::{
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    expressions::CmpOperator,
    types::{
        PyTrait,
        instance::{instance_user_order, subclass_overrides},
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
            CmpOperator::Lt | CmpOperator::LtE | CmpOperator::Gt | CmpOperator::GtE => {
                let this = self;
                let result = this.cmp_ordering(op, lhs, rhs)?;
                defer_drop!(result, this);
                result.py_bool(this)
            }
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

        let result = lhs.py_rich_eq(rhs, this)?;
        this.push(result);
        Ok(())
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

        let result = lhs.py_rich_eq(rhs, this)?;
        defer_drop!(result, this);
        let is_not_equal = !result.py_bool(this)?;
        this.push(Value::Bool(is_not_equal));
        Ok(())
    }

    /// Evaluates an ordering comparison, preserving CPython's behavior for
    /// unordered values such as `NaN` and incomparable operand types.
    #[inline]
    fn cmp_ordering(&mut self, op: CmpOperator, lhs: &Value, rhs: &Value) -> RunResult<Value> {
        if let (Value::Int(a), Value::Int(b)) = (lhs, rhs) {
            return Ok(Value::Bool(match op {
                CmpOperator::Lt => a < b,
                CmpOperator::LtE => a <= b,
                CmpOperator::Gt => a > b,
                CmpOperator::GtE => a >= b,
                _ => unreachable!("cmp_ordering reached with a non-ordering operator"),
            }));
        }

        // A strict subclass has priority on the right, even with an inherited slot.
        let reflected_op = match op {
            CmpOperator::Lt => CmpOperator::Gt,
            CmpOperator::LtE => CmpOperator::GtE,
            CmpOperator::Gt => CmpOperator::Lt,
            CmpOperator::GtE => CmpOperator::LtE,
            _ => unreachable!("cmp_ordering reached with a non-ordering operator"),
        };
        let right_first = subclass_overrides(lhs, rhs, None, self);
        let result = if right_first {
            ordering_slot(rhs, lhs, reflected_op, self)?
        } else {
            None
        };
        if let Some(result) = result {
            return Ok(result);
        }
        if let Some(result) = ordering_slot(lhs, rhs, op, self)? {
            return Ok(result);
        }
        if !right_first && let Some(result) = ordering_slot(rhs, lhs, reflected_op, self)? {
            return Ok(result);
        }

        lhs.py_cmp(rhs, self)?
            .test_order(op)
            .map(Value::Bool)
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

    /// Pops both operands and pushes their comparison result.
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

        let result = match op {
            CmpOperator::Lt | CmpOperator::LtE | CmpOperator::Gt | CmpOperator::GtE => {
                this.cmp_ordering(op, lhs, rhs)?
            }
            _ => Value::Bool(this.cmp_values(op, lhs, rhs)?),
        };
        this.push(result);
        Ok(())
    }
}

/// Tries a user or native slot before falling back to the ordinary ordering.
fn ordering_slot(lhs: &Value, rhs: &Value, op: CmpOperator, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    if let Some(result) = instance_user_order(lhs, rhs, op, vm)? {
        Ok(Some(result))
    } else {
        lhs.py_cmp_op(rhs, op, vm).map(|result| result.map(Value::Bool))
    }
}

/// Defines a specialized entry point for each comparison opcode.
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
