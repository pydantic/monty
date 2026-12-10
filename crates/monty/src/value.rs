use std::{
    borrow::Cow,
    cmp::Ordering,
    convert::identity,
    fmt::{self, Write},
    mem,
    ops::Deref,
    str::{self, FromStr},
};

use num_bigint::{BigInt, Sign};
use num_traits::ToPrimitive;
use serde::de::Error as _;

use crate::{
    annotations,
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    expressions::CmpOperator,
    frozen::FrozenFunctions,
    hash::{HashValue, hash_f64, hash_named, hash_one},
    heap::{
        ContainsHeap, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapObjectRead, HeapPayload, HeapReadOutput,
        HeapReader,
    },
    identity::Identity,
    intern::{BytesId, FunctionId, Interns, LongIntId, StaticStrings, StringId},
    modules::ModuleFunctions,
    py_attrs::{self, NativeMethod},
    py_value::PyValue,
    string_builder::StringBuilder,
    types::{
        Bytes, BytesIterator, CmpOrder, Complex, HeapStr, LazyHeapSet, LongInt, Property, PyTrait, Tuple, Type,
        TypeRef,
        bytes::PyBytes,
        decimal,
        instance::{class_defines, instance_getattr, instance_str, instance_user_eq, subclass_overrides},
        long_int::{
            PyInt, bigint_cmp_f64, bigint_cmp_i64, bigint_divmod_tuple, bigint_eq_f64, bigint_eq_i64, i64_cmp_f64,
        },
        namedtuple::cmp_item_seqs,
        str::{InlineStr, PyStr},
    },
};

/// Owns a Python value and its typed view after the caller gives up the original
/// `Value`. Use this for results such as [`Value::py_index`] that return a new
/// owner and whose callers need to inspect the result as a specific type.
/// Borrow the view through `Deref`.
///
/// Guard the wrapper with `defer_drop!` or release it through
/// [`DropWithContext`]. Cleanup drops the view first, so any heap reader is
/// released before the wrapper can drop the last reference to the value.
#[must_use]
pub(crate) struct OwnedView<T> {
    value: Value,
    view: T,
}

/// Projects an existing value into a typed view with the VM's heap lifetime.
///
/// An implementation can copy inline data or an interned ID, or hold a typed
/// heap reader. The result carries no borrow of the input `&Value`, so
/// [`Value::try_into_view`] can move the owner and view into the same wrapper.
/// Callers using a standalone view must keep the owner alive until the view
/// is dropped.
pub(crate) trait ValueView<'h>: Sized {
    /// Returns `None` if the value has the wrong type. This checks the existing
    /// value without coercion or calls into Python.
    fn from_value(value: &Value, vm: &VM<'h>) -> Option<Self>;
}

impl<'h> ValueView<'h> for PyStr<'h> {
    fn from_value(value: &Value, vm: &VM<'h>) -> Option<Self> {
        PyStr::from_value(value, vm)
    }
}

impl<'h> ValueView<'h> for PyInt<'h> {
    fn from_value(value: &Value, vm: &VM<'h>) -> Option<Self> {
        match value {
            Value::Int(n) => Some(Self::Small(*n)),
            Value::InternLongInt(id) => Some(Self::Interned(*id)),
            Value::Ref(id) => vm.heap.read_as(*id).map(Self::Heap),
            _ => None,
        }
    }
}

impl<T> Deref for OwnedView<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.view
    }
}

impl<T, C: ContainsHeap> DropWithContext<C> for OwnedView<T> {
    fn drop_with(self, ctx: &mut C) {
        // A heap view must release its reader before the last reference can be dropped.
        drop(self.view);
        self.value.drop_with(ctx);
    }
}

/// Primary value type representing Python objects at runtime.
///
/// Stores immediate values directly and arena objects through `Ref(HeapId)`.
///
/// NOTE: `Clone` is intentionally NOT derived. Use `clone_with_heap()`. Direct cloning via `.clone()` would
/// bypass reference counting and cause memory leaks.
///
/// NOTE: it's important to keep this size small to minimize memory overhead!
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum Value {
    // Immediate values (stored inline, no heap allocation)
    #[serde(rename = "U")]
    Undefined,
    #[serde(rename = "E")]
    Ellipsis,
    #[serde(rename = "N")]
    NotImplemented,
    #[serde(rename = "O")]
    None,
    #[serde(rename = "B")]
    Bool(bool),
    #[serde(rename = "I")]
    Int(i64),
    #[serde(rename = "F")]
    Float(f64),
    /// An interned string literal. The StringId references the string in the Interns table.
    /// To get the actual string content, use `interns.get(string_id)`.
    #[serde(rename = "T")]
    InternString(StringId),
    /// A short UTF-8 string stored directly in the value slot.
    #[serde(rename = "S")]
    InlineString(InlineStr),
    /// An interned bytes literal. The BytesId references the bytes in the Interns table.
    /// To get the actual bytes content, use `interns.get_bytes(bytes_id)`.
    #[serde(rename = "R")]
    InternBytes(BytesId),
    /// An interned long integer literal. The `LongIntId` references the `BigInt` in the Interns table.
    /// Used for integer literals exceeding i64 range; loading them shares the interned payload.
    #[serde(rename = "L")]
    InternLongInt(LongIntId),
    /// A builtin function or exception type
    #[serde(rename = "A")]
    Builtin(Builtins),
    /// A function from a module (not a global builtin).
    /// Module functions require importing a module to access (e.g., `asyncio.gather`).
    #[serde(rename = "M")]
    ModuleFunction(ModuleFunctions),
    /// A method descriptor read from a native class.
    #[serde(rename = "W")]
    NativeMethod(NativeMethod),
    /// A function defined in the module (not a closure, doesn't capture any variables)
    #[serde(rename = "D")]
    DefFunction(FunctionId),
    /// A marker value representing special objects like sys.stdout/stderr.
    /// These exist but have minimal functionality in the sandboxed environment.
    #[serde(rename = "K")]
    Marker(Marker),
    /// A property descriptor that computes its value when accessed.
    /// When retrieved via `py_getattr`, the property's getter is invoked.
    #[serde(rename = "P")]
    Property(Property),

    // Heap-allocated values (stored in arena)
    #[serde(rename = "C")]
    Ref(HeapId),

    /// Sentinel value indicating this Value was properly cleaned up via `drop_with`.
    /// Only exists when `memory-model-checks` feature is enabled. Used to verify reference counting
    /// correctness - if a `Ref` variant is dropped without calling `drop_with`, the
    /// Drop impl will panic.
    #[cfg(feature = "memory-model-checks")]
    #[serde(rename = "G")]
    Dereferenced,
}

