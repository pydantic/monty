//! Byte assignment follows the index protocol and translates conversion errors.

use std::fmt;

use num_traits::ToPrimitive;

use crate::{
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::DropWithContext,
    types::{PyTrait, Type},
    value::Value,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(super) struct BufferFormat(char);

impl fmt::Display for BufferFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl BufferFormat {
    pub(super) const BYTE: Self = Self('B');

    pub(super) fn pack(self, value: &Value, vm: &mut VM<'_>) -> RunResult<u8> {
        let index = value
            .py_index_impl_sync(vm)
            .map_err(|error| self.conversion_error(error, vm))?
            .ok_or_else(|| self.invalid_type())?;
        defer_drop!(index, vm);
        match index {
            Value::Int(n) => u8::try_from(*n).ok(),
            Value::Bool(n) => Some(u8::from(*n)),
            _ => index.as_long_int(vm).and_then(ToPrimitive::to_u8),
        }
        .ok_or_else(|| self.invalid_value())
    }

    fn invalid_type(self) -> RunError {
        ExcType::type_error(format!("memoryview: invalid type for format '{self}'"))
    }

    fn invalid_value(self) -> RunError {
        ExcType::value_error(format!("memoryview: invalid value for format '{self}'"))
    }

    fn conversion_error(self, error: RunError, vm: &mut VM<'_>) -> RunError {
        let RunError::Exc(raise) = &error else {
            return error;
        };
        let kind = Type::from(raise.exc.exc_type());
        let replacement = if kind.is_subclass_of(Type::TypeError) {
            self.invalid_type()
        } else if kind.is_subclass_of(Type::ValueError) || kind.is_subclass_of(Type::OverflowError) {
            self.invalid_value()
        } else {
            return error;
        };
        error.drop_with(vm);
        replacement
    }
}
