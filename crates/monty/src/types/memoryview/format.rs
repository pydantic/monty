//! Scalar codecs use a deterministic little-endian LP64 layout.
//! Pointer-format values are integers and never become host pointers.

use std::fmt;

use num_traits::ToPrimitive;

use super::MemoryView;
use crate::{
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropWithContext, HeapData, HeapObjectRead},
    types::{Bytes, Complex, LongInt, PyTrait, Type, instance::instance_call_dunder_sync},
    value::{VALUE_SIZE, Value},
};

/// Keep the one-character dump format. Internally F and D identify the complex
/// pairs, but only the buffer protocol spellings Zf and Zd are valid Python input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(super) struct BufferFormat(char);

impl fmt::Display for BufferFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            'F' => f.write_str("Zf"),
            'D' => f.write_str("Zd"),
            code => code.fmt(f),
        }
    }
}

impl BufferFormat {
    pub(super) const BYTE: Self = Self('B');

    pub(super) fn parse(format: &str) -> RunResult<Self> {
        match format.strip_prefix('@').unwrap_or(format).as_bytes() {
            b"Zf" => Ok(Self('F')),
            b"Zd" => Ok(Self('D')),
            [code] if b"Bbc?hHiIlLqQnNefdP".contains(code) => Ok(Self(char::from(*code))),
            _ => Err(ExcType::value_error(
                "memoryview: destination format must be a native format prefixed with an optional '@'",
            )),
        }
    }

    pub(super) fn is_byte(self) -> bool {
        matches!(self.0, 'B' | 'b' | 'c')
    }

    pub(super) fn itemsize(self) -> usize {
        match self.0 {
            'B' | 'b' | 'c' | '?' => 1,
            'h' | 'H' | 'e' => 2,
            'i' | 'I' | 'f' => 4,
            'l' | 'L' | 'q' | 'Q' | 'n' | 'N' | 'd' | 'P' | 'F' => 8,
            'D' => 16,
            _ => unreachable!("validated buffer format"),
        }
    }

    /// Collection preflight includes heap storage for one-byte bytes, complex numbers and large unsigned integers.
    pub(super) fn allocation_cost_hint(self) -> usize {
        VALUE_SIZE
            + if matches!(self.0, 'c' | 'L' | 'Q' | 'N' | 'P' | 'F' | 'D') {
                128
            } else {
                0
            }
    }

    pub(super) fn unpack(self, bytes: &[u8], vm: &VM<'_>) -> RunResult<Value> {
        if bytes.len() != self.itemsize() {
            return Err(ExcType::value_error("memoryview: invalid item size"));
        }
        Ok(match self.0 {
            'B' => Value::Int(i64::from(bytes[0])),
            'b' => Value::Int(i64::from(bytes[0].cast_signed())),
            'c' => Bytes::allocate(vec![bytes[0]], vm.heap),
            '?' => Value::Bool(bytes[0] != 0),
            'h' => Value::Int(i64::from(i16::from_le_bytes(array(bytes)?))),
            'H' => Value::Int(i64::from(u16::from_le_bytes(array(bytes)?))),
            'i' => Value::Int(i64::from(i32::from_le_bytes(array(bytes)?))),
            'I' => Value::Int(i64::from(u32::from_le_bytes(array(bytes)?))),
            'l' | 'q' | 'n' => Value::Int(i64::from_le_bytes(array(bytes)?)),
            'L' | 'Q' | 'N' | 'P' => LongInt::value_from_u128(u128::from(u64::from_le_bytes(array(bytes)?)), vm.heap),
            'e' => Value::Float(decode_half(u16::from_le_bytes(array(bytes)?))),
            'f' => Value::Float(f64::from(f32::from_le_bytes(array(bytes)?))),
            'd' => Value::Float(f64::from_le_bytes(array(bytes)?)),
            'F' => Complex::new(
                f64::from(f32::from_le_bytes(array(&bytes[..4])?)),
                f64::from(f32::from_le_bytes(array(&bytes[4..])?)),
            )
            .into_value(vm.heap),
            'D' => Complex::new(
                f64::from_le_bytes(array(&bytes[..8])?),
                f64::from_le_bytes(array(&bytes[8..])?),
            )
            .into_value(vm.heap),
            _ => unreachable!("validated buffer format"),
        })
    }

