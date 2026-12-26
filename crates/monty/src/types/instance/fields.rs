//! Keep small instances in insertion order without allocating a dictionary.
//! Four values fit inside the instance. The fifth field or a wide ID moves
//! them to separate name and value vectors. At 33 fields the instance uses
//! a dictionary so a linear lookup always examines at most 32 names.

use std::mem;

use monty_types::ResourceTracker;

use super::Instance;
use crate::{
    bytecode::VM,
    exception_private::RunResult,
    heap::{DropWithContext, Heap, HeapId, HeapItem, HeapReadMut, HeapReader},
    intern::{Interns, StringId},
    types::Dict,
    value::{VALUE_SIZE, Value},
};

const INLINE: usize = 4;
const LIMIT: usize = 32;

/// Preserve the original `A` key on dumps that store a full attribute dict.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum Fields {
    #[serde(rename = "I")]
    Inline {
        #[serde(rename = "L")]
        len: u8,
        #[serde(rename = "K")]
        names: [u16; INLINE],
        #[serde(rename = "V")]
        values: [Value; INLINE],
    },
    #[serde(rename = "S")]
    Spilled {
        #[serde(rename = "K")]
        names: Vec<StringId>,
        #[serde(rename = "V")]
        values: Vec<Value>,
    },
    #[serde(rename = "A")]
    General(Box<Dict>),
}

#[inline]
fn narrow(key: StringId) -> Option<u16> {
    u16::try_from(key.raw()).ok()
}

impl Fields {
    pub(super) fn new(attrs: Dict) -> Self {
        if attrs.is_empty() {
            Self::Inline {
                len: 0,
                names: [0; INLINE],
                values: [const { Value::Undefined }; INLINE],
            }
        } else {
            Self::General(Box::new(attrs))
        }
    }

    pub(crate) fn dict(&self) -> Option<&Dict> {
        if let Self::General(dict) = self {
            Some(dict)
        } else {
            None
        }
    }

    pub(crate) fn dict_mut(&mut self) -> Option<&mut Dict> {
        if let Self::General(dict) = self {
            Some(dict)
        } else {
            None
        }
    }

    /// The initialized prefix is the only part visible to Python and the GC.
    pub(super) fn values(&self) -> &[Value] {
        match self {
            Self::Inline { len, values, .. } => &values[..usize::from(*len)],
            Self::Spilled { values, .. } => values,
            Self::General(_) => &[],
        }
    }

    fn name_at(&self, i: usize) -> StringId {
        match self {
            Self::Inline { names, .. } => StringId::from_index(names[i]),
            Self::Spilled { names, .. } => names[i],
            Self::General(_) => unreachable!(),
        }
    }

    #[inline]
    fn get(&self, key: StringId, heap: &Heap, interns: &Interns) -> Option<&Value> {
        match self {
            Self::Inline { len, names, values } => {
                let i = names[..usize::from(*len)]
                    .iter()
                    .position(|&k| StringId::from_index(k) == key)?;
                Some(&values[i])
            }
            Self::Spilled { names, values } => {
                let i = names.iter().position(|&k| k == key)?;
                values.get(i)
            }
            Self::General(dict) => dict.get_by_interned(key, heap, interns),
        }
    }

    /// Grow to eight slots on the fifth field or a name outside the inline range.
    /// The caller checks the allocation before we move any live references.
    fn spill(&mut self) {
        let Self::Inline { len, names, values } = self else {
            unreachable!()
        };
        let len = usize::from(*len);
        let mut wide = Vec::with_capacity(INLINE * 2);
        let mut moved = Vec::with_capacity(INLINE * 2);
        wide.extend(names[..len].iter().copied().map(StringId::from_index));
        moved.extend(values[..len].iter_mut().map(|v| mem::replace(v, Value::Undefined)));
        *self = Self::Spilled {
            names: wide,
            values: moved,
        };
    }

    pub(super) fn release(&mut self, stack: &mut Vec<HeapId>) {
        let items: &mut [Value] = match self {
            Self::Inline { len, values, .. } => &mut values[..usize::from(*len)],
            Self::Spilled { values, .. } => values,
            Self::General(dict) => return dict.py_dec_ref_ids(stack),
        };
        for item in items {
            item.py_dec_ref_ids(stack);
        }
    }
}

impl Instance {
    /// Probe a compiled name without converting it back to text.
    #[inline]
    pub(crate) fn field(&self, key: StringId, heap: &Heap, interns: &Interns) -> Option<&Value> {
        self.attrs.get(key, heap, interns)
    }

    /// Runtime callers can supply names that have never been interned.
    pub(crate) fn field_by_name(&self, name: &str, heap: &Heap, interns: &Interns) -> Option<&Value> {
        if let Some(dict) = self.attrs.dict() {
            dict.get_by_str(name, heap, interns)
        } else {
            self.attrs.get(interns.get_string_id_by_name(name)?, heap, interns)
        }
    }

