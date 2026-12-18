//! Per-run string cache for `json.loads()`.
//!
//! This cache deduplicates repeated strings of 16–64 UTF-8 bytes across
//! `json.loads()` calls within one execution. Shorter strings are interned or
//! stored inline. Cache hits return a `clone_with_heap` of the existing `Value`.
//!
//! The design is modelled on jiter's `PyStringCache`: a fixed-capacity
//! fully-associative cache with linear probing and no eviction (when all probe
//! slots are occupied, the string is allocated without caching). The cache is
//! lazily initialized so programs that never call `json.loads()` pay zero cost.
//!
//! The cache lives on the [`VM`] and is scoped to a single execution run. It
//! is cleaned up when the VM is dropped; cached values stay alive across cycle
//! collections because each `Value::Ref` keeps the entry's refcount above zero,
//! and trial deletion treats non-zero refcount as proof of liveness.

use std::{iter, mem};

use ahash::RandomState;

use crate::{
    heap::{ContainsHeap, DropWithContext, HeapReader},
    value::Value,
};

/// Number of slots in the cache.
///
/// Must be a power of two so the compiler can convert modulo to a bitwise AND.
const CAPACITY: usize = 16_384;

/// Minimum string length eligible for caching.
///
/// Shorter strings use reserved IDs or inline storage.
const MIN_LEN: usize = 16;

/// Maximum string length eligible for caching.
///
/// Very long strings rarely repeat and would waste cache space.
const MAX_LEN: usize = 64;

/// Entry in the string cache: `(hash, raw string, allocated Value)`.
type CacheEntry = Option<(u64, Box<str>, Value)>;

/// Lazily-initialized string cache for `json.loads()`.
///
/// Wraps an `Option<CacheInner>` so the backing array is only allocated on the
/// first eligible string, and programs that never parse JSON pay nothing.
///
/// # Lifecycle
///
/// - Created as empty (`None`) when the VM starts.
/// - Backing storage allocated on the first `get_or_allocate` call with an
///   eligible string (16–64 bytes).
/// - Persists across multiple `json.loads()` calls within the same run.
/// - Cleaned up when the VM is dropped via [`drop_all`](Self::drop_all).
/// - Cached values keep themselves alive via the refcount on each cached
///   `Value::Ref`; the trial-deletion cycle collector treats any non-zero
///   refcount as proof of liveness, so no explicit root walk is required.
#[derive(Default)]
pub(crate) struct JsonStringCache {
    inner: Option<CacheInner>,
}

/// Backing storage: a fixed-size array of cache entries plus a hash builder.
struct CacheInner {
    entries: Box<[CacheEntry; CAPACITY]>,
    hash_builder: RandomState,
}

impl JsonStringCache {
    /// Looks up `s` in the cache. On hit, returns a cloned `Value` (with its
    /// refcount incremented). On miss, allocates the string on the heap, stores
    /// a clone in the cache, and returns the original.
    ///
    /// Strings shorter than [`MIN_LEN`] or longer than [`MAX_LEN`] bypass the
    /// cache entirely and are allocated directly.
    ///
    /// The backing array is allocated lazily on the first eligible string.
    pub fn get_or_allocate(&mut self, s: String, heap: &HeapReader<'_>) -> Value {
        let len = s.len();
        if !(MIN_LEN..=MAX_LEN).contains(&len) {
            return Value::from_str(s, heap.heap());
        }

        // drop-lint: ignore call &mut std::option::Option<modules::json::string_cache::CacheInner> — TODO: triage refcount finding.
        let inner = self.inner.get_or_insert_with(CacheInner::new);
        inner.get_or_allocate(s, heap)
    }

