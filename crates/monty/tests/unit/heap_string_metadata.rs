use monty_types::ResourceTracker;

use super::*;
use crate::{
    defer_drop,
    heap::TrackedHeap,
    run::{Program, SessionTables},
    types::{
        List,
        str::{PyStr, allocate_string_on_heap},
    },
    value::Value,
};

#[test]
fn heap_string_view_survives_collection_of_a_referring_cycle() {
    let mut heap = TrackedHeap::new(16, ResourceTracker::default());
    let mut tables = SessionTables::default();
    Program::for_tests().with_test_vm(&mut heap, &mut tables, |vm| {
        let string = allocate_string_on_heap("é".repeat(128), vm.heap);
        defer_drop!(string, vm);
        let address = string.as_str(vm).unwrap().as_ptr();
        let text = PyStr::from_value(string, vm).unwrap();
        let slice = text.as_str();
        assert_eq!(slice.as_ptr(), address);
        let cycle = Value::allocate(List::new(vec![string.clone_with_heap(vm.heap)]), vm.heap);
        vm.heap
            .read_as::<List>(cycle.ref_id().unwrap())
            .unwrap()
            .append(vm, cycle.clone_with_heap(vm.heap))
            .unwrap();
        cycle.drop_with(vm);
        assert_eq!(vm.heap.collect_cycles(), 1);
        let reused = Value::from_str("another heap string", vm.heap);
        assert_eq!(slice, "é".repeat(128));
        reused.drop_with(vm);
    });
}

fn char_len(value: &HeapStr) -> usize {
    value.checked_char_len(|| Ok::<_, ()>(())).unwrap()
}

#[test]
fn ascii_detection_polls_until_classified() {
    let ascii = HeapStr::new("a".repeat(128 * 1024).into_boxed_str());
    let checks = Cell::new(0);
    assert_eq!(
        ascii.checked_is_ascii(|| {
            checks.set(checks.get() + 1);
            if checks.get() == 2 { Err("deadline") } else { Ok(()) }
        }),
        Err("deadline")
    );
    assert_eq!(ascii.known_char_len(), None);
    assert_eq!(ascii.checked_is_ascii(|| Ok::<_, ()>(())), Ok(true));
    assert_eq!(ascii.checked_is_ascii(|| Err("already classified")), Ok(true));
    assert_eq!(ascii.known_char_len(), Some(128 * 1024));

    let unicode = HeapStr::new("é".repeat(128 * 1024).into_boxed_str());
    let checks = Cell::new(0);
    assert!(
        !unicode
            .checked_is_ascii(|| {
                checks.set(checks.get() + 1);
                Ok::<_, ()>(())
            })
            .unwrap()
    );
    assert_eq!(checks.get(), 1);
    assert_eq!(unicode.known_char_len(), None);
    assert_eq!(unicode.checked_is_ascii(|| Err("already classified")), Ok(false));
}

#[test]
fn ascii_detection_polls_starting_at_one_chunk() {
    let short = HeapStr::new("a".repeat(64 * 1024 - 1).into_boxed_str());
    assert_eq!(short.checked_is_ascii(|| Err("deadline")), Ok(true));

    let full_chunk = HeapStr::new("a".repeat(64 * 1024).into_boxed_str());
    assert_eq!(full_chunk.checked_is_ascii(|| Err("deadline")), Err("deadline"));
    assert_eq!(full_chunk.known_char_len(), None);
}

#[test]
fn interrupted_character_count_is_retried_before_caching() {
    let value = HeapStr::new("a中".repeat(40_000).into_boxed_str());
    let checks = Cell::new(0);
    let interrupted = value.checked_char_len(|| {
        checks.set(checks.get() + 1);
        if checks.get() == 2 { Err("deadline") } else { Ok(()) }
    });
    assert_eq!(interrupted, Err("deadline"));
    assert_eq!(value.known_char_len(), None);
    assert_eq!(value.checked_char_len(|| Ok::<_, ()>(())), Ok(80_000));
    assert_eq!(value.checked_char_len(|| Err("unexpected scan")), Ok(80_000));
}

#[test]
fn ascii_checks_do_not_force_unicode_character_counts() {
    let text = "é".repeat(4096);
    let value = HeapStr::new(text.into_boxed_str());
    assert_eq!(value.char_len.get(), 0);
    assert!(!value.is_ascii());
    assert_eq!(value.char_len.get(), 1);
    assert!(!value.is_ascii());
    assert_eq!(value.char_len.get(), 1);
    assert_eq!(char_len(&value), 4096);
    assert_eq!(value.known_char_len(), Some(4096));
    assert!(!value.is_ascii());

    let ascii = HeapStr::new("a".repeat(4096).into_boxed_str());
    assert!(ascii.is_ascii());
    assert_eq!(ascii.known_char_len(), Some(4096));
    assert_eq!(char_len(&ascii), 4096);
}

#[test]
fn short_heap_strings_do_not_confuse_counts_with_sentinels() {
    for text in ["", "a", "é", "中", "🐍", "ab", "éa", "é🐍"] {
        let count = text.chars().count();
        for value in [
            HeapStr::new(text.into()),
            HeapStr::with_ascii(text.is_ascii(), text.into()),
            HeapStr::with_char_len(text.into(), count),
        ] {
            // Exercise both access orders, including repeated reads of sentinel-sized counts.
            let clone = value.clone();
            for _ in 0..3 {
                assert_eq!(char_len(&value), count, "{text:?}");
                assert_eq!(value.is_ascii(), text.is_ascii(), "{text:?}");
                assert_eq!(clone.is_ascii(), text.is_ascii(), "{text:?}");
                assert_eq!(char_len(&clone), count, "{text:?}");
            }
        }
    }
}

#[test]
fn clones_preserve_metadata_and_snapshots_restart_lazily() {
    let text = "é".repeat(4096);
    let value = HeapStr::with_ascii(false, text.clone().into_boxed_str());
    assert_eq!(value.char_len.get(), 1);
    let clone = value.clone();
    assert_eq!(clone.char_len.get(), 1);
    assert_eq!(char_len(&clone), 4096);
    assert_eq!(value.char_len.get(), 1);
    assert_eq!(char_len(&value), 4096);

    let encoded = minicbor_serde::to_vec(&value).unwrap();
    assert_eq!(encoded, minicbor_serde::to_vec(&text).unwrap());
    let restored: HeapStr = minicbor_serde::from_slice(&encoded).unwrap();
    assert_eq!(restored.char_len.get(), 0);
    assert_eq!(restored.known_char_len(), None);
    assert!(!restored.is_ascii());
    assert_eq!(char_len(&restored), 4096);
    assert_eq!(
        size_of::<HeapStr>(),
        size_of::<(Box<str>, Cell<Option<HashValue>>, usize)>()
    );
}

#[test]
fn known_counts_include_short_unknown_heap_strings() {
    for text in ["", "a", "é", "中", "🐍", "ab", "éa", "abcd", "éé"] {
        let value = HeapStr::new(text.into());
        assert_eq!(value.known_char_len(), Some(text.chars().count()), "{text:?}");
        assert_eq!(value.is_ascii(), text.is_ascii(), "{text:?}");
        assert_eq!(char_len(&value), text.chars().count(), "{text:?}");
    }
    let value = HeapStr::new("éabc".into());
    assert_eq!(value.known_char_len(), None);
    assert_eq!(value.char_len.get(), 0);
}