    fn pair_at(&self, i: usize, heap: &HeapReader<'_>) -> (StringId, Value) {
        (self.attrs.name_at(i), self.attrs.values()[i].clone_with_heap(heap))
    }

    /// Retain the names and values across recursive export, which can mutate this instance.
    pub(crate) fn snapshot_fields(&self, heap: &HeapReader<'_>) -> Vec<(Value, Value)> {
        if let Some(dict) = self.attrs.dict() {
            dict.iter()
                .map(|(k, v)| (k.clone_with_heap(heap), v.clone_with_heap(heap)))
                .collect()
        } else {
            (0..self.attrs.values().len())
                .map(|i| {
                    let (id, value) = self.pair_at(i, heap);
                    (Value::InternString(id), value)
                })
                .collect()
        }
    }
}

impl<'h> HeapReadMut<'h, Instance> {
    /// Build the complete replacement first. On allocation failure the old fields remain intact.
    pub(crate) fn materialize(&self, vm: &mut VM<'h>) -> RunResult<()> {
        let fields = &self.get(vm.heap).attrs;
        if fields.dict().is_some() {
            return Ok(());
        }
        vm.heap.tracker().check_allocation(size_of::<Dict>())?;
        let mut dict = Box::new(Dict::new());
        for i in 0..fields.values().len() {
            let (key, value) = self.get(vm.heap).pair_at(i, vm.heap);
            if let Err(e) = dict.set_new_interned(key, value, vm) {
                (*dict).drop_with(vm);
                return Err(e);
            }
        }
        match mem::replace(&mut self.get_mut(vm.heap).attrs, Fields::General(dict)) {
            Fields::Inline { values, .. } => values.drop_with(vm),
            Fields::Spilled { values, .. } => values.drop_with(vm),
            Fields::General(_) => unreachable!(),
        }
        Ok(())
    }

    /// Existing inline keys must still update in place when all four slots are occupied.
    pub(crate) fn write_field(&self, name: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Value::InternString(key) = &name {
            let fields = &mut self.get_mut(vm.heap).attrs;
            if let Fields::Inline { len, names, values } = fields {
                let n = usize::from(*len);
                if let Some(k) = narrow(*key) {
                    if let Some(i) = names[..n].iter().position(|&id| id == k) {
                        return Ok(Some(mem::replace(&mut values[i], value)));
                    }
                    if n < INLINE {
                        names[n] = k;
                        values[n] = value;
                        *len += 1;
                        return Ok(None);
                    }
                }
                let bytes = 2 * INLINE * (size_of::<StringId>() + VALUE_SIZE);
                if let Err(e) = vm.heap.tracker().check_pending_allocation(bytes) {
                    value.drop_with(vm);
                    return Err(e.into());
                }
                self.get_mut(vm.heap).attrs.spill();
            }
            if let Fields::Spilled { names, values } = &mut self.get_mut(vm.heap).attrs {
                if let Some(i) = names.iter().position(|&id| id == *key) {
                    return Ok(Some(mem::replace(&mut values[i], value)));
                }
                if names.len() < LIMIT {
                    let bytes = ResourceTracker::growth_bytes(names.len(), names.capacity(), size_of::<StringId>())
                        + ResourceTracker::growth_bytes(values.len(), values.capacity(), VALUE_SIZE);
                    if let Err(e) = vm.heap.tracker().check_pending_allocation(bytes) {
                        value.drop_with(vm);
                        return Err(e.into());
                    }
                    let Fields::Spilled { names, values } = &mut self.get_mut(vm.heap).attrs else {
                        unreachable!()
                    };
                    names.push(*key);
                    values.push(value);
                    return Ok(None);
                }
            }
        }
        if let Err(e) = self.materialize(vm) {
            [name, value].drop_with(vm);
            return Err(e);
        }
        self.attrs_mut().set(name, value, vm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_key_boundaries() {
        let last = StringId::from_raw(65_535);
        let wide = StringId::from_raw(65_536);
        assert_eq!(narrow(last).map(StringId::from_index), Some(last));
        assert_eq!(narrow(wide), None);
        let mut fields = Fields::Inline {
            names: [0, 7, 42, narrow(last).unwrap()],
            values: [Value::Int(1), Value::Int(2), Value::Int(3), Value::Int(4)],
            len: 4,
        };
        fields.spill();
        assert_eq!(fields.name_at(0), StringId::from_raw(0));
        assert_eq!(fields.name_at(3), last);
        assert!(matches!(
            fields.values(),
            [Value::Int(1), Value::Int(2), Value::Int(3), Value::Int(4)]
        ));
    }
}
