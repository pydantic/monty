//! [`TypeRef`]: any Python type, native or a class object on the heap.
//!
//! `py_type()` returns one, and inheritance, `isinstance`, `issubclass` and
//! `except` matching all work on it, so they have one implementation whether
//! the types involved are native, user-defined or a mix.

use std::{borrow::Cow, convert::Infallible, iter::FusedIterator, slice};

use monty_types::ResourceTracker;

use crate::{
    builtins::Builtins,
    bytecode::VM,
    exception_private::RunResult,
    heap::{Heap, HeapData, HeapId, HeapObjectRead},
    intern::Interns,
    types::{Dict, Instance, PyClass, Type, native::NativeMro},
    value::{EitherStr, Value},
};

/// A borrowed reference to a type: a native [`Type`] or a class object.
///
/// `Copy` and never owns a refcount, so a `TypeRef::Class` is only valid while
/// something else keeps the class alive (the instance it came from, or the
/// class value being inspected). Store an owned [`OwnedTypeRef`] instead, and
/// use [`to_value`](Self::to_value) to hand a type to Python code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum TypeRef {
    /// A Rust-defined type.
    Native(Type),
    /// A class object on the heap: a `PyClass`, `NamedTupleClass` or `HostClassType`.
    Class(HeapId),
}

/// A borrowed ID for a Python-defined class, including a Python-defined metaclass.
/// As with [`TypeRef`], the caller must keep the class alive while using this ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PyClassId(HeapId);

impl PyClassId {
    /// The class object is already known to have Python class storage.
    pub(crate) fn from_class(class: &HeapObjectRead<'_, PyClass>) -> Self {
        Self(class.id())
    }

    /// An ordinary instance already holds a reference to a Python class.
    pub(crate) fn of_instance(value: &Value, heap: &Heap) -> Option<Self> {
        Some(Self(value.get_as::<Instance>(heap)?.class()))
    }

    /// Borrow the class identity for APIs that accept any heap object.
    pub(crate) fn heap_id(self) -> HeapId {
        self.0
    }

    /// Allocate an empty instance that owns a reference to its class.
    /// The caller has ruled out metaclasses, whose instances need class storage.
    pub(crate) fn allocate(self, heap: &Heap) -> Value {
        heap.inc_ref(self.0);
        Value::allocate(Instance::new(self.0, Dict::new()), heap)
    }

    pub(crate) fn get(self, heap: &Heap) -> &PyClass {
        let HeapData::Class(class) = heap.get(self.0) else {
            unreachable!("PyClassId refers to a Python class")
        };
        class
    }

    pub(crate) fn name<'a>(self, vm: &'a VM<'_>) -> &'a str {
        self.get(vm.heap).name().as_str(vm.heap, vm.interns)
    }

    /// Borrow a member from the class or its Python ancestors in MRO order.
    pub(crate) fn lookup<'a>(self, name: &str, vm: &'a VM<'_>) -> Option<&'a Value> {
        self.get(vm.heap).lookup(name, vm.heap, vm.interns)
    }

    /// Checks this class and its Python-defined bases in MRO order. Even `None` counts as a definition.
    /// Unlike `hasattr`, this skips native bases and never invokes descriptors or `__getattr__`.
    /// For example, inheriting `object.__init__` alone leaves `defines("__init__", vm)` false.
    pub(crate) fn defines(self, name: &str, vm: &VM<'_>) -> bool {
        self.lookup(name, vm).is_some()
    }
}

impl From<PyClassId> for TypeRef {
    fn from(class: PyClassId) -> Self {
        Self::Class(class.0)
    }
}

impl From<Type> for TypeRef {
    #[inline]
    fn from(ty: Type) -> Self {
        Self::Native(ty)
    }
}

/// Lets `obj.py_type(vm) == Type::Int` read as it did when `py_type` returned a `Type`.
impl PartialEq<Type> for TypeRef {
    #[inline]
    fn eq(&self, other: &Type) -> bool {
        *self == Self::Native(*other)
    }
}

impl TypeRef {
    /// The native type, if this is one.
    #[inline]
    #[must_use]
    pub(crate) fn native(self) -> Option<Type> {
        match self {
            Self::Native(ty) => Some(ty),
            Self::Class(_) => None,
        }
    }

    /// Narrow a type to a Python class. Named tuple and host classes have different layouts.
    #[must_use]
    pub(crate) fn as_py_class(self, heap: &Heap) -> Option<PyClassId> {
        match self {
            Self::Class(id) if matches!(heap.get(id), HeapData::Class(_)) => Some(PyClassId(id)),
            _ => None,
        }
    }

    /// The type a value denotes, if it is a type object: a native type or a class.
    #[must_use]
    pub(crate) fn from_value(value: &Value, heap: &Heap) -> Option<Self> {
        match value {
            Value::Builtin(Builtins::Type(ty)) => Some(Self::Native(*ty)),
            Value::Ref(id) if is_class_like(heap.get(*id)) => Some(Self::Class(*id)),
            _ => None,
        }
    }

