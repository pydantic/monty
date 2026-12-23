use std::{cmp::Reverse, fmt::Write, ops::Range};

use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};

use crate::error::{NdError, NdResult, too_big};

/// A shape, or one index per axis.
pub type Dims = SmallVec<[usize; 4]>;

/// The most axes an array may have, as in NumPy.
pub const MAX_DIMS: usize = 64;

/// How an array's elements are laid out over a 1-D buffer.
///
/// Strides are in elements, not bytes. Every position a layout can reach lies
/// inside the buffer it was created for; the methods here preserve that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    #[serde(rename = "S")]
    shape: Dims,
    #[serde(rename = "T")]
    strides: SmallVec<[isize; 4]>,
    #[serde(rename = "O")]
    offset: usize,
}

impl Layout {
    /// The C-contiguous layout of `shape`, starting at buffer position 0.
    ///
    /// The caller checks the size with [`Self::checked_size`] first.
    #[must_use]
    pub fn contiguous(shape: Dims) -> Self {
        let mut strides = smallvec![0; shape.len()];
        let mut step = 1_isize;
        for (stride, dim) in strides.iter_mut().zip(&shape).rev() {
            *stride = step;
            step = step.saturating_mul(isize::try_from(*dim).unwrap_or(isize::MAX));
        }
        Self {
            shape,
            strides,
            offset: 0,
        }
    }

    /// The 1-D layout of `len` elements.
    #[must_use]
    pub fn vector(len: usize) -> Self {
        Self::contiguous(smallvec![len])
    }

    /// The number of elements `shape` holds, rejecting too many axes and a product that overflows.
    pub fn checked_size(shape: &[usize]) -> NdResult<usize> {
        if shape.len() > MAX_DIMS {
            return Err(NdError::value(format!(
                "maximum supported dimension for an ndarray is currently {MAX_DIMS}, found {}",
                shape.len()
            )));
        }
        shape
            .iter()
            .try_fold(1_usize, |size, dim| size.checked_mul(*dim))
            .filter(|size| isize::try_from(*size).is_ok())
            .ok_or_else(too_big)
    }

    /// The length of each axis.
    #[must_use]
    pub fn shape(&self) -> &[usize] {
        &self.shape
    }

    /// The number of axes.
    #[must_use]
    pub fn ndim(&self) -> usize {
        self.shape.len()
    }

    /// The number of elements.
    #[must_use]
    pub fn size(&self) -> usize {
        // Saturating: beside an empty axis the others can be too long to multiply.
        self.shape.iter().fold(1, |size, dim| size.saturating_mul(*dim))
    }

    /// The buffer position of the first element.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// The buffer range holding exactly this layout's elements in C order, if there is one.
    #[must_use]
    pub fn contiguous_range(&self) -> Option<Range<usize>> {
        let size = self.size();
        if size == 0 {
            return Some(0..0);
        }
        let mut expected = 1_isize;
        for (stride, dim) in self.strides.iter().zip(&self.shape).rev() {
            if *dim != 1 && *stride != expected {
                return None;
            }
            expected *= isize::try_from(*dim).ok()?;
        }
        Some(self.offset..self.offset + size)
    }

    /// Calls `run(start, stride, len)` for each run along the last axis, in C order.
    pub(crate) fn for_each_run(&self, mut run: impl FnMut(usize, isize, usize)) {
        if self.size() == 0 {
            return;
        }
        let Some((inner_len, outer_shape)) = self.shape.split_last() else {
            run(self.offset, 1, 1);
            return;
        };
        let inner_stride = self.strides[outer_shape.len()];
        let mut index: Dims = smallvec![0; outer_shape.len()];
        let mut start = self.offset.cast_signed();
        loop {
            run(start.cast_unsigned(), inner_stride, *inner_len);
            let mut axis = outer_shape.len();
            loop {
                if axis == 0 {
                    return;
                }
                axis -= 1;
                index[axis] += 1;
                start += self.strides[axis];
                if index[axis] < outer_shape[axis] {
                    break;
                }
                start -= self.strides[axis] * outer_shape[axis].cast_signed();
                index[axis] = 0;
            }
        }
    }

