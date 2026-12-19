//! Reference counting and cycle collection over a minimal payload type.

use monty_heap::{Heap, HeapEntry, HeapId, HeapObject, HeapObjectRead, HeapPtr, HeapReader, StableHeap};
use monty_types::ResourceTracker;
use serde::{Deserialize, Serialize};

/// A permanent leaf at id 0, then lists of owned child ids.
#[derive(Debug, Serialize, Deserialize)]
enum Node {
    Leaf,
    List(Vec<HeapId>),
}

enum NodeRead<'a> {
    Leaf,
    List(HeapObjectRead<'a, Vec<HeapId>>),
}

/// Records the hook calls so tests can check weak-state maintenance.
#[derive(Debug, Default)]
struct Hooks {
    freed: Vec<HeapId>,
    restored: Vec<HeapId>,
}

impl HeapObject for Node {
    type Extra = Hooks;
    type Read<'a> = NodeRead<'a>;

    fn initial_entries() -> Vec<Self> {
        vec![Self::Leaf]
    }

    #[expect(unsafe_code, reason = "projects the payload of the variant it matched")]
    fn read<'a>(ptr: HeapPtr<'a, Self>, id: HeapId, reader: &HeapReader<'a, Self>) -> NodeRead<'a> {
        match ptr.data(reader) {
            Self::Leaf => NodeRead::Leaf,
            // SAFETY: `children` is the payload of the variant `data()` holds.
            Self::List(children) => NodeRead::List(unsafe { ptr.project(id, reader, children) }),
        }
    }

    fn is_gc_tracked(&self) -> bool {
        matches!(self, Self::List(_))
    }

    fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Self::List(children) = self {
            children.iter().copied().for_each(&mut on_child);
        }
    }

    fn dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Self::List(children) = self {
            stack.append(children);
        }
    }

    fn on_free(&mut self, extra: &mut Hooks, id: HeapId) {
        extra.freed.push(id);
    }

    fn on_restore(&mut self, extra: &mut Hooks, id: HeapId) {
        extra.restored.push(id);
    }
}

const LEAF: HeapId = HeapId::from_index(0);

fn with<R>(heap: &mut Heap<Node>, f: impl FnOnce(&mut HeapReader<'_, Node>) -> R) -> R {
    HeapReader::with(heap, &ResourceTracker::default(), &mut (), |reader, ()| f(reader))
}

fn dec_ref(heap: &mut Heap<Node>, id: HeapId) {
    with(heap, |reader| reader.dec_ref(id));
}

#[expect(
    clippy::redundant_closure_for_method_calls,
    reason = "the method path is not general over the reader's brand"
)]
fn collect(heap: &mut Heap<Node>) -> usize {
    with(heap, |reader| reader.collect_cycles())
}

fn is_alive(heap: &Heap<Node>, id: HeapId) -> bool {
    heap.entries().iter().any(|(other, _)| other == id)
}

/// Makes `from` own one more reference to each of `to`.
fn link(heap: &mut Heap<Node>, from: HeapId, to: &[HeapId]) {
    for &id in to {
        heap.inc_ref(id);
    }
    let Node::List(children) = heap.get_mut(from) else {
        unreachable!("links only start from lists")
    };
    children.extend_from_slice(to);
}

/// A one-element list holding itself: refcount 2 (allocation + self-edge).
fn self_cycle(heap: &mut Heap<Node>) -> HeapId {
    let id = heap.allocate(Node::List(vec![]));
    link(heap, id, &[id]);
    id
}

/// `P → [A, A, A]` and `A → [P]`: refcounts 2 and 4.
fn dup_child_cycle(heap: &mut Heap<Node>) -> (HeapId, HeapId) {
    let p = heap.allocate(Node::List(vec![]));
    let a = heap.allocate(Node::List(vec![]));
    link(heap, p, &[a, a, a]);
    link(heap, a, &[p]);
    (p, a)
}

#[test]
fn isolated_cycle_is_collected() {
    let mut heap = Heap::new(16);
    let id = self_cycle(&mut heap);
    dec_ref(&mut heap, id);
    assert_eq!(heap.purple_count(), 1);
    assert_eq!(collect(&mut heap), 1);
    assert!(!is_alive(&heap, id));
    assert_eq!(heap.purple_count(), 0);
    assert_eq!(heap.extra().freed, [id]);
}

/// A reference held only on the Rust stack keeps a cycle alive: its refcount unit
/// is not accounted for by any in-cycle edge.
#[test]
fn stack_rooted_cycle_survives_collection() {
    let mut heap = Heap::new(16);
    let id = self_cycle(&mut heap);
    heap.inc_ref(id);
    dec_ref(&mut heap, id);
    assert_eq!(heap.purple_count(), 1);
    assert_eq!(collect(&mut heap), 0);
    assert!(is_alive(&heap, id));

    dec_ref(&mut heap, id);
    assert_eq!(heap.purple_count(), 1);
    assert_eq!(collect(&mut heap), 1);
    assert!(!is_alive(&heap, id));
}

