//! Process-wide, lock-free-read store for compiled vendored CPython stdlib modules.
//!
//! Each module is compiled lazily on first import inside `monty_types::allocate_into_baseline`
//! into exact-sized `OnceLock<Box<[T]>>` chunks under the partitioned vendored ID ranges
//! (`StringId` `0x8000..=0xFFFE`, `FunctionId` `0x8000..=0xFFFF`, `BytesId`/`LongIntId` bit 31).

use std::{
    mem::take,
    ops::Range,
    sync::{Arc, LazyLock, Mutex, OnceLock},
};

use ahash::AHashMap;
use monty_types::{AssertMessageAnnotations, CompileOptions, allocate_into_baseline};
use num_bigint::BigInt;

use super::{VendoredSource, sources};
use crate::{
    args::Signature,
    bytecode::Compiler,
    expressions::Identifier,
    function::Function,
    hash::WithHash,
    intern::{
        BytesId, CapturedVendored, CompileInterns, FileSource, FunctionId, InternedString, LongIntId, RESERVED_STRS,
        StaticStrings, StringId, VENDORED_FUNCTION_ID_BASE, VENDORED_SOURCE_ID_BASE, VENDORED_STRING_ID_BASE,
        VENDORED_STRING_ID_MAX, VendoredModuleSet,
    },
    name_map::NameMap,
    parse::{CodeRange, parse_module_with_filename_id},
    prepare::{SnippetNames, prepare_snippet},
};

const STR_CHUNK_SHIFT: u32 = 5; // 32 entries per chunk
const STR_CHUNK_SIZE: usize = 1 << STR_CHUNK_SHIFT;
const STR_CHUNK_MASK: usize = STR_CHUNK_SIZE - 1;
const STR_CHUNKS: usize = 0x8000 / STR_CHUNK_SIZE; // 1024 chunks

const FUNC_CHUNK_SHIFT: u32 = 5; // 32 entries per chunk
const FUNC_CHUNK_SIZE: usize = 1 << FUNC_CHUNK_SHIFT;
const FUNC_CHUNK_MASK: usize = FUNC_CHUNK_SIZE - 1;
const FUNC_CHUNKS: usize = 0x8000 / FUNC_CHUNK_SIZE; // 1024 chunks

const BYTES_CHUNK_SHIFT: u32 = 4; // 16 entries per chunk
const BYTES_CHUNK_SIZE: usize = 1 << BYTES_CHUNK_SHIFT;
const BYTES_CHUNK_MASK: usize = BYTES_CHUNK_SIZE - 1;
const BYTES_CHUNKS: usize = 256; // 4,096 bytes literals

const LONG_INT_CHUNK_SHIFT: u32 = 4; // 16 entries per chunk
const LONG_INT_CHUNK_SIZE: usize = 1 << LONG_INT_CHUNK_SHIFT;
const LONG_INT_CHUNK_MASK: usize = LONG_INT_CHUNK_SIZE - 1;
const LONG_INT_CHUNKS: usize = 256; // 4,096 long int literals

const _: () = assert!(sources::SOURCES.len() <= VendoredModuleSet::CAPACITY);

static MODULES: [OnceLock<CompiledVendoredModule>; sources::SOURCES.len()] =
    [const { OnceLock::new() }; sources::SOURCES.len()];
static STRING_CHUNKS: [OnceLock<Box<[InternedString]>>; STR_CHUNKS] = [const { OnceLock::new() }; STR_CHUNKS];
static FUNCTION_CHUNKS: [OnceLock<Box<[Function]>>; FUNC_CHUNKS] = [const { OnceLock::new() }; FUNC_CHUNKS];
type BytesChunk = OnceLock<Box<[WithHash<Vec<u8>>]>>;
static BYTES_CHUNKS_STORE: [BytesChunk; BYTES_CHUNKS] = [const { OnceLock::new() }; BYTES_CHUNKS];
static LONG_INT_CHUNKS_STORE: [OnceLock<Box<[WithHash<BigInt>]>>; LONG_INT_CHUNKS] =
    [const { OnceLock::new() }; LONG_INT_CHUNKS];