    /// Like [`Self::for_each_run`] for two layouts of one shape at once: `run` gets the start and
    /// stride of each layout's run, then the length they share.
    pub(crate) fn for_each_run_with(&self, other: &Self, mut run: impl FnMut((usize, isize), (usize, isize), usize)) {
        debug_assert_eq!(self.shape, other.shape);
        if self.size() == 0 {
            return;
        }
        let Some((inner_len, outer_shape)) = self.shape.split_last() else {
            run((self.offset, 1), (other.offset, 1), 1);
            return;
        };
        let inner = outer_shape.len();
        let mut index: Dims = smallvec![0; inner];
        let (mut left, mut right) = (self.offset.cast_signed(), other.offset.cast_signed());
        loop {
            let (left_run, right_run) = (
                (left.cast_unsigned(), self.strides[inner]),
                (right.cast_unsigned(), other.strides[inner]),
            );
            run(left_run, right_run, *inner_len);
            let mut axis = inner;
            loop {
                if axis == 0 {
                    return;
                }
                axis -= 1;
                index[axis] += 1;
                left += self.strides[axis];
                right += other.strides[axis];
                if index[axis] < outer_shape[axis] {
                    break;
                }
                left -= self.strides[axis] * outer_shape[axis].cast_signed();
                right -= other.strides[axis] * outer_shape[axis].cast_signed();
                index[axis] = 0;
            }
        }
    }

    /// Calls `visit` with the buffer position of every element, in C order.
    pub(crate) fn for_each_position(&self, mut visit: impl FnMut(usize)) {
        self.for_each_run(|start, stride, len| {
            let mut position = start.cast_signed();
            for _ in 0..len {
                visit(position.cast_unsigned());
                position += stride;
            }
        });
    }

    /// This layout stretched to `shape` by NumPy's broadcasting rules.
    pub fn broadcast_to(&self, shape: &[usize]) -> NdResult<Self> {
        let extra = shape
            .len()
            .checked_sub(self.ndim())
            .ok_or_else(|| broadcast_error(&[&self.shape, shape]))?;
        let mut strides = smallvec![0; shape.len()];
        for (axis, (dim, stride)) in self.shape.iter().zip(&self.strides).enumerate() {
            let target = shape[extra + axis];
            if *dim == target {
                strides[extra + axis] = *stride;
            } else if *dim != 1 {
                return Err(broadcast_error(&[&self.shape, shape]));
            }
        }
        Ok(Self {
            shape: shape.into(),
            strides,
            offset: self.offset,
        })
    }

    /// The slice at `index` along `axis`, which the result no longer has.
    #[must_use]
    pub fn pick(&self, axis: usize, index: usize) -> Self {
        let mut picked = self.clone();
        picked.shape.remove(axis);
        let stride = picked.strides.remove(axis);
        picked.offset = (self.offset.cast_signed() + stride * index.cast_signed()).cast_unsigned();
        picked
    }

    /// This layout with `axis` moved to the end.
    pub(crate) fn axis_last(&self, axis: usize) -> Self {
        let mut moved = self.clone();
        let (dim, stride) = (moved.shape.remove(axis), moved.strides.remove(axis));
        moved.shape.push(dim);
        moved.strides.push(stride);
        moved
    }

    /// The order NumPy's iterator visits the axes in: by decreasing step, so the walk follows memory.
    pub(crate) fn memory_order(&self) -> SmallVec<[usize; 4]> {
        let mut axes: SmallVec<[usize; 4]> = (0..self.ndim()).collect();
        axes.sort_by_key(|axis| Reverse(self.strides[*axis].unsigned_abs()));
        axes
    }

    /// The axis lengths after merging each group of axes that walks the buffer in even steps:
    /// one length when the elements, in C order, are a single run.
    pub(crate) fn runs(&self) -> Dims {
        let mut runs = Dims::new();
        // An empty layout has no runs, and its other axes can be too long to multiply.
        if self.size() == 0 {
            return runs;
        }
        let mut inner: Option<(isize, usize)> = None;
        for (stride, dim) in self.strides.iter().zip(&self.shape).rev().filter(|(_, dim)| **dim != 1) {
            inner = match inner {
                Some((step, len)) if *stride == step * len.cast_signed() => Some((step, len * dim)),
                Some((_, len)) => {
                    runs.push(len);
                    Some((*stride, *dim))
                }
                None => Some((*stride, *dim)),
            };
        }
        runs.extend(inner.map(|(_, len)| len));
        runs.reverse();
        runs
    }

