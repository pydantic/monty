use std::borrow::Cow;

use arrow_buffer::ScalarBuffer;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::dtype::{DType, Scalar};

/// Owned element storage: one typed arrow buffer per dtype.
///
/// The buffer always starts at element 0; offsets and strides live in the
/// [`Layout`](crate::Layout). Cloning shares the buffer until either copy is written to.
#[derive(Debug, Clone)]
pub enum Storage {
    /// One byte per element, always 0 or 1, as NumPy stores `bool`.
    Bool(ScalarBuffer<u8>),
    Int64(ScalarBuffer<i64>),
    Float64(ScalarBuffer<f64>),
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

    /// The elements as little-endian bytes.
    fn le_bytes(&self) -> Cow<'_, [u8]> {
        match self {
            Self::Bool(data) => Cow::Borrowed(data),
            Self::Int64(data) if cfg!(target_endian = "little") => Cow::Borrowed(data.inner().as_slice()),
            Self::Float64(data) if cfg!(target_endian = "little") => Cow::Borrowed(data.inner().as_slice()),
            Self::Int64(data) => Cow::Owned(data.iter().flat_map(|value| value.to_le_bytes()).collect()),
            Self::Float64(data) => Cow::Owned(data.iter().flat_map(|value| value.to_le_bytes()).collect()),
        }
    }

    /// Rebuilds storage from [`Self::le_bytes`]; `None` if the length is not a whole number of elements.
    fn from_le_bytes(dtype: DType, bytes: Vec<u8>) -> Option<Self> {
        match dtype {
            DType::Bool => Some(Self::Bool(bytes.into())),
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
        Self::Bool(ScalarBuffer::default())
    }
}

impl From<Vec<i64>> for Storage {
    fn from(values: Vec<i64>) -> Self {
        Self::Int64(values.into())
    }
}

impl From<Vec<f64>> for Storage {
    fn from(values: Vec<f64>) -> Self {
        Self::Float64(values.into())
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
