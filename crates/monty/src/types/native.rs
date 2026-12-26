//! The native type table: one [`TypeDef`] entry per Rust-defined Python type.
//!
//! [`native_types!`] generates the fieldless [`Type`] enum and a static
//! [`TypeDef`] per variant from a single table, so adding a native type is one
//! entry plus its constructor. Facts that used to live in scattered `match`es —
//! names, bases, constructors, class attributes, behaviour flags — live here.
//!
//! Variant names are the dump contract (dumps store them as strings).
//! [`Type::legacy_index`] pins numeric identity codes independently of table order;
//! existing codes must never change or be reused.

use std::{fmt, iter::FusedIterator, slice, sync::LazyLock};

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, MapAccess, Visitor},
};
use strum::VariantNames;

use crate::{
    args::ArgValues,
    builtins::{
        base_exception,
        filter::builtin_filter,
        iter::builtin_iter,
        map::builtin_map,
        object::{Object, builtin_object},
        type_::builtin_type,
    },
    bytecode::{CallResult, PyGeneratorImpl, VM},
    exception_private::{ExcType, RunResult, exc_new},
    modules::{asyncio, collections, csv, hashlib, itertools, pydantic},
    py_attrs::{AttrTable, NativeMethod, PyAttrs, SubtypeCall},
    types::{
        ByteArray, Bytes, Deque, Dict, ForwardRef, FrozenSet, List, Partial, Path, Random, Range, Set, Slice, TimeZone,
        Tuple, TypeAdapter, builtin_descriptor, complex, date, datetime, decimal,
        io::{BytesIo, PyBytesIoImpl, PyStringIoImpl, StringIo},
        iter::IteratorMethods,
        long_int, numeric,
        str::PyStr,
        super_::super_new,
        time, timedelta,
        r#type::{bool_init, float_init, int_init, union_init},
    },
    value::Value,
};

/// Facts about one native type, read through [`Type::def`].
///
/// Built only by the `const fn` builder methods inside [`native_types!`]; every
/// field defaults to "absent" so an entry names just what differs.
#[expect(clippy::struct_excessive_bools, reason = "independent facts, each read on its own")]
pub(crate) struct TypeDef {
    /// CPython's `tp_name`: qualified for module types (`datetime.date`), so it
    /// is what reprs and error messages print; `__name__` strips the module.
    /// Types hash by this string, so it is part of the dump contract.
    pub name: &'static str,
    /// The defining module of a Python-level class, whose `tp_name` is bare
    /// (`TypeAdapter`) while its repr is qualified (`pydantic.type_adapter.TypeAdapter`).
    pub module: Option<&'static str>,
    /// The name bound in the builtins namespace, if the type is one (`iter` for `Iterator`).
    pub builtin: Option<&'static str>,
    /// Direct bases in declaration order; empty only for `object`.
    pub bases: &'static [Type],
    /// The C3 linearisation, written only for types with several bases;
    /// [`Type::mro`] walks the first base otherwise.
    pub mro: Option<&'static [Type]>,
    /// Whether CPython allows subclassing (`Py_TPFLAGS_BASETYPE`).
    pub basetype: bool,
    /// Whether subscripting the type builds a `types.GenericAlias` (`list[int]`).
    pub class_getitem: bool,
    /// Whether multiplication can fall back to sequence repetition.
    pub sequence_repeat: bool,
    /// Whether this is one of CPython's concrete iterator types.
    pub iterator: bool,
    /// Every instance can acquire and advance its iterator without running Python or suspending.
    pub sync_iterable: bool,
    /// How calling the type constructs an instance.
    pub ctor: Constructor,
    /// Attributes defined in this native namespace.
    pub attrs: Option<AttrTable>,
    /// Calls this type's descriptors on native subtypes with different payloads.
    pub subtype_call: Option<SubtypeCall>,
    /// The boundary exception type, for exception classes.
    pub exc: Option<ExcType>,
}

/// How calling a native type builds its instance.
#[derive(Clone, Copy)]
pub(crate) enum Constructor {
    /// The type cannot be instantiated from Python: calling it raises `TypeError`.
    None,
    /// Builds the value without running Python code.
    Value(for<'h> fn(&mut VM<'h>, ArgValues) -> RunResult<Value>),
    /// May push a frame or suspend (`iter()` calling a user `__iter__`).
    Call(for<'h> fn(&mut VM<'h>, ArgValues) -> RunResult<CallResult>),
    /// Shared by a family of types, so it is told which one was called.
    Typed(for<'h> fn(Type, &mut VM<'h>, ArgValues) -> RunResult<Value>),
}

impl TypeDef {
    /// An entry with `name` and `bases` and everything else absent.
    const fn new(name: &'static str, bases: &'static [Type]) -> Self {
        Self {
            name,
            module: None,
            builtin: None,
            bases,
            mro: None,
            basetype: false,
            class_getitem: false,
            sequence_repeat: false,
            iterator: false,
            sync_iterable: false,
            ctor: Constructor::None,
            attrs: None,
            subtype_call: None,
            exc: None,
        }
    }

    /// The root of the hierarchy: no bases at all.
    const fn root(mut self) -> Self {
        self.bases = &[];
        self
    }

    /// A Python-level class defined in `module`: errors print the bare name, reprs qualify it.
    const fn module(mut self, module: &'static str) -> Self {
        self.module = Some(module);
        self
    }

    /// Bound in the builtins namespace under its own name.
    const fn builtin(mut self) -> Self {
        self.builtin = Some(self.name);
        self
    }

    /// Bound in the builtins namespace under a name other than its own.
    const fn builtin_as(mut self, name: &'static str) -> Self {
        self.builtin = Some(name);
        self
    }

    /// Subclassable, as CPython's `Py_TPFLAGS_BASETYPE` marks it.
    const fn basetype(mut self) -> Self {
        self.basetype = true;
        self
    }

    /// Subscripting the type builds a `types.GenericAlias`.
    const fn class_getitem(mut self) -> Self {
        self.class_getitem = true;
        self
    }

    /// Multiplication may fall back to sequence repetition.
    const fn sequence_repeat(mut self) -> Self {
        self.sequence_repeat = true;
        self
    }

    /// One of CPython's concrete iterator types.
    const fn iterator(mut self) -> Self {
        self.iterator = true;
        self
    }

    /// Iteration can be collected without calling Python or suspending.
    const fn sync_iterable(mut self) -> Self {
        self.sync_iterable = true;
        self
    }

    /// Calling the type builds an instance with `ctor`.
    const fn ctor(mut self, ctor: Constructor) -> Self {
        self.ctor = ctor;
        self
    }

    /// Registers the attributes defined by this type.
    const fn attrs(mut self, attrs: AttrTable) -> Self {
        self.attrs = Some(attrs);
        self
    }

    /// Adapts this type's descriptors to native subtypes with different payloads.
    const fn subtype_call(mut self, call: SubtypeCall) -> Self {
        self.subtype_call = Some(call);
        self
    }

    /// The written C3 linearisation, for a type with several bases.
    const fn mro(mut self, mro: &'static [Type]) -> Self {
        self.mro = Some(mro);
        self
    }

    /// An exception class: subclassable, constructed by [`exc_new`], reported to hosts as `exc`.
    const fn exc(mut self, exc: ExcType) -> Self {
        self.exc = Some(exc);
        self.basetype = true;
        self.ctor = Constructor::Typed(exc_new);
        self
    }
}