/// Scoped view of a value that keeps a referenced heap entry open for repeated operations.
pub(crate) enum ValueRead<'h, 'v> {
    /// Immediate values need no heap access.
    Immediate(&'v Value),
    /// Heap values retain the typed heap object handle.
    Heap {
        value: PyValue<'h>,
        /// `py_next` calls made through this view, keying its amortized
        /// time check.
        steps: usize,
    },
}

impl<'h> ValueRead<'h, '_> {
    /// Advances this value without reacquiring its heap entry.
    ///
    /// This is the timeout boundary for Rust-side loops over retained iterators
    /// (amortized on the view's step count). Bytecode iteration dispatches
    /// directly after the VM's per-opcode check.
    ///
    /// The step count lives on the view, so a loop must hold one across its
    /// iterations; rebuilding one per call (as `itertools.chain` does) never
    /// polls, and is only safe under a caller whose own view counts.
    pub(crate) fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match self {
            Self::Immediate(value) => Err(ExcType::type_error_not_iterator(&value.py_type_name(vm))),
            Self::Heap { value, steps } => {
                vm.heap.tracker().check_memory_time_every(*steps)?;
                *steps += 1;
                value.next_sync(vm)
            }
        }
    }

    /// Returns the iterator's internal remaining-length hint when available.
    pub(crate) fn iter_size_hint(&self, vm: &VM<'h>) -> usize {
        match self {
            Self::Heap {
                value: PyValue::ListIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(vm.heap),
            Self::Heap {
                value: PyValue::DequeIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(vm.heap),
            Self::Heap {
                value: PyValue::TupleIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(vm.heap),
            Self::Heap {
                value: PyValue::StringIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(vm),
            Self::Heap {
                value: PyValue::BytesIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(vm),
            Self::Heap {
                value: PyValue::RangeIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(),
            Self::Heap {
                value: PyValue::DictKeyIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(),
            Self::Heap {
                value: PyValue::DictItemIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(),
            Self::Heap {
                value: PyValue::DictValueIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(),
            Self::Heap {
                value: PyValue::SetIterator(iter),
                ..
            } => iter.get(vm.heap).size_hint(),
            Self::Heap {
                value: PyValue::Itertools(iter),
                ..
            } => iter.get(vm.heap).size_hint(),
            _ => 0,
        }
    }
}

/// Size of a single `Value` slot in bytes.
///
/// Used to preflight operations that allocate many value slots at once.
pub(crate) const VALUE_SIZE: usize = mem::size_of::<Value>();

/// Runs a protocol method on the Python-type view of `$value`.
///
/// Immediate ints dominate arithmetic and truth tests in hot loops, so they open
/// their `PyInt` view directly instead of building the full `PyValue`
/// (whose wide match the optimizer cannot thread through). `PyValue::Int`
/// forwards every protocol to the same `PyInt`, so semantics are unchanged.
macro_rules! dispatch_py_value {
    ($value:expr, $vm:expr, |$view:ident| $body:expr) => {
        match $value {
            Value::Int(small) => {
                let $view = PyInt::Small(*small);
                $body
            }
            value => {
                let $view = value.py_value($vm);
                $body
            }
        }
    };
}

/// Drop implementation that panics if a `Ref` variant is dropped without calling `drop_with`.
/// This helps catch reference counting bugs during development/testing.
/// Only enabled when the `memory-model-checks` feature is active.
#[cfg(feature = "memory-model-checks")]
impl Drop for Value {
    fn drop(&mut self) {
        if let Self::Ref(id) = self {
            panic!("Value::Ref({id:?}) dropped without calling drop_with() - this is a reference counting bug");
        }
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<Type> for Value {
    fn from(ty: Type) -> Self {
        Self::Builtin(Builtins::Type(ty))
    }
}

impl From<BuiltinsFunctions> for Value {
    fn from(function: BuiltinsFunctions) -> Self {
        Self::Builtin(Builtins::Function(function))
    }
}

impl From<FrozenFunctions> for Value {
    fn from(function: FrozenFunctions) -> Self {
        Self::ModuleFunction(ModuleFunctions::Frozen(function))
    }
}

impl<'h> PyTrait<'h> for Value {
    /// Forwards to the inherent [`Value::py_type_name`], so generic `PyTrait`
    /// callers also see the real class name of a named tuple or host instance.
    fn py_type_name(&self, vm: &VM<'h>) -> Cow<'h, str> {
        Self::py_type_name(self, vm)
    }

    fn py_type(&self, vm: &VM<'_>) -> TypeRef {
        match self {
            Self::Undefined => panic!("Cannot get type of undefined value"),
            Self::Ellipsis => Type::Ellipsis.into(),
            Self::NotImplemented => Type::NotImplementedType.into(),
            Self::None => Type::NoneType.into(),
            Self::Bool(_) => Type::Bool.into(),
            Self::Int(_) | Self::InternLongInt(_) => Type::Int.into(),
            Self::Float(_) => Type::Float.into(),
            Self::InternString(_) => Type::Str.into(),
            Self::InlineString(_) => Type::Str.into(),
            Self::InternBytes(_) => Type::Bytes.into(),
            Self::Builtin(c) => c.py_type().into(),
            Self::NativeMethod(_) => Type::MethodDescriptor.into(),
            Self::ModuleFunction(_) => Type::BuiltinFunction.into(),
            Self::DefFunction(_) => Type::Function.into(),
            Self::Marker(m) => m.py_type().into(),
            Self::Property(_) => Type::Property.into(),
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap).py_type(vm),
            #[cfg(feature = "memory-model-checks")]
            Self::Dereferenced => panic!("Cannot access Dereferenced object"),
        }
    }

    fn py_len(&self, vm: &VM<'_>) -> RunResult<Option<usize>> {
        self.py_value(vm).py_len(vm)
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'_>) -> RunResult<Option<bool>> {
        match self {
            // `Undefined` is a sentinel and is never equal to anything.
            Self::Undefined => Ok(Some(false)),

            Self::None => Ok(matches!(other, Self::None).then_some(true)),
            Self::Ellipsis => Ok(matches!(other, Self::Ellipsis).then_some(true)),
            Self::NotImplemented => Ok(matches!(other, Self::NotImplemented).then_some(true)),
            Self::Bool(b) => Ok(eq_i64(i64::from(*b), other, vm)),
            Self::Int(a) => Ok(eq_i64(*a, other, vm)),
            Self::Float(f) => Ok(eq_f64(*f, other, vm)),
            Self::InternLongInt(id) => Ok(eq_bigint(vm.interns.get_long_int(*id), other, vm)),
            Self::InternString(id) => Ok(match other {
                // Interned strings are deduplicated, so equal ids ⇔ equal content.
                Self::InternString(o) => Some(id == o),
                _ => eq_str(vm.interns.get_str(*id), other, vm),
            }),
            Self::InlineString(text) => Ok(text.eq_value(other, vm)),
            Self::InternBytes(id) => Ok(match other {
                // Fast path for the same interned bytes; otherwise compare content
                // (interned bytes are not deduplicated, unlike strings).
                Self::InternBytes(o) if id == o => Some(true),
                _ => eq_bytes(vm.interns.get_bytes(*id), other, vm),
            }),
            Self::Builtin(b) => Ok(match other {
                Self::Builtin(o) => Some(b == o),
                _ => None,
            }),
            Self::NativeMethod(m) => Ok(match other {
                Self::NativeMethod(o) => Some(m == o),
                _ => None,
            }),
            Self::ModuleFunction(mf) => Ok(match other {
                Self::ModuleFunction(o) => Some(mf == o),
                _ => None,
            }),
            Self::DefFunction(f) => Ok(match other {
                Self::DefFunction(o) => Some(f == o),
                _ => None,
            }),
            Self::Marker(m) => Ok(match other {
                Self::Marker(o) => Some(m == o),
                _ => None,
            }),
            Self::Property(p) => Ok(match other {
                Self::Property(o) => Some(p == o),
                _ => None,
            }),
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap).py_eq_impl(other, vm),
            #[cfg(feature = "memory-model-checks")]
            Self::Dereferenced => panic!("Cannot access Dereferenced object"),
        }
    }

    fn py_cmp(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<CmpOrder> {
        let interns = vm.interns;
        // py_cmp handles numbers, strings, bytes, tuples, and lists.
        // Recursion depth tracking for tuples/lists is handled by their iterators.
        //
        // `from_numeric` maps a `None` from a numeric helper to
        // `CmpOrder::Unordered` (only `NaN` yields `None` there), while
        // `from_total` maps `None` from a total-order comparison to
        // `CmpOrder::Incomparable`. Any operand pair with no comparison at all
        // falls through to the catch-alls below, which try a `Decimal` operand last so
        // the common types never pay for that check.
        match (self, other) {
            (Self::Int(s), Self::Int(o)) => Ok(CmpOrder::Ordered(s.cmp(o))),
            (Self::Float(s), Self::Float(o)) => Ok(CmpOrder::from_numeric(s.partial_cmp(o))),
            // Int/float ordering is exact (no rounding of either operand).
            (Self::Int(s), Self::Float(o)) => Ok(CmpOrder::from_numeric(i64_cmp_f64(*s, *o))),
            (Self::Float(s), Self::Int(o)) => Ok(CmpOrder::from_numeric(i64_cmp_f64(*o, *s).map(Ordering::reverse))),
            (Self::Int(a), rhs) if let Some(b) = rhs.as_long_int(vm) => {
                Ok(CmpOrder::Ordered(bigint_cmp_i64(b, *a).reverse()))
            }
            (lhs, Self::Int(b)) if let Some(a) = lhs.as_long_int(vm) => Ok(CmpOrder::Ordered(bigint_cmp_i64(a, *b))),
            (Self::Float(a), rhs) if let Some(b) = rhs.as_long_int(vm) => {
                Ok(CmpOrder::from_numeric(bigint_cmp_f64(b, *a).map(Ordering::reverse)))
            }
            (lhs, Self::Float(b)) if let Some(a) = lhs.as_long_int(vm) => {
                Ok(CmpOrder::from_numeric(bigint_cmp_f64(a, *b)))
            }
            (Self::InternLongInt(a), rhs) if let Some(b) = rhs.as_long_int(vm) => {
                Ok(CmpOrder::Ordered(interns.get_long_int(*a).cmp(b)))
            }
            (lhs, Self::InternLongInt(b)) if let Some(a) = lhs.as_long_int(vm) => {
                Ok(CmpOrder::Ordered(a.cmp(interns.get_long_int(*b))))
            }
            // Bool promotion: convert to Int and re-dispatch. Recursion is bounded
            // to at most 2 levels (Bool→Int, then Int matches directly above).
            (Self::Bool(s), _) => Self::Int(i64::from(*s)).py_cmp(other, vm),
            (_, Self::Bool(s)) => self.py_cmp(&Self::Int(i64::from(*s)), vm),
            // Ref vs Ref comparison: same-kind heap values, then a `Decimal` operand
            (Self::Ref(id1), Self::Ref(id2)) => {
                let order = cmp_heap_pair(*id1, *id2, vm)?;
                if order == CmpOrder::Incomparable {
                    decimal_cmp_or_incomparable(self, other, vm)
                } else {
                    Ok(order)
                }
            }
            // Interned string comparisons
            (Self::InternString(s1), Self::InternString(s2)) => {
                Ok(CmpOrder::Ordered(interns.get_str(*s1).cmp(interns.get_str(*s2))))
            }
            (Self::InlineString(text), Self::Ref(id)) if let HeapData::Str(value) = vm.heap.get(*id) => {
                Ok(CmpOrder::Ordered(text.as_bytes().cmp(value.as_str().as_bytes())))
            }
            (Self::Ref(id), Self::InlineString(text)) if let HeapData::Str(value) = vm.heap.get(*id) => {
                Ok(CmpOrder::Ordered(value.as_str().as_bytes().cmp(text.as_bytes())))
            }
            (Self::InlineString(left), Self::InlineString(right)) => {
                // UTF-8 byte order matches Unicode scalar order, including prefixes.
                Ok(CmpOrder::Ordered(left.as_bytes().cmp(right.as_bytes())))
            }
            (Self::InlineString(text), Self::InternString(id)) => {
                Ok(CmpOrder::Ordered(text.as_bytes().cmp(interns.get_str(*id).as_bytes())))
            }
            (Self::InternString(id), Self::InlineString(text)) => {
                Ok(CmpOrder::Ordered(interns.get_str(*id).as_bytes().cmp(text.as_bytes())))
            }
            // Cross-type string comparisons: interned vs heap-allocated
            (Self::InternString(s1), Self::Ref(id2)) if let HeapData::Str(s2) = vm.heap.get(*id2) => {
                Ok(CmpOrder::Ordered(interns.get_str(*s1).cmp(s2.as_str())))
            }
            (Self::Ref(id1), Self::InternString(s2)) if let HeapData::Str(s1) = vm.heap.get(*id1) => {
                Ok(CmpOrder::Ordered(s1.as_str().cmp(interns.get_str(*s2))))
            }
            (Self::InternBytes(b1), Self::InternBytes(b2)) => {
                Ok(CmpOrder::Ordered(interns.get_bytes(*b1).cmp(interns.get_bytes(*b2))))
            }
            // Cross-type bytes comparisons: interned vs heap-allocated
            (Self::InternBytes(b1), Self::Ref(id2)) if let HeapData::Bytes(b2) = vm.heap.get(*id2) => {
                Ok(CmpOrder::Ordered(interns.get_bytes(*b1).cmp(b2.as_slice())))
            }
            (Self::Ref(id1), Self::InternBytes(b2)) if let HeapData::Bytes(b1) = vm.heap.get(*id1) => {
                Ok(CmpOrder::Ordered(b1.as_slice().cmp(interns.get_bytes(*b2))))
            }
            _ => decimal_cmp_or_incomparable(self, other, vm),
        }
    }

    fn py_bool(&self, vm: &mut VM<'_>) -> RunResult<bool> {
        // Comparison results feed every conditional jump; answer them before opening a view.
        if let Self::Bool(value) = self {
            return Ok(*value);
        }
        dispatch_py_value!(self, vm, |view| view.py_bool(vm))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'_>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        self.py_value(vm).py_repr_fmt(f, vm, heap_ids)
    }

    /// Overrides the default `py_repr` with allocation-light fast paths for the
    /// values whose repr is cheap to produce:
    /// - singletons (`None`/`True`/`False`/`Ellipsis`) resolve to a pre-interned
    ///   `StringId`, so `repr`/`str`/`print`/f-strings allocate nothing at all;
    /// - `int` formats via `itoa` straight into a right-sized `Value::from_str`,
    ///   skipping the grow-then-shrink intermediate `String`.
    ///
    /// Every other variant takes the generic `py_repr_fmt` buffered path. `str`
    /// is also served allocation-free, but by [`py_str`](Self::py_str) — `repr`
    /// of a `str` still needs a buffer for quoting/escaping.
    fn py_repr(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        match self {
            Self::None => Ok(Self::InternString(vm.interns.intern_static(StaticStrings::NoneRepr))),
            Self::Bool(true) => Ok(Self::InternString(vm.interns.intern_static(StaticStrings::TrueRepr))),
            Self::Bool(false) => Ok(Self::InternString(vm.interns.intern_static(StaticStrings::FalseRepr))),
            Self::Ellipsis => Ok(Self::InternString(
                vm.interns.intern_static(StaticStrings::EllipsisRepr),
            )),
            Self::NotImplemented => Ok(Self::InternString(
                vm.interns.intern_static(StaticStrings::NotImplementedRepr),
            )),
            Self::Int(i) => Ok(Self::from_str(itoa::Buffer::new().format(*i), vm.heap)),
            _ => Ok(Self::from_str(self.py_repr_string(vm)?, vm.heap)),
        }
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        match self {
            // Interned/heap strings are already what `str()` returns — hand the
            // same value back (inc-ref'd for the heap case) instead of cloning
            // the bytes into a fresh allocation.
            Self::InternString(string_id) => Ok(Self::InternString(*string_id)),
            Self::InlineString(text) => Ok(Self::InlineString(*text)),
            Self::Ref(id) if matches!(vm.heap.get(*id), HeapData::Str(_)) => Ok(self.clone_with_heap(vm.heap)),
            // Instances dispatch to a user `__str__`/`__repr__` (needs the heap id).
            Self::Ref(id) if matches!(vm.heap.get(*id), HeapData::Instance(_)) => instance_str(*id, vm),
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap).py_str(vm),
            _ => self.py_repr(vm),
        }
    }

    /// For lists/deques, tries user `__radd__` before native extension from an iterable.
    /// A reflected result replaces the value; native extension preserves the container's identity.
    fn py_iadd_impl(&mut self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        // CPython tries numeric addition, including the RHS's `__radd__`, before
        // sequence in-place concatenation. A user operand can therefore replace
        // the assigned value even if it is iterable; aliases keep the original container.
        // Only an absent or declined `__radd__` permits native extension; errors propagate.
        let sequence = matches!(self.py_type_heap(vm.heap).native(), Some(Type::List | Type::Deque));
        if sequence
            && other.is_instance(vm.heap)
            && let Some(result) = other.py_radd_impl(self, vm)?
        {
            let old = mem::replace(self, result);
            old.drop_with(vm);
            return Ok(true);
        }

        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_iadd_impl(other, vm)
        } else {
            Ok(false)
        }
    }

    /// For lists/deques, tries user `__rmul__` before native repetition through `__index__`.
    /// A reflected result replaces the value; native repetition preserves the container's identity.
    fn py_imul_impl(&mut self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        // CPython tries numeric multiplication, including the RHS's `__rmul__`, before
        // sequence in-place repetition. A user operand can therefore replace
        // the assigned value even if it implements `__index__`; aliases keep the original container.
        // Only an absent or declined `__rmul__` permits native repetition; errors propagate.
        let sequence = matches!(self.py_type_heap(vm.heap).native(), Some(Type::List | Type::Deque));
        if sequence
            && other.is_instance(vm.heap)
            && let Some(result) = other.py_rmul_impl(self, vm)?
        {
            let old = mem::replace(self, result);
            old.drop_with(vm);
            return Ok(true);
        }

        if let Self::Ref(id) = self {
            let handled = PyValue::from_heap(*id, vm.heap).py_imul_impl(other, vm)?;
            if !handled && sequence && other.is_instance(vm.heap) {
                // `__rmul__` already declined; binary dispatch would call it a second time.
                return Err(ExcType::type_error_sequence_repeat(other.py_type_name(vm)));
            }
            Ok(handled)
        } else {
            Ok(false)
        }
    }

    fn py_ixor_impl(&mut self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_ixor_impl(other, vm)
        } else {
            Ok(false)
        }
    }

    fn py_isub_impl(&mut self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_isub_impl(other, vm)
        } else {
            Ok(false)
        }
    }

    fn py_iand_impl(&mut self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_iand_impl(other, vm)
        } else {
            Ok(false)
        }
    }

    fn py_ior_impl(&mut self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_ior_impl(other, vm)
        } else {
            Ok(false)
        }
    }

    fn py_cmp_op(&self, other: &Self, op: CmpOperator, vm: &mut VM<'_>) -> RunResult<Option<bool>> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_cmp_op(other, op, vm)
        } else {
            Ok(None)
        }
    }

    fn py_index_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_index_impl(vm))
    }

    fn py_abs_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_abs_impl(vm))
    }

    fn py_invert_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_invert_impl(vm))
    }

    fn py_round_impl(&self, ndigits: Option<&Self>, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_round_impl(ndigits, vm))
    }

    fn py_int_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_int_impl(vm))
    }

    fn py_float_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<f64>> {
        dispatch_py_value!(self, vm, |view| view.py_float_impl(vm))
    }

    fn py_floor_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_floor_impl(vm))
    }

    fn py_ceil_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_ceil_impl(vm))
    }

    fn py_trunc_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_trunc_impl(vm))
    }

    fn py_neg_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_neg_impl(vm))
    }

    fn py_pos_impl(&self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_pos_impl(vm))
    }

    /// One-sided implementation of Python `+` over logical operand types.
    fn py_add_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_add_impl(other, vm))
    }

    /// Reflected implementation of Python `+`.
    fn py_radd_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_radd_impl(other, vm))
    }

    /// One-sided implementation of Python `-`.
    fn py_sub_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_sub_impl(other, vm))
    }

    /// Reflected implementation of Python `-`.
    fn py_rsub_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rsub_impl(other, vm))
    }

    /// One-sided implementation of Python `*` over logical operand types.
    fn py_mul_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_mul_impl(other, vm))
    }

    /// Reflected implementation of Python `*`, including sequence repetition.
    fn py_rmul_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rmul_impl(other, vm))
    }

    /// One-sided implementation of Python `/`.
    fn py_truediv_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_truediv_impl(other, vm))
    }

    /// Reflected implementation of Python `/`.
    fn py_rtruediv_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rtruediv_impl(other, vm))
    }

    /// One-sided implementation of Python `//`.
    fn py_floordiv_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_floordiv_impl(other, vm))
    }

    /// Reflected implementation of Python `//`.
    fn py_rfloordiv_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rfloordiv_impl(other, vm))
    }

    /// One-sided implementation of Python `%`.
    fn py_mod_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_mod_impl(other, vm))
    }

    /// Reflected implementation of Python `%`.
    fn py_rmod_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rmod_impl(other, vm))
    }

    /// One-sided implementation of Python `divmod()`.
    fn py_divmod_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_divmod_impl(other, vm))
    }

    /// Reflected implementation of Python `divmod()`.
    fn py_rdivmod_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rdivmod_impl(other, vm))
    }

    /// One-sided implementation of Python `** or pow()`.
    fn py_pow_impl(&self, other: &Self, modulus: Option<&Self>, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_pow_impl(other, modulus, vm))
    }

    /// Reflected implementation of Python `** or pow()`.
    fn py_rpow_impl(&self, other: &Self, modulus: Option<&Self>, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rpow_impl(other, modulus, vm))
    }

    /// One-sided implementation of Python `&`.
    fn py_and_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_and_impl(other, vm))
    }

    /// Reflected implementation of Python `&`.
    fn py_rand_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rand_impl(other, vm))
    }

    /// One-sided implementation of Python `|`.
    fn py_or_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_or_impl(other, vm))
    }

    /// Reflected implementation of Python `|`.
    fn py_ror_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_ror_impl(other, vm))
    }

    /// One-sided implementation of Python `^`.
    fn py_xor_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_xor_impl(other, vm))
    }

    /// Reflected implementation of Python `^`.
    fn py_rxor_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rxor_impl(other, vm))
    }

    /// One-sided implementation of Python `<<`.
    fn py_lshift_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_lshift_impl(other, vm))
    }

    /// Reflected implementation of Python `<<`.
    fn py_rlshift_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rlshift_impl(other, vm))
    }

    /// One-sided implementation of Python `>>`.
    fn py_rshift_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rshift_impl(other, vm))
    }

    /// Reflected implementation of Python `>>`.
    fn py_rrshift_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        dispatch_py_value!(self, vm, |view| view.py_rrshift_impl(other, vm))
    }

    /// One-sided implementation of matrix multiplication.
    fn py_matmul_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_matmul_impl(other, vm)
        } else {
            Ok(None)
        }
    }

    /// Reflected implementation of matrix multiplication.
    fn py_rmatmul_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_rmatmul_impl(other, vm)
        } else {
            Ok(None)
        }
    }

    fn py_getitem(&self, key: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.py_value(vm).subscript(key, vm)
    }

    fn py_setitem(&mut self, key: Self, value: Self, vm: &mut VM<'_>) -> RunResult<()> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_setitem(key, value, vm)
        } else {
            key.drop_with(vm);
            value.drop_with(vm);
            Err(ExcType::type_error_not_sub_assignment(&self.py_type_name(vm)))
        }
    }

    fn py_delitem(&self, key: Self, vm: &mut VM<'_>) -> RunResult<()> {
        self.py_value(vm).py_delitem(key, vm)
    }

    fn py_is_iterator(&self, vm: &VM<'_>) -> bool {
        // No immediate value is an iterator; interned `str`/`bytes` are iterable
        // but, as in CPython, are not their own iterators.
        match self {
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap).py_is_iterator(vm),
            _ => false,
        }
    }

    fn py_is_iterable(&self, vm: &VM<'_>) -> bool {
        match self {
            // Interned string and bytes literals iterate without ever reaching
            // the heap, so they answer here rather than through a heap-backed `PyValue`.
            Self::InternString(_) | Self::InlineString(_) | Self::InternBytes(_) => true,
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap).py_is_iterable(vm),
            _ => false,
        }
    }

    fn py_iter(&self, vm: &mut VM<'_>) -> RunResult<CallResult> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_iter(vm)
        } else {
            match self {
                Self::InternString(id) => PyStr::Interned(*id).py_iter(vm),
                Self::InlineString(text) => PyStr::Inline(*text).py_iter(vm),
                Self::InternBytes(id) => Ok(CallResult::Value(BytesIterator::from_intern(*id, vm))),
                _ => Err(ExcType::type_error_not_iterable(&self.py_type_name(vm))),
            }
        }
    }

    fn py_next(&mut self, vm: &mut VM<'_>) -> RunResult<Option<CallResult>> {
        if let Self::Ref(id) = self {
            PyValue::from_heap(*id, vm.heap).py_next(vm)
        } else {
            Err(ExcType::type_error_not_iterator(&self.py_type_name(vm)))
        }
    }
}

