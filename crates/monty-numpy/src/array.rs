use std::{borrow::Cow, fmt, mem};

use serde::{Deserialize, Serialize};

use crate::{
    dtype::{DType, Scalar},
    error::{Budget, NdError, NdResult},
    layout::{Dims, Layout},
    storage::Storage,
};

/// An array: element storage plus the layout that addresses it.
#[derive(Debug, Serialize, Deserialize)]
pub struct Array {
    #[serde(rename = "S")]
    storage: Storage,
    #[serde(rename = "L")]
    layout: Layout,
}

impl Array {
    /// Pairs `storage` with a `layout` whose positions all lie inside it.
    #[must_use]
    pub fn new(storage: Storage, layout: Layout) -> Self {
        debug_assert!(layout.size() == 0 || layout.offset() < storage.len());
        Self { storage, layout }
    }

    /// A C-contiguous array of `shape` over `storage`, which holds exactly its elements.
    pub(crate) fn contiguous(storage: Storage, shape: Dims) -> Self {
        debug_assert_eq!(storage.len(), shape.iter().product::<usize>());
        Self::new(storage, Layout::contiguous(shape))
    }

    /// Borrows the array for a kernel.
    #[must_use]
    pub fn view(&self) -> ArrayView<'_> {
        ArrayView {
            storage: &self.storage,
            layout: &self.layout,
        }
    }

    /// The layout addressing the storage.
    #[must_use]
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The storage and the layout addressing it.
    #[must_use]
    pub fn into_parts(self) -> (Storage, Layout) {
        (self.storage, self.layout)
    }
}

/// A borrowed array: what every kernel takes.
#[derive(Debug, Clone, Copy)]
pub struct ArrayView<'a> {
    storage: &'a Storage,
    layout: &'a Layout,
}

impl<'a> ArrayView<'a> {
    /// Views `storage` through a `layout` whose positions all lie inside it.
    #[must_use]
    pub fn new(storage: &'a Storage, layout: &'a Layout) -> Self {
        debug_assert!(layout.size() == 0 || layout.offset() < storage.len());
        Self { storage, layout }
    }

    /// The storage the layout addresses.
    #[must_use]
    pub fn storage(self) -> &'a Storage {
        self.storage
    }

    /// The element type.
    #[must_use]
    pub fn dtype(self) -> DType {
        self.storage.dtype()
    }

    /// The layout addressing the storage.
    #[must_use]
    pub fn layout(self) -> &'a Layout {
        self.layout
    }

    /// The length of each axis.
    #[must_use]
    pub fn shape(self) -> &'a [usize] {
        self.layout.shape()
    }

    /// The number of elements.
    #[must_use]
    pub fn size(self) -> usize {
        self.layout.size()
    }

    /// The first element in C order, or `None` for an empty array.
    #[must_use]
    pub fn first(self) -> Option<Scalar> {
        (self.size() > 0).then(|| self.storage.get(self.layout.offset()))
    }

    /// The element at buffer position `position`, which the layout must be able to reach.
    pub(crate) fn scalar_at(self, position: usize) -> Scalar {
        self.storage.get(position)
    }

    /// Calls `visit` with every element in C order.
    pub fn for_each(self, mut visit: impl FnMut(Scalar)) {
        match self.storage {
            Storage::Bool(data) => self.layout.for_each_position(|i| visit(Scalar::Bool(data[i] != 0))),
            Storage::Int64(data) => self.layout.for_each_position(|i| visit(Scalar::Int(data[i]))),
            Storage::Float64(data) => self.layout.for_each_position(|i| visit(Scalar::Float(data[i]))),
        }
    }

    /// The elements in C order as `T`, borrowed when they are stored that way.
    pub(crate) fn load<T: Elem>(self, budget: Budget<'_>) -> NdResult<Cow<'a, [T]>> {
        T::load(self.storage, self.layout, budget)
    }

    /// The elements in C order as `T`, seen through `layout` instead of the view's own.
    pub(crate) fn load_as<T: Elem>(self, layout: &Layout, budget: Budget<'_>) -> NdResult<Cow<'a, [T]>> {
        T::load(self.storage, layout, budget)
    }

    /// A new C-contiguous array with the elements converted to `dtype`.
    pub fn cast(self, dtype: DType, budget: Budget<'_>) -> NdResult<Array> {
        let storage = match dtype {
            DType::Bool => u8::into_storage(self.load::<u8>(budget)?.into_owned_within(budget)?),
            DType::Int64 => i64::into_storage(self.load::<i64>(budget)?.into_owned_within(budget)?),
            DType::Float64 => f64::into_storage(self.load::<f64>(budget)?.into_owned_within(budget)?),
        };
        Ok(Array::contiguous(storage, self.shape().into()))
    }

    /// A new C-contiguous array holding a copy of the elements.
    pub fn copy(self, budget: Budget<'_>) -> NdResult<Array> {
        self.cast(self.dtype(), budget)
    }

    /// A copy of the elements in C order with `shape`, which must hold as many.
    pub fn reshape(self, shape: Dims, budget: Budget<'_>) -> NdResult<Array> {
        let size = Layout::checked_size(&shape)?;
        if size != self.size() {
            return Err(NdError::value(format!(
                "cannot reshape array of size {} into shape {}",
                self.size(),
                Layout::contiguous(shape).compact_shape()
            )));
        }
        let copy = self.copy(budget)?;
        Ok(Array::new(copy.storage, Layout::contiguous(shape)))
    }
}

/// Formats a shape the way Python prints a tuple: `(2, 3)`, `(4,)`, `()`.
pub(crate) struct ShapeDisplay<'a>(pub &'a [usize]);