    pub(super) fn pack<'h>(
        self,
        value: &Value,
        view: &HeapObjectRead<'h, MemoryView>,
        vm: &mut VM<'h>,
    ) -> RunResult<Vec<u8>> {
        match self.0 {
            'c' => {
                let bytes = match value {
                    Value::InternBytes(id) => Some(vm.interns.get_bytes(*id)),
                    Value::Ref(id) => match vm.heap.get(*id) {
                        HeapData::Bytes(bytes) => Some(bytes.as_slice()),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(bytes) = bytes else {
                    return Err(self.invalid_type());
                };
                let [byte] = bytes else {
                    return Err(self.invalid_value());
                };
                Ok(vec![*byte])
            }
            '?' => Ok(vec![u8::from(value.py_bool_sync(vm)?)]),
            'd'..='f' => {
                let value = value
                    .py_float(vm)
                    .map_err(|error| self.conversion_error(error, vm))?
                    .ok_or_else(|| self.invalid_type())?;
                // Float conversion may release the view; that error precedes half-format overflow.
                view.get(vm.heap).check_live()?;
                match self.0 {
                    'e' => encode_half(value)
                        .map(|bits| bits.to_le_bytes().to_vec())
                        .ok_or_else(|| self.invalid_value()),
                    'f' => Ok(encode_float(value).to_vec()),
                    'd' => Ok(value.to_le_bytes().to_vec()),
                    _ => unreachable!("float format"),
                }
            }
            'F' | 'D' => {
                let z = complex_value(value, vm)
                    .map_err(|error| self.conversion_error(error, vm))?
                    .ok_or_else(|| self.invalid_type())?;
                let mut bytes = Vec::with_capacity(self.itemsize());
                for part in [z.real, z.imag] {
                    if self.0 == 'F' {
                        bytes.extend_from_slice(&encode_float(part));
                    } else {
                        bytes.extend_from_slice(&part.to_le_bytes());
                    }
                }
                Ok(bytes)
            }
            _ => self.pack_integer(value, vm),
        }
    }

    fn pack_integer(self, value: &Value, vm: &mut VM<'_>) -> RunResult<Vec<u8>> {
        let index = if self.0 == 'P' {
            // CPython's pointer converter accepts actual ints rather than the index protocol.
            if !matches!(value, Value::Int(_) | Value::Bool(_)) && value.as_long_int(vm).is_none() {
                return Err(self.invalid_type());
            }
            value.clone_with_heap(vm.heap)
        } else {
            value
                .py_index_impl_sync(vm)
                .map_err(|error| self.conversion_error(error, vm))?
                .ok_or_else(|| self.invalid_type())?
        };
        defer_drop!(index, vm);
        let n = match index {
            Value::Int(n) => Some(i128::from(*n)),
            Value::Bool(n) => Some(i128::from(u8::from(*n))),
            _ => index.as_long_int(vm).and_then(ToPrimitive::to_i128),
        }
        .ok_or_else(|| self.invalid_value())?;
        let signed = matches!(self.0, 'b' | 'h' | 'i' | 'l' | 'q' | 'n');
        let bits = self.itemsize() * 8;
        let min = if self.0 == 'P' {
            i128::from(i64::MIN)
        } else if signed {
            -(1i128 << (bits - 1))
        } else {
            0
        };
        let max = if signed {
            (1i128 << (bits - 1)) - 1
        } else {
            (1i128 << bits) - 1
        };
        if n < min || n > max {
            return Err(self.invalid_value());
        }
        let encoded = if n < 0 {
            i64::try_from(n).expect("checked signed range").cast_unsigned()
        } else {
            u64::try_from(n).expect("checked unsigned range")
        };
        Ok(encoded.to_le_bytes()[..self.itemsize()].to_vec())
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

/// Complex buffer writes use the numeric protocol and never parse strings.
fn complex_value(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<Complex>> {
    if let Some(number) = value.get_as::<Complex>(vm.heap) {
        return Ok(Some(*number));
    }
    if let Value::Ref(id) = value
        && matches!(vm.heap.get(*id), HeapData::Instance(_))
        && let Some(result) = instance_call_dunder_sync(*id, "__complex__", None, vm)?
    {
        defer_drop!(result, vm);
        return Ok(result.get_as::<Complex>(vm.heap).copied());
    }
    Ok(value.py_float(vm)?.map(|real| Complex::new(real, 0.0)))
}

fn array<const N: usize>(bytes: &[u8]) -> RunResult<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| ExcType::value_error("memoryview: invalid item size"))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "IEEE binary32 packing intentionally rounds binary64 and permits infinity"
)]
fn encode_float(value: f64) -> [u8; 4] {
    (value as f32).to_le_bytes()
}

fn decode_half(bits: u16) -> f64 {
    let exponent = (bits >> 10) & 31;
    let fraction = bits & 1023;
    let magnitude = if exponent == 0 {
        // Every binary16 subnormal is an exact multiple of 2^-24.
        f64::from(fraction) / f64::from(1 << 24)
    } else {
        // Rebias normal exponents and preserve infinity and NaN payloads, including the signaling bit.
        let biased = if exponent == 31 { 0x7ff } else { exponent + (1023 - 15) };
        f64::from_bits((u64::from(biased) << 52) | (u64::from(fraction) << 42))
    };
    if bits & 0x8000 != 0 { -magnitude } else { magnitude }
}

fn encode_half(value: f64) -> Option<u16> {
    let bits = value.to_bits();
    let sign = u16::try_from((bits >> 48) & 0x8000).expect("sign bit");
    let exponent = i32::from(u16::try_from((bits >> 52) & 0x7ff).expect("exponent bits")) - 1023;
    let fraction = bits & ((1u64 << 52) - 1);
    if exponent == 1024 {
        let payload = u16::try_from(fraction >> 42).expect("half NaN payload");
        // Truncating a nonzero payload to zero must not turn a NaN into infinity.
        let payload = if fraction != 0 && payload == 0 { 0x200 } else { payload };
        return Some(sign | 0x7c00 | payload);
    }
    if exponent < -25 {
        return Some(sign);
    }
    let significand = fraction | (1u64 << 52);
    if exponent < -14 {
        let rounded = round_shift(significand, u32::try_from(28 - exponent).expect("subnormal shift"));
        return Some(sign | u16::try_from(rounded).expect("half subnormal"));
    }
    if exponent > 15 {
        return None;
    }
    let mut exponent = exponent;
    let mut rounded = round_shift(significand, 42);
    if rounded == 2048 {
        exponent += 1;
        rounded = 1024;
    }
    if exponent > 15 {
        return None;
    }
    let exponent = u16::try_from(exponent + 15).expect("half exponent");
    let fraction = u16::try_from(rounded - 1024).expect("half fraction");
    Some(sign | (exponent << 10) | fraction)
}

/// Round ties to even directly from binary64, avoiding double rounding through binary32.
fn round_shift(value: u64, shift: u32) -> u64 {
    let high = value >> shift;
    let low = value & ((1u64 << shift) - 1);
    let halfway = 1u64 << (shift - 1);
    high + u64::from(low > halfway || (low == halfway && high & 1 != 0))
}

#[cfg(test)]
mod tests {
    use super::{BufferFormat, decode_half, encode_half};

    #[test]
    fn half_patterns_round_trip() {
        for bits in 0..=u16::MAX {
            assert_eq!(encode_half(decode_half(bits)), Some(bits));
        }
    }

    #[test]
    fn half_midpoints_round_to_even() {
        for lower in 0..0x7bffu16 {
            let upper = lower + 1;
            let midpoint = decode_half(lower).midpoint(decode_half(upper));
            let tied = if lower & 1 == 0 { lower } else { upper };
            for (value, expected) in [
                (midpoint.next_down(), lower),
                (midpoint, tied),
                (midpoint.next_up(), upper),
            ] {
                assert_eq!(encode_half(value), Some(expected));
                assert_eq!(encode_half(-value), Some(expected | 0x8000));
            }
        }
    }

    #[test]
    fn half_rounding_and_overflow() {
        assert_eq!(encode_half(65519.0), Some(0x7bff));
        assert_eq!(encode_half(65520.0), None);
        let smallest = 1.0 / f64::from(1 << 24);
        assert_eq!(decode_half(1), smallest);
        assert_eq!(encode_half(smallest / 2.0), Some(0));
        assert_eq!(encode_half(smallest), Some(1));
        assert_eq!(encode_half(-0.0), Some(0x8000));
        assert_eq!(encode_half(f64::INFINITY), Some(0x7c00));
        assert_eq!(encode_half(f64::from_bits(0x7ff0_0000_0000_0001)), Some(0x7e00));
        assert_eq!(encode_half(f64::from_bits(0xfff4_0000_0000_0000)), Some(0xfd00));
        assert_eq!(encode_half(1.0 + 1.0 / 2048.0), Some(0x3c00));
        assert_eq!(encode_half(1.0 + 3.0 / 2048.0), Some(0x3c02));
    }

    #[test]
    fn parse_native_formats() {
        for code in "Bbc?hHiIlLqQnNefdP".chars() {
            assert_eq!(
                BufferFormat::parse(&format!("@{code}")).unwrap().to_string(),
                code.to_string()
            );
        }
        for code in ["Zf", "Zd"] {
            assert_eq!(BufferFormat::parse(&format!("@{code}")).unwrap().to_string(), code);
        }
        for code in ["", "@", "@@B", "<i", "=i", "2i", "F", "D", "w", "x"] {
            assert!(BufferFormat::parse(code).is_err());
        }
    }
}