    /// The type as a Python value, taking a reference for a class.
    #[must_use]
    pub(crate) fn to_value(self, heap: &Heap) -> Value {
        match self {
            Self::Native(ty) => Value::from(ty),
            Self::Class(id) => {
                heap.inc_ref(id);
                Value::Ref(id)
            }
        }
    }

    /// Takes an owned reference for storage in a heap object.
    #[must_use]
    pub(crate) fn to_owned_ref(self, heap: &Heap) -> OwnedTypeRef {
        match self {
            Self::Native(ty) => OwnedTypeRef::Native(ty),
            Self::Class(id) => {
                heap.inc_ref(id);
                OwnedTypeRef::Class(id)
            }
        }
    }

    /// The Python-visible name: CPython's `tp_name` for a native type, the class
    /// name otherwise. Borrows only `interns`, so it outlives heap mutation.
    #[must_use]
    pub(crate) fn name<'i>(self, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
        match self {
            Self::Native(ty) => Cow::Borrowed(ty.name()),
            Self::Class(id) => class_like_name(id, heap, interns),
        }
    }

    /// The name `__name__` reports: native names lose their module qualifier.
    #[must_use]
    pub(crate) fn dunder_name<'i>(self, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
        match self {
            Self::Native(ty) => Cow::Borrowed(ty.dunder_name()),
            Self::Class(id) => class_like_name(id, heap, interns),
        }
    }

    /// Borrows the name when the caller can keep the class alive through formatting.
    pub(crate) fn dunder_name_ref<'a>(self, heap: &'a Heap, interns: &'a Interns) -> &'a str {
        match self {
            Self::Native(ty) => ty.dunder_name(),
            Self::Class(id) => class_like_name_field(id, heap).as_str(heap, interns),
        }
    }

    /// [`name`](Self::name) as CPython's "argument N must be X, not Y" errors
    /// render it, where `NoneType` reads `None`.
    #[must_use]
    pub(crate) fn cpython_arg_name<'i>(self, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
        match self {
            Self::Native(ty) => Cow::Borrowed(ty.cpython_arg_name()),
            Self::Class(id) => class_like_name(id, heap, interns),
        }
    }

    /// Whether multiplication can fall back to sequence repetition; never for a class.
    #[must_use]
    pub(crate) fn has_sequence_repeat(self) -> bool {
        self.native().is_some_and(Type::has_sequence_repeat)
    }

    /// Whether this is one of CPython's concrete iterator types; never for a class.
    #[must_use]
    pub(crate) fn is_iterator(self) -> bool {
        self.native().is_some_and(Type::is_iterator)
    }

    /// Whether the type guarantees iterator acquisition and advancement without Python or suspension.
    #[must_use]
    pub(crate) fn is_sync_iterable(self) -> bool {
        self.native().is_some_and(Type::is_sync_iterable)
    }

    /// This type then its ancestors, in method resolution order, ending at `object`.
    pub(crate) fn mro(self, heap: &Heap) -> TypeMro<'_> {
        match self {
            Self::Native(ty) => TypeMro::Native(ty.mro()),
            Self::Class(id) => TypeMro::Class {
                this: Some(id),
                rest: class_like_mro(heap.get(id)).iter(),
            },
        }
    }

    /// Whether this is `type` or a subclass of it.
    #[must_use]
    pub(crate) fn is_metaclass(self, heap: &Heap) -> bool {
        match self {
            Self::Native(ty) => ty.is_subclass_of(Type::Type),
            Self::Class(id) => matches!(heap.get(id), HeapData::Class(class) if class.is_metaclass()),
        }
    }

    /// Whether `self` is `other` or inherits from it: `issubclass(self, other)`.
    #[must_use]
    pub(crate) fn is_subclass_of(self, other: Self, heap: &Heap) -> bool {
        self.try_is_subclass_of(other, heap, || Ok(()))
            .unwrap_or_else(|never: Infallible| match never {})
    }

    /// Calls `poll` before checking each stored ancestor.
    pub(crate) fn try_is_subclass_of<E>(
        self,
        other: Self,
        heap: &Heap,
        mut poll: impl FnMut() -> Result<(), E>,
    ) -> Result<bool, E> {
        Ok(match (self, other) {
            _ if self == other => true,
            (_, Self::Native(Type::Object)) => true,
            (Self::Native(ty), Self::Native(base)) => ty.is_subclass_of(base),
            // A native type never inherits from a class.
            (Self::Native(_), Self::Class(_)) => false,
            (Self::Class(_), _) => {
                for ancestor in self.mro(heap).skip(1) {
                    poll()?;
                    if ancestor == other {
                        return Ok(true);
                    }
                }
                false
            }
        })
    }
}

