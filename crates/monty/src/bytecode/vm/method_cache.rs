//! A global cache of user-class method lookups, keyed by class version and name.
//!
//! `obj.method(...)` on an instance otherwise hashes the method name into each
//! namespace along the class's MRO on every call. This is the same scheme as
//! CPython's type attribute cache: a small direct-mapped table whose keys are a
//! [`Class::version`](crate::types::Class::version) tag and the name's [`StringId`].

use crate::{
    bytecode::VM,
    heap::HeapId,
    intern::{FunctionId, StringId},
    types::{class::namespace_epoch, instance::is_method_value},
    value::Value,
};

/// Number of slots; a power of two so the index is a shift.
const SLOTS: usize = 256;

/// Maps `(class version, name)` to the method that name resolves to through the MRO.
///
/// Holds no references. A class version names one class and is never reused,
/// and an entry is valid only while no class namespace has been written since
/// it was stored, so a hit implies the receiver's class (and so its MRO) is
/// alive and an ancestor's namespace still owns the method. Only methods are
/// cached, never data attributes or misses. Lives on the VM and is never dumped.
#[derive(Debug, Default)]
pub(crate) struct MethodCache {
    /// Empty until the first insert, so runs without method calls pay nothing.
    slots: Vec<Option<Slot>>,
}

impl MethodCache {
    /// Returns the cached method for `name` on the class tagged `version`.
    #[inline]
    pub fn get(&self, version: u64, name: StringId, vm: &VM<'_>) -> Option<Value> {
        let epoch = namespace_epoch();
        self.slots
            .get(slot_index(version, name))
            .copied()
            .flatten()
            .filter(|slot| slot.version == version && slot.name == name && slot.epoch == epoch)
            .map(|slot| slot.method.to_value(vm))
    }

    /// Records that `name` on the class tagged `version` resolved to `method` at `epoch`.
    ///
    /// `epoch` is the [`namespace_epoch`] read before the lookup, so a namespace
    /// written between the lookup and this insert leaves the entry already stale.
    pub fn insert(&mut self, version: u64, name: StringId, epoch: u64, method: CachedMethod) {
        if self.slots.is_empty() {
            self.slots = vec![None; SLOTS];
        }
        self.slots[slot_index(version, name)] = Some(Slot {
            version,
            name,
            epoch,
            method,
        });
    }
}

/// Mixes the key into a slot index with a Fibonacci hash.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the shift leaves at most log2(SLOTS) bits"
)]
fn slot_index(version: u64, name: StringId) -> usize {
    let key = version ^ ((name.index() as u64) << 32);
    let shift = u64::BITS - SLOTS.trailing_zeros();
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> shift) as usize
}

/// One cache entry.
#[derive(Debug, Clone, Copy)]
struct Slot {
    version: u64,
    name: StringId,
    /// The class namespace epoch when the entry was stored.
    epoch: u64,
    method: CachedMethod,
}

/// A cached method value, stored without a reference count.
#[derive(Debug, Clone, Copy)]
pub(crate) enum CachedMethod {
    /// A plain `def` with no closure or defaults.
    Def(FunctionId),
    /// A heap method value, such as a closure, a function with defaults or a `functools.partial`.
    Heap(HeapId),
}

impl CachedMethod {
    /// Classifies a class member; `None` for anything that does not bind `self`.
    pub fn from_value(value: &Value, vm: &VM<'_>) -> Option<Self> {
        match value {
            Value::DefFunction(id) => Some(Self::Def(*id)),
            Value::Ref(id) if is_method_value(value, vm) => Some(Self::Heap(*id)),
            _ => None,
        }
    }

    /// Returns an owned value for the cached method, taking a new reference.
    fn to_value(self, vm: &VM<'_>) -> Value {
        match self {
            Self::Def(id) => Value::DefFunction(id),
            Self::Heap(id) => {
                vm.heap.inc_ref(id);
                Value::Ref(id)
            }
        }
    }
}