static COMPILE_LOCK: LazyLock<Mutex<VendoredAllocator>> = LazyLock::new(|| Mutex::new(VendoredAllocator::default()));

/// Pre-interned dunder keys for building a vendored module's namespace dict.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VendoredDunderKeys {
    pub(crate) name: StringId,
    pub(crate) file: StringId,
    pub(crate) package: StringId,
    pub(crate) path: StringId,
}

/// Metadata and ownership ranges for one compiled vendored stdlib module.
#[derive(Debug)]
pub(crate) struct CompiledVendoredModule {
    /// Index in `sources::SOURCES`.
    #[expect(dead_code, reason = "useful metadata alongside filename_id")]
    pub(crate) module_index: u16,
    /// `StringId(VENDORED_SOURCE_ID_BASE + module_index)`.
    pub(crate) filename_id: StringId,
    /// Compiled `<module>` initializer function in `FUNCTION_CHUNKS`.
    pub(crate) init_func_id: FunctionId,
    /// Pre-interned `__name__` (e.g. `"collections"`).
    pub(crate) name_id: StringId,
    /// Pre-interned `__file__` (e.g. `"<stdlib>/collections/__init__.py"`).
    pub(crate) path_id: StringId,
    /// Pre-interned `__package__` (e.g. `"collections"`, parent, or `StringId::EMPTY`).
    pub(crate) package_id: StringId,
    /// Pre-interned `__path__[0]` for packages, `None` for non-packages.
    pub(crate) package_dir_id: Option<StringId>,
    /// Pre-interned dunder keys (`__name__`, `__file__`, `__package__`, `__path__`).
    pub(crate) dunder_keys: VendoredDunderKeys,
    /// Contiguous range of vendored `FunctionId`s (`0x8000..=0xFFFF`) owned by this module.
    pub(crate) func_ids: Range<u16>,
    /// Contiguous range of vendored `BytesId` offsets owned by this module.
    pub(crate) bytes_offsets: Range<u32>,
    /// Contiguous range of vendored `LongIntId` offsets owned by this module.
    pub(crate) long_int_offsets: Range<u32>,
    /// Sorted, deduplicated vendored `StringId`s (`0x8000..=0xFFFE`) referenced by this module.
    pub(crate) referenced_strings: Box<[u16]>,
}

/// Allocator state protected by `COMPILE_LOCK`, touched only during first-time compilation.
#[derive(Default)]
struct VendoredAllocator {
    next_str_chunk: usize,
    next_func_chunk: usize,
    next_bytes_chunk: usize,
    next_long_int_chunk: usize,
    /// Reverse lookup for deduplicating strings across vendored modules.
    string_ids: AHashMap<Arc<str>, StringId>,
    static_string_ids: AHashMap<StaticStrings, StringId>,
}

/// Private compilation buffer for a single vendored module.
#[derive(Debug, Default)]
pub(crate) struct VendoredCompileState {
    base_str_offset: usize,
    base_func_id: usize,
    base_bytes_offset: usize,
    base_long_int_offset: usize,
    /// Snapshot of previously published vendored string lookups (moved in from `VendoredAllocator`).
    prev_string_ids: AHashMap<Arc<str>, StringId>,
    prev_static_string_ids: AHashMap<StaticStrings, StringId>,
    new_strings: Vec<InternedString>,
    new_string_ids: AHashMap<Arc<str>, StringId>,
    new_static_string_ids: AHashMap<StaticStrings, StringId>,
    new_bytes: Vec<WithHash<Vec<u8>>>,
    new_long_ints: Vec<WithHash<BigInt>>,
    new_functions: Vec<Function>,
    referenced_strings: Vec<u16>,
}