/// Generates [`Type`], its [`TypeDef`] table and the name lookups from one list.
///
/// Each entry is `Variant("tp_name", Base | Base)` followed by builder calls;
/// omitted bases mean `object`. Doc comments on an entry document the variant.
macro_rules! native_types {
    (@bases) => { &[Type::Object] };
    (@bases $($base:ident)|+) => { &[$(Type::$base),+] };
    ($(
        $(#[doc = $doc:literal])*
        $variant:ident($name:literal $(, $($base:ident)|+)?) $(.$method:ident($($arg:expr),*))*
    ),* $(,)?) => {
        /// A Rust-defined Python type: builtins, stdlib types and exception classes.
        ///
        /// Fieldless, so it is `Copy`, one byte and safe to store anywhere; a
        /// user-defined class is a heap object instead, and code that handles
        /// either uses [`TypeRef`](crate::types::TypeRef). Facts about a type
        /// come from [`Type::def`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[expect(clippy::enum_variant_names, reason = "`Type`, `NoneType` and friends mirror Python's names")]
        pub enum Type {
            $($(#[doc = $doc])* $variant,)*
        }

        impl Type {
            /// Every native type, in declaration order.
            pub(crate) const ALL: [Self; [$(stringify!($variant)),*].len()] = [$(Self::$variant),*];

            /// The Rust variant names, which dumps store.
            const VARIANT_NAMES: [&'static str; Self::ALL.len()] = [$(stringify!($variant)),*];
        }

        /// One entry per [`Type`], indexed by discriminant; a `const` so other
        /// tables can be computed from it at compile time.
        const TYPE_DEFS_CONST: [TypeDef; Type::ALL.len()] = [
            $(TypeDef::new($name, native_types!(@bases $($($base)|+)?))$(.$method($($arg),*))*,)*
        ];

        /// The runtime copy of [`TYPE_DEFS_CONST`], read by [`Type::def`].
        static TYPE_DEFS: [TypeDef; Type::ALL.len()] = TYPE_DEFS_CONST;
    };
}

impl Type {
    /// The facts about this type.
    #[inline]
    pub(crate) fn def(self) -> &'static TypeDef {
        &TYPE_DEFS[self as usize]
    }

    /// CPython's `tp_name` (`int`, `datetime.date`, `json.JSONDecodeError`).
    #[inline]
    pub(crate) fn name(self) -> &'static str {
        self.def().name
    }

    /// The defining module of a Python-level class, which reprs prefix to [`name`](Self::name).
    #[inline]
    pub(crate) fn module(self) -> Option<&'static str> {
        self.def().module
    }

    /// The boundary exception type, if this is an exception class.
    #[inline]
    pub(crate) fn exc_type(self) -> Option<ExcType> {
        self.def().exc
    }

    /// The Rust variant name, which dumps store.
    pub(crate) fn variant_name(self) -> &'static str {
        Self::VARIANT_NAMES[self as usize]
    }

    /// Resolves a stored variant name; `None` for an unknown name.
    pub(crate) fn from_variant_name(name: &str) -> Option<Self> {
        Self::VARIANT_NAMES
            .iter()
            .position(|candidate| *candidate == name)
            .map(|index| Self::ALL[index])
    }

    /// Resolves a bare name in the builtins namespace (`int`, `ValueError`, `iter`).
    ///
    /// Module types such as `datetime.date` or `FrozenInstanceError` need an import.
    #[must_use]
    pub fn from_builtin_name(name: &str) -> Option<Self> {
        BUILTIN_TYPES.get(name)
    }

    /// The canonical name this type is bound to in the builtins namespace, if any.
    #[must_use]
    pub fn builtin_name(self) -> Option<&'static str> {
        self.def().builtin
    }

    /// Permanent native type codes, independent of the table's dense discriminants.
    /// Slots 27–29 remain reserved for the former `HostClass`, `Instance` and `Exception` variants.
    pub(crate) fn legacy_index(self) -> u32 {
        match self {
            Self::Ellipsis => 0,
            Self::NotImplementedType => 1,
            Self::Type => 2,
            Self::NoneType => 3,
            Self::Bool => 4,
            Self::Int => 5,
            Self::Float => 6,
            Self::Complex => 7,
            Self::Range => 8,
            Self::Slice => 9,
            Self::Date => 10,
            Self::DateTime => 11,
            Self::TimeDelta => 12,
            Self::TimeZone => 13,
            Self::Str => 14,
            Self::Bytes => 15,
            Self::List => 16,
            Self::Tuple => 17,
            Self::NamedTuple => 18,
            Self::Dict => 19,
            Self::DefaultDict => 20,
            Self::Counter => 21,
            Self::DictKeys => 22,
            Self::DictItems => 23,
            Self::DictValues => 24,
            Self::Set => 25,
            Self::FrozenSet => 26,
            Self::Function => 30,
            Self::BuiltinFunction => 31,
            Self::Cell => 32,
            Self::Iterator => 33,
            Self::ListIterator => 34,
            Self::CallableIterator => 35,
            Self::Coroutine => 36,
            Self::Module => 37,
            Self::TextIOWrapper => 38,
            Self::BufferedReader => 39,
            Self::BufferedWriter => 40,
            Self::BufferedRandom => 41,
            Self::SpecialForm => 42,
            Self::Path => 43,
            Self::Property => 44,
            Self::RePattern => 45,
            Self::ReMatch => 46,
            Self::DirEntry => 47,
            Self::ScandirIterator => 48,
            Self::WalkGenerator => 49,
            Self::TupleIterator => 50,
            Self::StrAsciiIterator => 51,
            Self::StrIterator => 52,
            Self::BytesIterator => 53,
            Self::RangeIterator => 54,
            Self::DictKeyIterator => 55,
            Self::DictItemIterator => 56,
            Self::DictValueIterator => 57,
            Self::SetIterator => 58,
            Self::ItertoolsCount => 59,
            Self::ItertoolsRepeat => 60,
            Self::DataclassField => 61,
            Self::Deque => 62,
            Self::DequeIterator => 63,
            Self::ItertoolsPairwise => 64,
            Self::ItertoolsCompress => 65,
            Self::ItertoolsIslice => 66,
            Self::ItertoolsChain => 67,
            Self::ItertoolsCycle => 68,
            Self::DataclassParams => 69,
            Self::MissingType => 70,
            Self::ItertoolsTakeWhile => 71,
            Self::ItertoolsDropWhile => 72,
            Self::ItertoolsFilterFalse => 73,
            Self::ItertoolsStarMap => 74,
            Self::Object => 75,
            Self::Time => 76,
            Self::Partial => 77,
            Self::ItertoolsAccumulate => 78,
            Self::ItertoolsBatched => 79,
            Self::ItertoolsZipLongest => 80,
            Self::GenericAlias => 81,
            Self::Union => 82,
            Self::ItertoolsCombinations => 83,
            Self::ItertoolsCombinationsWithReplacement => 84,
            Self::ItertoolsPermutations => 85,
            Self::ItertoolsProduct => 86,
            Self::ItertoolsGroupBy => 87,
            Self::ItertoolsGrouper => 88,
            Self::ItertoolsTee => 89,
            Self::ItertoolsTeeDataObject => 90,
            Self::Random => 91,
            Self::LruCacheWrapper => 92,
            Self::HashlibHash => 93,
            Self::HashlibHashXof => 94,
            Self::Blake2b => 95,
            Self::Blake2s => 96,
            Self::CsvReader => 97,
            Self::CsvWriter => 98,
            Self::CsvDictReader => 99,
            Self::CsvDictWriter => 100,
            Self::CsvDialect => 101,
            Self::Decimal => 102,
            Self::DecimalContext => 103,
            Self::DecimalSignalDict => 104,
            Self::DecimalContextManager => 105,
            Self::ForwardRef => 106,
            Self::Exception => 107,
            Self::BaseException => 108,
            Self::SystemExit => 109,
            Self::KeyboardInterrupt => 110,
            Self::ArithmeticError => 111,
            Self::OverflowError => 112,
            Self::ZeroDivisionError => 113,
            Self::LookupError => 114,
            Self::IndexError => 115,
            Self::KeyError => 116,
            Self::RuntimeError => 117,
            Self::NotImplementedError => 118,
            Self::RecursionError => 119,
            Self::AttributeError => 120,
            Self::FrozenInstanceError => 121,
            Self::NameError => 122,
            Self::UnboundLocalError => 123,
            Self::ValueError => 124,
            Self::UnicodeDecodeError => 125,
            Self::UnicodeEncodeError => 126,
            Self::JsonDecodeError => 127,
            Self::TomlDecodeError => 128,
            Self::ImportError => 129,
            Self::ModuleNotFoundError => 130,
            Self::OSError => 131,
            Self::FileNotFoundError => 132,
            Self::FileExistsError => 133,
            Self::IsADirectoryError => 134,
            Self::NotADirectoryError => 135,
            Self::PermissionError => 136,
            Self::UnsupportedOperation => 137,
            Self::TimeoutError => 138,
            Self::AssertionError => 139,
            Self::MemoryError => 140,
            Self::StopIteration => 141,
            Self::SyntaxError => 142,
            Self::TypeError => 143,
            Self::RePatternError => 144,
            Self::BinasciiError => 145,
            Self::BinasciiIncomplete => 146,
            Self::CsvError => 147,
            Self::DecimalException => 148,
            Self::DecimalClamped => 149,
            Self::DecimalInvalidOperation => 150,
            Self::DecimalConversionSyntax => 151,
            Self::DecimalDivisionByZero => 152,
            Self::DecimalDivisionImpossible => 153,
            Self::DecimalDivisionUndefined => 154,
            Self::DecimalInexact => 155,
            Self::DecimalInvalidContext => 156,
            Self::DecimalRounded => 157,
            Self::DecimalSubnormal => 158,
            Self::DecimalOverflow => 159,
            Self::DecimalUnderflow => 160,
            Self::DecimalFloatOperation => 161,
            Self::StatisticsError => 162,
            Self::Map => 163,
            Self::Filter => 164,
            Self::Task => 165,
            Self::InvalidStateError => 166,
            Self::StringIo => 167,
            Self::BytesIo => 168,
            Self::BlockingIOError => 169,
            Self::ClassMethod => 170,
            Self::StaticMethod => 171,
            Self::MethodDescriptor => 172,
            Self::Super => 173,
            Self::TypeAdapter => 174,
            Self::ValidationError => 175,
            Self::PydanticSerializationError => 176,
            Self::PydanticUserError => 177,
            Self::PydanticSchemaGenerationError => 178,
            Self::MemberDescriptor => 179,
            Self::GetSetDescriptor => 180,
            Self::SequenceIterator => 181,
            Self::ByteArray => 182,
            Self::ByteArrayIterator => 183,
            Self::BufferError => 184,
        }
    }

    /// This type then its ancestors, in method resolution order, ending at `object`.
    pub(crate) fn mro(self) -> NativeMro {
        match self.def().mro {
            Some(written) => NativeMro::Written(written.iter()),
            None => NativeMro::Chain(Some(self)),
        }
    }

    /// Whether `self` is `other` or inherits from it.
    #[inline]
    pub(crate) fn is_subclass_of(self, other: Self) -> bool {
        self == other || other == Self::Object || self.mro().skip(1).any(|ty| ty == other)
    }
}

