//! Writing elements into existing storage, for `a[key] = value` and in-place operators on views.

use std::mem;

use arrow_buffer::{ArrowNativeType, ScalarBuffer};

use crate::{
    array::{ArrayView, Elem},
    elementwise::{Operand, Side},
    error::{Budget, NdError, NdResult},
    index::check_mask_shape,
    layout::Layout,
    storage::Storage,
};

/// Stores `source` in the elements of `storage` that `layout` addresses, converting to the
/// storage's dtype and broadcasting to the layout's shape.
///
/// `source` must not borrow `storage`, so an overlapping assignment copies its source first.
pub fn assign(storage: &mut Storage, layout: &Layout, source: Operand<'_>, budget: Budget<'_>) -> NdResult<()> {
    match storage {
        Storage::Bool(data) => write(data, layout, source, budget),
        Storage::Int64(data) => write(data, layout, source, budget),
        Storage::Float64(data) => write(data, layout, source, budget),
    }
}

/// Stores `source` in the elements `layout` addresses for which `mask` is true (`a[mask] = value`).
///
/// An array source supplies one value per true element, in C order.
pub fn assign_where(
    storage: &mut Storage,
    layout: &Layout,
    mask: ArrayView<'_>,
    source: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<()> {
    check_mask_shape(layout.shape(), mask.shape())?;
    match storage {
        Storage::Bool(data) => write_where(data, layout, mask, source, budget),
        Storage::Int64(data) => write_where(data, layout, mask, source, budget),
        Storage::Float64(data) => write_where(data, layout, mask, source, budget),
    }
}

fn write<T: Elem + ArrowNativeType>(
    data: &mut ScalarBuffer<T>,
    layout: &Layout,
    source: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<()> {
    let values = load_source::<T>(source, layout.shape(), budget)?;
    with_elements(data, budget, |elements| {
        let mut next = 0;
        layout.for_each_run(|start, stride, len| {
            match &values {
                Side::One(value) if stride == 1 => elements[start..start + len].fill(*value),
                Side::Many(values) if stride == 1 => {
                    elements[start..start + len].copy_from_slice(&values[next..next + len]);
                }
                _ => {
                    let mut position = start.cast_signed();
                    for index in next..next + len {
                        elements[position.cast_unsigned()] = values.get(index);
                        position += stride;
                    }
                }
            }
            next += len;
        });
    })
}

fn write_where<T: Elem + ArrowNativeType>(
    data: &mut ScalarBuffer<T>,
    layout: &Layout,
    mask: ArrayView<'_>,
    source: Operand<'_>,
    budget: Budget<'_>,
) -> NdResult<()> {
    let mask = mask.load::<u8>(budget)?;
    let count = mask.iter().map(|keep| usize::from(*keep != 0)).sum::<usize>();
    let values = match source {
        Operand::Array(view) if view.size() != 1 && view.size() != count => {
            return Err(NdError::value(format!(
                "NumPy boolean array indexing assignment cannot assign {} input values to the {count} output values where the mask is true",
                view.size()
            )));
        }
        Operand::Array(view) if view.size() == count && view.shape().len() > 1 => {
            return Err(NdError::unsupported(
                "assigning an array with more than one dimension through a boolean index is not supported",
            ));
        }
        source => load_source::<T>(source, &[count], budget)?,
    };
    with_elements(data, budget, |elements| {
        let mut next = 0;
        let mut flags = mask.iter();
        layout.for_each_position(|position| {
            if flags.next().is_some_and(|keep| *keep != 0) {
                elements[position] = values.get(next);
                next += 1;
            }
        });
    })
}

/// `source` as `T`, broadcast to `shape`; leading axes of length one are dropped first, as NumPy does.
fn load_source<'a, T: Elem>(source: Operand<'a>, shape: &[usize], budget: Budget<'_>) -> NdResult<Side<'a, T>> {
    if let Operand::Array(view) = source
        && view.size() != 1
    {
        let extra = view.shape().len().saturating_sub(shape.len());
        let (leading, kept) = view.shape().split_at(extra);
        let fits = leading.iter().all(|dim| *dim == 1)
            && kept.len() <= shape.len()
            && kept
                .iter()
                .rev()
                .zip(shape.iter().rev())
                .all(|(from, to)| from == to || *from == 1);
        if !fits {
            return Err(NdError::value(format!(
                "could not broadcast input array from shape {} into shape {}",
                view.layout().compact_shape(),
                Layout::contiguous(shape.into()).compact_shape()
            )));
        }
        if extra > 0 {
            let layout = view.layout().without_leading(extra).broadcast_to(shape)?;
            return view.load_as(&layout, budget).map(Side::Many);
        }
    }
    Side::load(source, shape, budget)
}

/// Runs `edit` on the buffer's elements, which costs no copy while the buffer is unshared.
fn with_elements<T: ArrowNativeType>(
    data: &mut ScalarBuffer<T>,
    budget: Budget<'_>,
    edit: impl FnOnce(&mut [T]),
) -> NdResult<()> {
    let mut elements = match mem::take(data).into_inner().into_vec::<T>() {
        Ok(elements) => elements,
        Err(shared) => {
            let shared = ScalarBuffer::<T>::from(shared);
            if let Err(error) = budget.reserve::<T>(shared.len()) {
                *data = shared;
                return Err(error);
            }
            shared.to_vec()
        }
    };
    edit(&mut elements);
    *data = elements.into();
    Ok(())
}