impl VendoredCompileState {
    fn from_allocator(allocator: &mut VendoredAllocator) -> Self {
        Self {
            base_str_offset: allocator.next_str_chunk * STR_CHUNK_SIZE,
            base_func_id: VENDORED_FUNCTION_ID_BASE + allocator.next_func_chunk * FUNC_CHUNK_SIZE,
            base_bytes_offset: allocator.next_bytes_chunk * BYTES_CHUNK_SIZE,
            base_long_int_offset: allocator.next_long_int_chunk * LONG_INT_CHUNK_SIZE,
            prev_string_ids: take(&mut allocator.string_ids),
            prev_static_string_ids: take(&mut allocator.static_string_ids),
            ..Self::default()
        }
    }

    fn return_allocator_maps(&mut self, allocator: &mut VendoredAllocator) {
        allocator.string_ids = take(&mut self.prev_string_ids);
        allocator.static_string_ids = take(&mut self.prev_static_string_ids);
    }

    #[inline]
    fn record_ref(&mut self, id: StringId) {
        if id.is_vendored() {
            self.referenced_strings
                .push(u16::try_from(id.raw()).expect("vendored StringId fits u16"));
        }
    }

    pub(crate) fn intern(&mut self, text: &str) -> StringId {
        if text.is_empty() {
            StringId::EMPTY
        } else if text.len() == 1 {
            StringId::from_ascii(text.as_bytes()[0])
        } else if let Some(&id) = self.new_string_ids.get(text).or_else(|| self.prev_string_ids.get(text)) {
            self.record_ref(id);
            id
        } else if let Ok(tag) = text.parse::<StaticStrings>() {
            self.intern_static(tag)
        } else {
            self.push_string(InternedString::owned(Arc::from(text)))
        }
    }

    pub(crate) fn intern_static(&mut self, value: StaticStrings) -> StringId {
        let text: &'static str = value.into();
        if text.is_empty() {
            StringId::EMPTY
        } else if text.len() == 1 {
            StringId::from_ascii(text.as_bytes()[0])
        } else if let Some(&id) = self
            .new_static_string_ids
            .get(&value)
            .or_else(|| self.prev_static_string_ids.get(&value))
        {
            self.record_ref(id);
            id
        } else {
            self.push_string(InternedString::static_string(value))
        }
    }

    fn push_string(&mut self, entry: InternedString) -> StringId {
        let raw = VENDORED_STRING_ID_BASE + self.base_str_offset + self.new_strings.len();
        assert!(raw <= VENDORED_STRING_ID_MAX, "vendored StringId overflow");
        let id = StringId::from_raw(u32::try_from(raw).expect("vendored StringId fits u32"));
        if let Some(tag) = entry.static_value() {
            self.new_static_string_ids.insert(tag, id);
        } else {
            self.new_string_ids.insert(Arc::clone(entry.owned_text()), id);
        }
        self.new_strings.push(entry);
        self.referenced_strings
            .push(u16::try_from(raw).expect("vendored StringId fits u16"));
        id
    }

    pub(crate) fn get_string_id_by_name(&self, text: &str) -> Option<StringId> {
        if text.is_empty() {
            Some(StringId::EMPTY)
        } else if text.len() == 1 {
            Some(StringId::from_ascii(text.as_bytes()[0]))
        } else if let Some(&id) = self.new_string_ids.get(text).or_else(|| self.prev_string_ids.get(text)) {
            Some(id)
        } else if let Ok(tag) = text.parse::<StaticStrings>() {
            self.new_static_string_ids
                .get(&tag)
                .or_else(|| self.prev_static_string_ids.get(&tag))
                .copied()
        } else {
            None
        }
    }

    pub(crate) fn intern_bytes(&mut self, bytes: &[u8]) -> BytesId {
        let offset = self.base_bytes_offset + self.new_bytes.len();
        let id = BytesId::vendored(u32::try_from(offset).expect("vendored BytesId overflow"));
        self.new_bytes.push(WithHash::for_bytes(bytes.to_vec()));
        assert!(
            (offset >> BYTES_CHUNK_SHIFT) < BYTES_CHUNKS,
            "vendored bytes chunks exhausted"
        );
        id
    }