    /// Drops all cached values, decrementing their refcounts.
    ///
    /// Called during `VM::drop()` before the heap is torn down.
    pub fn drop_all(&mut self, heap: &mut impl ContainsHeap) {
        mem::take(self).drop_with(heap);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for JsonStringCache {
    fn drop_with(self, heap: &mut C) {
        let Self { inner } = self;
        if let Some(mut inner) = inner {
            for entry in &mut *inner.entries {
                if let Some((_, _, value)) = entry.take() {
                    value.drop_with(heap);
                }
            }
            // drop-lint: ignore drop modules::json::string_cache::CacheInner — TODO: triage refcount finding.
        }
    }
}

impl CacheInner {
    /// Creates a new cache with zeroed entries.
    ///
    /// Uses `iter::repeat_with().collect()` to avoid allocating the large array
    /// on the stack (see jiter PR #239).
    fn new() -> Self {
        Self {
            entries: iter::repeat_with(|| None)
                .take(CAPACITY)
                .collect::<Vec<_>>()
                .into_boxed_slice()
                .try_into()
                .expect("Vec length equals CAPACITY"),
            hash_builder: RandomState::default(),
        }
    }

    /// Looks up `s` in the cache. On hit, returns a cloned `Value`. On miss,
    /// allocates on the heap and inserts into the cache.
    fn get_or_allocate(&mut self, s: String, heap: &HeapReader<'_>) -> Value {
        let hash = self.hash_builder.hash_one(s.as_str());
        // Truncation is intentional — we only need the low bits for indexing.
        #[expect(clippy::cast_possible_truncation)]
        let primary = hash as usize & (CAPACITY - 1);

        // Linear probe up to 5 contiguous slots, wrapping around the table end.
        for offset in 0..5 {
            let index = (primary + offset) & (CAPACITY - 1);
            let entry = &mut self.entries[index];
            match entry {
                Some((entry_hash, cached_str, cached_value)) => {
                    if *entry_hash == hash && **cached_str == *s {
                        return cached_value.clone_with_heap(heap);
                    }
                }
                None => {
                    // Empty slot — allocate and insert.
                    return self.insert_at(index, hash, s, heap);
                }
            }
        }
        // All 5 probe slots occupied — allocate without caching.
        Value::from_str(s, heap.heap())
    }

    /// Allocates `s` on the heap, stores a clone in `entries[index]`, and
    /// returns the original `Value`.
    fn insert_at(&mut self, index: usize, hash: u64, s: String, heap: &HeapReader<'_>) -> Value {
        let key = s.clone().into_boxed_str();
        let value = Value::from_str(s, heap.heap());
        let cached = value.clone_with_heap(heap);
        // drop-lint: ignore transfer std::option::Option<(u64, std::boxed::Box<str>, value::Value)> — The clone moves into a vacant slot in the guarded cache.
        self.entries[index] = Some((hash, key, cached));
        value
    }
}

#[cfg(test)]
mod tests {
    use monty_types::ResourceTracker;

    use super::*;
    use crate::{heap::TrackedHeap, types::HeapStr, value::Value};

    #[test]
    fn inline_strings_bypass_the_cache() {
        let mut cache = JsonStringCache::default();
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());

        heap.with(&mut (), |reader, ()| {
            let value = cache.get_or_allocate("123456789012345".to_owned(), reader);
            assert!(matches!(value, Value::InlineString(_)));
        });

        assert!(cache.inner.is_none());
    }

    #[test]
    fn sixteen_byte_strings_use_the_cache() {
        let mut cache = JsonStringCache::default();
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());

        heap.with(&mut (), |reader, ()| {
            let first = cache.get_or_allocate("1234567890123456".to_owned(), reader);
            let second = cache.get_or_allocate("1234567890123456".to_owned(), reader);
            assert!(matches!((&first, &second), (Value::Ref(a), Value::Ref(b)) if a == b));
            first.drop_with(reader);
            second.drop_with(reader);
        });
        assert!(cache.inner.is_some());
        cache.drop_all(&mut heap);
    }

    #[test]
    fn full_probe_window_allocates_without_caching() {
        let mut cache = JsonStringCache {
            inner: Some(CacheInner::new()),
        };
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());

        heap.with(&mut (), |reader, ()| {
            let key = "cache probe overflow";
            let inner = cache.inner.as_mut().unwrap();
            let hash = inner.hash_builder.hash_one(key);
            let primary = usize::try_from(hash % u64::try_from(CAPACITY).unwrap()).unwrap();
            for offset in 0..5 {
                let occupied = format!("occupied probe slot {offset}");
                let hash = inner.hash_builder.hash_one(occupied.as_str());
                let index = (primary + offset) & (CAPACITY - 1);
                inner.insert_at(index, hash, occupied, reader).drop_with(reader);
            }

            let first = cache.get_or_allocate(key.to_owned(), reader);
            let second = cache.get_or_allocate(key.to_owned(), reader);
            let id = first.ref_id().unwrap();
            assert_ne!(id, second.ref_id().unwrap());
            assert_eq!(reader.read_as::<HeapStr>(id).unwrap().get(reader).as_str(), key);
            first.drop_with(reader);
            second.drop_with(reader);
        });
        cache.drop_all(&mut heap);
    }
}