/// Orders two heap values of the same kind: long ints, strings, bytes, sequences,
/// temporal values and paths; `Incomparable` for any other pair.
///
/// Separate from `py_cmp` so its read guards are released before the caller's
/// `Decimal` fallback, which needs the heap mutably.
fn cmp_heap_pair(id1: HeapId, id2: HeapId, vm: &mut VM<'_>) -> RunResult<CmpOrder> {
    match (vm.heap.read(id1), vm.heap.read(id2)) {
        (HeapReadOutput::LongInt(a), HeapReadOutput::LongInt(b)) => {
            Ok(CmpOrder::Ordered(a.get(vm.heap).inner().cmp(b.get(vm.heap).inner())))
        }
        (HeapReadOutput::Str(lhs_heap_string), HeapReadOutput::Str(rhs_heap_string)) => {
            PyStr::Heap(lhs_heap_string).py_cmp(&PyStr::Heap(rhs_heap_string), vm)
        }
        (HeapReadOutput::Bytes(a), HeapReadOutput::Bytes(b)) => Ok(CmpOrder::Ordered(
            a.get(vm.heap).as_slice().cmp(b.get(vm.heap).as_slice()),
        )),
        (HeapReadOutput::Tuple(a), HeapReadOutput::Tuple(b)) => a.py_cmp(&b, vm),
        // A namedtuple orders like the tuple it subclasses, including
        // against a plain tuple in either direction. Both sides are
        // cloned first because the comparison needs `&mut VM`, which
        // cannot coexist with two live `HeapRead`s. Guard the first clone
        // while the second clone's memory check can still fail.
        (HeapReadOutput::NamedTuple(a), HeapReadOutput::NamedTuple(b)) => {
            let mut a_items = DropGuard::new(a.cloned_items(vm, Vec::with_capacity)?, vm);
            let b_items = b.cloned_items(a_items.ctx(), Vec::with_capacity)?;
            cmp_item_seqs(a_items.into_inner(), b_items, vm)
        }
        (HeapReadOutput::NamedTuple(a), HeapReadOutput::Tuple(b)) => {
            let mut a_items = DropGuard::new(a.cloned_items(vm, Vec::with_capacity)?, vm);
            let b_items = b.cloned_items(a_items.ctx())?;
            cmp_item_seqs(a_items.into_inner(), b_items, vm)
        }
        (HeapReadOutput::Tuple(a), HeapReadOutput::NamedTuple(b)) => {
            let mut a_items = DropGuard::new(a.cloned_items(vm)?, vm);
            let b_items = b.cloned_items(a_items.ctx(), Vec::with_capacity)?;
            cmp_item_seqs(a_items.into_inner(), b_items, vm)
        }
        (HeapReadOutput::List(a), HeapReadOutput::List(b)) => a.py_cmp(&b, vm),
        (HeapReadOutput::Deque(a), HeapReadOutput::Deque(b)) => a.py_cmp(&b, vm),
        (HeapReadOutput::Date(a), HeapReadOutput::Date(b)) => {
            Ok(CmpOrder::from_total(a.get(vm.heap).partial_cmp(b.get(vm.heap))))
        }
        (HeapReadOutput::DateTime(a), HeapReadOutput::DateTime(b)) => a.py_cmp(&b, vm),
        (HeapReadOutput::Time(a), HeapReadOutput::Time(b)) => a.py_cmp(&b, vm),
        (HeapReadOutput::TimeDelta(a), HeapReadOutput::TimeDelta(b)) => {
            Ok(CmpOrder::from_total(a.get(vm.heap).partial_cmp(b.get(vm.heap))))
        }
        (HeapReadOutput::Path(a), HeapReadOutput::Path(b)) => a.py_cmp(&b, vm),
        _ => Ok(CmpOrder::Incomparable),
    }
}

/// The ordering of a pair with a `Decimal` operand, `Incomparable` for any other pair.
///
/// Tried only once the common types have missed, keeping them off this check.
fn decimal_cmp_or_incomparable(lhs: &Value, rhs: &Value, vm: &mut VM<'_>) -> RunResult<CmpOrder> {
    Ok(decimal::py::cmp_order(lhs, rhs, vm)?.unwrap_or(CmpOrder::Incomparable))
}

/// `Value` releases its (possible) heap reference through any [`ContainsHeap`]
/// context — `Heap`, `HeapReader`, `VM`, or the json `Encoder`. Forwards to the
/// inherent [`Value::drop_with`], which also serves direct callers.
impl<C: ContainsHeap> DropWithContext<C> for Value {
    #[inline]
    fn drop_with(self, ctx: &mut C) {
        // Resolves to the inherent `Value::drop_with` (inherent methods take
        // priority), not this trait method — so no recursion.
        Self::drop_with(self, ctx);
    }
}

impl Value {
    /// Constructs the view immediately and transfers ownership to the wrapper.
    /// On a type mismatch, returns the original value for the caller to handle.
    pub(crate) fn try_into_view<'h, T: ValueView<'h>>(self, vm: &VM<'h>) -> Result<OwnedView<T>, Self> {
        match T::from_value(&self, vm) {
            Some(view) => Ok(OwnedView { value: self, view }),
            None => Err(self),
        }
    }

    /// Allocates a heap payload and transfers its initial reference to the returned value.
    pub(crate) fn allocate<T: HeapPayload>(payload: T, heap: &Heap) -> Self {
        Self::Ref(heap.allocate(payload.into_heap_data()))
    }

