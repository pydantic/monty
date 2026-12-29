//! A per-session cache of class attribute lookups, keyed by class and name.
//!
//! Reading, writing or calling `obj.name` on an instance otherwise hashes the name into
//! each namespace along the class's MRO, every time. This is the same scheme as CPython's
//! type attribute cache: a small direct-mapped table whose keys are a
//! [`Class::lookup_cache_id`](crate::types::Class::lookup_cache_id) and the name's [`StringId`].

use std::cell::{Cell, OnceCell};

use crate::{
    bytecode::VM,
    heap::{HeapData, HeapId},
    intern::StringId,
    types::TypeRef,
    value::Value,
};

/// Number of slots; a power of two so the index is a shift.
const SLOTS: usize = 256;

/// Maps `(lookup cache id, name)` to the class in the MRO whose namespace defines the
/// name, or to a miss.
///
/// Holds no references. A lookup cache id names one class and is never reused, and an
/// entry is valid only while no class namespace in the session has been written since it
/// was stored, so on a hit the owner is still in the live class's MRO and still defines the name.
/// A write to a base must invalidate lookups cached on its subclasses, and bases do not know
/// their subclasses, so any class write invalidates every entry (see [`Self::invalidate`]).
/// Lives in the session's `ExecutionState`, so it outlives each turn's VM, and is never dumped.
#[derive(Debug, Default)]
pub(crate) struct ClassLookupCache {
    /// Allocated on first use, so runs without attribute lookups pay nothing.
    /// Cells let `&VM` lookups fill the cache.
    slots: OnceCell<Box<[Cell<Option<Slot>>]>>,
    /// Counts class namespace writes in the session; an entry is valid only at the epoch it
    /// was stored in. Per session, so other interpreters in the process never invalidate it.
    epoch: Cell<u64>,
}

impl ClassLookupCache {
    /// Invalidates every cached lookup, after a write to any class namespace in the session.
    pub fn invalidate(&self) {
        self.epoch.set(self.epoch.get() + 1);
    }

    /// Looks up `name` through `class_id`'s MRO, as `Class::lookup` does.
    ///
    /// A hit costs one namespace probe for a found name and none for a missing one,
    /// whatever the MRO depth.
    pub fn lookup<'v>(&self, class_id: HeapId, name: StringId, vm: &'v VM<'_>) -> Option<&'v Value> {
        let HeapData::Class(class) = vm.heap.get(class_id) else {
            return None;
        };
        let name_str = vm.interns.get_str(name);
        let class_key = class.lookup_cache_id();
        let epoch = self.epoch.get();
        let slot =
            &self.slots.get_or_init(|| (0..SLOTS).map(|_| Cell::new(None)).collect())[slot_index(class_key, name)];
        if let Some(hit) = slot.get()
            && hit.class_key == class_key
            && hit.name == name
            && hit.epoch == epoch
        {
            return hit.owner.and_then(|owner| match vm.heap.get(owner) {
                HeapData::Class(owner) => owner.namespace().get_by_str(name_str, vm.heap, vm.interns),
                _ => None,
            });
        }
        let found = class
            .namespace()
            .get_by_str(name_str, vm.heap, vm.interns)
            .map(|value| (class_id, value))
            .or_else(|| {
                class.ancestors().iter().find_map(|ancestor| match ancestor {
                    TypeRef::Class(id) => match vm.heap.get(*id) {
                        HeapData::Class(base) => base
                            .namespace()
                            .get_by_str(name_str, vm.heap, vm.interns)
                            .map(|value| (*id, value)),
                        _ => None,
                    },
                    TypeRef::Native(_) => None,
                })
            });
        slot.set(Some(Slot {
            class_key,
            name,
            epoch,
            owner: found.map(|(owner, _)| owner),
        }));
        found.map(|(_, value)| value)
    }
}

/// Mixes the key into a slot index with a Fibonacci hash.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the shift leaves at most log2(SLOTS) bits"
)]
fn slot_index(class_key: u64, name: StringId) -> usize {
    let key = class_key ^ ((name.index() as u64) << 32);
    let shift = u64::BITS - SLOTS.trailing_zeros();
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> shift) as usize
}

/// One cache entry.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// The [`Class::lookup_cache_id`](crate::types::Class::lookup_cache_id) of the looked-up class.
    class_key: u64,
    name: StringId,
    /// The class namespace epoch when the entry was stored.
    epoch: u64,
    /// The class whose namespace defines the name, or `None` for a miss.
    owner: Option<HeapId>,
}