    pub(crate) fn intern_long_int(&mut self, value: BigInt) -> LongIntId {
        let offset = self.base_long_int_offset + self.new_long_ints.len();
        let id = LongIntId::vendored(u32::try_from(offset).expect("vendored LongIntId overflow"));
        self.new_long_ints.push(WithHash::for_long_int(value));
        assert!(
            (offset >> LONG_INT_CHUNK_SHIFT) < LONG_INT_CHUNKS,
            "vendored long int chunks exhausted"
        );
        id
    }

    pub(crate) fn push_function(&mut self, function: Function) -> usize {
        let id = self.functions_len();
        assert!(u16::try_from(id).is_ok(), "vendored FunctionId overflow");
        self.new_functions.push(function);
        id
    }

    #[inline]
    pub(crate) fn functions_len(&self) -> usize {
        self.base_func_id + self.new_functions.len()
    }

    pub(crate) fn get_str(&self, id: StringId) -> &str {
        if let Some(text) = RESERVED_STRS.get(id.index()) {
            text
        } else {
            let offset = id.vendored_offset();
            if offset >= self.base_str_offset {
                self.new_strings[offset - self.base_str_offset].as_str()
            } else {
                VendoredStore::get_str(id).as_str()
            }
        }
    }

    pub(crate) fn get_bytes(&self, id: BytesId) -> &[u8] {
        debug_assert!(id.is_vendored());
        let offset = id.vendored_offset();
        if offset >= self.base_bytes_offset {
            self.new_bytes[offset - self.base_bytes_offset].value()
        } else {
            VendoredStore::get_bytes(id).value()
        }
    }

    pub(crate) fn get_long_int(&self, id: LongIntId) -> &BigInt {
        debug_assert!(id.is_vendored());
        let offset = id.vendored_offset();
        if offset >= self.base_long_int_offset {
            self.new_long_ints[offset - self.base_long_int_offset].value()
        } else {
            VendoredStore::get_long_int(id).value()
        }
    }
}

/// Process-wide cache of compiled vendored stdlib modules.
pub(crate) struct VendoredStore;

