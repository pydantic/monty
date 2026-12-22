use smallvec::SmallVec;

use crate::{
    array::{Array, ArrayView, Elem},
    dtype::DType,
    error::{Budget, NdError, NdResult},
    layout::{Dims, Layout, MAX_DIMS},
};

/// One item of a basic index expression such as `a[1, ::2, ..., None]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexItem {
    /// An integer, which removes its axis.
    Int(i64),
    /// A slice, which keeps its axis.
    Slice {
        start: Option<i64>,
        stop: Option<i64>,
        step: Option<i64>,
    },
    /// `...`: every axis not otherwise indexed.
    Ellipsis,
    /// `None` / `np.newaxis`: a new axis of length 1.
    NewAxis,
}

impl Layout {
    /// The layout basic indexing with `items` selects; it addresses the same buffer.
    pub fn index(&self, items: &[IndexItem]) -> NdResult<Self> {
        let consumed = items
            .iter()
            .filter(|item| matches!(item, IndexItem::Int(_) | IndexItem::Slice { .. }))
            .count();
        if consumed > self.ndim() {
            return Err(NdError::index(format!(
                "too many indices for array: array is {}-dimensional, but {consumed} were indexed",
                self.ndim()
            )));
        }
        if items.iter().filter(|item| matches!(item, IndexItem::Ellipsis)).count() > 1 {
            return Err(NdError::index("an index can only have a single ellipsis ('...')"));
        }
        let mut shape = Dims::new();
        let mut strides = SmallVec::<[isize; 4]>::new();
        let mut offset = self.offset().cast_signed();
        let mut axis = 0;
        let keep = |shape: &mut Dims, strides: &mut SmallVec<[isize; 4]>, axis: &mut usize, count: usize| {
            for _ in 0..count {
                shape.push(self.shape()[*axis]);
                strides.push(self.strides()[*axis]);
                *axis += 1;
            }
        };
        for item in items {
            match *item {
                IndexItem::Ellipsis => keep(&mut shape, &mut strides, &mut axis, self.ndim() - consumed),
                IndexItem::NewAxis => {
                    shape.push(1);
                    strides.push(0);
                }
                IndexItem::Int(index) => {
                    let len = self.shape()[axis];
                    let position = normalize_index(index, len).ok_or_else(|| {
                        NdError::index(format!(
                            "index {index} is out of bounds for axis {axis} with size {len}"
                        ))
                    })?;
                    offset += position.cast_signed() * self.strides()[axis];
                    axis += 1;
                }
                IndexItem::Slice { start, stop, step } => {
                    let (start, step, count) = slice_indices(start, stop, step, self.shape()[axis])?;
                    if count > 0 {
                        offset += start * self.strides()[axis];
                    }
                    shape.push(count);
                    // With at most one element the stride is never used, and the product could overflow.
                    strides.push(if count > 1 { self.strides()[axis] * step } else { 0 });
                    axis += 1;
                }
            }
        }
        let rest = self.ndim() - axis;
        keep(&mut shape, &mut strides, &mut axis, rest);
        if shape.len() > MAX_DIMS {
            return Err(NdError::Index(
                format!(
                    "number of dimensions must be within [0, {MAX_DIMS}], indexing result would have {}",
                    shape.len()
                )
                .into(),
            ));
        }
        let empty = shape.contains(&0);
        Ok(Self::from_parts(
            shape,
            strides,
            if empty { self.offset() } else { offset.cast_unsigned() },
        ))
    }
}

impl Layout {
    /// The buffer position of element `index` of a 1-D layout; `None` for any other number of axes.
    pub fn element(&self, index: i64) -> NdResult<Option<usize>> {
        let &[len] = self.shape() else {
            return Ok(None);
        };
        let position = normalize_index(index, len)
            .ok_or_else(|| NdError::index(format!("index {index} is out of bounds for axis 0 with size {len}")))?;
        Ok(Some(
            (self.offset().cast_signed() + position.cast_signed() * self.stride(0)).cast_unsigned(),
        ))
    }
}

/// Resolves a possibly negative index against an axis of `len`.
fn normalize_index(index: i64, len: usize) -> Option<usize> {
    let len = i64::try_from(len).ok()?;
    let index = if index < 0 { index + len } else { index };
    (0..len).contains(&index).then(|| usize::try_from(index).ok())?
}