    /// Opens a Python-type view without copying heap payloads or borrowing this owner.
    /// Drop the view before releasing the owning `Value`, so its heap readers are gone at cleanup.
    pub(crate) fn py_value<'h>(&self, vm: &VM<'h>) -> PyValue<'h> {
        match self {
            Self::InternString(id) => PyValue::Str(PyStr::Interned(*id)),
            Self::InlineString(text) => PyValue::Str(PyStr::Inline(*text)),
            Self::InternBytes(id) => PyValue::Bytes(PyBytes::Interned(*id)),
            Self::Int(value) => PyValue::Int(PyInt::Small(*value)),
            Self::InternLongInt(id) => PyValue::Int(PyInt::Interned(*id)),
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap),
            Self::Undefined => PyValue::Undefined,
            Self::Ellipsis => PyValue::Ellipsis,
            Self::NotImplemented => PyValue::NotImplemented,
            Self::None => PyValue::None,
            Self::Bool(value) => PyValue::Bool(*value),
            Self::Float(value) => PyValue::Float(*value),
            Self::Builtin(value) => PyValue::Builtin(*value),
            Self::NativeMethod(method) => PyValue::NativeMethod(*method),
            Self::ModuleFunction(value) => PyValue::ModuleFunction(*value),
            Self::DefFunction(id) => PyValue::DefFunction(*id),
            Self::Marker(value) => PyValue::Marker(*value),
            Self::Property(value) => PyValue::Property(*value),
            #[cfg(feature = "memory-model-checks")]
            Self::Dereferenced => panic!("Cannot access Dereferenced object"),
        }
    }

    #[cfg(test)]
    pub(crate) fn inline_str(&self) -> Option<&str> {
        let Self::InlineString(text) = self else {
            return None;
        };
        Some(text.as_str())
    }

    /// The class `type(self)` returns: [`py_type`](PyTrait::py_type), except
    /// that a factory-made named tuple, which dispatches as the native
    /// `namedtuple` type, belongs to its class object.
    #[must_use]
    pub(crate) fn py_class(&self, vm: &VM<'_>) -> TypeRef {
        match self {
            Self::Ref(id)
                if let HeapData::NamedTuple(nt) = vm.heap.get(*id)
                    && let Some(class_id) = nt.class_id() =>
            {
                TypeRef::Class(class_id)
            }
            _ => self.py_type(vm),
        }
    }

    /// Whether this is an instance of a user-defined class (`HeapData::Instance`).
    #[must_use]
    pub(crate) fn is_instance(&self, heap: &Heap) -> bool {
        matches!(self, Self::Ref(id) if matches!(heap.get(*id), HeapData::Instance(_)))
    }

    /// Returns the Python `Type` for this value using only `&Heap` (no full VM borrow).
    ///
    /// Wraps [`py_type_shallow`](Self::py_type_shallow) for immediate values and
    /// delegates to [`HeapData::py_type`] for `Value::Ref`. Useful in code paths
    /// that need a type label (e.g. CPython-style "argument N must be X, not Y"
    /// errors) but don't have a `&VM` handy — notably the macro-generated
    /// `from_args` bodies, which are passed `heap` + `interns` rather than a VM.
    #[must_use]
    pub(crate) fn py_type_heap(&self, heap: &Heap) -> TypeRef {
        match self {
            Self::Ref(id) => heap.get(*id).py_type(),
            _ => self.py_type_shallow().into(),
        }
    }

    /// Resolved display name of this value's type for error messages and
    /// reprs — user-class instances, named tuples, and host class instances
    /// render as their real class name rather than a generic placeholder.
    ///
    /// The result borrows only `vm.interns` (never the heap), so it can be
    /// captured before `drop_with` cleanup and formatted after.
    #[must_use]
    pub(crate) fn py_type_name<'h>(&self, vm: &VM<'h>) -> Cow<'h, str> {
        self.dynamic_class_name(vm.heap, vm.interns)
            .unwrap_or_else(|| self.py_type(vm).name(vm.heap, vm.interns))
    }

    /// Borrows even heap-backed names while the caller formats a diagnostic.
    pub(crate) fn py_type_name_ref<'a>(&self, vm: &'a VM<'_>) -> &'a str {
        if let Self::Ref(id) = self
            && let HeapData::NamedTuple(tuple) = vm.heap.get(*id)
        {
            return tuple.name_either().as_str(vm.heap, vm.interns);
        }
        match self.py_type(vm) {
            TypeRef::Native(Type::Random) => "Random",
            TypeRef::Native(ty) => ty.name(),
            ty @ TypeRef::Class(_) => ty.dunder_name_ref(vm.heap, vm.interns),
        }
    }

    /// [`py_type_name`](Self::py_type_name) for contexts without a `&VM` —
    /// notably the macro-generated `from_args` bodies, which are passed
    /// `heap` + `interns` instead (mirrors [`py_type_heap`](Self::py_type_heap)).
    #[must_use]
    pub(crate) fn py_type_name_heap<'i>(&self, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
        self.dynamic_class_name(heap, interns)
            .unwrap_or_else(|| self.py_type_heap(heap).name(heap, interns))
    }

    /// Class name to use in error messages when the [`TypeRef`] does not carry
    /// it: a named tuple or a `random.Random`.
    ///
    /// Named tuples report the native `namedtuple` type but keep their class
    /// name in the heap entry, so messages name the class (`'P'`) rather than
    /// the generic `'namedtuple'`, matching CPython. That includes structseqs,
    /// whose stored name is already the qualified `sys.version_info`. `Random`
    /// is the reverse case: its `Type` name is the qualified `random.Random`,
    /// but messages use the bare class name.
    #[must_use]
    fn dynamic_class_name<'i>(&self, heap: &Heap, interns: &'i Interns) -> Option<Cow<'i, str>> {
        let Self::Ref(heap_id) = self else {
            return None;
        };
        let name = match heap.get(*heap_id) {
            HeapData::NamedTuple(nt) => nt.name_either(),
            // A Python class in CPython, so messages carry the bare name and
            // only `repr(type(x))` the module-qualified one.
            HeapData::Random(_) => return Some(Cow::Borrowed("Random")),
            _ => return None,
        };
        Some(name.to_cow(heap, interns))
    }

    /// Returns the Python `Type` for immediate (non-heap) values without VM access.
    ///
    /// For `Value::Ref` variants this cannot determine the concrete type (that requires
    /// reading from the heap), so it falls back to `Type::NoneType` as a sentinel.
    /// Callers handling `Ref` should use `HeapData::py_type()` on the resolved data instead.
    #[must_use]
    pub(crate) fn py_type_shallow(&self) -> Type {
        match self {
            Self::Undefined | Self::None => Type::NoneType,
            Self::Ellipsis => Type::Ellipsis,
            Self::NotImplemented => Type::NotImplementedType,
            Self::Bool(_) => Type::Bool,
            Self::Int(_) | Self::InternLongInt(_) => Type::Int,
            Self::Float(_) => Type::Float,
            Self::InternString(_) => Type::Str,
            Self::InlineString(_) => Type::Str,
            Self::InternBytes(_) => Type::Bytes,
            Self::Builtin(_) => Type::BuiltinFunction,
            Self::NativeMethod(_) => Type::MethodDescriptor,
            Self::ModuleFunction(_) | Self::DefFunction(_) => Type::Function,
            Self::Marker(m) => m.py_type(),
            Self::Property(_) => Type::Property,
            Self::Ref(_) => Type::NoneType, // callers should resolve Ref via HeapData::py_type()
            #[cfg(feature = "memory-model-checks")]
            Self::Dereferenced => Type::NoneType,
        }
    }

    /// Returns this value's complete structural identity.
    ///
    /// Immediate values retain Monty's value-derived identity, while heap objects
    /// use their arena index.
    pub(crate) fn id(&self) -> Identity {
        Identity::new(self)
    }

    /// Returns the Ref ID if this value is a reference, otherwise returns None.
    pub fn ref_id(&self) -> Option<HeapId> {
        match self {
            Self::Ref(id) => Some(*id),
            _ => None,
        }
    }

    /// Consumes this Value as a reference, returning the contained HeapId otherwise returns None.
    ///
    /// The caller is responsible for ensuring the `HeapId` is properly decref'd.
    pub fn into_ref_id(self) -> Option<HeapId> {
        match self {
            Self::Ref(id) => {
                #[cfg(feature = "memory-model-checks")]
                {
                    // Mark the value as dereferenced to prevent double-free
                    mem::forget(self);
                }
                Some(id)
            }
            _ => None,
        }
    }

    /// Python-visible `is` operator using complete structural identity.
    ///
    /// Values compare using their full immediate or arena identity.
    pub fn is(&self, other: &Self) -> bool {
        self.id() == other.id()
    }

    /// Whether this value is Python's `NotImplemented` singleton.
    #[must_use]
    pub(crate) fn is_not_implemented(&self) -> bool {
        matches!(self, Self::NotImplemented)
    }

    /// Equality as containers perform it: identity before user equality.
    pub fn py_eq(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        if self.is(other) {
            Ok(true)
        } else {
            self.py_eq_operator(other, vm)
        }
    }

    /// Python's `==` operator normalized to a boolean.
    pub fn py_eq_operator(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        let result = self.py_rich_eq(other, vm)?;
        defer_drop!(result, vm);
        result.py_bool(vm)
    }

    /// Direct Python `==`, preserving any arbitrary value returned by `__eq__`.
    ///
    /// Tries the left operand, then reflected equality when it returns
    /// `NotImplemented`, or the right operand first when its class is a strict
    /// subclass of the left's; identity is the final fallback after both decline.
    pub(crate) fn py_rich_eq(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        if let (Self::Int(a), Self::Int(b)) = (self, other) {
            return Ok(Self::Bool(a == b));
        }
        if let (Self::Bool(a), Self::Bool(b)) = (self, other) {
            return Ok(Self::Bool(a == b));
        }
        if subclass_overrides(self, other, None, vm) {
            let rhs_result = other.py_rich_eq_impl(self, vm)?;
            if !rhs_result.is_not_implemented() {
                return Ok(rhs_result);
            }
            let lhs_result = self.py_rich_eq_impl(other, vm)?;
            return Ok(if lhs_result.is_not_implemented() {
                Self::Bool(self.is(other))
            } else {
                lhs_result
            });
        }
        let lhs_result = self.py_rich_eq_impl(other, vm)?;
        if !lhs_result.is_not_implemented() {
            return Ok(lhs_result);
        }

        let rhs_result = other.py_rich_eq_impl(self, vm)?;
        if !rhs_result.is_not_implemented() {
            return Ok(rhs_result);
        }

        Ok(Self::Bool(self.is(other)))
    }

    /// Runs one side of rich equality, using `NotImplemented` to request reflected dispatch.
    fn py_rich_eq_impl(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        if let Self::Ref(id) = self
            && matches!(vm.heap.get(*id), HeapData::Instance(_))
        {
            if let Some(result) = instance_user_eq(*id, other, vm)? {
                Ok(result)
            } else if self.is(other) {
                Ok(Self::Bool(true))
            } else {
                Ok(Self::NotImplemented)
            }
        } else if let Some(result) = self.py_eq_impl(other, vm)? {
            Ok(Self::Bool(result))
        } else {
            Ok(Self::NotImplemented)
        }
    }

    /// Acquires and validates an iterator, allowing user `__iter__` methods to suspend.
    /// Rust consumers which cannot yield must explicitly require synchronous completion.
    pub fn py_iter(&self, vm: &mut VM<'_>) -> RunResult<CallResult> {
        <Self as PyTrait<'_>>::py_iter(self, vm)
    }

    /// Converts an owned value into its Python iterator and releases the original reference.
    ///
    /// This is the ownership-preserving entry point for Rust consumers of the
    /// iteration protocol; the pending call or resulting iterator retains its source as needed.
    pub(crate) fn into_py_iter(self, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let iterator = self.py_iter(vm);
        self.drop_with(vm);
        iterator
    }

    /// Creates a scoped view that retains this value's heap reader when needed.
    pub(crate) fn read<'h, 'v>(&'v self, vm: &VM<'h>) -> ValueRead<'h, 'v> {
        match self {
            Self::Ref(id) => ValueRead::Heap {
                value: PyValue::from_heap(*id, vm.heap),
                steps: 0,
            },
            _ => ValueRead::Immediate(self),
        }
    }

    /// Borrows the referenced payload for the lifetime of the heap borrow.
    pub(crate) fn get_as<'a, T: HeapPayload>(&self, heap: &'a Heap) -> Option<&'a T> {
        T::from_heap_data(heap.get(self.ref_id()?))
    }

    /// Opens a typed reader when this value references a heap object of type `T`.
    pub(crate) fn read_as<'h, T: HeapPayload>(&self, heap: &HeapReader<'h>) -> Option<HeapObjectRead<'h, T>> {
        heap.read_as::<T>(self.ref_id()?)
    }

    /// Reads the heap entry this value references, or `None` if it is not a
    /// heap reference.
    pub(crate) fn read_heap<'a>(&self, vm: &VM<'a>) -> Option<HeapReadOutput<'a>> {
        match self {
            Self::Ref(id) => Some(vm.heap.read(*id)),
            _ => None,
        }
    }

    /// Computes the hash value for this value, used for dict keys.
    ///
    /// Returns `Ok(Some(hash))` for hashable types (immediate values and immutable heap types).
    /// Returns `Ok(None)` for unhashable types (list, dict).
    /// Returns `Err(ResourceError::Recursion)` if the recursion limit is exceeded
    /// while hashing deeply nested containers (e.g., tuples of tuples).
    ///
    /// For heap-allocated values (Ref variant), this computes the hash lazily
    /// on first use and caches it for subsequent calls.
    pub fn py_hash(&self, vm: &mut VM<'_>) -> RunResult<Option<HashValue>> {
        // The hot arms (int/str/ref) return precomputed or cached hashes; only the
        // cold arms construct a hasher, via `hash_one`.
        match self {
            Self::InternString(string_id) => PyStr::Interned(*string_id).py_hash(vm),
            Self::InlineString(text) => PyStr::Inline(*text).py_hash(vm),
            Self::InternBytes(bytes_id) => Ok(Some(vm.interns.bytes_hash(*bytes_id))),
            Self::InternLongInt(long_int_id) => Ok(Some(vm.interns.long_int_hash(*long_int_id))),
            // Bool and int hash directly as their value, and are equivalent
            Self::Bool(b) => Ok(Some(HashValue::new((*b).into()))),
            Self::Int(i) => Ok(Some(HashValue::new(i.cast_unsigned()))),
            Self::Float(f) => Ok(Some(hash_f64(*f))),
            // For heap-allocated values, dispatch to the per-type `py_hash`
            // impl. Types that benefit from caching (Str/Bytes/Tuple/
            // NamedTuple/FrozenSet/Path) carry an inline `cached_hash`;
            // cheap-to-hash types recompute each call.
            Self::Ref(id) => PyValue::from_heap(*id, vm.heap).py_hash(vm),
            // Values with no heap identity hash by name, never by discriminant:
            // dict and set entries persist their hash, so a hash tied to an
            // enum's declaration order would break lookups in older dumps.
            Self::Undefined => Ok(Some(hash_named("singleton", "Undefined"))),
            Self::Ellipsis => Ok(Some(hash_named("singleton", "Ellipsis"))),
            Self::NotImplemented => Ok(Some(hash_named("singleton", "NotImplemented"))),
            Self::None => Ok(Some(hash_named("singleton", "None"))),
            Self::Builtin(Builtins::Function(function)) => Ok(Some(hash_named("builtin", (*function).into()))),
            // `type` was a builtin function before it joined the type table;
            // keeping that hash keeps stored dicts keyed by `type` valid.
            Self::Builtin(Builtins::Type(Type::Type)) => Ok(Some(hash_named("builtin", "type"))),
            Self::Builtin(Builtins::Type(ty)) => Ok(Some(hash_named("type", ty.name()))),
            // the `Debug` form carries the module too, so `time.sleep` and `asyncio.sleep` differ
            Self::NativeMethod(method) => Ok(Some(hash_one((
                "method_descriptor",
                method.owner.legacy_index(),
                method.name.raw(),
            )))),
            Self::ModuleFunction(function) => Ok(Some(hash_named("module_function", &format!("{function:?}")))),
            // Hash functions based on function ID
            Self::DefFunction(f_id) => Ok(Some(hash_one(f_id))),
            Self::Marker(marker) => Ok(Some(hash_named("marker", marker.0.into()))),
            Self::Property(property) => Ok(Some(hash_named("property", property.name()))),
            #[cfg(feature = "memory-model-checks")]
            Self::Dereferenced => panic!("Cannot access Dereferenced object"),
        }
    }

    /// Checks if `item` is contained in `self` (the container) — Python's `in`.
    ///
    /// Type-specific logic lives on each type's [`PyTrait::py_contains_impl`]; this
    /// resolves the value and applies CPython's protocol order: a type's own
    /// containment first (`sq_contains`), then consuming it by iteration
    /// (`tp_iter`), then `TypeError`.
    pub fn py_contains(&self, item: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        let result = self.py_value(vm).py_contains_impl(item, vm)?;
        match result {
            Some(found) => Ok(found),
            None if self.py_is_iterable(vm) => self.contains_by_iteration(item, vm),
            None => Err(ExcType::type_error_not_container(&self.py_type_name(vm))),
        }
    }

    /// Consumes `self` as an iterable, reporting whether `item` compares equal
    /// to any element — the `in` fallback for anything without `__contains__`.
    ///
    /// Only called for values already known to be iterable, so it does not
    /// re-check. An endless iterable runs until a resource limit fires.
    fn contains_by_iteration(&self, item: &Self, vm: &mut VM<'_>) -> RunResult<bool> {
        let iter = self.py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iter, vm);
        let mut iter = iter.read(vm);
        loop {
            let Some(el) = iter.py_next(vm)? else {
                break Ok(false);
            };
            let eq = item.py_eq(&el, vm);
            el.drop_with(vm);
            if eq? {
                break Ok(true);
            }
        }
    }

    /// Gets an attribute from this value.
    ///
    /// Dispatches to `py_getattr` on the underlying types where appropriate.
    /// Accepts `PyStr` to borrow interned or heap-allocated names without copying text.
    ///
    /// Returns `AttributeError` for other types or unknown attributes.
    pub fn py_getattr<'h>(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<CallResult> {
        match self {
            Self::Int(i) => match attr.static_string(vm) {
                Some(StaticStrings::Real | StaticStrings::Numerator) => {
                    return Ok(CallResult::Value(Self::Int(*i)));
                }
                Some(StaticStrings::Imag) => return Ok(CallResult::Value(Self::Int(0))),
                Some(StaticStrings::Denominator) => return Ok(CallResult::Value(Self::Int(1))),
                _ => {}
            },
            Self::InternLongInt(id) => match attr.static_string(vm) {
                Some(StaticStrings::Real | StaticStrings::Numerator) => {
                    return Ok(CallResult::Value(Self::InternLongInt(*id)));
                }
                Some(StaticStrings::Imag) => return Ok(CallResult::Value(Self::Int(0))),
                Some(StaticStrings::Denominator) => return Ok(CallResult::Value(Self::Int(1))),
                _ => {}
            },
            Self::Bool(b) => match attr.static_string(vm) {
                Some(StaticStrings::Real | StaticStrings::Numerator) => {
                    return Ok(CallResult::Value(Self::Int(i64::from(*b))));
                }
                Some(StaticStrings::Imag) => return Ok(CallResult::Value(Self::Int(0))),
                Some(StaticStrings::Denominator) => return Ok(CallResult::Value(Self::Int(1))),
                _ => {}
            },
            Self::Float(f) => match attr.static_string(vm) {
                Some(StaticStrings::Real) => return Ok(CallResult::Value(Self::Float(*f))),
                Some(StaticStrings::Imag) => return Ok(CallResult::Value(Self::Float(0.0))),
                _ => {}
            },
            // Instances resolve attributes (instance dict → class methods/vars,
            // binding methods) in a dedicated path that has the heap id needed to
            // build bound methods.
            Self::Ref(heap_id) if matches!(vm.heap.get(*heap_id), HeapData::Instance(_)) => {
                return instance_getattr(*heap_id, attr, vm);
            }
            Self::Ref(heap_id) => {
                if let Some(call_result) = PyValue::from_heap(*heap_id, vm.heap).py_getattr(attr, vm)? {
                    return Ok(call_result);
                }
                // CPython names the module, not its type, for a missing module attribute.
                if let HeapData::Module(module) = vm.heap.get(*heap_id) {
                    return Err(ExcType::attribute_error_module(
                        module.error_name(vm).ok(),
                        attr.as_str(vm),
                    ));
                }
            }
            // Type objects (`list`, `date`, `chain`) answer for themselves:
            // `__name__`, class constants and the members handed out as values
            // all live with the type, including the `AttributeError`.
            Self::Builtin(Builtins::Type(t)) => {
                return t
                    .class_getattr(attr, vm)
                    .map(CallResult::Value)
                    .ok_or_else(|| t.attribute_error(attr, vm));
            }
            Self::Builtin(Builtins::Function(func)) => match attr.as_str(vm) {
                "__name__" => {
                    let full_name: &'static str = (*func).into();
                    let name = full_name.rsplit_once('.').map_or(full_name, |(_, n)| n);
                    return Ok(CallResult::Value(Self::from_str(name, vm.heap)));
                }
                "__qualname__" => {
                    let full_name: &'static str = (*func).into();
                    return Ok(CallResult::Value(Self::from_str(full_name, vm.heap)));
                }
                "__doc__" => return Ok(CallResult::Value(Self::None)),
                "__module__" => {
                    return Ok(CallResult::Value(Self::from_str("builtins", vm.heap)));
                }
                _ => {}
            },
            Self::ModuleFunction(func) => match attr.as_str(vm) {
                "__name__" | "__qualname__" => {
                    return Ok(CallResult::Value(Self::from_str(func.to_string(), vm.heap)));
                }
                "__doc__" => return Ok(CallResult::Value(Self::None)),
                "__module__" => {
                    return Ok(CallResult::Value(Self::from_str(func.module_name(), vm.heap)));
                }
                _ => {}
            },
            Self::NativeMethod(method) => {
                if let Some(value) = method.attr(attr.as_str(vm), vm) {
                    return Ok(CallResult::Value(value));
                }
            }
            // A plain `def` has its PEP 649, defaults, and introspection attributes and nothing else.
            Self::DefFunction(func_id) => {
                if let Some(result) = annotations::function_getattr(*func_id, None, &[], attr, vm) {
                    return result;
                }
            }
            _ => {}
        }
        if let TypeRef::Native(ty) = self.py_type(vm)
            && let Some(method) = py_attrs::read_member(ty, attr, Some(self), vm)
        {
            return Ok(CallResult::Value(method));
        }
        let type_name = self.py_type_name(vm);
        Err(ExcType::attribute_error(type_name, attr.as_str(vm)))
    }

    /// Sets an attribute, consuming `value` on both success and error.
    pub fn py_set_attr<'h>(&self, name: &PyStr<'h>, value: Self, vm: &mut VM<'h>) -> RunResult<()> {
        if let Self::Ref(heap_id) = self {
            PyValue::from_heap(*heap_id, vm.heap).py_set_attr(name, value, vm)
        } else {
            value.drop_with(vm);
            let is_readonly = match self {
                Self::Int(_) | Self::InternLongInt(_) | Self::Bool(_) => matches!(
                    name.static_string(vm),
                    Some(
                        StaticStrings::Real
                            | StaticStrings::Imag
                            | StaticStrings::Numerator
                            | StaticStrings::Denominator
                    )
                ),
                Self::Float(_) => matches!(name.static_string(vm), Some(StaticStrings::Real | StaticStrings::Imag)),
                _ => false,
            };
            if is_readonly {
                let owner_type = if matches!(self, Self::Float(_)) { "float" } else { "int" };
                Err(ExcType::attribute_error_not_writable(name.as_str(vm), owner_type))
            } else {
                let type_name = self.py_type_name(vm);
                Err(ExcType::attribute_error_no_setattr(&type_name, name.as_str(vm)))
            }
        }
    }

    /// Extracts an integer value from the Value.
    ///
    /// Accepts `Int`, `Bool` (True=1, False=0) and `LongInt` (if it fits in
    /// i64), and falls back to a user `__index__` — CPython's `PyNumber_Index`,
    /// which is what every "cannot be interpreted as an integer" consumer uses.
    /// Returns a `TypeError` for other types and an `OverflowError` if the value
    /// is too large.
    ///
    /// Takes `&mut VM` because `__index__` re-enters the interpreter; it runs
    /// synchronously, so one calling an external/OS function raises rather than
    /// suspending (see `limitations/classes.md`).
    ///
    /// Note: The LongInt-to-i64 conversion path is defensive code. In normal execution,
    /// heap-allocated `LongInt` values always exceed i64 range because `LongInt::into_value()`
    /// automatically demotes i64-fitting values to `Value::Int`. However, this path could be
    /// reached via deserialization of crafted snapshot data.
    pub fn as_int(&self, vm: &mut VM<'_>) -> RunResult<i64> {
        self.as_int_with_overflow(vm, ExcType::overflow_c_ssize_t)
    }

    /// Returns an owned integer through `__index__` without narrowing its magnitude.
    pub(crate) fn py_index<'h>(&self, vm: &mut VM<'h>) -> RunResult<OwnedView<PyInt<'h>>> {
        self.try_index_view(vm)?
            .ok_or_else(|| ExcType::type_error_not_integer(&self.py_type_name(vm)))
    }

    /// Leaves the missing-`__index__` error to callers with their own diagnostics.
    pub(crate) fn try_index_view<'h>(&self, vm: &mut VM<'h>) -> RunResult<Option<OwnedView<PyInt<'h>>>> {
        Ok(self
            .py_index_impl(vm)?
            .map(|index| index.try_into_view(vm).expect("py_index_impl returned an integer")))
    }

    /// Converts through `__index__` to a platform-sized integer.
    pub(crate) fn as_ssize_index(&self, vm: &mut VM<'_>) -> RunResult<isize> {
        let index = self.py_index(vm)?;
        defer_drop!(index, vm);
        if let Some(size) = index.to_i64(vm).and_then(|size| isize::try_from(size).ok()) {
            return Ok(size);
        }
        let name = self.py_type_name_ref(vm);
        let mut message = StringBuilder::new(vm.heap.tracker());
        message.push_fmt(format_args!("cannot fit '{name}' into an index-sized integer"))?;
        Err(SimpleException::new(ExcType::OverflowError, Some(message.finish_raw()?)).into())
    }

    /// Converts an index to `i64`, saturating rather than raising on overflow.
    pub(crate) fn saturating_index(&self, vm: &mut VM<'_>) -> RunResult<i64> {
        let index = self.py_index(vm)?;
        defer_drop!(index, vm);
        Ok(index.with_value(vm, identity, saturating_i64))
    }

    /// Numeric float conversion, trying `__float__` before `__index__`.
    /// Leaves unsupported-type errors to the consumer and never parses strings.
    pub(crate) fn py_float(&self, vm: &mut VM<'_>) -> RunResult<Option<f64>> {
        if let Some(value) = self.py_float_impl(vm)? {
            Ok(Some(value))
        } else if let Some(index) = self.py_index_impl(vm)? {
            defer_drop!(index, vm);
            index.py_float_impl(vm)
        } else {
            Ok(None)
        }
    }

    /// [`Self::as_int`] with a caller-chosen overflow error.
    ///
    /// The width a value must fit is a property of the *consumer*, not of the
    /// coercion: CPython's clinic `int` parameters (`str.expandtabs`'s
    /// `tabsize`) report `... to C int` where an `ssize_t` parameter reports
    /// `... to C ssize_t`, at every magnitude and through `__index__` alike.
    /// Callers narrower than `i64` still range-check the result themselves —
    /// this only makes the message theirs to choose.
    pub(crate) fn as_int_with_overflow(&self, vm: &mut VM<'_>, on_overflow: fn() -> RunError) -> RunResult<i64> {
        match self {
            // Fast path for the common case; `py_index_impl` answers identically
            // for a plain `int`, just via a clone the caller then drops.
            Self::Int(i) => Ok(*i),
            // Everything else is either `__index__`-able — `bool` and `LongInt`
            // included, since both are ints — or a type error, and the protocol
            // answers which without this arm inspecting the heap.
            _ => {
                if let Some(index) = self.py_index_impl(vm)? {
                    Self::narrow_index_to_i64(index, vm).ok_or_else(on_overflow)
                } else {
                    let msg = format!("'{}' object cannot be interpreted as an integer", self.py_type_name(vm));
                    Err(SimpleException::new_msg(ExcType::TypeError, msg).into())
                }
            }
        }
    }

    /// Extracts an index value for sequence operations.
    ///
    /// Accepts `Int`, `Bool` (True=1, False=0), and `LongInt` (if it fits in
    /// i64), and falls back to a user `__index__` as CPython's subscript path
    /// does. Returns a `TypeError` for other types with the container type name
    /// included, and an `IndexError` if the value is too large to use as an index.
    ///
    /// Takes `&mut VM` for the same reason as [`Self::as_int`].
    ///
    /// Note: The LongInt-to-i64 conversion path is defensive code. In normal execution,
    /// heap-allocated `LongInt` values always exceed i64 range because `LongInt::into_value()`
    /// automatically demotes i64-fitting values to `Value::Int`. However, this path could be
    /// reached via deserialization of crafted snapshot data.
    pub fn as_index(&self, vm: &mut VM<'_>, container_type: Type) -> RunResult<i64> {
        match self {
            Self::Int(i) => Ok(*i),
            // Shaped like [`Self::as_int`]'s fallback, differing only in messages.
            _ => match self.py_index_impl(vm)? {
                Some(index) => Self::narrow_index_to_i64(index, vm)
                    .ok_or_else(|| ExcType::index_error_cannot_fit(&self.py_type_name(vm))),
                None => Err(ExcType::type_error_indices(container_type, &self.py_type_name(vm))),
            },
        }
    }

    /// Narrows an `__index__` result to `i64`, consuming it.
    ///
    fn narrow_index_to_i64(index: Self, vm: &mut VM<'_>) -> Option<i64> {
        defer_drop!(index, vm);
        match index {
            Self::Int(i) => Some(*i),
            Self::Bool(b) => Some(i64::from(*b)),
            _ => index
                .as_long_int(vm)
                .expect("py_index_impl validated the result is an int")
                .to_i64(),
        }
    }

    /// Saturating `i64` view of a `LongInt`-valued int (interned or
    /// heap-allocated), for the consumers that clamp rather than raise on
    /// overflow — slice bounds, where CPython clamps to the sequence so
    /// `[1, 2, 3][10**30:]` is `[]` rather than an error.
    ///
    /// Returns `None` for every other value, `Int`/`Bool` included, so callers
    /// keep their own fast paths for those. Do NOT use it for arguments that
    /// must reject out-of-range ints — [`Self::as_int`] and [`Self::as_index`]
    /// raise there instead.
    pub(crate) fn long_int_to_i64_saturating(&self, vm: &VM<'_>) -> Option<i64> {
        self.as_long_int(vm).map(saturating_i64)
    }

    /// Borrows the arbitrary-precision value of a `LongInt`-valued int (interned
    /// or heap-allocated). `None` for every other value, `Int`/`Bool` included,
    /// so callers keep their own fast paths for those.
    pub(crate) fn as_long_int<'a>(&self, vm: &'a VM<'_>) -> Option<&'a BigInt> {
        match self {
            Self::InternLongInt(id) => Some(vm.interns.get_long_int(*id)),
            _ => self.get_as::<LongInt>(vm.heap).map(LongInt::inner),
        }
    }

    /// Performs Python `+` with reflected-operation fallback.
    pub(crate) fn py_add(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        if let Some(result) = self.py_add_result(other, vm)? {
            Ok(result)
        } else {
            let lhs_type = self.py_type(vm);
            Err(ExcType::binary_type_error(
                "+",
                lhs_type,
                self.py_type_name(vm),
                other.py_type_name(vm),
            ))
        }
    }

    /// Tries direct and reflected addition without producing the final type error.
    pub(crate) fn py_add_result(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Option<Self>> {
        self.binary_op_result(
            other,
            vm,
            |vm| self.py_add_impl(other, vm),
            |vm| other.py_radd_impl(self, vm),
            "__radd__",
        )
    }

    /// Performs Python `-` with reflected-operation fallback.
    pub(crate) fn py_sub(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_sub_impl(other, vm),
            |vm| other.py_rsub_impl(self, vm),
            "__rsub__",
            "-",
        )
    }

    /// Performs Python `*`, trying the left implementation then the right reflected implementation.
    /// Same-class user instances skip the reflected retry. For a builtin sequence on the left
    /// and a user instance on the right, `__rmul__` precedes `__index__`-based repetition.
    /// Absent or declined methods allow fallback; exceptions propagate immediately.
    pub(crate) fn py_mul(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        if matches!(other, Self::Ref(_))
            && other.is_instance(vm.heap)
            && self.py_type_heap(vm.heap).has_sequence_repeat()
        {
            // Numeric reflected multiplication precedes the sequence's `__index__` conversion.
            if let Some(result) = other.py_rmul_impl(self, vm)? {
                return Ok(result);
            }
            return self
                .py_mul_impl(other, vm)?
                .ok_or_else(|| ExcType::type_error_sequence_repeat(other.py_type_name(vm)));
        }

        self.binary_op(
            other,
            vm,
            |vm| self.py_mul_impl(other, vm),
            |vm| other.py_rmul_impl(self, vm),
            "__rmul__",
            "*",
        )
    }

    /// Performs Python `@` with reflected-operation fallback.
    pub(crate) fn py_matmul(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_matmul_impl(other, vm),
            |vm| other.py_rmatmul_impl(self, vm),
            "__rmatmul__",
            "@",
        )
    }

    /// Performs Python `/` with reflected-operation fallback.
    pub(crate) fn py_truediv(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_truediv_impl(other, vm),
            |vm| other.py_rtruediv_impl(self, vm),
            "__rtruediv__",
            "/",
        )
    }

    /// Performs Python `//` with reflected-operation fallback.
    pub(crate) fn py_floordiv(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_floordiv_impl(other, vm),
            |vm| other.py_rfloordiv_impl(self, vm),
            "__rfloordiv__",
            "//",
        )
    }

    /// Performs Python `%` with reflected-operation fallback.
    pub(crate) fn py_mod(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_mod_impl(other, vm),
            |vm| other.py_rmod_impl(self, vm),
            "__rmod__",
            "%",
        )
    }

    /// Performs Python `divmod()` with reflected-operation fallback.
    ///
    /// CPython spells the operator as `divmod()` in the `TypeError` an
    /// unsupported pair raises, so that is the name passed through.
    pub(crate) fn py_divmod(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_divmod_impl(other, vm),
            |vm| other.py_rdivmod_impl(self, vm),
            "__rdivmod__",
            "divmod()",
        )
    }

    /// Performs Python `** or pow()` with reflected-operation fallback.
    pub(crate) fn py_pow(&self, other: &Self, modulus: Option<&Self>, vm: &mut VM<'_>) -> RunResult<Self> {
        let modulus = modulus.filter(|value| !matches!(value, Self::None));
        let result = self.binary_op_result(
            other,
            vm,
            |vm| self.py_pow_impl(other, modulus, vm),
            |vm| other.py_rpow_impl(self, modulus, vm),
            "__rpow__",
        )?;
        if let Some(result) = result {
            Ok(result)
        } else if let Some(modulus) = modulus {
            // CPython also offers builtin numeric slots on the third operand
            // the triple. A user modulus does not dispatch its __pow__.
            if matches!(modulus, Self::Float(_)) {
                Err(ExcType::type_error_pow_modulo())
            } else if modulus.py_type(vm) == Type::Complex
                && [self, other].iter().all(|value| {
                    matches!(
                        value.py_type(vm).native(),
                        Some(Type::Int | Type::Bool | Type::Float | Type::Complex)
                    )
                })
            {
                Err(ExcType::value_error_complex_modulo())
            } else {
                Err(ExcType::ternary_pow_type_error(
                    self.py_type_name(vm),
                    other.py_type_name(vm),
                    modulus.py_type_name(vm),
                ))
            }
        } else {
            Err(ExcType::binary_type_error(
                "** or pow()",
                self.py_type(vm),
                self.py_type_name(vm),
                other.py_type_name(vm),
            ))
        }
    }

    /// Performs Python `&` with reflected-operation fallback.
    pub(crate) fn py_and(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_and_impl(other, vm),
            |vm| other.py_rand_impl(self, vm),
            "__rand__",
            "&",
        )
    }

    /// Performs Python `|` with reflected-operation fallback.
    pub(crate) fn py_or(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_or_impl(other, vm),
            |vm| other.py_ror_impl(self, vm),
            "__ror__",
            "|",
        )
    }

    /// Performs Python `^` with reflected-operation fallback.
    pub(crate) fn py_xor(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_xor_impl(other, vm),
            |vm| other.py_rxor_impl(self, vm),
            "__rxor__",
            "^",
        )
    }

    /// Performs Python `<<` with reflected-operation fallback.
    pub(crate) fn py_lshift(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_lshift_impl(other, vm),
            |vm| other.py_rlshift_impl(self, vm),
            "__rlshift__",
            "<<",
        )
    }

    /// Performs Python `>>` with reflected-operation fallback.
    pub(crate) fn py_rshift(&self, other: &Self, vm: &mut VM<'_>) -> RunResult<Self> {
        self.binary_op(
            other,
            vm,
            |vm| self.py_rshift_impl(other, vm),
            |vm| other.py_rrshift_impl(self, vm),
            "__rrshift__",
            ">>",
        )
    }

    /// Applies the shared direct, reflected, then unsupported binary protocol.
    fn binary_op(
        &self,
        other: &Self,
        vm: &mut VM<'_>,
        direct: impl FnOnce(&mut VM<'_>) -> RunResult<Option<Self>>,
        reflected: impl FnOnce(&mut VM<'_>) -> RunResult<Option<Self>>,
        reflected_dunder: &'static str,
        operator: &'static str,
    ) -> RunResult<Self> {
        if let Some(result) = self.binary_op_result(other, vm, direct, reflected, reflected_dunder)? {
            Ok(result)
        } else {
            let lhs_type = self.py_type(vm);
            let lhs_name = self.py_type_name(vm);
            if operator == "*" && lhs_type.has_sequence_repeat() {
                Err(ExcType::type_error_sequence_repeat(other.py_type_name(vm)))
            } else if operator == "*" && other.py_type(vm).has_sequence_repeat() {
                Err(ExcType::type_error_sequence_repeat(lhs_name))
            } else {
                Err(ExcType::binary_type_error(
                    operator,
                    lhs_type,
                    lhs_name,
                    other.py_type_name(vm),
                ))
            }
        }
    }

    /// Tries numeric slots, suppressing reflected dispatch between instances of
    /// the same class, and trying the reflected slot first when the right
    /// operand's class is a subclass overriding it, as CPython does.
    /// Builtin representations still need both sides: an immediate `int` can
    /// delegate to a heap `LongInt` even though both have Python type `int`.
    fn binary_op_result(
        &self,
        other: &Self,
        vm: &mut VM<'_>,
        direct: impl FnOnce(&mut VM<'_>) -> RunResult<Option<Self>>,
        reflected: impl FnOnce(&mut VM<'_>) -> RunResult<Option<Self>>,
        reflected_dunder: &'static str,
    ) -> RunResult<Option<Self>> {
        if subclass_overrides(self, other, Some(reflected_dunder), vm) {
            match reflected(vm)? {
                Some(result) => Ok(Some(result)),
                None => direct(vm),
            }
        } else if let Some(result) = direct(vm)? {
            Ok(Some(result))
        } else if self.is_instance(vm.heap) && self.py_type(vm) == other.py_type(vm) {
            Ok(None)
        } else {
            reflected(vm)
        }
    }

    /// Clones a value with proper heap reference counting.
    ///
    /// For immediate values (Int, Bool, None, etc.), this performs a simple copy.
    /// For heap-allocated values (Ref variant), this increments the reference count
    /// and returns a new reference to the same heap value.
    ///
    /// Takes `ContainsHeap` to allow directly passing the `VM` in many contexts. Where
    /// borrow checking creates conflicts, it may be preferred to pass `&Heap` directly
    /// (e.g. as `vm.heap` / `self.heap` etc.).
    ///
    /// # Important
    /// This method MUST be used instead of the derived `Clone` implementation to ensure
    /// proper reference counting. Using `.clone()` directly will bypass reference counting
    /// and cause memory leaks or double-frees.
    #[must_use]
    #[inline]
    pub fn clone_with_heap(&self, heap: &impl ContainsHeap) -> Self {
        self.copy_with_ref(|id| {
            heap.heap().inc_ref(id);
            Self::Ref(id)
        })
    }

    /// Copies a value that holds no heap reference, for contexts with no heap
    /// to count against — the compiler's constant arena, which only ever holds
    /// literals and interned ids.
    ///
    /// # Panics
    ///
    /// Panics on `Ref`, which must go through
    /// [`clone_with_heap`](Self::clone_with_heap) to stay refcounted.
    #[must_use]
    #[inline]
    pub fn copy_immediate(&self) -> Self {
        self.copy_with_ref(|_| panic!("heap reference copied without refcounting"))
    }

    #[inline]
    fn copy_with_ref(&self, copy_ref: impl FnOnce(HeapId) -> Self) -> Self {
        match self {
            Self::Undefined => Self::Undefined,
            Self::Ellipsis => Self::Ellipsis,
            Self::NotImplemented => Self::NotImplemented,
            Self::None => Self::None,
            Self::Bool(b) => Self::Bool(*b),
            Self::Int(v) => Self::Int(*v),
            Self::Float(v) => Self::Float(*v),
            Self::Builtin(b) => Self::Builtin(*b),
            Self::NativeMethod(method) => Self::NativeMethod(*method),
            Self::ModuleFunction(mf) => Self::ModuleFunction(*mf),
            Self::DefFunction(f) => Self::DefFunction(*f),
            Self::InternString(s) => Self::InternString(*s),
            Self::InlineString(text) => Self::InlineString(*text),
            Self::InternBytes(b) => Self::InternBytes(*b),
            Self::InternLongInt(bi) => Self::InternLongInt(*bi),
            Self::Marker(m) => Self::Marker(*m),
            Self::Property(p) => Self::Property(*p),
            Self::Ref(id) => copy_ref(*id),
            #[cfg(feature = "memory-model-checks")]
            Self::Dereferenced => panic!("Cannot copy Dereferenced object"),
        }
    }

    /// Drops an value, decrementing its heap reference count if applicable.
    ///
    /// For immediate values, this is a no-op. For heap-allocated values (Ref variant),
    /// this decrements the reference count and frees the value (and any children) when
    /// the count reaches zero. For Closure variants, this decrements ref counts on all
    /// captured cells.
    ///
    /// Pass `vm.heap` instead of `vm` when cleanup must leave other VM fields borrowed.
    ///
    /// # Important
    /// This method MUST be called before overwriting a namespace slot or discarding
    /// a value to prevent memory leaks. Call it directly only on a simple, linear
    /// cleanup path; use `defer_drop!` or `DropGuard` when any branch or `?` could
    /// bypass cleanup.
    #[cfg(not(feature = "memory-model-checks"))]
    #[inline]
    pub fn drop_with(self, heap: &mut impl ContainsHeap) {
        if let Self::Ref(id) = self {
            heap.dec_ref(id);
        }
    }
    /// With `memory-model-checks` enabled, `Ref` variants are replaced with `Dereferenced` and
    /// the original is forgotten to prevent the Drop impl from panicking. Non-Ref variants
    /// are left unchanged since they don't trigger the Drop panic.
    #[cfg(feature = "memory-model-checks")]
    pub fn drop_with(mut self, heap: &mut impl ContainsHeap) {
        let old = mem::replace(&mut self, Self::Dereferenced);
        if let Self::Ref(id) = &old {
            heap.dec_ref(*id);
            mem::forget(old);
        }
    }

    /// Mark as Dereferenced to prevent Drop panic
    ///
    /// This should be called from `py_dec_ref_ids` methods only
    #[cfg(feature = "memory-model-checks")]
    pub fn dec_ref_forget(&mut self) {
        let old = mem::replace(self, Self::Dereferenced);
        mem::forget(old);
    }

    /// Pushes any contained `HeapId` onto the stack for reference counting.
    ///
    /// For `Value::Ref` variants, pushes the heap ID so the referenced object's
    /// refcount can be decremented. When `memory-model-checks` is enabled, also marks
    /// this value as `Dereferenced` to prevent Drop panics.
    pub fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Self::Ref(id) = self {
            stack.push(*id);
            #[cfg(feature = "memory-model-checks")]
            self.dec_ref_forget();
        }
    }

    /// Retains a string identity without copying its text. The caller owns the result
    /// and must transfer it into a heap object or release it with `drop_with`.
    pub fn clone_either_str(&self, heap: &Heap) -> Option<EitherStr> {
        match self {
            Self::InternString(id) => Some(EitherStr::Interned(*id)),
            Self::InlineString(text) => Some(EitherStr::Inline(*text)),
            Self::Ref(heap_id) => match heap.get(*heap_id) {
                HeapData::Str(_) => {
                    heap.inc_ref(*heap_id);
                    Some(EitherStr::Heap(*heap_id))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// Borrows the contents of interned or heap-allocated bytes.
    pub(crate) fn as_bytes<'a>(&self, vm: &'a VM<'_>) -> Option<&'a [u8]> {
        self.as_bytes_heap(vm.heap, vm.interns)
    }

    /// [`as_bytes`](Self::as_bytes) for callers with a separate heap and intern table.
    pub(crate) fn as_bytes_heap<'a>(&self, heap: &'a Heap, interns: &'a Interns) -> Option<&'a [u8]> {
        match self {
            Self::InternBytes(id) => Some(interns.get_bytes(*id)),
            _ => self.get_as::<Bytes>(heap).map(Bytes::as_slice),
        }
    }

    /// Borrows a bytes argument or raises the buffer protocol's type error.
    pub(crate) fn try_as_bytes<'a>(&self, vm: &'a VM<'_>) -> RunResult<&'a [u8]> {
        self.as_bytes(vm)
            .ok_or_else(|| ExcType::type_error_bytes_like(self.py_type_name(vm)))
    }

    /// Borrows string contents without allocating, or returns `None` for non-strings.
    pub(crate) fn as_str<'a>(&'a self, vm: &'a VM<'_>) -> Option<&'a str> {
        self.as_str_heap(vm.heap, vm.interns)
    }

    /// [`as_str`](Self::as_str) for contexts without a `&VM`.
    pub(crate) fn as_str_heap<'a>(&'a self, heap: &'a Heap, interns: &'a Interns) -> Option<&'a str> {
        match self {
            Self::InternString(string_id) => Some(interns.get_str(*string_id)),
            Self::InlineString(text) => Some(text.as_str()),
            _ => self.get_as::<HeapStr>(heap).map(HeapStr::as_str),
        }
    }

    /// Borrows string contents, or raises `TypeError` with `expected string, not <type>`.
    pub(crate) fn try_as_str<'a>(&'a self, vm: &'a VM<'_>) -> RunResult<&'a str> {
        self.try_as_str_heap(vm.heap, vm.interns)
    }

    /// [`try_as_str`](Self::try_as_str) for contexts without a `&VM` — takes `heap` and
    /// `interns` separately so callers can keep a disjoint `&mut` borrow of
    /// another `VM` field alive (e.g. resolving a `str` `Value` produced by
    /// `py_str` while writing it to `vm.print_writer`).
    pub(crate) fn try_as_str_heap<'a>(&'a self, heap: &'a Heap, interns: &'a Interns) -> RunResult<&'a str> {
        self.as_str_heap(heap, interns).ok_or_else(|| {
            ExcType::type_error(format!(
                "expected string, not {}",
                self.py_type_name_heap(heap, interns)
            ))
        })
    }

    /// check if the value is a string.
    pub fn is_str(&self, heap: &Heap) -> bool {
        match self {
            Self::InternString(_) | Self::InlineString(_) => true,
            Self::Ref(heap_id) => matches!(heap.get(*heap_id), HeapData::Str(_)),
            _ => false,
        }
    }

    /// Whether calling this value would succeed at dispatch.
    ///
    /// Dispatch can't double as the predicate — it pushes a frame, clones
    /// defaults, constructs an instance. For user instances, a class-level
    /// `__call__` enables the protocol even when that member is not callable.
    pub(crate) fn is_callable(&self, vm: &VM<'_>) -> bool {
        match self {
            Self::Builtin(_) | Self::ModuleFunction(_) | Self::NativeMethod(_) | Self::DefFunction(_) => true,
            Self::Ref(id) => match vm.heap.get(*id) {
                HeapData::Instance(instance) => class_defines(instance.class(), "__call__", vm),
                value => value.is_callable(),
            },
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Shared one-sided equality helpers
//
// Each compares a primitive operand (extracted from either an inline `Value`
// or a heap object) against an arbitrary `other: &Value`, resolving `other`'s
// representation as needed. They return `None` (NotImplemented) when `other`
// is not a compatible Python type, so the reflected comparison can run. These
// are shared by `Value::py_eq_impl` (inline operands) and
// `PyValue::py_eq_impl` (heap operands) so the interned-vs-heap and
// numeric-tower logic lives once.
// ---------------------------------------------------------------------------

/// `a == other` over Python's numeric tower (`int`/`bool`/`float`/big `int`).
pub(crate) fn eq_i64(a: i64, other: &Value, vm: &VM<'_>) -> Option<bool> {
    match other {
        Value::Int(b) => Some(a == *b),
        Value::Bool(b) => Some(a == i64::from(*b)),
        Value::Float(f) => Some(i64_cmp_f64(a, *f) == Some(Ordering::Equal)),
        _ => other.as_long_int(vm).map(|big| bigint_eq_i64(big, a)),
    }
}

/// `f == other`, comparing against ints/bools/big ints *exactly* (no rounding).
pub(crate) fn eq_f64(f: f64, other: &Value, vm: &VM<'_>) -> Option<bool> {
    match other {
        Value::Float(o) => Some(f == *o),
        Value::Int(o) => Some(i64_cmp_f64(*o, f) == Some(Ordering::Equal)),
        Value::Bool(o) => Some(i64_cmp_f64(i64::from(*o), f) == Some(Ordering::Equal)),
        _ => other.as_long_int(vm).map(|big| bigint_eq_f64(big, f)),
    }
}

/// `b == other` over the numeric tower, for heap `LongInt` / interned long-int
/// operands. A heap `LongInt` is always outside i64 range, so it never equals
/// an `Int`/`Bool` — but comparing exactly keeps the logic uniform.
pub(crate) fn eq_bigint(b: &BigInt, other: &Value, vm: &VM<'_>) -> Option<bool> {
    match other {
        Value::Int(o) => Some(bigint_eq_i64(b, *o)),
        Value::Bool(o) => Some(bigint_eq_i64(b, i64::from(*o))),
        Value::Float(f) => Some(bigint_eq_f64(b, *f)),
        _ => other.as_long_int(vm).map(|big| b == big),
    }
}

/// `s == other`, returning `None` for non-string operands.
pub(crate) fn eq_str(s: &str, other: &Value, vm: &VM<'_>) -> Option<bool> {
    match other {
        Value::InternString(id) => Some(s == vm.interns.get_str(*id)),
        Value::InlineString(text) => Some(s.as_bytes() == text.as_bytes()),
        Value::Ref(id) if let HeapData::Str(o) = vm.heap.get(*id) => Some(s == o.as_str()),
        _ => None,
    }
}

/// `b == other`, resolving the other operand from interned or heap bytes.
pub(crate) fn eq_bytes(b: &[u8], other: &Value, vm: &VM<'_>) -> Option<bool> {
    other.as_bytes(vm).map(|bytes| b == bytes)
}

/// Owned string identity for names retained by objects.
///
/// Heap references must be released through `DropWithContext` or enumerated by
/// the containing object's `HeapItem` implementation. Cloning retains the identity.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum EitherStr {
    /// Interned string identifier (cheap comparisons and no allocation).
    Interned(StringId),
    /// Short UTF-8 string stored without a heap allocation.
    Inline(InlineStr),
    /// Owned reference to a heap `Str`.
    #[serde(rename = "Ref")]
    Heap(HeapId),
    /// Legacy copied text, replaced before the restored session is used.
    #[serde(rename = "Heap", skip_serializing)]
    LegacyText(Box<str>),
}

impl From<StringId> for EitherStr {
    fn from(id: StringId) -> Self {
        Self::Interned(id)
    }
}

impl<C: ContainsHeap> DropWithContext<C> for EitherStr {
    fn drop_with(self, ctx: &mut C) {
        self.into_value().drop_with(ctx);
    }
}

impl EitherStr {
    /// Allocates a name supplied from outside the interpreter.
    pub fn new(text: impl AsRef<str> + Into<Box<str>>, heap: &Heap) -> Self {
        match Value::from_str(text, heap) {
            Value::InternString(id) => Self::Interned(id),
            Value::InlineString(text) => Self::Inline(text),
            value @ Value::Ref(_) => Self::Heap(value.into_ref_id().expect("matched a heap reference")),
            _ => unreachable!("Value::from_str always returns a string"),
        }
    }

    /// Retains this name's identity for another owner.
    pub fn clone_with_heap(&self, heap: &impl ContainsHeap) -> Self {
        match self {
            Self::Interned(id) => Self::Interned(*id),
            Self::Inline(text) => Self::Inline(*text),
            Self::Heap(id) => {
                heap.heap().inc_ref(*id);
                Self::Heap(*id)
            }
            Self::LegacyText(_) => unreachable!("dump names must be upgraded before use"),
        }
    }

    /// Transfers ownership to a Python value without copying text.
    pub fn into_value(self) -> Value {
        match self {
            Self::Interned(id) => Value::InternString(id),
            Self::Inline(text) => Value::InlineString(text),
            Self::Heap(id) => Value::Ref(id),
            Self::LegacyText(_) => unreachable!("dump names must be upgraded before use"),
        }
    }

    /// The owned heap edge, for traversal by the containing object's GC implementation.
    pub fn heap_id(&self) -> Option<HeapId> {
        match self {
            Self::Interned(_) | Self::Inline(_) | Self::LegacyText(_) => None,
            Self::Heap(id) => Some(*id),
        }
    }

    /// Enumerates the owned reference for iterative destruction.
    pub fn py_dec_ref_ids(&self, stack: &mut Vec<HeapId>) {
        if let Some(id) = self.heap_id() {
            stack.push(id);
        }
    }

    /// Borrows a stored name for error messages or comparisons.
    pub fn as_str<'a>(&'a self, heap: &'a Heap, interns: &'a Interns) -> &'a str {
        match self {
            Self::Interned(id) => interns.get_str(*id),
            Self::Inline(text) => text.as_str(),
            Self::Heap(id) => match heap.get(*id) {
                HeapData::Str(s) => s.as_str(),
                _ => unreachable!("EitherStr always holds a str"),
            },
            Self::LegacyText(_) => unreachable!("dump names must be upgraded before use"),
        }
    }

    /// The text as a `Cow` borrowing only `interns`, so it outlives heap
    /// borrows — error messages format the name after `drop_with` cleanup.
    pub fn to_cow<'i>(&self, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
        match self {
            Self::Interned(id) => Cow::Borrowed(interns.get_str(*id)),
            Self::Inline(_) | Self::Heap(_) => Cow::Owned(self.as_str(heap, interns).to_owned()),
            Self::LegacyText(_) => unreachable!("dump names must be upgraded before use"),
        }
    }
}

