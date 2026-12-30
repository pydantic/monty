//! Comparison operation helpers for the VM.

use super::{CallResult, VM};
use crate::{
    defer_drop,
    exception_private::{RunError, RunResult},
    expressions::CmpOperator,
    heap::HeapReadOutput,
    truthiness::call_not,
    types::PyTrait,
    value::Value,
};

impl VM<'_> {
    /// Evaluates a comparison as a boolean for consumers that cannot suspend.
    #[inline]
    pub(crate) fn cmp_values(&mut self, op: CmpOperator, lhs: &Value, rhs: &Value) -> RunResult<bool> {
        match op {
            CmpOperator::Eq => lhs.py_eq_operator(rhs, self),
            CmpOperator::NotEq => lhs.py_ne_operator(rhs, self),
            CmpOperator::Lt => lhs.py_lt_operator(rhs, self),
            CmpOperator::LtE => lhs.py_le_operator(rhs, self),
            CmpOperator::Gt => lhs.py_gt_operator(rhs, self),
            CmpOperator::GtE => lhs.py_ge_operator(rhs, self),
            CmpOperator::Is => Ok(lhs.is(rhs)),
            CmpOperator::IsNot => Ok(!lhs.is(rhs)),
            CmpOperator::In => rhs.py_contains(lhs, self),
            CmpOperator::NotIn => Ok(!rhs.py_contains(lhs, self)?),
        }
    }

    /// The truth test implied by the default `__ne__` can suspend independently of `__eq__`.
    pub(super) fn compare_ne(&mut self) -> RunResult<CallResult> {
        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);
        lhs.py_rich_ne_call(rhs, this)
    }

    /// Truth-tests `__contains__` after dispatch, so its result's truth hook can suspend.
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

    /// Pops two operands and preserves rich comparison results.
    /// The const operand specializes each opcode.
    fn compare_op<const OP: u8>(&mut self) -> Result<(), RunError> {
        const { assert!(CmpOperator::from_repr(OP).is_some(), "invalid CmpOperator operand") };
        let op = CmpOperator::from_repr(OP).expect("invalid CmpOperator operand");
        let this = self;
        let rhs = this.pop();
        defer_drop!(rhs, this);
        let lhs = this.pop();
        defer_drop!(lhs, this);

        let result = match op {
            CmpOperator::Eq => lhs.py_rich_eq(rhs, this)?,
            CmpOperator::Lt => lhs.py_rich_lt(rhs, this)?,
            CmpOperator::LtE => lhs.py_rich_le(rhs, this)?,
            CmpOperator::Gt => lhs.py_rich_gt(rhs, this)?,
            CmpOperator::GtE => lhs.py_rich_ge(rhs, this)?,
            _ => Value::Bool(this.cmp_values(op, lhs, rhs)?),
        };
        this.push(result);
        Ok(())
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
    compare_eq => Eq,
    compare_lt => Lt,
    compare_le => LtE,
    compare_gt => Gt,
    compare_ge => GtE,
    compare_is => Is,
    compare_is_not => IsNot,
}