/// A live read guard counts as an external reference.
#[test]
fn guarded_cycle_survives_collection() {
    let mut heap = Heap::new(16);
    let id = self_cycle(&mut heap);
    with(&mut heap, |reader| {
        let NodeRead::List(guard) = reader.read(id) else {
            unreachable!()
        };
        reader.dec_ref(id);
        assert_eq!(reader.collect_cycles(), 0);
        assert_eq!(guard.get(reader), &[id]);
        drop(guard);
        reader.inc_ref(id);
        reader.dec_ref(id);
        assert_eq!(reader.collect_cycles(), 1);
    });
    assert!(!is_alive(&heap, id));
}

/// Duplicate edges must be decremented per edge but walked once.
#[test]
fn duplicate_child_edges_are_collected() {
    let mut heap = Heap::new(16);
    let (p, a) = dup_child_cycle(&mut heap);
    dec_ref(&mut heap, p);
    dec_ref(&mut heap, a);
    assert_eq!(heap.purple_count(), 2);
    assert_eq!(collect(&mut heap), 2);
    assert!(!is_alive(&heap, p));
    assert!(!is_alive(&heap, a));
}

/// Resurrection must restore exactly the refcounts `MarkGray` removed, or dropping
/// the pin afterwards leaks the cycle.
#[test]
fn resurrected_cycle_collects_after_pin_dropped() {
    let mut heap = Heap::new(16);
    let (p, a) = dup_child_cycle(&mut heap);
    heap.inc_ref(p);
    dec_ref(&mut heap, p);
    dec_ref(&mut heap, a);
    assert_eq!(collect(&mut heap), 0);
    assert!(is_alive(&heap, p) && is_alive(&heap, a));

    dec_ref(&mut heap, p);
    assert_eq!(collect(&mut heap), 2);
    assert!(!is_alive(&heap, p));
    assert!(!is_alive(&heap, a));
}

#[test]
fn permanent_entry_survives_collection() {
    let mut heap = Heap::new(16);
    assert!(heap.is_permanent(LEAF));
    heap.inc_ref(LEAF);
    dec_ref(&mut heap, LEAF);
    collect(&mut heap);
    assert!(is_alive(&heap, LEAF));
}

/// Freeing a long chain uses a work stack, not recursion.
#[test]
fn deep_chain_frees_without_recursion() {
    let mut heap = Heap::new(16);
    let mut head = heap.allocate(Node::List(vec![]));
    let first = head;
    for _ in 0..100_000 {
        let next = heap.allocate(Node::List(vec![head]));
        head = next;
    }
    dec_ref(&mut heap, head);
    assert!(!is_alive(&heap, first));
    assert_eq!(heap.entries().iter().count(), 1);
}

/// A pending candidate must stay pending through a dump, or a cycle that became
/// garbage just before the snapshot would leak.
#[test]
fn pending_candidate_round_trips() {
    let mut heap = Heap::new(16);
    let id = self_cycle(&mut heap);
    dec_ref(&mut heap, id);
    let bytes = minicbor_serde::to_vec(heap.entries()).expect("serialize");
    let entries: StableHeap<HeapEntry<Node>> = minicbor_serde::from_slice(&bytes).expect("deserialize");
    let mut restored = Heap::restore(
        entries,
        heap.purple_count(),
        heap.get_allocations_since_gc(),
        Hooks::default(),
    )
    .expect("restore");
    assert_eq!(restored.extra().restored, [LEAF, id]);
    assert_eq!(restored.purple_count(), 1);
    assert_eq!(collect(&mut restored), 1);
    assert!(!is_alive(&restored, id));
}

/// Allocating while a guard is live, then reading the new entry, keeps both valid.
#[test]
fn guards_survive_allocation() {
    let mut heap = Heap::new(1);
    let id = heap.allocate(Node::List(vec![LEAF]));
    heap.inc_ref(LEAF);
    with(&mut heap, |reader| {
        let NodeRead::List(guard) = reader.read(id) else {
            unreachable!()
        };
        let (new_id, _) = reader.allocate_with_ptr(Node::List(vec![]));
        for _ in 0..1000 {
            reader.allocate(Node::Leaf);
        }
        assert_eq!(guard.get(reader), &[LEAF]);
        guard.get_mut(reader).push(new_id);
        assert_eq!(guard.get(reader), &[LEAF, new_id]);
    });
}

/// Debug builds catch a projection of a reference outside the entry's payload.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "the field is not part of this entry's payload")]
#[expect(unsafe_code, reason = "breaks the projection contract to exercise the debug check")]
fn projection_rejects_foreign_field() {
    let mut heap = Heap::new(16);
    let id = heap.allocate(Node::List(vec![]));
    with(&mut heap, |reader| {
        let elsewhere: Vec<HeapId> = Vec::new();
        // SAFETY: none: this breaks the contract on purpose, and the debug check panics first.
        let _ = unsafe { reader.read_ptr(id).project(id, reader, &elsewhere) };
    });
}

/// Freeing an entry with a live guard is refused.
#[test]
#[should_panic(expected = "active reader")]
fn freeing_guarded_entry_panics() {
    let mut heap = Heap::new(16);
    let id = heap.allocate(Node::List(vec![]));
    with(&mut heap, |reader| {
        let guard = reader.read(id);
        reader.dec_ref(id);
        drop(guard);
    });
}