    /// The axis NumPy's reductions run their inner loop along: the one with the smallest step.
    pub(crate) fn inner_axis(&self) -> Option<usize> {
        // An axis of length one takes no steps, so it never hosts the loop.
        (0..self.ndim())
            .rev()
            .filter(|axis| self.shape[*axis] != 1)
            .min_by_key(|axis| self.strides[*axis].unsigned_abs())
            .or(self.ndim().checked_sub(1))
    }

    /// This layout without its first `count` axes, each of which must have length one.
    pub(crate) fn without_leading(&self, count: usize) -> Self {
        Self {
            shape: self.shape[count..].into(),
            strides: self.strides[count..].into(),
            offset: self.offset,
        }
    }

    /// The same elements seen with `shape`, when it holds as many and that needs no copy.
    #[must_use]
    pub fn reshaped(&self, shape: Dims) -> Option<Self> {
        if Self::checked_size(&shape).ok()? != self.size() {
            return None;
        }
        let range = self.contiguous_range()?;
        let mut layout = Self::contiguous(shape);
        layout.offset = range.start;
        Some(layout)
    }

    /// The layout with its axes in the order `axes`, which must be a permutation of them.
    #[must_use]
    pub fn permuted(&self, axes: &[usize]) -> Self {
        Self {
            shape: axes.iter().map(|axis| self.shape[*axis]).collect(),
            strides: axes.iter().map(|axis| self.strides[*axis]).collect(),
            offset: self.offset,
        }
    }

    /// The layout without its axes of length one.
    #[must_use]
    pub fn squeezed(&self) -> Self {
        let kept = || (0..self.ndim()).filter(|axis| self.shape[*axis] != 1);
        Self {
            shape: kept().map(|axis| self.shape[axis]).collect(),
            strides: kept().map(|axis| self.strides[axis]).collect(),
            offset: self.offset,
        }
    }

    /// The layout with its axes reversed (`.T`).
    #[must_use]
    pub fn transposed(&self) -> Self {
        Self {
            shape: self.shape.iter().rev().copied().collect(),
            strides: self.strides.iter().rev().copied().collect(),
            offset: self.offset,
        }
    }

    /// The shape as NumPy's broadcast errors print it: `(2,3)`, `(4,)`, `()`.
    #[must_use]
    pub fn compact_shape(&self) -> String {
        let mut out = String::new();
        write_compact_shape(&mut out, &self.shape);
        out
    }

    /// Builds a layout from already validated parts.
    pub(crate) fn from_parts(shape: Dims, strides: SmallVec<[isize; 4]>, offset: usize) -> Self {
        Self { shape, strides, offset }
    }

    /// The stride of one axis, in elements.
    pub(crate) fn stride(&self, axis: usize) -> isize {
        self.strides[axis]
    }

    /// The stride of each axis, in elements.
    pub(crate) fn strides(&self) -> &[isize] {
        &self.strides
    }
}

/// The shape two operands broadcast to.
pub fn broadcast_shapes(left: &[usize], right: &[usize]) -> NdResult<Dims> {
    let ndim = left.len().max(right.len());
    let mut shape: Dims = smallvec![1; ndim];
    for (axis, dim) in shape.iter_mut().enumerate() {
        let a = (axis + left.len()).checked_sub(ndim).map_or(1, |i| left[i]);
        let b = (axis + right.len()).checked_sub(ndim).map_or(1, |i| right[i]);
        *dim = match (a, b) {
            (a, b) if a == b => a,
            (1, b) => b,
            (a, 1) => a,
            _ => return Err(broadcast_error(&[left, right])),
        };
    }
    Ok(shape)
}

/// NumPy's message for operands whose shapes do not broadcast.
pub(crate) fn broadcast_error(shapes: &[&[usize]]) -> NdError {
    let mut message = String::from("operands could not be broadcast together with shapes ");
    for shape in shapes {
        write_compact_shape(&mut message, shape);
        message.push(' ');
    }
    NdError::value(message)
}

/// Writes a shape as NumPy's broadcast errors do: `(2,3)`, `(4,)`, `()`.
fn write_compact_shape(out: &mut String, shape: &[usize]) {
    out.push('(');
    for (axis, dim) in shape.iter().enumerate() {
        if axis > 0 {
            out.push(',');
        }
        let _ = write!(out, "{dim}");
    }
    if shape.len() == 1 {
        out.push(',');
    }
    out.push(')');
}