/// Iterator over a type's MRO, from [`TypeRef::mro`].
pub(crate) enum TypeMro<'h> {
    /// A native type's own MRO.
    Native(NativeMro),
    /// A class: itself, then its stored ancestors (which end at `object`).
    Class {
        this: Option<HeapId>,
        rest: slice::Iter<'h, TypeRef>,
    },
}

impl Iterator for TypeMro<'_> {
    type Item = TypeRef;

    fn next(&mut self) -> Option<TypeRef> {
        match self {
            Self::Native(mro) => mro.next().map(TypeRef::Native),
            Self::Class { this, rest } => match this.take() {
                Some(id) => Some(TypeRef::Class(id)),
                None => rest.next().copied(),
            },
        }
    }
}

impl FusedIterator for TypeMro<'_> {}

/// A type reference that owns its class reference, for storing in heap objects.
///
/// The owner releases the class id in `py_dec_ref_ids` and exposes it to the cycle collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum OwnedTypeRef {
    /// A Rust-defined type, which needs no reference.
    Native(Type),
    /// An owned reference to a class object.
    Class(HeapId),
}

impl OwnedTypeRef {
    /// Borrows this as a [`TypeRef`].
    #[inline]
    #[must_use]
    pub(crate) fn borrow(self) -> TypeRef {
        match self {
            Self::Native(ty) => TypeRef::Native(ty),
            Self::Class(id) => TypeRef::Class(id),
        }
    }

    /// The owned class id, if any, for refcount release and GC tracing.
    #[inline]
    #[must_use]
    pub(crate) fn class_id(self) -> Option<HeapId> {
        match self {
            Self::Native(_) => None,
            Self::Class(id) => Some(id),
        }
    }
}

/// Whether heap data is a class object that a [`TypeRef::Class`] may name.
#[must_use]
pub(crate) fn is_class_like(data: &HeapData) -> bool {
    matches!(
        data,
        HeapData::Class(_) | HeapData::NamedTupleClass(_) | HeapData::HostClassType(_)
    )
}

/// The ancestors stored for a class-like object, excluding itself.
fn class_like_mro(data: &HeapData) -> &[TypeRef] {
    /// A named tuple class derives from `tuple`.
    const NAMED_TUPLE_MRO: &[TypeRef] = &[TypeRef::Native(Type::Tuple), TypeRef::Native(Type::Object)];
    /// A host class is opaque here: the host sends no bases.
    const OBJECT_MRO: &[TypeRef] = &[TypeRef::Native(Type::Object)];
    match data {
        HeapData::Class(class) => class.ancestors(),
        HeapData::NamedTupleClass(_) => NAMED_TUPLE_MRO,
        HeapData::HostClassType(_) => OBJECT_MRO,
        _ => unreachable!("TypeRef::Class names a class object"),
    }
}

/// The name of a class-like heap object.
fn class_like_name<'i>(id: HeapId, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
    class_like_name_field(id, heap).to_cow(heap, interns)
}

fn class_like_name_field(id: HeapId, heap: &Heap) -> &EitherStr {
    match heap.get(id) {
        HeapData::Class(class) => class.name(),
        HeapData::NamedTupleClass(class) => class.name_either(),
        HeapData::HostClassType(class) => class.name_either(),
        _ => unreachable!("TypeRef::Class names a class object"),
    }
}

/// CPython's C3 merge: linearises `sequences` (each base's MRO, then the list
/// of bases) into one order, or returns `Ok(Err)` with the heads still pending
/// when no consistent order exists.
///
/// Cubic in the number of bases at worst, so it polls `tracker`'s time limit.
pub(crate) fn c3_merge(
    mut sequences: Vec<Vec<TypeRef>>,
    tracker: &ResourceTracker,
) -> RunResult<Result<Vec<TypeRef>, Vec<TypeRef>>> {
    let mut merged = Vec::new();
    let mut heads_tested = 0;
    loop {
        sequences.retain(|sequence| !sequence.is_empty());
        if sequences.is_empty() {
            return Ok(Ok(merged));
        }
        // The first head that appears in no sequence's tail comes next.
        let mut next = None;
        for sequence in &sequences {
            tracker.check_time_every(heads_tested)?;
            heads_tested += 1;
            let head = sequence[0];
            if !sequences.iter().any(|sequence| sequence[1..].contains(&head)) {
                next = Some(head);
                break;
            }
        }
        let Some(next) = next else {
            let mut pending: Vec<TypeRef> = Vec::new();
            for sequence in &sequences {
                if !pending.contains(&sequence[0]) {
                    pending.push(sequence[0]);
                }
            }
            return Ok(Err(pending));
        };
        merged.push(next);
        for sequence in &mut sequences {
            if sequence[0] == next {
                sequence.remove(0);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/type_ref.rs"]
mod tests;