impl fmt::Display for ShapeDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(")?;
        for (axis, dim) in self.0.iter().enumerate() {
            if axis > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{dim}")?;
        }
        if self.0.len() == 1 {
            f.write_str(",")?;
        }
        f.write_str(")")
    }
}

/// Copies a borrowed load into an owned vector, asking the budget only for the copy.
pub(crate) trait IntoOwnedWithin<T> {
    fn into_owned_within(self, budget: Budget<'_>) -> NdResult<Vec<T>>;
}

impl<T: Clone> IntoOwnedWithin<T> for Cow<'_, [T]> {
    fn into_owned_within(self, budget: Budget<'_>) -> NdResult<Vec<T>> {
        match self {
            Cow::Borrowed(values) => {
                budget.reserve::<T>(values.len())?;
                Ok(values.to_vec())
            }
            Cow::Owned(values) => Ok(values),
        }
    }
}

/// A Rust type that stores one dtype's elements.
pub(crate) trait Elem: Copy + Default + PartialOrd + 'static {
    /// Converts a scalar of any dtype to this type.
    fn from_scalar(scalar: Scalar) -> Self;

    /// Wraps a vector of elements as storage.
    fn into_storage(values: Vec<Self>) -> Storage;

    /// The stored elements, when `storage` holds this type.
    fn slice(storage: &Storage) -> Option<&[Self]>;

    /// The elements `layout` addresses in `storage`, in C order, converted to this type.
    ///
    /// Borrows when the storage already holds this type contiguously; otherwise
    /// allocates within `budget`.
    fn load<'a>(storage: &'a Storage, layout: &Layout, budget: Budget<'_>) -> NdResult<Cow<'a, [Self]>>;
}

impl Elem for u8 {
    fn from_scalar(scalar: Scalar) -> Self {
        Self::from(scalar.as_bool())
    }

    fn into_storage(values: Vec<Self>) -> Storage {
        Storage::Bool(values)
    }

    fn slice(storage: &Storage) -> Option<&[Self]> {
        match storage {
            Storage::Bool(data) => Some(data),
            _ => None,
        }
    }

    fn load<'a>(storage: &'a Storage, layout: &Layout, budget: Budget<'_>) -> NdResult<Cow<'a, [Self]>> {
        match storage {
            Storage::Bool(data) => same(data, layout, budget),
            Storage::Int64(data) => convert(data, layout, budget, |value| Self::from(value != 0)).map(Cow::Owned),
            Storage::Float64(data) => convert(data, layout, budget, |value| Self::from(value != 0.0)).map(Cow::Owned),
        }
    }
}

impl Elem for i64 {
    fn from_scalar(scalar: Scalar) -> Self {
        scalar.as_i64()
    }

    fn into_storage(values: Vec<Self>) -> Storage {
        values.into()
    }

    fn slice(storage: &Storage) -> Option<&[Self]> {
        match storage {
            Storage::Int64(data) => Some(data),
            _ => None,
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "the saturating float cast is the intended conversion"
    )]
    fn load<'a>(storage: &'a Storage, layout: &Layout, budget: Budget<'_>) -> NdResult<Cow<'a, [Self]>> {
        match storage {
            Storage::Bool(data) => convert(data, layout, budget, Self::from).map(Cow::Owned),
            Storage::Int64(data) => same(data, layout, budget),
            Storage::Float64(data) => convert(data, layout, budget, |value| value as Self).map(Cow::Owned),
        }
    }
}

impl Elem for f64 {
    fn from_scalar(scalar: Scalar) -> Self {
        scalar.as_f64()
    }

    fn into_storage(values: Vec<Self>) -> Storage {
        values.into()
    }

    fn slice(storage: &Storage) -> Option<&[Self]> {
        match storage {
            Storage::Float64(data) => Some(data),
            _ => None,
        }
    }

    fn load<'a>(storage: &'a Storage, layout: &Layout, budget: Budget<'_>) -> NdResult<Cow<'a, [Self]>> {
        match storage {
            Storage::Bool(data) => convert(data, layout, budget, Self::from).map(Cow::Owned),
            Storage::Int64(data) => convert(data, layout, budget, |value| value as Self).map(Cow::Owned),
            Storage::Float64(data) => same(data, layout, budget),
        }
    }
}

/// Elements already of the wanted type: borrowed if contiguous, gathered otherwise.
fn same<'a, T: Copy>(data: &'a [T], layout: &Layout, budget: Budget<'_>) -> NdResult<Cow<'a, [T]>> {
    match layout.contiguous_range() {
        Some(range) => Ok(Cow::Borrowed(&data[range])),
        None => convert(data, layout, budget, |value| value).map(Cow::Owned),
    }
}