/// Marker values for special objects that exist but have minimal functionality.
///
/// These are used for:
/// - System objects like `sys.stdout` and `sys.stderr` that need to exist but don't
///   provide functionality in the sandboxed environment
/// - Typing constructs from the `typing` module that are imported for type hints but
///   don't need runtime functionality
/// - Stateless sentinels such as `dataclasses.MISSING`, compared only by identity
///
/// Wraps a `StaticStrings` variant to leverage its string conversion capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Marker(pub StaticStrings);

impl serde::Serialize for Marker {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value: &'static str = self.0.into();
        serde::Serialize::serialize(value, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Marker {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        StaticStrings::from_str(&value).map(Self).map_err(D::Error::custom)
    }
}

impl Marker {
    /// Returns the Python type of this marker.
    ///
    /// System markers (stdout, stderr) are `TextIOWrapper`, `dataclasses.MISSING`
    /// is `_MISSING_TYPE`, and the typing markers (Any, Optional, etc.) are
    /// `_SpecialForm`. (`typing.Union` is a real type, `Type::Union`, not a marker.)
    pub(crate) fn py_type(self) -> Type {
        match self.0 {
            StaticStrings::Stdout | StaticStrings::Stderr => Type::TextIOWrapper,
            StaticStrings::Missing => Type::MissingType,
            _ => Type::SpecialForm,
        }
    }

