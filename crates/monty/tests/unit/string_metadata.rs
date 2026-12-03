use monty_types::{PrintWriter, ResourceTracker};

use super::*;
use crate::{
    bytecode::VM,
    heap::{Heap, HeapReader},
    run::{Program, SessionTables},
    types::PyTrait,
    value::Value,
};

#[test]
fn character_lengths_survive_text_only_serialization() {
    for text in ["", "a", "ascii literal", "é", "aé🦀", "e\u{301}"] {
        let entry = InternedString::owned(Arc::from(text));
        assert_eq!(entry.known_char_len(), (!text.is_empty()).then(|| text.chars().count()));
        assert_eq!(entry.known_char_len().unwrap_or(0) == text.len(), text.is_ascii());
        assert_eq!(entry.clone().known_char_len(), entry.known_char_len());

        let serialized = serde_json::to_string(&entry).unwrap();
        assert_eq!(serialized, serde_json::to_string(text).unwrap());
        let restored: InternedString = serde_json::from_str(&serialized).unwrap();
        assert_eq!(restored.as_str(), text);
        assert_eq!(restored.known_char_len(), entry.known_char_len());
    }

    let interns = Interns::new("");
    for (index, text) in RESERVED_STRS.iter().enumerate() {
        let id = StringId(index.try_into().unwrap());
        assert_eq!(interns.known_str_char_len(id), Some(text.chars().count()));
        assert!(interns.str_is_ascii(id));
    }

    for &value in CORE_STATIC_STRINGS {
        let entry = InternedString::static_string(value);
        assert_eq!(entry.known_char_len(), Some(entry.as_str().chars().count()));
        let id = interns.intern_static(value);
        assert_eq!(interns.known_str_char_len(id), entry.known_char_len());
        assert_eq!(interns.str_is_ascii(id), entry.as_str().is_ascii());
    }
}

#[test]
fn interner_restore_rejects_duplicate_and_reserved_strings() {
    let cases: &[(&[&str], &str)] = &[
        (&[""], ""),
        (&["x"], "x"),
        (&["splitlines", "splitlines"], "splitlines"),
        (&["ordinary_name", "ordinary_name"], "ordinary_name"),
    ];
    let mut state = serde_json::to_value(Interns::new("")).unwrap();
    for &(strings, rejected) in cases {
        state["strings"] = serde_json::json!(strings);
        let error = serde_json::from_value::<Interns>(state.clone()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("duplicate or reserved interned string {rejected:?}")
        );
    }
}

#[test]
#[should_panic(expected = "static entries are indexed by tag")]
fn static_string_has_no_owned_lookup_key() {
    InternedString::static_string(StaticStrings::Module).owned_text();
}

#[test]
fn uncached_interned_character_lengths_are_recounted() {
    let mut heap = Heap::new(16, ResourceTracker::default());
    let mut tables = SessionTables::default();
    let program = Program::for_tests();
    let texts = ["ascii", "aé🦀", "e\u{301}"];
    let ids = texts.map(|text| {
        let mut entry = InternedString::owned(Arc::from(text));
        // Stand in for a count that exceeds the interner's u32 cache.
        entry.char_len = None;
        let id = next_string_id(tables.interns.strings.len());
        tables.interns.strings.push(entry);
        id
    });
    HeapReader::with(&mut heap, &mut (&program, &mut tables), |reader, (program, tables)| {
        let vm = VM::new(Vec::new(), tables, program, reader, PrintWriter::Disabled);
        for (text, id) in texts.into_iter().zip(ids) {
            assert_eq!(vm.interns.known_str_char_len(id), None);
            assert_eq!(vm.interns.str_is_ascii(id), text.is_ascii());
            assert_eq!(Value::InternString(id).py_len(&vm).unwrap(), Some(text.chars().count()));
        }
    });
}

#[test]
fn cached_character_lengths_use_zero_as_the_sentinel() {
    let empty = InternedString::owned(Arc::from(""));
    assert_eq!(empty.char_len, None);

    let mut entry = InternedString::owned(Arc::from("é"));
    assert_eq!(entry.char_len, NonZeroU32::new(1));

    // The largest u32 count is representable; only zero denotes a missing count.
    entry.char_len = NonZeroU32::new(u32::MAX);
    assert_eq!(entry.known_char_len(), Some(u32::MAX as usize));
    assert_eq!(size_of::<Option<NonZeroU32>>(), size_of::<u32>());
}

/// A larger slot adds its padding cost to all 256 entries reserved by each page.
#[test]
#[cfg(target_pointer_width = "64")]
fn interned_string_slots_stay_compact() {
    assert_eq!(size_of::<Option<InternedString>>(), 40);
}