impl VendoredStore {
    /// Returns the compiled module for `module_index`, compiling it once on first use.
    pub(crate) fn get_or_compile(module_index: usize) -> &'static CompiledVendoredModule {
        if let Some(compiled) = MODULES[module_index].get() {
            return compiled;
        }
        let mut allocator = COMPILE_LOCK.lock().expect("vendored compile lock poisoned");
        if let Some(compiled) = MODULES[module_index].get() {
            return compiled;
        }
        // Workers are single-threaded; multi-threaded embedders leave BASELINE_MEMORY unset (no-op).
        let compiled = allocate_into_baseline(|| compile_module(module_index, &mut allocator));
        let _ = MODULES[module_index].set(compiled);
        MODULES[module_index].get().expect("just published vendored module")
    }

    #[inline]
    pub(crate) fn get_str(id: StringId) -> &'static InternedString {
        let offset = id.vendored_offset();
        let chunk = STRING_CHUNKS[offset >> STR_CHUNK_SHIFT]
            .get()
            .expect("vendored string chunk not initialized");
        &chunk[offset & STR_CHUNK_MASK]
    }

    #[inline]
    pub(crate) fn get_function(id: FunctionId) -> &'static Function {
        let offset = id.vendored_offset();
        let chunk = FUNCTION_CHUNKS[offset >> FUNC_CHUNK_SHIFT]
            .get()
            .expect("vendored function chunk not initialized");
        &chunk[offset & FUNC_CHUNK_MASK]
    }

    #[inline]
    pub(crate) fn get_bytes(id: BytesId) -> &'static WithHash<Vec<u8>> {
        let offset = id.vendored_offset();
        let chunk = BYTES_CHUNKS_STORE[offset >> BYTES_CHUNK_SHIFT]
            .get()
            .expect("vendored bytes chunk not initialized");
        &chunk[offset & BYTES_CHUNK_MASK]
    }

    #[inline]
    pub(crate) fn get_long_int(id: LongIntId) -> &'static WithHash<BigInt> {
        let offset = id.vendored_offset();
        let chunk = LONG_INT_CHUNKS_STORE[offset >> LONG_INT_CHUNK_SHIFT]
            .get()
            .expect("vendored long int chunk not initialized");
        &chunk[offset & LONG_INT_MASK_COMPAT]
    }

    #[inline]
    pub(crate) fn get_filename(module_index: usize) -> &'static str {
        let compiled = MODULES[module_index].get().expect("vendored module not initialized");
        Self::get_str(compiled.path_id).as_str()
    }

    #[inline]
    pub(crate) fn file_source(module_index: usize) -> Option<&'static str> {
        VendoredSource::by_index(module_index).map(VendoredSource::source)
    }

    /// Captures all vendored entries referenced by the modules recorded in `set`
    /// into a self-contained snapshot payload.
    pub(crate) fn capture_modules(set: &VendoredModuleSet) -> CapturedVendored {
        let mut string_ids: Vec<u16> = Vec::new();
        let mut bytes: Vec<(u32, WithHash<Vec<u8>>)> = Vec::new();
        let mut long_ints: Vec<(u32, WithHash<BigInt>)> = Vec::new();
        let mut functions: Vec<(u16, Box<Function>)> = Vec::new();
        let mut sources_out: Vec<(u32, FileSource)> = Vec::new();

        for module_index in set.iter() {
            let compiled = Self::get_or_compile(module_index);
            let vendored = VendoredSource::by_index(module_index).expect("valid vendored module index");
            string_ids.extend_from_slice(&compiled.referenced_strings);
            for offset in compiled.bytes_offsets.clone() {
                let id = BytesId::vendored(offset);
                bytes.push((offset, Self::get_bytes(id).clone()));
            }
            for offset in compiled.long_int_offsets.clone() {
                let id = LongIntId::vendored(offset);
                long_ints.push((offset, Self::get_long_int(id).clone()));
            }
            for raw_id in compiled.func_ids.clone() {
                let id = FunctionId::from_index(raw_id);
                functions.push((raw_id, Box::new(Self::get_function(id).clone())));
            }
            let path = Self::get_str(compiled.path_id).as_str();
            sources_out.push((
                u32::try_from(module_index).expect("vendored module index fits u32"),
                FileSource::new(Arc::from(path), Arc::from(vendored.source())),
            ));
        }

        string_ids.sort_unstable();
        string_ids.dedup();
        bytes.sort_unstable_by_key(|(k, _)| *k);
        long_ints.sort_unstable_by_key(|(k, _)| *k);
        functions.sort_unstable_by_key(|(k, _)| *k);
        sources_out.sort_unstable_by_key(|(k, _)| *k);

        let strings = string_ids
            .into_iter()
            .map(|raw| (raw, Self::get_str(StringId::from_index(raw)).clone()))
            .collect();

        CapturedVendored {
            strings,
            bytes,
            long_ints,
            functions,
            sources: sources_out,
        }
    }
}

const LONG_INT_MASK_COMPAT: usize = LONG_INT_CHUNK_MASK;