    /// Whether this `typing` form is subscriptable (`List[int]`, `ClassVar[int]`),
    /// building a [`GenericAlias`](crate::types::GenericAlias); `Optional[X]`
    /// builds a union instead, and `Any`, `TypeVar` and the rest are not generic.
    pub(crate) fn is_generic_form(self) -> bool {
        matches!(
            self.0,
            StaticStrings::ListType
                | StaticStrings::DictType
                | StaticStrings::TupleType
                | StaticStrings::SetType
                | StaticStrings::FrozenSet
                | StaticStrings::Callable
                | StaticStrings::Type
                | StaticStrings::Sequence
                | StaticStrings::Mapping
                | StaticStrings::Iterable
                | StaticStrings::IteratorType
                | StaticStrings::Generator
                | StaticStrings::ClassVar
                | StaticStrings::FinalType
                | StaticStrings::Literal
                | StaticStrings::Annotated
        )
    }

    /// Writes the Python repr for this marker.
    ///
    /// System markers have special repr formats ("<stdout>", "<stderr>");
    /// `dataclasses.MISSING` is a plain object, so it prints with its `id()`;
    /// typing markers are prefixed with "typing." (e.g., "typing.Any").
    pub(crate) fn py_repr_fmt(self, f: &mut impl Write) -> fmt::Result {
        let s: &'static str = self.0.into();
        match self.0 {
            StaticStrings::Stdout => f.write_str("<stdout>")?,
            StaticStrings::Stderr => f.write_str("<stderr>")?,
            StaticStrings::Missing => write!(
                f,
                "<dataclasses._MISSING_TYPE object at 0x{:x}>",
                Identity::Marker(self).encoded()
            )?,
            _ => write!(f, "typing.{s}")?,
        }
        Ok(())
    }
}

/// Clamps a `BigInt` to `i64`, pinning out-of-range values to the bound they
/// overflowed past. Backs [`Value::long_int_to_i64_saturating`].
fn saturating_i64(value: &BigInt) -> i64 {
    value.to_i64().unwrap_or({
        if value.sign() == Sign::Minus {
            i64::MIN
        } else {
            i64::MAX
        }
    })
}

/// Builds `divmod()`'s `(quotient, remainder)` tuple for two machine integers.
///
/// Only `i64::MIN // -1` overflows `i64`, and that lone case promotes to a
/// `LongInt` pair — too small to be worth preflighting against the tracker.
pub(crate) fn int_divmod_tuple(lhs: i64, rhs: i64, heap: &Heap) -> RunResult<Value> {
    if rhs == 0 {
        Err(ExcType::zero_division().into())
    } else if let Some((quotient, remainder)) = floor_divmod(lhs, rhs) {
        Ok(Tuple::two([Value::Int(quotient), Value::Int(remainder)], heap))
    } else {
        Ok(bigint_divmod_tuple(&BigInt::from(lhs), &BigInt::from(rhs), heap))
    }
}

/// Builds `divmod()`'s `(quotient, remainder)` tuple for float operands.
///
/// Shared with big-integer mixed-type arithmetic, which widens its long operand first.
pub(crate) fn float_divmod_tuple(lhs: f64, rhs: f64, heap: &Heap) -> RunResult<Value> {
    if rhs == 0.0 {
        Err(ExcType::zero_division().into())
    } else {
        let (quotient, remainder) = py_float_divmod(lhs, rhs);
        Ok(Tuple::two([Value::Float(quotient), Value::Float(remainder)], heap))
    }
}

/// Computes Python-style floor division and modulo.
///
/// Python's division rounds toward negative infinity (floor division),
/// and the remainder has the same sign as the divisor.
/// This differs from Rust's truncating division.
///
/// Returns `None` on overflow (i64::MIN / -1 doesn't fit in i64).
pub(crate) fn floor_divmod(a: i64, b: i64) -> Option<(i64, i64)> {
    let quot = a.checked_div(b)?;
    let rem = a.checked_rem(b)?;

    if rem != 0 && (rem < 0) != (b < 0) {
        Some((quot - 1, rem + b))
    } else {
        Some((quot, rem))
    }
}

/// Computes Python-style float floor division and modulo together (CPython's `float_divmod`).
///
/// The remainder comes from `fmod` adjusted to the divisor's sign, and the quotient is
/// floored from the exactly adjusted dividend rather than from `a / b`, which keeps
/// `quotient * b + remainder == a` as close as floats allow. Callers must reject a zero
/// divisor first; this helper assumes `b != 0`.
pub(crate) fn py_float_divmod(a: f64, b: f64) -> (f64, f64) {
    let mut modulus = a % b;
    let mut div = (a - modulus) / b;
    if modulus == 0.0 {
        modulus = 0.0f64.copysign(b);
    } else if (b < 0.0) != (modulus < 0.0) {
        modulus += b;
        div -= 1.0;
    }
    let floordiv = if div == 0.0 {
        0.0f64.copysign(a / b)
    } else {
        // `div` is within an ulp of an integer; an excess above one half means it rounded down.
        let floordiv = div.floor();
        if div - floordiv > 0.5 { floordiv + 1.0 } else { floordiv }
    };
    (floordiv, modulus)
}

/// Python `base ** exp` for real operands: [`float_pow`], except that a negative
/// base with a fractional exponent yields a `complex` as CPython's `float_pow` does
/// (`(-8.0) ** (1/3)`), which is why the result is a `Value` rather than an `f64`.
pub(crate) fn float_pow_value(base: f64, exp: f64, heap: &Heap) -> RunResult<Value> {
    if base < 0.0 && base.is_finite() && exp.is_finite() && exp.fract() != 0.0 {
        Ok(Complex::new(base, 0.0).pow(Complex::new(exp, 0.0))?.into_value(heap))
    } else {
        float_pow(base, exp).map(Value::Float)
    }
}

/// Raises `base` to `exp` with CPython's `float_pow` error rules, for callers that
/// know the result is real; Python-level `**` goes through [`float_pow_value`].
///
/// Zero to a finite negative power is `ZeroDivisionError`, and finite operands whose
/// result overflows raise `OverflowError` where C's `pow` would set `ERANGE`. Infinite or
/// NaN operands pass straight through `powf`, whose special cases match C99 `pow`
/// (so `0.0 ** -inf` is `inf`, not an error).
pub(crate) fn float_pow(base: f64, exp: f64) -> RunResult<f64> {
    if base == 0.0 && exp.is_finite() && exp < 0.0 {
        Err(ExcType::zero_negative_power())
    } else {
        let result = base.powf(exp);
        if result.is_infinite() && base.is_finite() && exp.is_finite() {
            Err(ExcType::overflow_float_pow())
        } else {
            Ok(result)
        }
    }
}

/// Computes Python-style float modulo (CPython's `float_rem`).
///
/// Unlike Rust's `%` (which follows the dividend's sign), the result takes the
/// divisor's sign — `-7.0 % 3.0 == 2.0` — and a zero result gets the divisor's
/// sign too (`6.0 % -3.0 == -0.0`). Callers must reject a zero divisor first
/// (`ZeroDivisionError`); this helper assumes `b != 0`.
pub(crate) fn py_float_mod(a: f64, b: f64) -> f64 {
    let r = a % b;
    if r == 0.0 {
        0.0f64.copysign(b)
    } else if (b < 0.0) != (r < 0.0) {
        r + b
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use monty_types::ResourceTracker;
    use num_bigint::BigInt;

    use super::*;
    use crate::{
        heap::TrackedHeap,
        intern::CompileInterns,
        run::{Program, SessionTables},
        types::{LongInt, py_trait::PyObjectIdentity, str::allocate_string_on_heap},
    };

    #[test]
    fn value_size_is_16_bytes() {
        assert_eq!(mem::size_of::<Value>(), 16);
    }

    #[test]
    fn inline_string_capacity_is_fifteen_utf8_bytes() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        for text in ["123456789012345", "ééééééabc"] {
            let value = Value::from_str(text.to_owned(), &heap);
            assert!(matches!(value, Value::InlineString(_)));
            assert_eq!(value.inline_str(), Some(text));
            value.drop_with(&mut heap);
        }
        for text in ["1234567890123456", "ééééééabcd"] {
            let value = Value::from_str(text.to_owned(), &heap);
            assert!(matches!(value, Value::Ref(_)));
            value.drop_with(&mut heap);
        }
    }

    #[test]
    fn inline_string_dump_roundtrip_preserves_every_length() {
        for length in 0..=15 {
            let text = "a".repeat(length);
            let value = Value::InlineString(InlineStr::new(&text).unwrap());
            let dumped = minicbor_serde::to_vec(&value).unwrap();
            let restored: Value = minicbor_serde::from_slice(&dumped).unwrap();
            assert_eq!(restored.inline_str(), Some("a".repeat(length).as_str()));
        }
        assert_eq!(Value::None.inline_str(), None);
    }

    /// Creates a heap and directly allocates a LongInt with the given BigInt value.
    ///
    /// This bypasses `LongInt::into_value()` which would demote i64-fitting values.
    /// Used to test defensive code paths that handle LongInt-as-index scenarios.
    fn create_heap_with_longint(value: BigInt) -> (TrackedHeap, HeapId) {
        let heap = TrackedHeap::new(16, ResourceTracker::default());
        let long_int = LongInt::new(value);
        let heap_id = heap.allocate(HeapData::LongInt(long_int));
        (heap, heap_id)
    }

    #[test]
    fn clone_either_str_keeps_inline_text_inline() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let value = Value::from_str("abcdefghijklmno".to_owned(), &heap);

        let name = value.clone_either_str(&heap).unwrap();
        assert!(matches!(name, EitherStr::Inline(_)));
        assert_eq!(name.as_str(&heap, &Interns::default()), "abcdefghijklmno");
        name.drop_with(&mut heap);
        value.drop_with(&mut heap);
    }

