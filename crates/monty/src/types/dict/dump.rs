//! Private fields dump as dictionaries. Shared namespaces keep their heap ID.
//! Materialized dictionaries retain tombstones because suspended iterators
//! can refer to physical positions.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{Dict, DictEntry, DictKind, PyHashTable};
use crate::{
    dump_format::DUMP_INTERNS,
    types::instance::fields::{Fields, INLINE, LIMIT},
    value::Value,
};

/// The same layout covers a borrowed table, a stream of compact fields and
/// the owned entries read back before deciding whether to build an index.
#[derive(Serialize, Deserialize)]
#[serde(rename = "Dict")]
struct DumpedDict<E, K = DictKind> {
    #[serde(rename = "E")]
    entries: E,
    #[serde(rename = "C")]
    contains_refs: bool,
    #[serde(rename = "K")]
    kind: K,
}

impl Serialize for Dict {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        DumpedDict {
            entries: &self.table,
            contains_refs: self.contains_refs,
            kind: &self.kind,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Dict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(DumpedDict::deserialize(deserializer)?.into_dict())
    }
}

impl DumpedDict<Vec<DictEntry>> {
    /// Index the original slots only when the restored object needs a dictionary.
    fn into_dict(self) -> Dict {
        Dict {
            // drop-lint: ignore call std::vec::Vec<types::dict::DictEntry> -- The table takes all slots unchanged.
            table: PyHashTable::from_dump_entries(self.entries),
            contains_refs: self.contains_refs,
            kind: self.kind,
        }
    }
}

impl Serialize for Fields {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::General(dict) = self {
            dict.serialize(serializer)
        } else {
            // drop-lint: ignore transfer types::dict::DictKind -- A plain dict has no factory reference.
            DumpedDict {
                entries: FieldEntries(self),
                contains_refs: self.values().iter().any(|v| matches!(v, Value::Ref(_))),
                kind: DictKind::plain(),
            }
            .serialize(serializer)
        }
    }
}

/// Stream borrowed values in insertion order without materializing a dictionary.
struct FieldEntries<'a>(&'a Fields);

impl Serialize for FieldEntries<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        DUMP_INTERNS.with(|interns| {
            serializer.collect_seq(self.0.values().iter().enumerate().map(|(i, value)| {
                let name = self.0.name_at(i);
                DictEntry {
                    key: Value::InternString(name),
                    value,
                    hash: interns.str_hash(name).raw(),
                }
            }))
        })
    }
}

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dump = DumpedDict::<Vec<DictEntry>>::deserialize(deserializer)?;
        let len = dump.entries.len();
        if len > LIMIT || dump.kind.0.is_some() {
            return Ok(Self::General(Box::new(dump.into_dict())));
        }

        // Check the keys before moving any values. A heap key or a deleted
        // slot requires the original dictionary, including all its positions.
        let mut names = [0; INLINE];
        let mut inline = len <= INLINE;
        for (i, entry) in dump.entries.iter().enumerate() {
            let Value::InternString(name) = entry.key else {
                return Ok(Self::General(Box::new(dump.into_dict())));
            };
            if inline {
                match u16::try_from(name.raw()) {
                    Ok(id) => names[i] = id,
                    Err(_) => inline = false,
                }
            }
        }

        if inline {
            let mut values = [const { Value::Undefined }; INLINE];
            // drop-lint: ignore call std::vec::Vec<types::dict::DictEntry> -- All entries fit in the inline array.
            for (slot, entry) in values.iter_mut().zip(dump.entries) {
                // drop-lint: ignore drop value::Value -- Each slot starts as Undefined and is filled once.
                *slot = entry.value;
                // drop-lint: ignore drop value::Value -- The only remaining value is the checked interned key.
            }
            Ok(Self::Inline {
                len: u8::try_from(len).expect("inline length fits in u8"),
                names,
                values,
            })
        } else {
            // drop-lint: ignore call std::vec::IntoIter<types::dict::DictEntry> -- Unzip moves every value into storage.
            let (names, values) = dump
                .entries
                .into_iter()
                .map(|entry| {
                    let Value::InternString(name) = entry.key else {
                        unreachable!("checked interned keys")
                    };
                    (name, entry.value)
                })
                .unzip();
            Ok(Self::Spilled { names, values })
        }
    }
}
