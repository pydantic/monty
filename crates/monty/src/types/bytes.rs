//! Immutable bytes storage, construction, hashing and Python identity.

use std::{cell::Cell, fmt::Write, mem, ops};

pub use monty_types::{bytes_repr, bytes_repr_fmt};

use super::{
    BytesIterator, CmpOrder, LazyHeapSet, PyTrait, Type, TypeRef,
    bytes_common::{BytesView, collect_iterator, encode_text, try_bytes_from_size},
};
use crate::{
    args::{ArgValues, FromArgs, StrArg},
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::{HashValue, hash_python_bytes},
    heap::{DropGuard, Heap, HeapId, HeapItem, HeapObjectRead, heap_read_ref_as_field},
    identity::Identity,
    intern::BytesId,
    modules::ModuleFunctions,
    percent_format::percent_format_bytes,
    py_value::PyValue,
    types::py_trait::PyObjectIdentity,
    value::{Value, eq_bytes},
};

/// Heap bytes cache their hash only for the lifetime of the running interpreter.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct Bytes(
    #[serde(with = "serde_bytes")] Vec<u8>,
    #[serde(skip)] Cell<Option<HashValue>>,
);

impl PartialEq for Bytes {
    /// Compares only the byte content — `cached_hash` is a pure optimisation.
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

/// Validates each byte before advancing the source.
pub(crate) const BYTES_SOURCE: &str = r#"
def __monty_bytes(object, iter_type, buffer_type, append_byte, type_error, type_type, next_fn, stop_iteration):
    try:
        iterator = iter_type(object)
    except type_error:
        raise type_error(f"cannot convert '{type_type(object).__name__}' object to bytes")
    result = buffer_type()
    while True:
        try:
            item = next_fn(iterator)
        except stop_iteration:
            break
        append_byte(result, item)
    return result.getvalue()
"#;

impl Bytes {
    /// Takes ownership of the byte buffer and allocates its Python value.
    pub(crate) fn allocate(bytes: Vec<u8>, heap: &Heap) -> Value {
        Value::allocate(Self::new(bytes), heap)
    }

    /// Creates a new Bytes from a byte vector.
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes, Cell::new(None))
    }

    /// Returns a reference to the inner byte slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// Creates bytes from the `bytes()` constructor call.
    ///
    /// - `bytes()` with no args returns empty bytes
    /// - `bytes(int)` returns bytes of that length filled with zeros
    /// - `bytes(string, encoding, errors)` encodes via the codec registry —
    ///   like CPython, a str source *requires* an encoding
    /// - `bytes(bytes)` returns the existing bytes object
    /// - `bytes(iterable)` builds bytes from an iterable of integers in `0..256`
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
        let BytesInitArgs {
            source,
            encoding,
            errors,
        } = BytesInitArgs::from_args(args, vm)?;
        defer_drop!(encoding, vm);
        defer_drop!(errors, vm);

        // bytes() with no source
        let Some(source) = source else {
            if encoding.is_some() {
                return Err(ExcType::type_error_encoding_without_string());
            }
            if errors.is_some() {
                return Err(ExcType::type_error_errors_without_string());
            }
            return Ok(CallResult::Value(Self::allocate(Vec::new(), vm.heap)));
        };

        let mut input = DropGuard::new(source, vm);
        let (source, vm) = input.as_parts_mut();

        // Synchronous path
        if let Some(value) = Self::try_init_sync(vm, source, encoding.as_ref(), errors.as_ref())? {
            return Ok(CallResult::Value(value));
        }

        // Suspendable path
        let (source, vm) = input.into_parts();
        vm.call_frozen_exact(
            FrozenFunction::Bytes,
            [
                source,
                Value::Builtin(Builtins::Type(Type::Iterator)),
                Value::Builtin(Builtins::Type(Type::BytesIo)),
                Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::AppendByte)),
                Value::Builtin(Builtins::Type(Type::TypeError)),
                Value::Builtin(Builtins::Type(Type::Type)),
                Value::Builtin(Builtins::Function(BuiltinsFunctions::Next)),
                Value::Builtin(Builtins::Type(Type::StopIteration)),
            ],
        )
    }

    /// Runs synchronously in these cases. `Ok(None)` leaves the source for the fallback.
    ///
    /// - Existing bytes, returned as-is.
    /// - Text with an encoding.
    /// - A size from an integer or `__index__`.
    /// - An iterable that needs no Python execution or suspension.
    /// - Invalid encoding arguments or non-iterable input.
    fn try_init_sync(
        vm: &mut VM<'_>,
        source: &mut Value,
        encoding: Option<&StrArg>,
        errors: Option<&StrArg>,
    ) -> RunResult<Option<Value>> {
        match (source.py_value(vm), encoding, errors) {
            (PyValue::Str(s), Some(encoding), errors) => {
                let data = encode_text(s.as_str(vm), encoding, errors, vm)?;
                return Ok(Some(Self::allocate(data, vm.heap)));
            }
            (PyValue::Bytes(_), None, None) => return Ok(Some(mem::replace(source, Value::Undefined))),
            (PyValue::Str(_), None, _) => return Err(ExcType::type_error_string_without_encoding()),
            (_, Some(_), _) => return Err(ExcType::type_error_encoding_without_string()),
            (_, None, Some(_)) => return Err(ExcType::type_error_errors_without_string()),
            (_, None, None) => {}
        }

        if let Some(data) = try_bytes_from_size(source, vm)? {
            return Ok(Some(Self::allocate(data, vm.heap)));
        }
        if source.py_type(vm).is_sync_iterable() {
            return Self::init_sync(vm, source).map(Some);
        }
        if !source.py_is_iterable(vm) {
            return Err(ExcType::type_error_bytes_init(&source.py_type_name(vm)));
        }
        Ok(None)
    }

    fn init_sync(vm: &mut VM<'_>, source: &Value) -> RunResult<Value> {
        let iterator = source.py_iter(vm)?.require_synchronous(vm)?;
        let data = collect_iterator(iterator, vm)?;
        Ok(Self::allocate(data, vm.heap))
    }
}

