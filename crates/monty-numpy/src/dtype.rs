use serde::{Deserialize, Serialize};

use crate::error::{NdError, NdResult};

/// The element type of an array.
///
/// Closed on purpose: adding a dtype is a compile error at every dispatch site until
/// it is handled. Ordered by promotion: the wider of two dtypes is their common type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DType {
    Bool,
    Int64,
    Float64,
}

impl DType {
    /// NumPy's canonical name, as `str(dtype)` prints it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int64 => "int64",
            Self::Float64 => "float64",
        }
    }

    /// NumPy's one-character kind code.
    #[must_use]
    pub fn kind(self) -> char {
        match self {
            Self::Bool => 'b',
            Self::Int64 => 'i',
            Self::Float64 => 'f',
        }
    }

    /// The size of one element in bytes.
    #[must_use]
    pub fn itemsize(self) -> usize {
        match self {
            Self::Bool => 1,
            Self::Int64 | Self::Float64 => 8,
        }
    }

    /// Resolves a dtype name or type code such as `'float64'`, `'f8'` or `'int'`.
    pub fn parse(name: &str) -> NdResult<Self> {
        match name {
            "bool" | "bool_" | "?" | "b1" => Ok(Self::Bool),
            "int" | "int_" | "int64" | "i8" | "long" | "longlong" | "intp" | "<i8" | "=i8" | "l" | "q" | "p" => {
                Ok(Self::Int64)
            }
            "float" | "float64" | "f8" | "double" | "<f8" | "=f8" | "d" => Ok(Self::Float64),
            "int8" | "int16" | "int32" | "uint8" | "uint16" | "uint32" | "uint64" | "uint" | "float16" | "float32"
            | "longdouble" | "complex" | "complex64" | "complex128" | "str" | "object" | "bytes" | "i1" | "i2"
            | "i4" | "u1" | "u2" | "u4" | "u8" | "f2" | "f4" | "c8" | "c16" | "O" | "U" | "S" | "b" | "h" | "i"
            | "B" | "H" | "I" | "L" | "Q" | "P" | "e" | "f" | "g" | "F" | "D" | "G" | "M" | "m" | "V" | "half"
            | "single" | "short" | "intc" | "byte" | "ubyte" | "ushort" | "uintc" | "uintp" | "ulong" | "ulonglong"
            | "csingle" | "cdouble" | "clongdouble" | "datetime64" | "timedelta64" | "str_" | "bytes_" | "object_"
            | "void" => Err(NdError::unsupported(format!("dtype '{name}' is not supported"))),
            _ => Err(NdError::type_(format!("data type '{name}' not understood"))),
        }
    }

    /// The common dtype of two operands.
    #[must_use]
    pub fn promote(self, other: Self) -> Self {
        self.max(other)
    }
}

/// One element, or a Python scalar taking part in an array operation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scalar {
    Bool(bool),
    Int(i64),
    Float(f64),
}

impl Scalar {
    /// The dtype holding this value.
    #[must_use]
    pub fn dtype(self) -> DType {
        match self {
            Self::Bool(_) => DType::Bool,
            Self::Int(_) => DType::Int64,
            Self::Float(_) => DType::Float64,
        }
    }

    /// The value as a float.
    #[must_use]
    pub fn as_f64(self) -> f64 {
        match self {
            Self::Bool(value) => f64::from(u8::from(value)),
            Self::Int(value) => value as f64,
            Self::Float(value) => value,
        }
    }

    /// The value as an integer; floats truncate towards zero as NumPy's casts do.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the saturating float cast is the intended conversion"
    )]
    pub fn as_i64(self) -> i64 {
        match self {
            Self::Bool(value) => i64::from(value),
            Self::Int(value) => value,
            Self::Float(value) => value as i64,
        }
    }

    /// The value's truth.
    #[must_use]
    pub fn as_bool(self) -> bool {
        match self {
            Self::Bool(value) => value,
            Self::Int(value) => value != 0,
            Self::Float(value) => value != 0.0,
        }
    }

    /// The value converted to `dtype`.
    #[must_use]
    pub fn cast(self, dtype: DType) -> Self {
        match dtype {
            DType::Bool => Self::Bool(self.as_bool()),
            DType::Int64 => Self::Int(self.as_i64()),
            DType::Float64 => Self::Float(self.as_f64()),
        }
    }
}
