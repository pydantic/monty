# monty-heap

The reference-counted, cycle-collected arena behind [Monty](https://github.com/pydantic/monty)'s sandbox interpreters.
An interpreter supplies its payload type through the `HeapObject` trait; this crate owns storage, reference counts,
typed read handles and cycle collection.

## What's here

- `Heap<D>` — paged entry storage with stable addresses, a free list, and reference counts.
  Entries never move, so read handles stay valid while the heap allocates.
- `HeapReader<'a, D>` — branded, scoped access created only by `HeapReader::with`.
  It holds the resource tracker and is the only way to release references or run the collector.
- `HeapObjectRead`, `HeapReadMut`, `HeapRead` — typed handles into an entry's payload.
  Mutable access goes through `get_mut(&mut HeapReader)`, so the reader serializes it; freeing an entry with a live
  handle panics rather than leaving a dangling pointer.
- Cycle collection — Bacon–Rajan trial deletion with iterative work stacks, so deep object graphs cannot overflow the
  native stack.
- `StableHeap` — the paged storage itself, also used for append-only interner tables.

## The `HeapObject` contract

`HeapObject::for_each_child_id` and `HeapObject::dec_ref_ids` must report every owned reference with its multiplicity.
Over-reporting a child lets the collector or `dec_ref` free an object still in use, leaving dangling `HeapId`s that the reader checks turn into panics; under-reporting leaks it.
`on_free` and `on_restore` maintain any weak indexes the interpreter keeps in `HeapObject::Extra`.

## Safety

This crate holds the `unsafe` code that the interpreters' heap access relies on.
Changes need security review of the invariants documented beside each `unsafe` block.

## Features

- `ref-count-return` — per-entry reference counts and unreachable-entry detection for leak tests.
- `memory-model-checks` — collects on every tracked allocation and tears the heap down on drop.
- `test-hooks` — `disable_gc` / `enable_gc`.