/// Python's `slice.indices`: the first index, the step, and the number of items.
fn slice_indices(
    start: Option<i64>,
    stop: Option<i64>,
    step: Option<i64>,
    len: usize,
) -> NdResult<(isize, isize, usize)> {
    let step = step.unwrap_or(1);
    if step == 0 {
        return Err(NdError::value("slice step cannot be zero"));
    }
    let len = i128::try_from(len).unwrap_or(i128::MAX);
    let step = i128::from(step);
    let (lower, upper) = if step > 0 { (0, len) } else { (-1, len - 1) };
    let clamp = |bound: Option<i64>, default: i128| match bound.map(i128::from) {
        None => default,
        Some(bound) if bound < 0 => (bound + len).max(lower),
        Some(bound) => bound.min(upper),
    };
    let start = clamp(start, if step > 0 { lower } else { upper });
    let stop = clamp(stop, if step > 0 { upper } else { lower });
    let count = if step > 0 && stop > start {
        (stop - start - 1) / step + 1
    } else if step < 0 && start > stop {
        (start - stop - 1) / -step + 1
    } else {
        0
    };
    let narrow = |value: i128| isize::try_from(value).unwrap_or(if value < 0 { isize::MIN } else { isize::MAX });
    Ok((narrow(start), narrow(step), usize::try_from(count).unwrap_or(0)))
}

/// The elements of `view` where `mask` is true, as a new 1-D array (`a[mask]`).
pub fn filter(view: ArrayView<'_>, mask: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    check_mask_shape(view.shape(), mask.shape())?;
    let mask = mask.load::<u8>(budget)?;
    let count = mask.iter().map(|keep| usize::from(*keep != 0)).sum();
    let storage = match view.dtype() {
        DType::Bool => select::<u8>(view, &mask, count, budget)?,
        DType::Int64 => select::<i64>(view, &mask, count, budget)?,
        DType::Float64 => select::<f64>(view, &mask, count, budget)?,
    };
    Ok(Array::new(storage, Layout::vector(count)))
}

/// Checks that a boolean index of shape `mask` selects from an array of `shape`.
pub(crate) fn check_mask_shape(shape: &[usize], mask: &[usize]) -> NdResult<()> {
    if shape != mask {
        let axis = shape.iter().zip(mask).position(|(a, b)| a != b).unwrap_or(0);
        if mask.len() > shape.len() {
            return Err(NdError::index(format!(
                "too many indices for array: array is {}-dimensional, but {} were indexed",
                shape.len(),
                mask.len()
            )));
        }
        if mask.len() < shape.len() && shape.starts_with(mask) {
            return Err(NdError::unsupported(
                "a boolean index with fewer dimensions than the array is not supported",
            ));
        }
        return Err(NdError::index(format!(
            "boolean index did not match indexed array along axis {axis}; size of axis is {} but size of corresponding boolean axis is {}",
            shape[axis], mask[axis]
        )));
    }
    Ok(())
}

/// Compacts the elements whose mask byte is set.
///
/// Works eight at a time: a chunk the mask rejects or keeps whole is skipped or copied,
/// and a mixed one is compacted without a branch per element.
fn select<T: Elem>(view: ArrayView<'_>, mask: &[u8], count: usize, budget: Budget<'_>) -> NdResult<crate::Storage> {
    const ALL: u64 = u64::from_ne_bytes([1; 8]);
    if count == 0 {
        return Ok(T::into_storage(Vec::new()));
    }
    let values = view.load::<T>(budget)?;
    budget.reserve::<T>(count)?;
    let mut out = Vec::with_capacity(count);
    let (value_chunks, value_rest) = values.as_chunks::<8>();
    let (mask_chunks, mask_rest) = mask.as_chunks::<8>();
    for (chunk, flags) in value_chunks.iter().zip(mask_chunks) {
        match u64::from_ne_bytes(*flags) {
            0 => {}
            ALL => out.extend_from_slice(chunk),
            _ => {
                let mut kept = [T::default(); 8];
                let mut len = 0;
                for (value, keep) in chunk.iter().zip(flags) {
                    kept[len] = *value;
                    len += usize::from(*keep != 0);
                }
                out.extend_from_slice(&kept[..len]);
            }
        }
    }
    out.extend(
        value_rest
            .iter()
            .zip(mask_rest)
            .filter(|(_, keep)| **keep != 0)
            .map(|(value, _)| *value),
    );
    Ok(T::into_storage(out))
}