fn compile_module(module_index: usize, allocator: &mut VendoredAllocator) -> CompiledVendoredModule {
    let vendored = VendoredSource::by_index(module_index).expect("valid vendored module index");
    let source = vendored.source();
    let name = vendored.name();
    let path = vendored.path();
    let package_dir = path.strip_suffix("/__init__.py");
    let package = match (package_dir, name.rsplit_once('.')) {
        (Some(_), _) => name,
        (None, Some((parent, _))) => parent,
        (None, None) => "",
    };

    let filename_id =
        StringId::from_raw(u32::try_from(VENDORED_SOURCE_ID_BASE + module_index).expect("vendored source ID fits u32"));

    let mut state = VendoredCompileState::from_allocator(allocator);
    let name_id = state.intern(name);
    let path_id = state.intern(&path);
    let package_id = state.intern(package);
    let package_dir_id = package_dir.map(|dir| state.intern(dir));
    let dunder_keys = VendoredDunderKeys {
        name: state.intern_static(StaticStrings::DunderName),
        file: state.intern("__file__"),
        package: state.intern("__package__"),
        path: state.intern("__path__"),
    };

    let options = CompileOptions {
        assert_message_annotations: AssertMessageAnnotations::Off,
        source_scan_threshold: usize::MAX,
    };

    let init_func_id = {
        let mut compile_interns = CompileInterns::vendored(&mut state);
        let parsed = parse_module_with_filename_id(
            source,
            filename_id,
            &mut compile_interns,
            options.source_scan_threshold,
            false,
        )
        .unwrap_or_else(|e| panic!("failed to parse vendored module '{name}': {e:?}"));
        let mut globals = NameMap::new();
        let nodes = prepare_snippet(parsed.nodes, &compile_interns, &mut globals, SnippetNames::NameOverDict)
            .unwrap_or_else(|e| panic!("failed to prepare vendored module '{name}': {e:?}"));
        // drop-lint: ignore call std::result::Result<bytecode::code::Code, bytecode::compiler::CompileError> -- Vendored code constants are immediate values, not heap refs.
        let code = Compiler::compile_snippet(
            &nodes,
            &mut compile_interns,
            &globals,
            options,
            true,
            parsed.future_annotations,
        )
        .unwrap_or_else(|e| panic!("failed to compile vendored module '{name}': {e:?}"));

        let position = CodeRange {
            filename: filename_id,
            start_byte: 0,
            end_byte: u32::try_from(source.len()).unwrap_or(u32::MAX),
        };
        let module_sym = compile_interns.intern_static(StaticStrings::Module);
        let function = Function::new(
            Identifier::new(module_sym, position),
            Signature::default(),
            0,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            0,
            false,
            code,
        );
        let raw_id = compile_interns.push_function(function);
        FunctionId::from_index(u16::try_from(raw_id).expect("vendored FunctionId fits u16"))
    };

    // Pre-warm lazy caches before publishing so readers never contend on init.
    for func in &state.new_functions {
        let _ = func.exact_positional_call();
        func.signature.prewarm_bind_mode();
    }

    let str_chunks_added = publish_chunks(
        &STRING_CHUNKS,
        allocator.next_str_chunk,
        STR_CHUNK_SIZE,
        take(&mut state.new_strings),
    );
    let func_count = state.new_functions.len();
    let func_chunks_added = publish_chunks(
        &FUNCTION_CHUNKS,
        allocator.next_func_chunk,
        FUNC_CHUNK_SIZE,
        take(&mut state.new_functions),
    );
    let bytes_count = state.new_bytes.len();
    let bytes_chunks_added = publish_chunks(
        &BYTES_CHUNKS_STORE,
        allocator.next_bytes_chunk,
        BYTES_CHUNK_SIZE,
        take(&mut state.new_bytes),
    );
    let long_int_count = state.new_long_ints.len();
    let long_int_chunks_added = publish_chunks(
        &LONG_INT_CHUNKS_STORE,
        allocator.next_long_int_chunk,
        LONG_INT_CHUNK_SIZE,
        take(&mut state.new_long_ints),
    );

    allocator.next_str_chunk += str_chunks_added;
    allocator.next_func_chunk += func_chunks_added;
    allocator.next_bytes_chunk += bytes_chunks_added;
    allocator.next_long_int_chunk += long_int_chunks_added;

    state.return_allocator_maps(allocator);
    allocator.string_ids.extend(state.new_string_ids);
    allocator.static_string_ids.extend(state.new_static_string_ids);

    state.referenced_strings.sort_unstable();
    state.referenced_strings.dedup();

    let func_start = u16::try_from(state.base_func_id).expect("vendored func_id start fits u16");
    let func_end = u16::try_from(state.base_func_id + func_count).expect("vendored func_id end fits u16");
    let bytes_start = u32::try_from(state.base_bytes_offset).expect("vendored bytes start fits u32");
    let bytes_end = u32::try_from(state.base_bytes_offset + bytes_count).expect("vendored bytes end fits u32");
    let long_start = u32::try_from(state.base_long_int_offset).expect("vendored long int start fits u32");
    let long_end = u32::try_from(state.base_long_int_offset + long_int_count).expect("vendored long int end fits u32");

    CompiledVendoredModule {
        module_index: u16::try_from(module_index).expect("vendored module index fits u16"),
        filename_id,
        init_func_id,
        name_id,
        path_id,
        package_id,
        package_dir_id,
        dunder_keys,
        func_ids: func_start..func_end,
        bytes_offsets: bytes_start..bytes_end,
        long_int_offsets: long_start..long_end,
        referenced_strings: state.referenced_strings.into_boxed_slice(),
    }
    // drop-lint: ignore drop std::vec::Vec<function::Function> -- Emptied by take() into FUNCTION_CHUNKS; contains no heap refs.
}

