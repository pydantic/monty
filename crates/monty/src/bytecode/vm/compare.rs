//! Comparison operation helpers for the VM.

use std::cmp::Ordering;

use super::{CallResult, VM};
use crate::{
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    expressions::CmpOperator,
    heap::HeapReadOutput,
    truthiness::call_not,
    types::{CmpOrder, PyTrait, long_int::i64_cmp_f64},
    value::Value,
};

impl VM<'_> {
    /// Evaluates a comparison as a boolean without consuming its operands.
    ///
    /// Used by native comparison consumers that cannot suspend during truth testing.
    #[inline]
    pub(crate) fn cmp_values(&mut self, op: CmpOperator, lhs: &Value, rhs: &Value) -> RunResult<bool> {
        match op {
            CmpOperator::Eq | CmpOperator::NotEq => {
                let result = lhs.py_rich_eq(rhs, self)?;
                let is_equal = result.py_bool_sync(self);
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

        let result = lhs.py_rich_eq(rhs, this)?;
        this.push(result);
        Ok(())
    }

    /// Executes direct `!=`; user `__ne__` dispatch is not yet supported.
    pub(super) fn compare_ne(&mut self) -> RunResult<CallResult> {
        if self.compare_numeric(|ordering| ordering != Some(Ordering::Equal)) {
            return Ok(CallResult::Value(self.pop()));
        }

        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);

        let result = lhs.py_rich_eq(rhs, this)?;
        call_not(result, this)
    }

    /// Direct membership preserves a user containment result until its truth test completes.
    pub(super) fn compare_membership(&mut self, invert: bool) -> RunResult<CallResult> {
        let this = self;
        let container = this.pop();
        defer_drop!(container, this);
        let item = this.pop();
        defer_drop!(item, this);
        let raw = if let Some(HeapReadOutput::Instance(instance)) = container.read_heap(this) {
            instance.contains_result(item, this)?
        } else {
            None
        };
        let result = match raw {
            Some(result) => result,
            None => Value::Bool(container.py_contains(item, this)?),
        };
        if invert {
            call_not(result, this)
        } else {
            defer_drop!(result, this);
            result.py_bool(this)
        }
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

        // Partial orders such as Counter containment answer the operator itself.
        // Native callers and bytecode comparisons share this dispatch.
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

        match lhs.py_cmp(rhs, self)? {
            CmpOrder::Ordered(ordering) => Ok(match op {
                CmpOperator::Lt => ordering.is_lt(),
                CmpOperator::LtE => ordering.is_le(),
                CmpOperator::Gt => ordering.is_gt(),
                CmpOperator::GtE => ordering.is_ge(),
                // `cmp_values` calls this only for ordering operators.
                _ => unreachable!("cmp_ordering reached with a non-ordering operator"),
            }),
            CmpOrder::Unordered => Ok(false),
            CmpOrder::Incomparable => {
                let left_type = lhs.py_type_name(self);
                let right_type = rhs.py_type_name(self);
                Err(ExcType::type_error_ordering(op.as_str(), &left_type, &right_type))
            }
        }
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
}