/// Gathers the elements `layout` addresses in C order, converting each with `cast`.
fn convert<T: Copy, U>(data: &[T], layout: &Layout, budget: Budget<'_>, cast: impl Fn(T) -> U) -> NdResult<Vec<U>> {
    let size = layout.size();
    budget.reserve::<U>(size)?;
    Ok(if let Some(range) = layout.contiguous_range() {
        data[range].iter().map(|value| cast(*value)).collect()
    } else {
        let mut out = Vec::with_capacity(size);
        layout.for_each_run(|start, stride, len| {
            if stride == 1 {
                out.extend(data[start..start + len].iter().map(|value| cast(*value)));
            } else {
                let mut position = start.cast_signed();
                for _ in 0..len {
                    out.push(cast(data[position.cast_unsigned()]));
                    position += stride;
                }
            }
        });
        out
    })
}

/// Collects Python scalars into an array, widening the dtype as values arrive.
#[derive(Debug)]
pub struct ArrayBuilder {
    data: BuilderData,
}

#[derive(Debug)]
enum BuilderData {
    /// Nothing pushed yet; an empty array is `float64`, as in NumPy.
    Empty,
    Bool(Vec<u8>),
    Int(Vec<i64>),
    Float(Vec<f64>),
}

impl Default for ArrayBuilder {
    fn default() -> Self {
        Self {
            data: BuilderData::Empty,
        }
    }
}

impl ArrayBuilder {
    /// The number of elements pushed so far.
    #[must_use]
    pub fn len(&self) -> usize {
        match &self.data {
            BuilderData::Empty => 0,
            BuilderData::Bool(values) => values.len(),
            BuilderData::Int(values) => values.len(),
            BuilderData::Float(values) => values.len(),
        }
    }

    /// Whether nothing has been pushed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends one element, widening the collected dtype if `value` needs it.
    pub fn push(&mut self, value: Scalar, budget: Budget<'_>) -> NdResult<()> {
        match (&mut self.data, value) {
            (BuilderData::Bool(values), Scalar::Bool(value)) => push_within(values, u8::from(value), budget),
            (BuilderData::Int(values), Scalar::Int(value)) => push_within(values, value, budget),
            (BuilderData::Int(values), Scalar::Bool(value)) => push_within(values, i64::from(value), budget),
            (BuilderData::Float(values), value) => push_within(values, value.as_f64(), budget),
            (BuilderData::Empty, Scalar::Bool(value)) => {
                self.data = BuilderData::Bool(Vec::new());
                self.push(Scalar::Bool(value), budget)
            }
            (BuilderData::Empty | BuilderData::Bool(_), Scalar::Int(_)) => {
                self.widen(DType::Int64, budget)?;
                self.push(value, budget)
            }
            (BuilderData::Empty | BuilderData::Bool(_) | BuilderData::Int(_), Scalar::Float(_)) => {
                self.widen(DType::Float64, budget)?;
                self.push(value, budget)
            }
        }
    }

    /// Converts the collected elements to the wider `dtype`.
    fn widen(&mut self, dtype: DType, budget: Budget<'_>) -> NdResult<()> {
        budget.reserve_bytes(self.len(), dtype.itemsize())?;
        self.data = match (mem::replace(&mut self.data, BuilderData::Empty), dtype) {
            (BuilderData::Empty, DType::Int64) => BuilderData::Int(Vec::new()),
            (BuilderData::Empty, _) => BuilderData::Float(Vec::new()),
            (BuilderData::Bool(values), DType::Int64) => BuilderData::Int(values.into_iter().map(i64::from).collect()),
            (BuilderData::Bool(values), _) => BuilderData::Float(values.into_iter().map(f64::from).collect()),
            (BuilderData::Int(values), _) => BuilderData::Float(values.into_iter().map(|value| value as f64).collect()),
            (data @ BuilderData::Float(_), _) => data,
        };
        Ok(())
    }

    /// Builds the array with `shape`, converting to `dtype` if one was requested.
    pub fn finish(self, shape: Dims, dtype: Option<DType>, budget: Budget<'_>) -> NdResult<Array> {
        let storage = match self.data {
            BuilderData::Empty => f64::into_storage(Vec::new()),
            BuilderData::Bool(values) => u8::into_storage(values),
            BuilderData::Int(values) => i64::into_storage(values),
            BuilderData::Float(values) => f64::into_storage(values),
        };
        let array = Array::contiguous(storage, shape);
        match dtype {
            Some(dtype) if dtype != array.view().dtype() => array.view().cast(dtype, budget),
            _ => Ok(array),
        }
    }
}

/// Pushes onto `values`, asking the budget whenever the vector has to grow.
fn push_within<T>(values: &mut Vec<T>, value: T, budget: Budget<'_>) -> NdResult<()> {
    if values.len() == values.capacity() {
        let additional = values.len().max(8);
        budget.reserve::<T>(values.len() + additional)?;
        values.reserve_exact(additional);
    }
    values.push(value);
    Ok(())
}