    #[test]
    fn try_into_view_preserves_string_storage() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        Program::for_tests().with_test_vm(&mut heap, &mut tables, |vm| {
            for (value, text) in [
                (Value::InternString(StringId::EMPTY), ""),
                (Value::from_str("inline", vm.heap), "inline"),
                (
                    allocate_string_on_heap("owned heap string", vm.heap),
                    "owned heap string",
                ),
            ] {
                let identity = value.py_value(vm).py_identity();
                let view = value.try_into_view::<PyStr>(vm).unwrap();
                assert!(view.py_identity() == identity);
                assert_eq!(view.as_str(vm), text);
                view.drop_with(vm);
            }
        });
    }

    #[test]
    fn try_into_view_preserves_integer_storage_and_returns_mismatched_values() {
        let (mut heap, integer) = create_heap_with_longint(BigInt::from(42));
        let mut tables = SessionTables::default();
        let big = CompileInterns::direct(&mut tables.interns).intern_long_int(BigInt::from(1_u128 << 100));
        Program::for_tests().with_test_vm(&mut heap, &mut tables, |vm| {
            let Err(value) = Value::Ref(integer).try_into_view::<PyStr>(vm) else {
                panic!("expected a non-string value");
            };
            assert!(matches!(value, Value::Ref(id) if id == integer));

            for (value, expected) in [
                (value, Some(42)),
                (Value::Int(-7), Some(-7)),
                (Value::InternLongInt(big), None),
            ] {
                let identity = value.py_value(vm).py_identity();
                let view = value.try_into_view::<PyInt>(vm).unwrap();
                assert!(view.py_identity() == identity);
                assert_eq!(view.to_i64(vm), expected);
                view.drop_with(vm);
            }
            assert!(matches!(
                Value::Bool(true).try_into_view::<PyInt>(vm),
                Err(Value::Bool(true))
            ));
        });
    }

    #[test]
    fn inline_attribute_names_resolve_without_inserting() {
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        program.with_test_vm(&mut heap, &mut tables, |vm| {
            let start = vm.interns.intern_static(StaticStrings::Start);
            let value = Value::from_str("start", vm.heap);
            defer_drop!(value, vm);
            let name = PyStr::from_value(value, vm).unwrap();
            assert!(name.matches(start, vm));
            assert!(matches!(name, PyStr::Inline(_)));
            assert_eq!(name.static_string(vm), vm.interns.static_string(start));
            assert!(matches!(name.resolve_interned(vm), PyStr::Interned(id) if id == start));

            let value = Value::from_str("zzq", vm.heap);
            defer_drop!(value, vm);
            let name = PyStr::from_value(value, vm).unwrap().resolve_interned(vm);
            assert!(matches!(name, PyStr::Inline(_)));
            assert!(!name.matches(start, vm));
            assert_eq!(name.static_string(vm), None);
            assert_eq!(name.as_str(vm), "zzq");
            assert!(vm.interns.get_string_id_by_name("zzq").is_none());
            drop(name);

            for text in ["start", "a_name_longer_than_inline"] {
                let value = allocate_string_on_heap(text, vm.heap);
                defer_drop!(value, vm);
                let name = PyStr::from_value(value, vm).unwrap().resolve_interned(vm);
                assert_eq!(name.as_str(vm), text);
                assert_eq!(matches!(name, PyStr::Interned(_)), text == "start");
            }
        });
    }

    /// Tests that `as_index()` correctly handles a LongInt containing an i64-fitting value.
    ///
    /// This tests a defensive code path that's normally unreachable because
    /// `LongInt::into_value()` demotes i64-fitting values to `Value::Int`.
    /// However, this path could be reached via deserialization of crafted data.
    #[test]
    fn as_index_longint_fits_in_i64() {
        let (mut heap, heap_id) = create_heap_with_longint(BigInt::from(42));
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert_eq!(result.unwrap(), 42);
        value.drop_with(&mut heap);
    }

    /// Tests that `as_index()` correctly handles a negative LongInt that fits in i64.
    #[test]
    fn as_index_longint_negative_fits_in_i64() {
        let (mut heap, heap_id) = create_heap_with_longint(BigInt::from(-100));
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert_eq!(result.unwrap(), -100);
        value.drop_with(&mut heap);
    }

    /// Tests that `as_index()` returns IndexError for LongInt values too large for i64.
    #[test]
    fn as_index_longint_too_large() {
        // 2^100 is way larger than i64::MAX
        let big_value = BigInt::from(2).pow(100);
        let (mut heap, heap_id) = create_heap_with_longint(big_value);
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert!(result.is_err());
        value.drop_with(&mut heap);
    }

    /// Tests that `as_int()` correctly handles a LongInt containing an i64-fitting value.
    ///
    /// Similar to `as_index`, this tests a defensive code path normally unreachable.
    #[test]
    fn as_int_longint_fits_in_i64() {
        let (mut heap, heap_id) = create_heap_with_longint(BigInt::from(12345));
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_int(vm));
        assert_eq!(result.unwrap(), 12345);
        value.drop_with(&mut heap);
    }

    /// Tests that `as_int()` returns an error for LongInt values too large for i64.
    #[test]
    fn as_int_longint_too_large() {
        let big_value = BigInt::from(2).pow(100);
        let (mut heap, heap_id) = create_heap_with_longint(big_value);
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_int(vm));
        assert!(result.is_err());
        value.drop_with(&mut heap);
    }

    /// Tests boundary values: i64::MAX as a LongInt.
    #[test]
    fn as_index_longint_at_i64_max() {
        let (mut heap, heap_id) = create_heap_with_longint(BigInt::from(i64::MAX));
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert_eq!(result.unwrap(), i64::MAX);
        value.drop_with(&mut heap);
    }

    /// Tests boundary values: i64::MIN as a LongInt.
    #[test]
    fn as_index_longint_at_i64_min() {
        let (mut heap, heap_id) = create_heap_with_longint(BigInt::from(i64::MIN));
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert_eq!(result.unwrap(), i64::MIN);
        value.drop_with(&mut heap);
    }

    /// Tests boundary values: i64::MAX + 1 as a LongInt (should fail).
    #[test]
    fn as_index_longint_just_over_i64_max() {
        let big_value = BigInt::from(i64::MAX) + BigInt::from(1);
        let (mut heap, heap_id) = create_heap_with_longint(big_value);
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert!(result.is_err());
        value.drop_with(&mut heap);
    }

    /// Tests boundary values: i64::MIN - 1 as a LongInt (should fail).
    #[test]
    fn as_index_longint_just_under_i64_min() {
        let big_value = BigInt::from(i64::MIN) - BigInt::from(1);
        let (mut heap, heap_id) = create_heap_with_longint(big_value);
        let value = Value::Ref(heap_id);

        let mut tables = SessionTables::default();
        let program = Program::for_tests();
        let result = program.with_test_vm(&mut heap, &mut tables, |vm| value.as_index(vm, Type::List));
        assert!(result.is_err());
        value.drop_with(&mut heap);
    }
}
