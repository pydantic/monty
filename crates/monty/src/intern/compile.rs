//! Compiler access to session tables, with private overlays for recoverable compilation.

use std::sync::Arc;

use ahash::AHashMap;
use num_bigint::BigInt;

use super::{
    BytesId, FILE_SOURCE_ID_BASE, FileSource, InternedString, Interns, LongIntId, SOURCE_ID_BASE, StaticStrings,
    StringId, next_string_id,
};
use crate::{function::Function, hash::WithHash, modules::vendored::VendoredCompileState};

/// Compilation tables with final IDs assigned before execution.
/// Existing sessions use a private overlay so rejection retains no products.
/// Fresh programs may insert directly: the caller discards their tables on failure.
/// Vendored stdlib modules compile into the shared `VendoredStore`.
#[derive(Debug)]
pub(crate) struct CompileInterns<'i>(CompileTarget<'i>);

#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Overlay is the common case and avoids boxing PendingInterns"
)]
enum CompileTarget<'i> {
    Overlay { base: &'i Interns, pending: PendingInterns },
    Direct { base: &'i mut Interns },
    Vendored { state: &'i mut VendoredCompileState },
}

/// An unpublished suffix of a session's tables, discarded unless compilation commits.
#[derive(Debug, Default)]
struct PendingInterns {
    strings: Vec<InternedString>,
    string_ids: AHashMap<Arc<str>, StringId>,
    static_string_ids: AHashMap<StaticStrings, StringId>,
    bytes: Vec<WithHash<Vec<u8>>>,
    long_ints: Vec<WithHash<BigInt>>,
    functions: Vec<Function>,
    sources: Vec<Arc<str>>,
    file_sources: Vec<FileSource>,
}

impl<'i> CompileInterns<'i> {
    /// Reserves the next IDs without modifying the committed tables.
    pub(crate) fn new(base: &'i Interns) -> Self {
        assert!(!base.compiling.replace(true), "overlapping compilations");
        // drop-lint: ignore transfer intern::compile::PendingInterns -- Pending code constants are immediate values, not heap refs.
        Self(CompileTarget::Overlay {
            base,
            pending: PendingInterns::default(),
        })
    }

    /// Compiles directly into exclusively borrowed tables that the caller discards on failure.
    /// Unlike `new`, this does not roll back; it is only for a fresh program, not a REPL feed.
    pub(crate) fn direct(base: &'i mut Interns) -> Self {
        assert!(!base.compiling.replace(true), "overlapping compilations");
        Self(CompileTarget::Direct { base })
    }

    /// Compiles a vendored stdlib module into `VendoredStore`'s partitioned ID ranges.
    pub(crate) fn vendored(state: &'i mut VendoredCompileState) -> Self {
        Self(CompileTarget::Vendored { state })
    }

    /// Whether compilation targets the shared `VendoredStore` (`0x8000..=0xFFFF`).
    #[inline]
    pub(crate) fn is_vendored(&self) -> bool {
        matches!(self.0, CompileTarget::Vendored { .. })
    }

    /// Publishes an overlay in provisional-ID order; direct compilation is already published.
    pub(crate) fn commit(mut self) {
        if let CompileTarget::Overlay { base, pending } = &mut self.0 {
            for entry in pending.strings.drain(..) {
                base.strings.push(entry);
            }
            base.string_id_by_name.borrow_mut().extend(pending.string_ids.drain());
            base.static_string_ids
                .borrow_mut()
                .extend(pending.static_string_ids.drain());
            for entry in pending.bytes.drain(..) {
                base.bytes.push(entry);
            }
            for entry in pending.long_ints.drain(..) {
                base.long_ints.push(entry);
            }
            for entry in pending.functions.drain(..) {
                // drop-lint: ignore call std::boxed::Box<function::Function> — TODO: triage refcount finding.
                base.functions.push(Box::new(entry));
            }
            for source in pending.sources.drain(..) {
                base.eval_sources.push(source);
            }
            for file in pending.file_sources.drain(..) {
                base.file_sources.push(file);
            }
        }
    }

    /// Deduplicates against pending and committed text before assigning an ID.
    pub(crate) fn intern(&mut self, text: &str) -> StringId {
        match &mut self.0 {
            CompileTarget::Vendored { state } => state.intern(text),
            CompileTarget::Overlay { base, pending } => {
                if text.is_empty() {
                    StringId::EMPTY
                } else if text.len() == 1 {
                    StringId::from_ascii(text.as_bytes()[0])
                } else if let Some(id) = pending.string_ids.get(text) {
                    *id
                } else if let Ok(tag) = text.parse::<StaticStrings>() {
                    self.intern_static(tag)
                } else {
                    let existing = base.string_id_by_name.borrow().get(text).copied();
                    if let Some(id) = existing {
                        id
                    } else {
                        self.push_string(InternedString::owned(Arc::from(text)))
                    }
                }
            }
            CompileTarget::Direct { base } => {
                if text.is_empty() {
                    StringId::EMPTY
                } else if text.len() == 1 {
                    StringId::from_ascii(text.as_bytes()[0])
                } else if let Ok(tag) = text.parse::<StaticStrings>() {
                    self.intern_static(tag)
                } else {
                    let existing = base.string_id_by_name.borrow().get(text).copied();
                    if let Some(id) = existing {
                        id
                    } else {
                        self.push_string(InternedString::owned(Arc::from(text)))
                    }
                }
            }
        }
    }

    /// Interns a compiler-generated name without parsing its known static tag again.
    pub(crate) fn intern_static(&mut self, value: StaticStrings) -> StringId {
        if let CompileTarget::Vendored { state } = &mut self.0 {
            return state.intern_static(value);
        }
        let text: &'static str = value.into();
        if text.is_empty() {
            StringId::EMPTY
        } else if text.len() == 1 {
            StringId::from_ascii(text.as_bytes()[0])
        } else {
            let existing = self.get_static_id(value);
            if let Some(id) = existing {
                id
            } else {
                self.push_string(InternedString::static_string(value))
            }
        }
    }

    /// Appends a bytes literal; these are not deduplicated.
    pub(crate) fn intern_bytes(&mut self, bytes: &[u8]) -> BytesId {
        match &mut self.0 {
            CompileTarget::Vendored { state } => state.intern_bytes(bytes),
            CompileTarget::Overlay { base, pending } => {
                let id = BytesId(
                    (base.bytes.len() + pending.bytes.len())
                        .try_into()
                        .expect("BytesId overflow"),
                );
                pending.bytes.push(WithHash::for_bytes(bytes.to_vec()));
                id
            }
            CompileTarget::Direct { base } => {
                let id = BytesId(base.bytes.len().try_into().expect("BytesId overflow"));
                base.bytes.push(WithHash::for_bytes(bytes.to_vec()));
                id
            }
        }
    }

    /// Appends an integer literal too large for an immediate value.
    pub(crate) fn intern_long_int(&mut self, value: BigInt) -> LongIntId {
        match &mut self.0 {
            CompileTarget::Vendored { state } => state.intern_long_int(value),
            CompileTarget::Overlay { base, pending } => {
                let id = LongIntId(
                    (base.long_ints.len() + pending.long_ints.len())
                        .try_into()
                        .expect("LongIntId overflow"),
                );
                pending.long_ints.push(WithHash::for_long_int(value));
                id
            }
            CompileTarget::Direct { base } => {
                let id = LongIntId(base.long_ints.len().try_into().expect("LongIntId overflow"));
                base.long_ints.push(WithHash::for_long_int(value));
                id
            }
        }
    }

    /// Borrows either committed or pending text for preparation and diagnostics.
    pub(crate) fn get_str(&self, id: StringId) -> &str {
        match &self.0 {
            CompileTarget::Vendored { state } => state.get_str(id),
            CompileTarget::Overlay { base, pending } => {
                let base_id = next_string_id(base.strings.len()).index();
                if id.index() >= base_id {
                    let pending_idx = id.index() - base_id;
                    if let Some(entry) = pending.strings.get(pending_idx) {
                        return entry.as_str();
                    }
                    // Handle IDs that crossed the session overflow gap (0x8000..=0xFFFF).
                    let slot = super::session_string_slot(id) - base.strings.len();
                    pending.strings[slot].as_str()
                } else {
                    base.get_str(id)
                }
            }
            CompileTarget::Direct { base } => base.get_str(id),
        }
    }

    /// Borrows a committed or pending bytes literal for diagnostics.
    pub(crate) fn get_bytes(&self, id: BytesId) -> &[u8] {
        match &self.0 {
            CompileTarget::Vendored { state } => state.get_bytes(id),
            CompileTarget::Overlay { base, pending } => {
                let base_len = base.bytes.len();
                if id.index() >= base_len {
                    pending.bytes[id.index() - base_len].value()
                } else {
                    base.get_bytes(id)
                }
            }
            CompileTarget::Direct { base } => base.get_bytes(id),
        }
    }

    /// Borrows a committed or pending big integer literal for diagnostics.
    pub(crate) fn get_long_int(&self, id: LongIntId) -> &BigInt {
        match &self.0 {
            CompileTarget::Vendored { state } => state.get_long_int(id),
            CompileTarget::Overlay { base, pending } => {
                let base_len = base.long_ints.len();
                if id.index() >= base_len {
                    pending.long_ints[id.index() - base_len].value()
                } else {
                    base.get_long_int(id)
                }
            }
            CompileTarget::Direct { base } => base.get_long_int(id),
        }
    }

    /// Finds a name already present in either table.
    pub(crate) fn get_string_id_by_name(&self, text: &str) -> Option<StringId> {
        match &self.0 {
            CompileTarget::Vendored { state } => state.get_string_id_by_name(text),
            CompileTarget::Overlay { base, pending } => {
                if text.is_empty() {
                    Some(StringId::EMPTY)
                } else if text.len() == 1 {
                    Some(StringId::from_ascii(text.as_bytes()[0]))
                } else if let Some(id) = pending.string_ids.get(text) {
                    Some(*id)
                } else if let Ok(tag) = text.parse::<StaticStrings>() {
                    self.get_static_id(tag)
                } else {
                    base.string_id_by_name.borrow().get(text).copied()
                }
            }
            CompileTarget::Direct { base } => {
                if text.is_empty() {
                    Some(StringId::EMPTY)
                } else if text.len() == 1 {
                    Some(StringId::from_ascii(text.as_bytes()[0]))
                } else if let Ok(tag) = text.parse::<StaticStrings>() {
                    self.get_static_id(tag)
                } else {
                    base.string_id_by_name.borrow().get(text).copied()
                }
            }
        }
    }

    /// Records source separately from canonical strings, preserving equal-string ID equality.
    pub(crate) fn add_eval_source(&mut self, source: Arc<str>) -> StringId {
        match &mut self.0 {
            CompileTarget::Vendored { .. } => unreachable!("vendored modules do not add eval sources"),
            CompileTarget::Overlay { base, pending } => {
                let index = SOURCE_ID_BASE + base.eval_sources.len() + pending.sources.len();
                let id = StringId(index.try_into().expect("source ID overflow"));
                pending.sources.push(source);
                id
            }
            CompileTarget::Direct { base } => {
                let index = SOURCE_ID_BASE + base.eval_sources.len();
                let id = StringId(index.try_into().expect("source ID overflow"));
                base.eval_sources.push(source);
                id
            }
        }
    }

    /// Records an imported file's source; tracebacks display `path` and its source lines.
    pub(crate) fn add_file_source(&mut self, path: Arc<str>, source: Arc<str>) -> StringId {
        match &mut self.0 {
            CompileTarget::Vendored { .. } => unreachable!("vendored modules do not add file sources"),
            CompileTarget::Overlay { base, pending } => {
                let index = FILE_SOURCE_ID_BASE + base.file_sources.len() + pending.file_sources.len();
                let id = StringId(index.try_into().expect("source ID overflow"));
                pending.file_sources.push(FileSource { path, source });
                id
            }
            CompileTarget::Direct { base } => {
                let index = FILE_SOURCE_ID_BASE + base.file_sources.len();
                let id = StringId(index.try_into().expect("source ID overflow"));
                base.file_sources.push(FileSource { path, source });
                id
            }
        }
    }

    /// Appends a compiled function under its final ID.
    pub(crate) fn push_function(&mut self, function: Function) -> usize {
        match &mut self.0 {
            CompileTarget::Vendored { state } => state.push_function(function),
            CompileTarget::Overlay { base, pending } => {
                let index = base.functions.len() + pending.functions.len();
                pending.functions.push(function);
                index
            }
            CompileTarget::Direct { base } => {
                let index = base.functions.len();
                // drop-lint: ignore call std::boxed::Box<function::Function> — TODO: triage refcount finding.
                base.functions.push(Box::new(function));
                index
            }
        }
    }

    /// Returns the next function ID, including unpublished functions.
    pub(crate) fn functions_len(&self) -> usize {
        match &self.0 {
            CompileTarget::Vendored { state } => state.functions_len(),
            CompileTarget::Overlay { base, pending } => base.functions.len() + pending.functions.len(),
            CompileTarget::Direct { base } => base.functions.len(),
        }
    }

    /// Finds a known static tag without converting it back to text.
    fn get_static_id(&self, value: StaticStrings) -> Option<StringId> {
        match &self.0 {
            CompileTarget::Vendored { .. } => unreachable!("handled by VendoredCompileState"),
            CompileTarget::Overlay { base, pending } => pending
                .static_string_ids
                .get(&value)
                .copied()
                .or_else(|| base.static_string_ids.borrow().get(&value).copied()),
            CompileTarget::Direct { base } => base.static_string_ids.borrow().get(&value).copied(),
        }
    }

    /// Assigns an ID to new text and records its reverse lookup in the same compilation mode.
    fn push_string(&mut self, entry: InternedString) -> StringId {
        match &mut self.0 {
            CompileTarget::Vendored { .. } => unreachable!("handled by VendoredCompileState"),
            CompileTarget::Overlay { base, pending } => {
                let id = next_string_id(base.strings.len() + pending.strings.len());
                if let Some(tag) = entry.static_value() {
                    pending.static_string_ids.insert(tag, id);
                } else {
                    pending.string_ids.insert(Arc::clone(entry.owned_text()), id);
                }
                pending.strings.push(entry);
                id
            }
            CompileTarget::Direct { base } => {
                let id = next_string_id(base.strings.len());
                if let Some(tag) = entry.static_value() {
                    base.static_string_ids.borrow_mut().insert(tag, id);
                } else {
                    base.string_id_by_name
                        .borrow_mut()
                        .insert(Arc::clone(entry.owned_text()), id);
                }
                base.strings.push(entry);
                id
            }
        }
    }
}

impl Drop for CompileInterns<'_> {
    fn drop(&mut self) {
        match &self.0 {
            CompileTarget::Overlay { base, .. } => base.compiling.set(false),
            CompileTarget::Direct { base } => base.compiling.set(false),
            CompileTarget::Vendored { .. } => {}
        }
    }
}