fn publish_chunks<T>(store: &[OnceLock<Box<[T]>>], start_chunk: usize, chunk_size: usize, mut items: Vec<T>) -> usize {
    if items.is_empty() {
        return 0;
    }
    let mut written = 0;
    while !items.is_empty() {
        let take = items.len().min(chunk_size);
        // drop-lint: ignore call std::vec::Drain<'_, T> -- Immediately collected into the published chunk.
        let chunk: Box<[T]> = items.drain(..take).collect();
        assert!(start_chunk + written < store.len(), "vendored chunk store exhausted");
        // drop-lint: ignore call std::boxed::Box<[T]> -- Published into process-wide OnceLock storage.
        let result = store[start_chunk + written].set(chunk);
        assert!(result.is_ok(), "vendored chunk already initialized");
        written += 1;
        // drop-lint: ignore drop std::result::Result<(), std::boxed::Box<[T]>> -- Only Err on double-init, impossible under COMPILE_LOCK.
    }
    written
    // drop-lint: ignore 2 drop std::vec::Vec<T> -- Emptied into chunks; vendored items contain no heap refs.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_vendored_modules_compile_within_partition_bounds() {
        for idx in 0..sources::SOURCES.len() {
            let compiled = VendoredStore::get_or_compile(idx);
            assert!(
                compiled.init_func_id.is_vendored(),
                "init_func_id for {} must be vendored",
                sources::SOURCES[idx].name()
            );
            assert!(
                usize::from(compiled.func_ids.start) >= VENDORED_FUNCTION_ID_BASE,
                "func_ids start out of range for {}",
                sources::SOURCES[idx].name()
            );
            assert!(
                compiled.referenced_strings.iter().all(|&raw| {
                    let id = StringId::from_index(raw);
                    id.is_vendored() && usize::from(raw) <= VENDORED_STRING_ID_MAX
                }),
                "referenced_strings out of range for {}",
                sources::SOURCES[idx].name()
            );
            assert_eq!(compiled.filename_id.raw() as usize, VENDORED_SOURCE_ID_BASE + idx);
        }
        let allocator = COMPILE_LOCK.lock().expect("lock poisoned");
        assert!(
            allocator.next_str_chunk < STR_CHUNKS,
            "vendored string chunks exhausted: {}/{STR_CHUNKS}",
            allocator.next_str_chunk
        );
        assert!(
            allocator.next_func_chunk < FUNC_CHUNKS,
            "vendored function chunks exhausted: {}/{FUNC_CHUNKS}",
            allocator.next_func_chunk
        );
    }
}
