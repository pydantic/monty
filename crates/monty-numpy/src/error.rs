use std::{borrow::Cow, mem};

/// The result of an engine operation.
pub type NdResult<T> = Result<T, NdError>;

/// Why an engine operation failed; the caller maps each variant to a Python exception.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NdError {
    /// The [`Budget`] refused an allocation of this many bytes.
    Memory { bytes: usize },
    /// `ValueError`.
    Value(Cow<'static, str>),
    /// `TypeError`.
    Type(Cow<'static, str>),
    /// `IndexError`.
    Index(Cow<'static, str>),
    /// `OverflowError`.
    Overflow(Cow<'static, str>),
    /// `ZeroDivisionError`.
    ZeroDivision(Cow<'static, str>),
    /// The writer given to `format_array` failed; the caller knows why.
    Format,
    /// A NumPy feature this engine does not implement yet (`NotImplementedError`).
    Unsupported(Cow<'static, str>),
}

impl NdError {
    pub(crate) fn value(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Value(message.into())
    }

    pub(crate) fn type_(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Type(message.into())
    }

    pub(crate) fn index(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Index(message.into())
    }

    pub(crate) fn unsupported(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Unsupported(message.into())
    }
}

/// The caller's allocation limit, asked before every element buffer is allocated.
///
/// The hook receives a size in bytes and returns whether it may be allocated.
/// A long kernel asks for zero bytes now and then, which lets the caller stop it.
#[derive(Clone, Copy)]
pub struct Budget<'a>(&'a dyn Fn(usize) -> bool);

impl<'a> Budget<'a> {
    /// A budget backed by `allow`.
    #[must_use]
    pub fn new(allow: &'a dyn Fn(usize) -> bool) -> Self {
        Self(allow)
    }

    /// A budget that allows everything, for tests and callers without limits.
    #[must_use]
    pub fn unlimited() -> Self {
        Self(&|_| true)
    }

    /// Checks that `len` elements of type `T` may be allocated.
    pub(crate) fn reserve<T>(self, len: usize) -> NdResult<()> {
        self.reserve_bytes(len, mem::size_of::<T>())
    }

    /// Asks the caller whether a long kernel may go on, as a request for no bytes.
    pub(crate) fn checkpoint(self) -> NdResult<()> {
        self.reserve_bytes(0, 1)
    }

    /// Checks that `len` elements of `item_size` bytes may be allocated.
    pub(crate) fn reserve_bytes(self, len: usize, item_size: usize) -> NdResult<()> {
        let bytes = len.checked_mul(item_size).ok_or_else(too_big)?;
        if (self.0)(bytes) {
            Ok(())
        } else {
            Err(NdError::Memory { bytes })
        }
    }
}

/// NumPy's error for a shape whose byte size overflows.
pub(crate) fn too_big() -> NdError {
    NdError::value("array is too big; `arr.size * arr.dtype.itemsize` is larger than the maximum possible size.")
}
