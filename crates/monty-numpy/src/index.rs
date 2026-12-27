use std::fmt::Write;

use smallvec::SmallVec;

use crate::{
    array::{Array, ArrayView, Elem},
    assign::assign,
    dtype::DType,
    elementwise::Operand,
    error::{Budget, NdError, NdResult, too_big},
    layout::{Dims, Layout, MAX_DIMS},
    storage::Storage,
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
            return Err(too_many_axes(shape.len()));
        }
        let empty = shape.contains(&0);
        Ok(Self::from_parts(
            shape,
            strides,
            if empty { self.offset() } else { offset.cast_unsigned() },
        ))
    }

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

/// NumPy's error for an index whose result would have `ndim` axes, more than [`MAX_DIMS`].
fn too_many_axes(ndim: usize) -> NdError {
    NdError::index(format!(
        "number of dimensions must be within [0, {MAX_DIMS}], indexing result would have {ndim}"
    ))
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

/// The sub-arrays of `view` at `indices` along its first axis, as a new array (`a[[2, 0]]`).
///
/// The result has the shape of `indices` followed by the rest of the array's.
pub fn take(view: ArrayView<'_>, indices: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    let positions = positions(view.layout(), indices, budget)?;
    take_at(view, &positions, indices.shape(), budget)
}

/// The sub-arrays at `positions` along the first axis, arranged in the `leading` shape.
pub(crate) fn take_at(
    view: ArrayView<'_>,
    positions: &[usize],
    leading: &[usize],
    budget: Budget<'_>,
) -> NdResult<Array> {
    let ndim = leading.len() + view.shape().len().saturating_sub(1);
    if ndim > MAX_DIMS {
        return Err(too_many_axes(ndim));
    }
    let storage = match view.dtype() {
        DType::Bool => gather::<u8>(view, positions, budget)?,
        DType::Int64 => gather::<i64>(view, positions, budget)?,
        DType::Float64 => gather::<f64>(view, positions, budget)?,
    };
    let mut shape = Dims::from_slice(leading);
    shape.extend_from_slice(&view.shape()[1..]);
    Ok(Array::new(storage, Layout::contiguous(shape)))
}

/// Stores `source` in the sub-arrays that `layout` addresses at `indices`, a 1-D array, along
/// its first axis (`a[[2, 0]] = value`); a repeated index keeps the last value.
pub fn put(
    storage: &mut Storage,
    layout: &Layout,
    indices: ArrayView<'_>,
    source: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<()> {
    if indices.shape().len() != 1 {
        return Err(NdError::unsupported(
            "assigning through an index array with more than one dimension is not supported",
        ));
    }
    put_at(storage, layout, &positions(layout, indices, budget)?, source, budget)
}

/// Stores `source` in the sub-arrays at `positions` along the first axis.
pub(crate) fn put_at(
    storage: &mut Storage,
    layout: &Layout,
    positions: &[usize],
    source: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<()> {
    let mut shape = Dims::from_slice(&[positions.len()]);
    shape.extend_from_slice(&layout.shape()[1..]);
    // An array source is broadcast to the selection, then written one sub-array at a time.
    let rows =
        match source {
            Operand::Array(view) => {
                let rows = leading_ones_dropped(view, shape.len()).broadcast_to(&shape).map_err(|_| {
                NdError::value(format!(
                    "shape mismatch: value array of shape {} could not be broadcast to indexing result of shape {}",
                    view.layout().compact_shape(),
                    Layout::contiguous(shape.clone()).compact_shape()
                ))
            })?;
                Some((view, rows))
            }
            // One scalar per position needs no sub-array.
            Operand::Scalar(scalar) if layout.ndim() == 1 => {
                let (offset, stride) = (layout.offset().cast_signed(), layout.stride(0));
                let scalar = scalar.cast(storage.dtype());
                for position in positions {
                    storage.set((offset + position.cast_signed() * stride).cast_unsigned(), scalar);
                }
                return Ok(());
            }
            Operand::Scalar(_) => None,
        };
    for (row, position) in positions.iter().enumerate() {
        let target = layout.pick(0, *position);
        match &rows {
            Some((view, rows)) => {
                let row = rows.pick(0, row);
                assign(
                    storage,
                    &target,
                    Operand::Array(ArrayView::new(view.storage(), &row)),
                    budget,
                )?;
            }
            None => assign(storage, &target, source, budget)?,
        }
    }
    Ok(())
}

/// The positions along the first axis of `layout` that the index array `indices` names.
fn positions(layout: &Layout, indices: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Vec<usize>> {
    match layout.shape().first() {
        Some(len) => axis_positions(*len, 0, indices, budget),
        None => Err(NdError::index(
            "too many indices for array: array is 0-dimensional, but 1 were indexed",
        )),
    }
}

/// The positions along axis number `axis`, of length `len`, that the index array `indices` names.
fn axis_positions(len: usize, axis: usize, indices: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Vec<usize>> {
    // An empty list arrives as an empty float array and selects nothing.
    if indices.dtype() == DType::Float64 && indices.size() > 0 {
        return Err(NdError::index(
            "arrays used as indices must be of integer (or boolean) type",
        ));
    }
    let indices = indices.load::<i64>(budget)?;
    budget.reserve::<usize>(indices.len())?;
    // Checked first, so that the conversion is a loop without an exit.
    if let Some(index) = indices.iter().find(|index| normalize_index(**index, len).is_none()) {
        return Err(NdError::index(format!(
            "index {index} is out of bounds for axis {axis} with size {len}"
        )));
    }
    let wrap = i64::try_from(len).unwrap_or(i64::MAX);
    let position = |index: &i64| {
        let index = if *index < 0 { *index + wrap } else { *index };
        usize::try_from(index).unwrap_or(usize::MAX)
    };
    Ok(indices.iter().map(position).collect())
}

/// The position along each axis of `dims` of every point the 1-D `indices` select together, and
/// how many points there are; an index of one element applies to them all.
///
/// `first` is the array's axis number of `dims[0]`, for error messages.
fn points(
    dims: &[usize],
    first: usize,
    indices: &[ArrayView<'_>],
    budget: Budget<'_>,
) -> NdResult<(Vec<Vec<usize>>, usize)> {
    let mut lists = Vec::with_capacity(indices.len());
    for (at, (len, index)) in dims.iter().zip(indices).enumerate() {
        lists.push(match (index.shape(), index.dtype()) {
            ([mask], DType::Bool) if mask == len => {
                let flags = index.load::<u8>(budget)?;
                budget.reserve::<usize>(flags.len())?;
                let set = flags.iter().enumerate().filter(|(_, flag)| **flag != 0);
                set.map(|(position, _)| position).collect()
            }
            ([mask], DType::Bool) => {
                return Err(NdError::index(format!(
                    "boolean index did not match indexed array; size of axis is {len} but size of corresponding boolean axis is {mask}"
                )));
            }
            ([_], _) => axis_positions(*len, first + at, *index, budget)?,
            _ => {
                return Err(NdError::unsupported(
                    "an index array inside a tuple must have one dimension",
                ));
            }
        });
    }
    let count = lists.iter().map(Vec::len).find(|len| *len != 1).unwrap_or(1);
    if lists.iter().any(|list| list.len() != count && list.len() != 1) {
        let mut message = String::from("shape mismatch: indexing arrays could not be broadcast together with shapes ");
        for list in &lists {
            let _ = write!(message, "({},) ", list.len());
        }
        return Err(NdError::index(message));
    }
    Ok((lists, count))
}

/// The elements at the points the 1-D `indices` select together along the axes of `view` from
/// `axis` on (`a[rows, columns]`, `a[:, columns]`); the points take the place of those axes.
pub fn take_points(view: ArrayView<'_>, indices: &[ArrayView<'_>], axis: usize, budget: Budget<'_>) -> NdResult<Array> {
    let ndim = view.shape().len();
    let dims = &view.shape()[axis..axis + indices.len()];
    let (lists, count) = points(dims, axis, indices, budget)?;
    budget.reserve::<usize>(count)?;
    let flat = |point: usize| {
        let along = |flat: usize, (list, dim): (&Vec<usize>, &usize)| flat * dim + list[point % list.len()];
        lists.iter().zip(dims).fold(0, along)
    };
    let flat: Vec<usize> = (0..count).map(flat).collect();
    // The indexed axes come first and become one, so that each point is a position along it.
    let order: Dims = (axis..axis + dims.len())
        .chain(0..axis)
        .chain(axis + dims.len()..ndim)
        .collect();
    let moved = view.layout().permuted(&order);
    let mut shape = Dims::from_slice(&[Layout::contiguous(dims.into()).size()]);
    shape.extend_from_slice(&moved.shape()[dims.len()..]);
    let copy;
    let (storage, merged) = match moved.reshaped(shape.clone()) {
        _ if dims.len() == 1 => (view.storage(), moved),
        Some(merged) => (view.storage(), merged),
        None => {
            copy = ArrayView::new(view.storage(), &moved).reshape(shape, budget)?;
            (copy.view().storage(), copy.layout().clone())
        }
    };
    let taken = take_at(ArrayView::new(storage, &merged), &flat, &[count], budget)?;
    if axis == 0 {
        Ok(taken)
    } else {
        // The points lead the result; they go back where the indexed axes were.
        let mut back: Dims = (1..=axis).collect();
        back.push(0);
        back.extend(axis + 1..taken.layout().ndim());
        let layout = taken.layout().permuted(&back);
        ArrayView::new(taken.view().storage(), &layout).copy(budget)
    }
}

/// The layout of a value to assign without the leading axes of length one that it has beyond
/// `ndim`, which NumPy drops before it broadcasts the value.
fn leading_ones_dropped(view: ArrayView<'_>, ndim: usize) -> Layout {
    let extra = view.shape().len().saturating_sub(ndim);
    let ones = view.shape().iter().take_while(|dim| **dim == 1).count();
    view.layout().without_leading(extra.min(ones))
}

/// Stores `source` at the points the 1-D `indices` select together along the axes of `layout`
/// from `axis` on (`a[rows, columns] = value`); a repeated point keeps the last value.
pub fn put_points(
    storage: &mut Storage,
    layout: &Layout,
    indices: &[ArrayView<'_>],
    axis: usize,
    source: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<()> {
    let (before, rest) = layout.shape().split_at(axis);
    let (dims, after) = rest.split_at(indices.len());
    let (lists, count) = points(dims, axis, indices, budget)?;
    let mut shape = Dims::from_slice(before);
    shape.push(count);
    shape.extend_from_slice(after);
    let rows = match source {
        Operand::Array(view) => Some((
            view,
            leading_ones_dropped(view, shape.len())
                .broadcast_to(&shape)
                .map_err(|_| {
                    NdError::value(format!(
                        "shape mismatch: value array of shape {} could not be broadcast to indexing result of shape {}",
                        view.layout().compact_shape(),
                        Layout::contiguous(shape.clone()).compact_shape()
                    ))
                })?,
        )),
        Operand::Scalar(_) => None,
    };
    // With every axis indexed each point is one element, stored where it lies.
    if layout.ndim() == lists.len() {
        for point in 0..count {
            let along = |position: isize, (axis, list): (usize, &Vec<usize>)| {
                position + list[point % list.len()].cast_signed() * layout.stride(axis)
            };
            let position = lists.iter().enumerate().fold(layout.offset().cast_signed(), along);
            let value = match (&rows, source) {
                (Some((view, rows)), _) => {
                    view.scalar_at((rows.offset().cast_signed() + point.cast_signed() * rows.stride(0)).cast_unsigned())
                }
                (None, Operand::Scalar(scalar)) => scalar,
                (None, Operand::Array(_)) => unreachable!("an array source has rows"),
            };
            storage.set(position.cast_unsigned(), value);
        }
        return Ok(());
    }
    for point in 0..count {
        let pick = |target: Layout, list: &Vec<usize>| target.pick(axis, list[point % list.len()]);
        let target = lists.iter().fold(layout.clone(), pick);
        match &rows {
            Some((view, rows)) => {
                let row = rows.pick(axis, point);
                assign(
                    storage,
                    &target,
                    Operand::Array(ArrayView::new(view.storage(), &row)),
                    budget,
                )?;
            }
            None => assign(storage, &target, source, budget)?,
        }
    }
    Ok(())
}

/// The rows a 1-D boolean `mask` selects from an array of `shape` with more axes (`a[a[:, 0] > 1]`);
/// `None` for any other mask.
pub(crate) fn row_positions(shape: &[usize], mask: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Option<Vec<usize>>> {
    if shape.len() > 1 && mask.shape() == &shape[..1] {
        let flags = mask.load::<u8>(budget)?;
        budget.reserve::<usize>(flags.len())?;
        let rows = flags.iter().enumerate().filter(|(_, flag)| **flag != 0);
        Ok(Some(rows.map(|(row, _)| row).collect()))
    } else {
        Ok(None)
    }
}

/// Copies the sub-array at each of `positions` along the first axis.
fn gather<T: Elem>(view: ArrayView<'_>, positions: &[usize], budget: Budget<'_>) -> NdResult<Storage> {
    let layout = view.layout();
    let row = layout.size().checked_div(layout.shape()[0]).unwrap_or(0);
    budget.reserve::<T>(positions.len().checked_mul(row).ok_or_else(too_big)?)?;
    let mut out = Vec::with_capacity(positions.len() * row);
    match T::slice(view.storage()) {
        // One element per position needs no sub-array.
        Some(data) if layout.ndim() == 1 => {
            let (offset, stride) = (layout.offset().cast_signed(), layout.stride(0));
            out.extend(
                positions
                    .iter()
                    .map(|position| data[(offset + position.cast_signed() * stride).cast_unsigned()]),
            );
        }
        _ => {
            for position in positions {
                out.extend_from_slice(&view.load_as::<T>(&layout.pick(0, *position), budget)?);
            }
        }
    }
    Ok(T::into_storage(out))
}

/// The elements of `view` where `mask` is true, as a new 1-D array (`a[mask]`), or its rows
/// where a 1-D mask is.
pub fn filter(view: ArrayView<'_>, mask: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Array> {
    if let Some(rows) = row_positions(view.shape(), mask, budget)? {
        return take_at(view, &rows, &[rows.len()], budget);
    }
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

/// `np.nonzero`: one `int64` array per axis, holding the indices of the elements that are true.
pub fn nonzero(view: ArrayView<'_>, budget: Budget<'_>) -> NdResult<Vec<Array>> {
    let shape = view.shape();
    let flags = view.load::<u8>(budget)?;
    let count = flags.iter().filter(|flag| **flag != 0).count();
    budget.reserve::<i64>(count.saturating_mul(shape.len()))?;
    let mut axes = vec![Vec::with_capacity(count); shape.len()];
    let set = flags.iter().enumerate().filter(|(_, flag)| **flag != 0);
    if let [indices] = axes.as_mut_slice() {
        // One axis needs no division.
        indices.extend(set.map(|(flat, _)| flat.cast_signed() as i64));
    } else {
        for (flat, _) in set {
            let mut rest = flat;
            for (indices, dim) in axes.iter_mut().zip(shape).rev() {
                indices.push(i64::try_from(rest % dim).unwrap_or(i64::MAX));
                rest /= dim;
            }
        }
    }
    Ok(axes
        .into_iter()
        .map(|indices| Array::contiguous(i64::into_storage(indices), Dims::from_slice(&[count])))
        .collect())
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
fn select<T: Elem>(view: ArrayView<'_>, mask: &[u8], count: usize, budget: Budget<'_>) -> NdResult<Storage> {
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