// Alternate builtin names share the canonical type and its persisted identity.
const BUILTIN_TYPE_ALIASES: [(&str, Type); 2] = [("EnvironmentError", Type::OSError), ("IOError", Type::OSError)];
const BUILTIN_TYPE_TABLE_CAPACITY: usize = Type::ALL.len() + BUILTIN_TYPE_ALIASES.len();

/// Builtin-namespace names to their types, sorted by name for binary search.
///
/// Global loads of `range`, `list` and the like resolve through this on every
/// miss in the module globals. Stored inline rather than in a heap map, so the
/// first lookup inside a session allocates nothing that `max_memory` would count.
static BUILTIN_TYPES: LazyLock<BuiltinTypeTable> = LazyLock::new(|| {
    let mut table = BuiltinTypeTable {
        entries: [("", Type::Object); BUILTIN_TYPE_TABLE_CAPACITY],
        len: 0,
    };
    for ty in Type::ALL {
        if let Some(name) = ty.builtin_name() {
            table.entries[table.len] = (name, ty);
            table.len += 1;
        }
    }
    for alias in BUILTIN_TYPE_ALIASES {
        table.entries[table.len] = alias;
        table.len += 1;
    }
    table.entries[..table.len].sort_unstable_by_key(|&(name, _)| name);
    table
});

/// Fixed-capacity storage for [`BUILTIN_TYPES`]; only the first `len` entries are used.
struct BuiltinTypeTable {
    entries: [(&'static str, Type); BUILTIN_TYPE_TABLE_CAPACITY],
    len: usize,
}

impl BuiltinTypeTable {
    /// Binary-searches the populated, name-sorted entries.
    fn get(&self, name: &str) -> Option<Type> {
        let entries = &self.entries[..self.len];
        entries
            .binary_search_by_key(&name, |&(entry, _)| entry)
            .ok()
            .map(|index| entries[index].1)
    }
}

/// Iterator over a native type's MRO, from [`Type::mro`].
pub(crate) enum NativeMro {
    /// A type with several bases: its written C3 linearisation.
    Written(slice::Iter<'static, Type>),
    /// A type with one base: walk the first base until `object`.
    Chain(Option<Type>),
}

impl Iterator for NativeMro {
    type Item = Type;

    fn next(&mut self) -> Option<Type> {
        match self {
            Self::Written(iter) => iter.next().copied(),
            Self::Chain(current) => {
                let ty = (*current)?;
                *current = ty.def().bases.first().copied();
                Some(ty)
            }
        }
    }
}

impl FusedIterator for NativeMro {}

impl From<ExcType> for Type {
    #[inline]
    fn from(exc: ExcType) -> Self {
        EXC_TYPES[exc as usize]
    }
}

/// The [`Type`] of every [`ExcType`], indexed by discriminant; computed from the table.
static EXC_TYPES: [Type; ExcType::VARIANTS.len()] = {
    let mut out = [Type::Object; ExcType::VARIANTS.len()];
    let mut i = 0;
    while i < Type::ALL.len() {
        if let Some(exc) = TYPE_DEFS_CONST[i].exc {
            out[exc as usize] = Type::ALL[i];
        }
        i += 1;
    }
    out
};

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Written as the variant name, a unit variant whose index is [`Type::legacy_index`].
impl Serialize for Type {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit_variant("Type", self.legacy_index(), self.variant_name())
    }
}

/// Reads a variant name, or the `{"Exception": "<ExcType>"}` map older dumps wrote
/// for exception classes before they joined the table.
impl<'de> Deserialize<'de> for Type {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(TypeVisitor)
    }
}

/// Visitor for [`Type`]'s two stored shapes.
struct TypeVisitor;

impl<'de> Visitor<'de> for TypeVisitor {
    type Value = Type;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a type variant name or a legacy exception map")
    }

