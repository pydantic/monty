use std::borrow::Cow;

use arrow_buffer::ToByteSlice;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::dtype::{DType, Scalar};

/// Owned element storage: one vector per dtype.
///
/// The elements always start at index 0; offsets and strides live in the
/// [`Layout`](crate::Layout).
#[derive(Debug)]
pub enum Storage {
    /// One byte per element, always 0 or 1, as NumPy stores `bool`.
    Bool(Vec<u8>),
    Int64(Vec<i64>),
    Float64(Vec<f64>),
}

impl Storage {
    /// The dtype of the elements.
    #[must_use]
    pub fn dtype(&self) -> DType {
        match self {
            Self::Bool(_) => DType::Bool,
            Self::Int64(_) => DType::Int64,
            Self::Float64(_) => DType::Float64,
        }
    }

    /// The number of elements stored.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Bool(data) => data.len(),
            Self::Int64(data) => data.len(),
            Self::Float64(data) => data.len(),
        }
    }

    /// Whether no elements are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The element at buffer position `index`.
    ///
    /// # Panics
    /// Panics if `index` is out of range; layouts only produce valid positions.
    #[must_use]
    pub fn get(&self, index: usize) -> Scalar {
        match self {
            Self::Bool(data) => Scalar::Bool(data[index] != 0),
            Self::Int64(data) => Scalar::Int(data[index]),
            Self::Float64(data) => Scalar::Float(data[index]),
        }
    }

    /// Stores `value`, converted to the dtype, at buffer position `index`.
    ///
    /// # Panics
    /// Panics if `index` is out of range; layouts only produce valid positions.
    pub fn set(&mut self, index: usize, value: Scalar) {
        match self {
            Self::Bool(data) => data[index] = u8::from(value.as_bool()),
            Self::Int64(data) => data[index] = value.as_i64(),
            Self::Float64(data) => data[index] = value.as_f64(),
        }
    }

    /// The elements as little-endian bytes.
    fn le_bytes(&self) -> Cow<'_, [u8]> {
        match self {
            Self::Bool(data) => Cow::Borrowed(data),
            Self::Int64(data) if cfg!(target_endian = "little") => Cow::Borrowed(data.to_byte_slice()),
            Self::Float64(data) if cfg!(target_endian = "little") => Cow::Borrowed(data.to_byte_slice()),
            Self::Int64(data) => Cow::Owned(data.iter().flat_map(|value| value.to_le_bytes()).collect()),
            Self::Float64(data) => Cow::Owned(data.iter().flat_map(|value| value.to_le_bytes()).collect()),
        }
    }

    /// Rebuilds storage from [`Self::le_bytes`]; `None` if the length is not a whole number of elements.
    fn from_le_bytes(dtype: DType, bytes: Vec<u8>) -> Option<Self> {
        match dtype {
            DType::Bool => Some(Self::Bool(bytes)),
            DType::Int64 => {
                let (chunks, rest) = bytes.as_chunks::<8>();
                rest.is_empty().then(|| {
                    Self::from(
                        chunks
                            .iter()
                            .map(|chunk| i64::from_le_bytes(*chunk))
                            .collect::<Vec<_>>(),
                    )
                })
            }
            DType::Float64 => {
                let (chunks, rest) = bytes.as_chunks::<8>();
                rest.is_empty().then(|| {
                    Self::from(
                        chunks
                            .iter()
                            .map(|chunk| f64::from_le_bytes(*chunk))
                            .collect::<Vec<_>>(),
                    )
                })
            }
        }
    }
}

impl Default for Storage {
    /// Empty storage, left in place while an array's elements are being written.
    fn default() -> Self {
        Self::Bool(Vec::new())
    }
}

impl From<Vec<i64>> for Storage {
    fn from(values: Vec<i64>) -> Self {
        Self::Int64(values)
    }
}

impl From<Vec<f64>> for Storage {
    fn from(values: Vec<f64>) -> Self {
        Self::Float64(values)
    }
}

/// The dumped form: a dtype tag and the elements as one little-endian byte string.
#[derive(Serialize)]
struct StorageRef<'a> {
    #[serde(rename = "D")]
    dtype: DType,
    #[serde(rename = "B", with = "serde_bytes")]
    bytes: &'a [u8],
}

#[derive(Deserialize)]
struct StorageOwned {
    #[serde(rename = "D")]
    dtype: DType,
    #[serde(rename = "B", with = "serde_bytes")]
    bytes: Vec<u8>,
}

impl Serialize for Storage {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        StorageRef {
            dtype: self.dtype(),
            bytes: &self.le_bytes(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Storage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let StorageOwned { dtype, bytes } = StorageOwned::deserialize(deserializer)?;
        Self::from_le_bytes(dtype, bytes)
            .ok_or_else(|| D::Error::custom("array data is not a whole number of elements"))
    }
}