/// The bytes constructor uses the plural "bytes" in its range error.
pub(super) fn index_byte(item: &Value, vm: &mut VM<'_>) -> RunResult<u8> {
    u8::try_from(item.saturating_index(vm)?).map_err(|_| ExcType::value_error_bytes_range())
}

/// Argument shape for `bytes(source=..., encoding=..., errors=...)`, all
/// pos-or-keyword. Unlike `str()`, CPython's `bytes_new` reports wrong-typed
/// `encoding`/`errors` with `_PyArg_BadArgument`'s wording (`must be str, not
/// None` for `None`), which is exactly the macro's `bad_arg_named` form.
#[derive(FromArgs)]
#[from_args(name = "bytes", at_most_total, bad_arg_named)]
struct BytesInitArgs {
    #[from_args(default)]
    source: Option<Value>,
    #[from_args(default)]
    encoding: Option<StrArg>,
    #[from_args(default)]
    errors: Option<StrArg>,
}

/// An allocation-free bytes view retaining its interned or heap identity.
/// Heap handles can remain live across `__index__` calls without borrowing the buffer.
pub(crate) enum PyBytes<'h> {
    Interned(BytesId),
    Heap(HeapObjectRead<'h, Bytes>),
}

impl<'h> PyBytes<'h> {
    /// Extracts bytes without copying their contents.
    pub(crate) fn from_value(value: &Value, vm: &VM<'h>) -> Option<Self> {
        match value {
            Value::InternBytes(id) => Some(Self::Interned(*id)),
            Value::Ref(id) => vm.heap.read_as(*id).map(Self::Heap),
            _ => None,
        }
    }

    /// Borrows the buffer only for the duration of the heap borrow.
    pub(crate) fn as_slice<'a>(&'a self, vm: &'a VM<'h>) -> &'a [u8] {
        match self {
            Self::Interned(id) => vm.interns.get_bytes(*id),
            Self::Heap(value) => value.get(vm.heap).as_slice(),
        }
    }
}

impl PyObjectIdentity for PyBytes<'_> {
    fn py_identity(&self) -> Identity {
        match self {
            Self::Interned(id) => Identity::InternBytes(id.index()),
            Self::Heap(value) => value.py_identity(),
        }
    }
}

impl<'h> PyTrait<'h> for PyBytes<'h> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        match self {
            Self::Interned(id) => Ok(CallResult::Value(BytesIterator::from_intern(*id, vm))),
            Self::Heap(value) => value.py_iter(vm),
        }
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        match self {
            Self::Interned(id) => Ok(Some(vm.interns.bytes_hash(*id))),
            Self::Heap(value) => value.py_hash(vm),
        }
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Bytes.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        match self {
            Self::Interned(id) => Value::InternBytes(*id).py_eq_impl(other, vm),
            Self::Heap(value) => value.py_eq_impl(other, vm),
        }
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        i64::try_from(self.as_slice(vm).len())
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(bytes_repr_fmt(self.as_slice(vm), f)?)
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        self.view(vm).contains(item, vm).map(Some)
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.view(vm).repeat(other, vm)
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.view(vm).add(other, vm)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        self.view(vm).getitem(key, vm)
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        percent_format_bytes(&self.view(vm), other, vm).map(Some)
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(bytes)
    }
}

impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        Self::new(bytes.to_vec())
    }
}

impl From<Bytes> for Vec<u8> {
    fn from(bytes: Bytes) -> Self {
        bytes.0
    }
}

impl ops::Deref for Bytes {
    type Target = Vec<u8>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Bytes> {
    /// One-sided implementation of Python membership (`__contains__`).
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        BytesView::Heap(self).contains(item, vm).map(Some)
    }

    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Bytes.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(BytesIterator::from_heap(self.id(), vm)))
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        i64::try_from(self.get(vm.heap).0.len())
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        BytesView::Heap(self).getitem(key, vm)
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // Heap bytes equal interned or heap bytes with the same content.
        Ok(eq_bytes(self.get(vm.heap).as_slice(), other, vm))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let b = self.get(vm.heap);
        if let Some(cached) = b.1.get() {
            return Ok(Some(cached));
        }
        // Delegates to the canonical helper used by both heap and intern paths;
        // an interned `b"foo"` and a heap `b"foo"` must hash identically for
        // dict lookup to work.
        let hash = hash_python_bytes(b.as_slice());
        b.1.set(Some(hash));
        Ok(Some(hash))
    }

    fn py_cmp(&self, other: &Self, vm: &mut VM<'h>) -> RunResult<CmpOrder> {
        Ok(CmpOrder::Ordered(self.get(vm.heap).0.cmp(&other.get(vm.heap).0)))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(bytes_repr_fmt(&self.get(vm.heap).0, f)?)
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        BytesView::Heap(self).add(other, vm)
    }

    /// `bytes % args` is printf-style formatting, see `percent_format`.
    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let template = heap_read_ref_as_field!(self, Bytes, 0);
        percent_format_bytes(&template.as_slice(), other, vm).map(Some)
    }
}

impl HeapItem for Bytes {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // No-op: bytes don't hold Value references
    }
}