    fn visit_str<E: de::Error>(self, name: &str) -> Result<Type, E> {
        Type::from_variant_name(name).ok_or_else(|| E::unknown_variant(name, &Type::VARIANT_NAMES))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Type, A::Error> {
        let Some(key) = map.next_key::<String>()? else {
            return Err(de::Error::invalid_length(0, &self));
        };
        if key != "Exception" {
            return Err(de::Error::unknown_variant(&key, &["Exception"]));
        }
        let exc: ExcType = map.next_value()?;
        Ok(Type::from(exc))
    }
}

native_types! {
    Ellipsis("ellipsis"),
    NotImplementedType("NotImplementedType"),
    Type("type")
        .attrs(<Type as PyAttrs<'static>>::TABLE)
        .builtin()
        .class_getitem()
        .ctor(Constructor::Call(builtin_type)),
    NoneType("NoneType"),
    Bool("bool", Int)
        .builtin()
        .ctor(Constructor::Call(bool_init)),
    Int("int")
        .builtin()
        .basetype()
        .ctor(Constructor::Value(int_init))
        .attrs(long_int::PyIntImpl::TABLE)
        .subtype_call(long_int::call_subtype_descriptor),
    Float("float")
        .builtin()
        .basetype()
        .ctor(Constructor::Value(float_init))
        .attrs(numeric::PyFloatImpl::TABLE),
    Complex("complex")
        .attrs(<super::complex::PyComplexImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .ctor(Constructor::Value(complex::init)),
    Range("range")
        .attrs(<super::range::PyRangeImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .sync_iterable()
        .ctor(Constructor::Value(Range::init)),
    Slice("slice")
        .attrs(super::slice::PySliceImpl::TABLE)
        .builtin()
        .class_getitem()
        .ctor(Constructor::Value(Slice::init)),
    /// The four `datetime` classes are qualified like `collections.deque`:
    /// this is the `tp_name` CPython gives these C types, so it is the
    /// spelling its reprs and type-naming error messages use. `__name__`
    /// reports the bare name, see `dunder_name`.
    Date("datetime.date")
        .subtype_call(date::call_subtype_descriptor)
        .attrs(<super::date::PyDateImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(date::init)),
    DateTime("datetime.datetime", Date)
        .attrs(<super::datetime::PyDateTimeImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(datetime::init)),
    TimeDelta("datetime.timedelta")
        .attrs(<super::timedelta::PyTimeDeltaImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(timedelta::init)),
    TimeZone("datetime.timezone")
        .attrs(<super::timezone::PyTimeZoneImpl as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(TimeZone::init)),
    Str("str")
        .attrs(<super::str::PyStr<'static> as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .sequence_repeat()
        .sync_iterable()
        .ctor(Constructor::Value(PyStr::init)),
    Bytes("bytes")
        .attrs(<super::bytes::PyBytes<'static> as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .sequence_repeat()
        .sync_iterable()
        .ctor(Constructor::Call(Bytes::init)),
    List("list")
        .attrs(<super::list::PyListImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .class_getitem()
        .sequence_repeat()
        .sync_iterable()
        .ctor(Constructor::Call(List::init)),
    Tuple("tuple")
        .subtype_call(super::namedtuple::call_tuple_descriptor)
        .attrs(<super::tuple::PyTupleImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .class_getitem()
        .sequence_repeat()
        .sync_iterable()
        .ctor(Constructor::Call(Tuple::init)),
    NamedTuple("namedtuple", Tuple)
        .attrs(<super::namedtuple::PyNamedTupleImpl as PyAttrs<'static>>::TABLE)
        .sequence_repeat()
        .sync_iterable(),
    Dict("dict")
        .attrs(<super::dict::PyDictImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .class_getitem()
        .sync_iterable()
        .ctor(Constructor::Call(Dict::init)),
    /// `collections.defaultdict` — a `dict` with a `default_factory` (stored as
    /// a `DictKind` on the `Dict`, not a separate heap type).
    DefaultDict("collections.defaultdict", Dict)
        .attrs(<super::dict::PyDefaultDictImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .class_getitem()
        .sync_iterable()
        .ctor(Constructor::Call(collections::defaultdict_init)),
    /// `collections.Counter` — a `dict` subclass (also a `DictKind`).
    Counter("Counter", Dict)
        .attrs(<super::dict::PyCounterImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .class_getitem()
        .sync_iterable()
        .ctor(Constructor::Call(collections::counter_init)),
    DictKeys("dict_keys")
        .attrs(<super::dict_view::PyDictKeysViewImpl as PyAttrs<'static>>::TABLE)
        .sync_iterable(),
    DictItems("dict_items")
        .attrs(<super::dict_view::PyDictItemsViewImpl as PyAttrs<'static>>::TABLE)
        .sync_iterable(),
    DictValues("dict_values")
        .attrs(<super::dict_view::DictValuesView as PyAttrs<'static>>::TABLE)
        .sync_iterable(),
    Set("set")
        .attrs(<super::set::PySetImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .class_getitem()
        .sync_iterable()
        .ctor(Constructor::Call(Set::init)),
    FrozenSet("frozenset")
        .attrs(<super::set::PyFrozenSetImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .class_getitem()
        .sync_iterable()
        .ctor(Constructor::Call(FrozenSet::init)),
    Function("function"),
    BuiltinFunction("builtin_function_or_method"),
    Cell("cell"),
    // The builtin's name and identity are persisted in existing dumps.
    Iterator("iterator")
        .builtin_as("iter")
        .ctor(Constructor::Call(builtin_iter)),
    SequenceIterator("iterator")
        .iterator()
        .attrs(IteratorMethods::TABLE),
    ListIterator("list_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    CallableIterator("callable_iterator")
        .iterator()
        .attrs(IteratorMethods::TABLE),
    /// Coroutine type for async functions and external futures.
    Coroutine("coroutine"),
    Module("module"),
    /// Marker types like stdout/stderr - displays as "_io.TextIOWrapper"
    TextIOWrapper("_io.TextIOWrapper")
        .iterator()
        .attrs(<super::file::PyFileImpl as PyAttrs<'static>>::TABLE),
    /// Binary file object returned by `open(..., "rb")`.
    BufferedReader("_io.BufferedReader")
        .iterator()
        .attrs(<super::file::PyFileImpl as PyAttrs<'static>>::TABLE),
    /// Binary file object returned by write-only binary modes.
    BufferedWriter("_io.BufferedWriter")
        .iterator()
        .attrs(<super::file::PyFileImpl as PyAttrs<'static>>::TABLE),
    /// Binary file object returned by read/write binary modes.
    BufferedRandom("_io.BufferedRandom")
        .iterator()
        .attrs(<super::file::PyFileImpl as PyAttrs<'static>>::TABLE),
    /// `io.StringIO`, an in-memory text stream.
    StringIo("_io.StringIO")
        .basetype()
        .sync_iterable()
        .ctor(Constructor::Value(StringIo::init))
        .iterator()
        .attrs(<PyStringIoImpl as PyAttrs<'static>>::TABLE),
    /// `io.BytesIO`, an in-memory binary stream.
    BytesIo("_io.BytesIO")
        .basetype()
        .sync_iterable()
        .ctor(Constructor::Value(BytesIo::init))
        .iterator()
        .attrs(<PyBytesIoImpl as PyAttrs<'static>>::TABLE),
    /// typing module special forms (Any, Optional, Union, etc.) - displays as "typing._SpecialForm"
    SpecialForm("typing._SpecialForm"),
    /// A filesystem path from `pathlib.Path` - displays as "PosixPath"
    Path("PosixPath")
        .attrs(<super::path::PyPathImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(Path::init)),
    /// A property descriptor - displays as "property"
    Property("property")
        .attrs(<builtin_descriptor::PyPropertyImpl as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(builtin_descriptor::property_init))
        .builtin()
        .basetype(),
    /// A compiled regex pattern from `re.compile()` - displays as "re.Pattern"
    RePattern("re.Pattern")
        .attrs(<super::re_pattern::PyRePatternImpl as PyAttrs<'static>>::TABLE)
        .class_getitem(),
    /// A regex match result from `re.match()` / `re.search()` etc. - displays as "re.Match"
    ReMatch("re.Match")
        .attrs(<super::re_match::PyReMatchImpl as PyAttrs<'static>>::TABLE)
        .class_getitem(),
    /// An `os.DirEntry` from `os.scandir()`.
    DirEntry("posix.DirEntry")
        .attrs(<super::dir_scan::PyDirEntryImpl as PyAttrs<'static>>::TABLE),
    /// The iterator `os.scandir()` returns.
    ScandirIterator("posix.ScandirIterator")
        .sync_iterable()
        .iterator()
        .attrs(<super::dir_scan::PyScandirImpl as PyAttrs<'static>>::TABLE),
    /// CPython's `generator`: a generator object, and the iterator `os.walk()` and
    /// `Path.walk()` return. The variant name predates generator functions; dumps store it.
    WalkGenerator("generator")
        .iterator()
        .attrs(<PyGeneratorImpl as PyAttrs<'static>>::TABLE),
    TupleIterator("tuple_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    StrAsciiIterator("str_ascii_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    StrIterator("str_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    BytesIterator("bytes_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    RangeIterator("range_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    DictKeyIterator("dict_keyiterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    DictItemIterator("dict_itemiterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    DictValueIterator("dict_valueiterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    SetIterator("set_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    ItertoolsCount("itertools.count")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsRepeat("itertools.repeat")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// A `dataclasses.Field` from a class's `__dataclass_fields__` — displays
    /// as "Field", the name CPython's `Field.__name__` reports.
    DataclassField("Field"),
    /// `collections.deque` — qualified like `datetime.datetime`/`re.Pattern` so
    /// the name matches CPython's `repr` and error messages; `__name__` reports
    /// the bare `'deque'`, see `dunder_name`.
    Deque("collections.deque")
        .attrs(<super::deque::PyDequeImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .class_getitem()
        .sequence_repeat()
        .sync_iterable()
        .ctor(Constructor::Call(Deque::init)),
    /// `iter(deque(...))` — CPython's `_collections._deque_iterator`.
    DequeIterator("_collections._deque_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    ItertoolsPairwise("itertools.pairwise")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsCompress("itertools.compress")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsIslice("itertools.islice")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsChain("itertools.chain")
        .iterator()
        .attrs(<itertools::PyChainImpl as PyAttrs<'static>>::TABLE)
        .class_getitem()
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsCycle("itertools.cycle")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// The `__dataclass_params__` of a `@dataclass`, named as CPython's
    /// private `dataclasses._DataclassParams` reports itself.
    DataclassParams("_DataclassParams"),
    /// The type of `dataclasses.MISSING`, CPython's private `_MISSING_TYPE`.
    MissingType("dataclasses._MISSING_TYPE"),
    ItertoolsTakeWhile("itertools.takewhile")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsDropWhile("itertools.dropwhile")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsFilterFalse("itertools.filterfalse")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsStarMap("itertools.starmap")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// `object`, the root of every class.
    Object("object")
        .attrs(<Object as PyAttrs<'static>>::TABLE)
        .root()
        .builtin()
        .basetype()
        .ctor(Constructor::Value(builtin_object)),
    Time("datetime.time")
        .attrs(<super::time::PyTimeImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(time::init)),
    /// `functools.partial` — qualified like `collections.deque`, so
    /// `type(p)` reads `<class 'functools.partial'>`.
    Partial("functools.partial")
        .basetype()
        .class_getitem()
        .ctor(Constructor::Value(Partial::init)),
    ItertoolsAccumulate("itertools.accumulate")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsBatched("itertools.batched")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsZipLongest("itertools.zip_longest")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// `types.GenericAlias`, the type of `list[int]`; qualified like
    /// `functools.partial`, so `type(list[int])` reads `<class 'types.GenericAlias'>`.
    GenericAlias("types.GenericAlias"),
    /// `typing.Union`, the type of `int | None` — one object with
    /// `types.UnionType` since CPython 3.14, and the value bound to
    /// `typing.Union` itself.
    Union("typing.Union")
        .ctor(Constructor::Value(union_init)),
    ItertoolsCombinations("itertools.combinations")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsCombinationsWithReplacement("itertools.combinations_with_replacement")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsPermutations("itertools.permutations")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsProduct("itertools.product")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    ItertoolsGroupBy("itertools.groupby")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// The sub-iterator `groupby` yields for each group — CPython's private
    /// `itertools._grouper`, named as such so `type()` matches.
    ItertoolsGrouper("itertools._grouper")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// The iterator `tee()` hands out — CPython's private `itertools._tee`,
    /// which it nonetheless exposes on the module.
    ItertoolsTee("itertools._tee")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Typed(itertools::construct)),
    /// The read-ahead buffer those iterators share, CPython's
    /// `itertools._tee_dataobject`. Never reachable from Python except as
    /// that name.
    ItertoolsTeeDataObject("itertools._tee_dataobject")
        .ctor(Constructor::Typed(itertools::construct)),
    /// `random.Random`, qualified like `collections.deque` so `type(rng)`
    /// reads `<class 'random.Random'>`.
    Random("random.Random")
        .attrs(<super::random::PyRandomImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(Random::init)),
    /// The wrapper returned by caching decorators. Monty exposes this type
    /// through `type(f)`, but not as a `functools` module attribute.
    LruCacheWrapper("functools._lru_cache_wrapper")
        .attrs(<super::lru_cache::PyLruCacheImpl as PyAttrs<'static>>::TABLE),
    /// The OpenSSL-backed `hashlib` hash object, `_hashlib.HASH`.
    HashlibHash("_hashlib.HASH")
        .attrs(<super::hashlib::PyHashImpl as PyAttrs<'static>>::TABLE),
    /// The `shake_128` / `shake_256` hash object, `_hashlib.HASHXOF`.
    HashlibHashXof("_hashlib.HASHXOF")
        .attrs(<super::hashlib::PyHashXofImpl as PyAttrs<'static>>::TABLE),
    /// `hashlib.blake2b`, a type in CPython and so callable here.
    Blake2b("_blake2.blake2b")
        .attrs(<super::hashlib::PyBlake2Impl<64, 16> as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(hashlib::blake2b_init)),
    /// `hashlib.blake2s`, a type in CPython and so callable here.
    Blake2s("_blake2.blake2s")
        .attrs(<super::hashlib::PyBlake2Impl<32, 8> as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(hashlib::blake2s_init)),
    /// The iterator `csv.reader()` returns, CPython's `_csv.reader`.
    CsvReader("_csv.reader")
        .iterator()
        .attrs(IteratorMethods::TABLE),
    /// The object `csv.writer()` returns, CPython's `_csv.writer`.
    CsvWriter("_csv.writer")
        .attrs(<super::csv::PyCsvWriterImpl as PyAttrs<'static>>::TABLE),
    /// `csv.DictReader`, a class in CPython and so callable here.
    CsvDictReader("csv.DictReader")
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Call(csv::dict_reader_call)),
    /// `csv.DictWriter`, a class in CPython and so callable here.
    CsvDictWriter("csv.DictWriter")
        .attrs(<super::csv::PyCsvDictWriterImpl as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(csv::dict_writer_init)),
    /// A resolved `csv` dialect, CPython's `_csv.Dialect`.
    CsvDialect("_csv.Dialect")
        .ctor(Constructor::Value(csv::dialect_init)),
    /// `decimal.Decimal`.
    Decimal("decimal.Decimal")
        .attrs(<super::decimal::py::PyDecimalImpl as PyAttrs<'static>>::TABLE)
        .basetype()
        .ctor(Constructor::Value(decimal::py::init)),
    /// `decimal.Context`.
    DecimalContext("decimal.Context")
        .attrs(<super::decimal::py_context::PyContextImpl as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(decimal::py_context::init)),
    /// The type of a context's `flags` / `traps`; CPython defines it in Python, so
    /// its name carries no module.
    DecimalSignalDict("SignalDict")
        .attrs(<super::decimal::py_context::PySignalDictImpl as PyAttrs<'static>>::TABLE),
    /// The manager `decimal.localcontext()` returns.
    DecimalContextManager("decimal.ContextManager"),
    /// `annotationlib.ForwardRef`, an unevaluated annotation.
    ForwardRef("annotationlib.ForwardRef")
        .attrs(<super::forward_ref::PyForwardRefImpl as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(ForwardRef::init)),
    /// `pydantic.TypeAdapter`, a Python class in pydantic: errors name it
    /// `TypeAdapter`, its repr `pydantic.type_adapter.TypeAdapter`.
    TypeAdapter("TypeAdapter")
        .module("pydantic.type_adapter")
        .attrs(<super::type_adapter::PyTypeAdapterImpl as PyAttrs<'static>>::TABLE)
        .ctor(Constructor::Value(TypeAdapter::init)),
    /// The base of every ordinary exception.
    Exception("Exception", BaseException)
        .attrs(<base_exception::Exception as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::Exception),
    /// The root of every exception class.
    BaseException("BaseException", Object)
        .attrs(<base_exception::BaseException as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::BaseException),
    SystemExit("SystemExit", BaseException)
        .attrs(<base_exception::SystemExit as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::SystemExit),
    KeyboardInterrupt("KeyboardInterrupt", BaseException)
        .attrs(<base_exception::KeyboardInterrupt as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::KeyboardInterrupt),
    ArithmeticError("ArithmeticError", Exception)
        .attrs(<base_exception::ArithmeticError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::ArithmeticError),
    OverflowError("OverflowError", ArithmeticError)
        .attrs(<base_exception::OverflowError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::OverflowError),
    ZeroDivisionError("ZeroDivisionError", ArithmeticError)
        .attrs(<base_exception::ZeroDivisionError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::ZeroDivisionError),
    LookupError("LookupError", Exception)
        .attrs(<base_exception::LookupError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::LookupError),
    IndexError("IndexError", LookupError)
        .attrs(<base_exception::IndexError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::IndexError),
    KeyError("KeyError", LookupError)
        .builtin()
        .exc(ExcType::KeyError),
    RuntimeError("RuntimeError", Exception)
        .attrs(<base_exception::RuntimeError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::RuntimeError),
    NotImplementedError("NotImplementedError", RuntimeError)
        .attrs(<base_exception::NotImplementedError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::NotImplementedError),
    RecursionError("RecursionError", RuntimeError)
        .attrs(<base_exception::RecursionError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::RecursionError),
    AttributeError("AttributeError", Exception)
        .attrs(<base_exception::AttributeError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::AttributeError),
    /// Subclass of AttributeError (from dataclasses module).
    FrozenInstanceError("FrozenInstanceError", AttributeError)
        .exc(ExcType::FrozenInstanceError),
    NameError("NameError", Exception)
        .attrs(<base_exception::NameError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::NameError),
    /// Subclass of NameError - for accessing local variable before assignment.
    UnboundLocalError("UnboundLocalError", NameError)
        .builtin()
        .exc(ExcType::UnboundLocalError),
    ValueError("ValueError", Exception)
        .attrs(<base_exception::ValueError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::ValueError),
    /// Subclass of ValueError - for encoding/decoding errors.
    UnicodeDecodeError("UnicodeDecodeError", ValueError)
        .attrs(<base_exception::UnicodeDecodeError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::UnicodeDecodeError),
    /// Subclass of ValueError - for encoding errors (e.g. `str.encode('ascii')`
    /// on a string containing non-ASCII characters).
    UnicodeEncodeError("UnicodeEncodeError", ValueError)
        .attrs(<base_exception::UnicodeEncodeError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::UnicodeEncodeError),
    /// Subclass of ValueError for invalid JSON syntax in `json.loads()`.
    JsonDecodeError("json.JSONDecodeError", ValueError)
        .exc(ExcType::JsonDecodeError),
    /// Subclass of ValueError for invalid TOML in `tomllib.loads()` / `tomllib.load()`.
    TomlDecodeError("tomllib.TOMLDecodeError", ValueError)
        .exc(ExcType::TomlDecodeError),
    /// Import-related errors (module not found, name not in module).
    ImportError("ImportError", Exception)
        .attrs(<base_exception::ImportError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::ImportError),
    /// Subclass of ImportError - for when a module cannot be found.
    ModuleNotFoundError("ModuleNotFoundError", ImportError)
        .builtin()
        .exc(ExcType::ModuleNotFoundError),
    /// OS-related errors (file not found, permission denied, etc.)
    OSError("OSError", Exception)
        .attrs(<base_exception::OSError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::OSError),
    /// Subclass of OSError - for when a file or directory cannot be found.
    FileNotFoundError("FileNotFoundError", OSError)
        .builtin()
        .exc(ExcType::FileNotFoundError),
    /// Subclass of OSError - for when a file already exists.
    FileExistsError("FileExistsError", OSError)
        .builtin()
        .exc(ExcType::FileExistsError),
    /// Subclass of OSError - for when a path is a directory but a file was expected.
    IsADirectoryError("IsADirectoryError", OSError)
        .builtin()
        .exc(ExcType::IsADirectoryError),
    /// Subclass of OSError - for when a path is not a directory but one was expected.
    NotADirectoryError("NotADirectoryError", OSError)
        .builtin()
        .exc(ExcType::NotADirectoryError),
    /// Subclass of OSError - for when an operation is not permitted (e.g., writing
    /// to a read-only mount, or attempting to access a path outside a mounted directory).
    PermissionError("PermissionError", OSError)
        .builtin()
        .exc(ExcType::PermissionError),
    /// `io.UnsupportedOperation` - raised by file objects when a requested
    /// operation isn't allowed by the open mode (e.g. `read()` on `'w'`).
    ///
    /// It derives from both `OSError` and `ValueError`, as in CPython, so
    /// `except ValueError:` and `except OSError:` both catch it.
    UnsupportedOperation("io.UnsupportedOperation", OSError | ValueError)
        .exc(ExcType::UnsupportedOperation)
        .mro(&[
            Type::UnsupportedOperation, Type::OSError, Type::ValueError, Type::Exception,
            Type::BaseException, Type::Object,
        ]),
    /// Subclass of OSError since Python 3.3 (PEP 3151).
    TimeoutError("TimeoutError", OSError)
        .builtin()
        .exc(ExcType::TimeoutError),
    /// Subclass of OSError, also exported as `io.BlockingIOError`.
    BlockingIOError("BlockingIOError", OSError)
        .builtin()
        .exc(ExcType::BlockingIOError),
    AssertionError("AssertionError", Exception)
        .attrs(<base_exception::AssertionError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::AssertionError),
    MemoryError("MemoryError", Exception)
        .attrs(<base_exception::MemoryError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::MemoryError),
    StopIteration("StopIteration", Exception)
        .attrs(<base_exception::StopIteration as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::StopIteration),
    SyntaxError("SyntaxError", Exception)
        .builtin()
        .exc(ExcType::SyntaxError),
    TypeError("TypeError", Exception)
        .attrs(<base_exception::TypeError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::TypeError),
    /// `re.PatternError` - raised for invalid regex patterns or unsupported regex features.
    ///
    /// # Behavior Note
    ///
    /// Limited to monty's exception type, `PatternError` does not provide `pattern`, `pos`,
    /// `lineno` and `colno` attributes.
    ///
    /// As per CPython's implementation, it would be hard to convert `fancy-regex`'s error
    /// representations into the required attributes.
    RePatternError("re.PatternError", Exception)
        .exc(ExcType::RePatternError),
    /// `binascii.Error` - raised by the `base64` codecs for malformed input.
    ///
    /// A `ValueError` subclass in CPython, so `except ValueError:` catches it.
    BinasciiError("binascii.Error", ValueError)
        .exc(ExcType::BinasciiError),
    /// `binascii.Incomplete` - a direct `Exception` subclass, not a `ValueError`.
    ///
    /// Nothing raises it: the `a2b_hqx` family it belonged to left CPython in
    /// 3.11, so the class survives only for `except binascii.Incomplete:` in
    /// older code. Monty exposes it for the same reason.
    BinasciiIncomplete("binascii.Incomplete", Exception)
        .exc(ExcType::BinasciiIncomplete),
    /// `csv.Error` - raised by the `csv` readers and writers for malformed data
    /// and unknown dialect names.
    ///
    /// A direct `Exception` subclass, named `_csv.Error` as in CPython.
    CsvError("_csv.Error", Exception)
        .exc(ExcType::CsvError),
    /// `decimal.DecimalException`, the base of every decimal signal.
    DecimalException("decimal.DecimalException", ArithmeticError)
        .exc(ExcType::DecimalException),
    /// `decimal.Clamped`: an exponent was changed to fit the representation.
    DecimalClamped("decimal.Clamped", DecimalException)
        .exc(ExcType::DecimalClamped),
    /// `decimal.InvalidOperation`: an operation with no meaningful result.
    DecimalInvalidOperation("decimal.InvalidOperation", DecimalException)
        .exc(ExcType::DecimalInvalidOperation),
    /// `decimal.ConversionSyntax`: a malformed numeric string.
    DecimalConversionSyntax("decimal.ConversionSyntax", DecimalInvalidOperation)
        .exc(ExcType::DecimalConversionSyntax),
    /// `decimal.DivisionByZero`: a finite non-zero dividend divided by zero.
    DecimalDivisionByZero("decimal.DivisionByZero", DecimalException | ZeroDivisionError)
        .exc(ExcType::DecimalDivisionByZero)
        .mro(&[
            Type::DecimalDivisionByZero, Type::DecimalException, Type::ZeroDivisionError,
            Type::ArithmeticError, Type::Exception, Type::BaseException, Type::Object,
        ]),
    /// `decimal.DivisionImpossible`: an integer quotient too long for the precision.
    DecimalDivisionImpossible("decimal.DivisionImpossible", DecimalInvalidOperation)
        .exc(ExcType::DecimalDivisionImpossible),
    /// `decimal.DivisionUndefined`: zero divided by zero.
    DecimalDivisionUndefined("decimal.DivisionUndefined", DecimalInvalidOperation | ZeroDivisionError)
        .exc(ExcType::DecimalDivisionUndefined)
        .mro(&[
            Type::DecimalDivisionUndefined, Type::DecimalInvalidOperation, Type::DecimalException,
            Type::ZeroDivisionError, Type::ArithmeticError, Type::Exception, Type::BaseException,
            Type::Object,
        ]),
    /// `decimal.Inexact`: a result was rounded and lost non-zero digits.
    DecimalInexact("decimal.Inexact", DecimalException)
        .exc(ExcType::DecimalInexact),
    /// `decimal.InvalidContext`: an invalid context setting was detected.
    DecimalInvalidContext("decimal.InvalidContext", DecimalInvalidOperation)
        .exc(ExcType::DecimalInvalidContext),
    /// `decimal.Rounded`: a result was rounded, perhaps without losing digits.
    DecimalRounded("decimal.Rounded", DecimalException)
        .exc(ExcType::DecimalRounded),
    /// `decimal.Subnormal`: a result's exponent fell below `Emin`.
    DecimalSubnormal("decimal.Subnormal", DecimalException)
        .exc(ExcType::DecimalSubnormal),
    /// `decimal.Overflow`: a result's exponent exceeded `Emax`.
    DecimalOverflow("decimal.Overflow", DecimalInexact | DecimalRounded)
        .exc(ExcType::DecimalOverflow)
        .mro(&[
            Type::DecimalOverflow, Type::DecimalInexact, Type::DecimalRounded, Type::DecimalException,
            Type::ArithmeticError, Type::Exception, Type::BaseException, Type::Object,
        ]),
    /// `decimal.Underflow`: a subnormal result was rounded.
    DecimalUnderflow("decimal.Underflow", DecimalInexact | DecimalRounded | DecimalSubnormal)
        .exc(ExcType::DecimalUnderflow)
        .mro(&[
            Type::DecimalUnderflow, Type::DecimalInexact, Type::DecimalRounded, Type::DecimalSubnormal,
            Type::DecimalException, Type::ArithmeticError, Type::Exception, Type::BaseException,
            Type::Object,
        ]),
    /// `decimal.FloatOperation`: floats and Decimals were mixed.
    DecimalFloatOperation("decimal.FloatOperation", DecimalException | TypeError)
        .exc(ExcType::DecimalFloatOperation)
        .mro(&[
            Type::DecimalFloatOperation, Type::DecimalException, Type::ArithmeticError,
            Type::TypeError, Type::Exception, Type::BaseException, Type::Object,
        ]),
    /// `statistics.StatisticsError`, raised for empty or too-small data sets.
    StatisticsError("statistics.StatisticsError", ValueError)
        .exc(ExcType::StatisticsError),
    Map("map")
        .builtin()
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Call(builtin_map)),
    Filter("filter")
        .builtin()
        .iterator()
        .attrs(IteratorMethods::TABLE)
        .ctor(Constructor::Call(builtin_filter)),
    /// `asyncio.Task`, whose `tp_name` is `_asyncio.Task`. Monty builds tasks only
    /// through `create_task`; calling the class directly is unsupported.
    Task("_asyncio.Task").attrs(<asyncio::PyTaskImpl as PyAttrs<'static>>::TABLE),
    /// `asyncio.InvalidStateError`, raised by `Task.result()` / `Task.exception()` on a pending task.
    InvalidStateError("asyncio.exceptions.InvalidStateError", Exception)
        .exc(ExcType::InvalidStateError),
    ClassMethod("classmethod")
        .attrs(<builtin_descriptor::PyFunctionDescriptorImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .ctor(Constructor::Value(builtin_descriptor::classmethod_init)),
    StaticMethod("staticmethod")
        .attrs(<builtin_descriptor::PyFunctionDescriptorImpl as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .ctor(Constructor::Value(builtin_descriptor::staticmethod_init)),
    MethodDescriptor("method_descriptor")
        .attrs(<NativeMethod as PyAttrs<'static>>::TABLE),
    Super("super")
        .builtin()
        .basetype()
        .ctor(Constructor::Value(super_new)),
    /// `pydantic_core.ValidationError`, carrying its line errors as plain data.
    ValidationError("pydantic_core._pydantic_core.ValidationError", ValueError)
        .exc(ExcType::ValidationError)
        .attrs(<pydantic::errors::PyValidationErrorImpl as PyAttrs<'static>>::TABLE),
    /// `pydantic_core.PydanticSerializationError`, for a value with no JSON form.
    PydanticSerializationError("pydantic_core._pydantic_core.PydanticSerializationError", ValueError)
        .exc(ExcType::PydanticSerializationError),
    /// `pydantic.errors.PydanticUserError`, the base of pydantic's API-misuse errors.
    PydanticUserError("pydantic.errors.PydanticUserError", RuntimeError)
        .exc(ExcType::PydanticUserError),
    /// `pydantic.errors.PydanticSchemaGenerationError`, for a type with no schema.
    PydanticSchemaGenerationError("pydantic.errors.PydanticSchemaGenerationError", PydanticUserError)
        .exc(ExcType::PydanticSchemaGenerationError),
    MemberDescriptor("member_descriptor")
        .attrs(<builtin_descriptor::PyAccessorDescriptorImpl as PyAttrs<'static>>::TABLE),
    GetSetDescriptor("getset_descriptor")
        .attrs(<builtin_descriptor::PyAccessorDescriptorImpl as PyAttrs<'static>>::TABLE),
    ByteArray("bytearray")
        .attrs(<ByteArray as PyAttrs<'static>>::TABLE)
        .builtin()
        .basetype()
        .sequence_repeat()
        .sync_iterable()
        .ctor(Constructor::Value(ByteArray::init)),
    ByteArrayIterator("bytearray_iterator")
        .iterator()
        .sync_iterable()
        .attrs(IteratorMethods::TABLE),
    BufferError("BufferError", Exception)
        .attrs(<base_exception::BufferError as PyAttrs<'static>>::TABLE)
        .builtin()
        .exc(ExcType::BufferError),
}

#[cfg(test)]
mod tests {
    use monty_types::{BuiltinsFunctions, MontyType, ResourceTracker};
    use strum::{IntoEnumIterator, VariantNames};

    use super::{ExcType, Type, TypeDef};
    use crate::{
        builtins::Builtins,
        object_bridge::MontyTypeExt,
        types::{TypeRef, type_ref::c3_merge},
    };

    #[test]
    fn sync_iterable_requires_opt_in() {
        let iterator = TypeDef::new("example_iterator", &[Type::Object]).iterator();
        assert!(iterator.iterator);
        assert!(!iterator.sync_iterable);
        assert!(iterator.sync_iterable().sync_iterable);
    }

    /// Types hash by name and dicts persist the hash, so every name must stay
    /// the one the pre-table enums gave it; types added since are not listed.
    #[test]
    fn names_match_pre_table_names() {
        let fixture = include_str!("../../tests/fixtures/type_names.txt");
        for line in fixture.lines() {
            let (variant, name) = line.split_once(' ').unwrap();
            let ty = Type::from_variant_name(variant).unwrap_or_else(|| panic!("{variant} was removed"));
            assert_eq!(ty.name(), name, "{variant}");
        }
    }

    /// Native type identity codes and dump names retain the pre-table format independently.
    #[test]
    fn serialization_matches_pre_table_format() {
        let fixture = include_str!("../../tests/fixtures/builtin_type_serialization.txt");
        for line in fixture.lines().filter(|line| !line.starts_with("HostClass ")) {
            let (variant, index) = line.split_once(' ').unwrap();
            let ty = Type::from_variant_name(variant).unwrap_or_else(|| panic!("{variant} was removed"));
            assert_eq!(ty.legacy_index(), index.parse::<u32>().unwrap(), "{variant}");
            let cbor = minicbor_serde::to_vec(ty).unwrap();
            assert_eq!(cbor, minicbor_serde::to_vec(variant).unwrap(), "{variant}");
            assert_eq!(minicbor_serde::from_slice::<Type>(&cbor).unwrap(), ty);
        }
    }

    /// Dumps written before exception classes joined the table stored them as
    /// `Type::Exception(ExcType)` and `Builtins::ExcType`, and `type` as a function.
    #[test]
    fn legacy_shapes_deserialize() {
        #[derive(serde::Serialize)]
        enum LegacyType {
            Exception(ExcType),
        }
        #[derive(serde::Serialize)]
        enum LegacyBuiltins {
            Function(BuiltinsFunctions),
            ExcType(ExcType),
        }
        let cbor = minicbor_serde::to_vec(LegacyType::Exception(ExcType::JsonDecodeError)).unwrap();
        assert_eq!(
            minicbor_serde::from_slice::<Type>(&cbor).unwrap(),
            Type::JsonDecodeError
        );

        let cbor = minicbor_serde::to_vec(LegacyBuiltins::ExcType(ExcType::KeyError)).unwrap();
        let builtin: Builtins = minicbor_serde::from_slice(&cbor).unwrap();
        assert_eq!(builtin, Builtins::Type(Type::KeyError));

        let cbor = minicbor_serde::to_vec(LegacyBuiltins::Function(BuiltinsFunctions::Type)).unwrap();
        let builtin: Builtins = minicbor_serde::from_slice(&cbor).unwrap();
        assert_eq!(builtin, Builtins::Type(Type::Type));
    }

    /// Every written MRO is C3 of its bases, and every walked one only passes
    /// types with a single base, which is when walking the first base is C3.
    #[test]
    fn mros_are_c3_linearisations() {
        for ty in Type::ALL {
            let def = ty.def();
            if def.mro.is_some() {
                let mut sequences: Vec<Vec<TypeRef>> = def
                    .bases
                    .iter()
                    .map(|base| base.mro().map(TypeRef::Native).collect())
                    .collect();
                sequences.push(def.bases.iter().copied().map(TypeRef::Native).collect());
                let mut expected = vec![TypeRef::Native(ty)];
                expected.extend(c3_merge(sequences, &ResourceTracker::default()).unwrap().unwrap());
                let written: Vec<TypeRef> = ty.mro().map(TypeRef::Native).collect();
                assert_eq!(written, expected, "{ty:?}");
            } else {
                for ancestor in ty.mro() {
                    assert!(ancestor.def().bases.len() <= 1, "{ty:?} walks through {ancestor:?}");
                }
            }
            assert_eq!(ty.mro().last(), Some(Type::Object), "{ty:?}");
        }
    }

    /// Every `ExcType` is exactly one exception class and back.
    #[test]
    fn exc_types_round_trip() {
        for name in ExcType::VARIANTS {
            let exc: ExcType = name.parse().unwrap();
            assert_eq!(Type::from(exc).exc_type(), Some(exc));
            assert_eq!(Type::from(exc).name(), *name);
        }
        let exception_classes = Type::ALL.iter().filter(|ty| ty.exc_type().is_some()).count();
        assert_eq!(exception_classes, ExcType::VARIANTS.len());
    }

    /// Every host-side `MontyType` names one native type, under the same name.
    #[test]
    fn monty_types_round_trip() {
        for monty_type in MontyType::iter() {
            let ty = monty_type.to_internal();
            assert_eq!(MontyType::from_internal_static(ty), Some(monty_type), "{monty_type:?}");
            assert_eq!(ty.name(), monty_type.name(), "{monty_type:?}");
        }
    }

    /// The `CallBuiltinType` operand table round-trips.
    #[test]
    fn callable_operands_round_trip() {
        for ty in Type::ALL {
            if let Some(operand) = ty.callable_to_u8() {
                assert_eq!(Type::callable_from_u8(operand), Some(ty));
            }
        }
        assert_eq!(Type::callable_from_u8(17), Some(Type::ByteArray));
        assert_eq!(Type::callable_from_u8(18), None);
    }
}
