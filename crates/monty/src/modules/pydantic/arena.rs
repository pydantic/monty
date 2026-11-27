//! The validator arena a `TypeAdapter` runs: one flat `Vec<Validator>` built
//! from a type hint, with validators referring to each other by [`ValidatorId`].
//!
//! A recursive type (a dataclass whose field names the class again) is an id
//! pointing at an earlier slot; there are no definitions or late binding. The
//! arena is owned by its `TypeAdapter` heap object, so the `Value`s it holds
//! (literal choices, dataclass defaults, class objects) are reference-counted
//! and cycle-collected with it, and the whole arena persists in dumps.

use std::{cell::RefCell, rc::Rc, slice};

use ahash::AHashMap;
use monty_types::{ResourceError, ResourceTracker};
use serde::{Deserialize, Serialize};

use crate::{
    bytecode::VM,
    exception_private::RunResult,
    heap::{ContainsHeap, DropWithContext, HeapId},
    modules::pydantic::MAX_NATIVE_DEPTH,
    string_builder::StringBuilder,
    symbols::SymbolId,
    value::Value,
};

/// Index of a validator in its arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct ValidatorId(u32);

impl ValidatorId {
    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// One node of the validator tree. Containers hold the ids of their item
/// validators; the leaves carry the coercion rules for one type.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Validator {
    Any,
    None,
    Bool,
    Int,
    Float,
    Str,
    Bytes,
    DateTime,
    Date,
    Time,
    TimeDelta,
    Decimal,
    List(ValidatorId),
    Set(ValidatorId),
    FrozenSet(ValidatorId),
    /// `tuple[A, B]` has fixed `items`; for `tuple[A, ...]` the last item repeats.
    Tuple {
        items: Vec<ValidatorId>,
        variadic: bool,
    },
    Dict {
        key: ValidatorId,
        value: ValidatorId,
    },
    /// A smart-mode union: every member is tried and the most exact match wins.
    Union(Vec<ValidatorId>),
    /// `X | None`: `None` passes, anything else validates as `X`.
    Nullable(ValidatorId),
    Literal(LiteralValidator),
    Dataclass(DataclassValidator),
    NamedTuple(NamedTupleValidator),
}

/// `Literal[...]`: the accepted values, matched by value and type.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct LiteralValidator {
    /// The choices in declaration order; OWNED references.
    pub(crate) choices: Vec<Value>,
    /// `'a' or 'b'`: the `expected` context of a `literal_error`.
    pub(crate) expected: Rc<String>,
    /// `literal['a','b']`: the validator's name.
    pub(crate) name: String,
}

/// A stdlib `@dataclass`: its fields in signature order, validated from a dict
/// or passed through when the input is already an instance.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DataclassValidator {
    /// The class object; an OWNED reference, so the arena keeps the class alive.
    pub(crate) class: Value,
    /// The class name, which is also the validator's name.
    pub(crate) name: String,
    pub(crate) fields: Vec<FieldValidator>,
    /// Whether the class defined `__post_init__`, called after the fields are set.
    pub(crate) post_init: bool,
}

/// One dataclass field.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FieldValidator {
    pub(crate) name: SymbolId,
    pub(crate) validator: ValidatorId,
    pub(crate) default: FieldDefault,
}

/// What a dataclass field gets when the input omits it.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum FieldDefault {
    Required,
    /// A default value; an OWNED reference.
    Value(Value),
    /// A `default_factory` callable; an OWNED reference.
    Factory(Value),
}

/// A `collections.namedtuple` class: positional or keyword arguments bound
/// to its fields, as pydantic's `call[Point]` validator does.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct NamedTupleValidator {
    /// The class object; an OWNED reference.
    pub(crate) class: Value,
    pub(crate) name: String,
    pub(crate) field_names: Vec<String>,
    /// How many trailing fields have defaults; the class supplies the values.
    pub(crate) defaults: usize,
}

/// The validators of one `TypeAdapter`, with the root last built.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Arena {
    validators: Vec<Validator>,
    #[serde(skip)]
    union_member_names: RefCell<AHashMap<ValidatorId, Rc<String>>>,
}

impl Arena {
    pub(crate) fn get(&self, id: ValidatorId) -> &Validator {
        &self.validators[id.index()]
    }

    /// Appends `validator`, returning its id.
    ///
    /// The growth is preflighted against the memory limit, since a hint whose
    /// generics name one alias twice (`tuple[h, h]`) builds exponentially many
    /// validators; a refused push releases `validator`.
    pub(crate) fn push(&mut self, validator: Validator, vm: &mut VM<'_>) -> RunResult<ValidatorId> {
        let (len, capacity) = (self.validators.len(), self.validators.capacity());
        if let Err(err) = vm.heap.tracker().check_growth(len, capacity, size_of::<Validator>()) {
            validator.drop_with(vm);
            return Err(err.into());
        }
        let id = ValidatorId(u32::try_from(len).expect("arena ids fit u32"));
        self.validators.push(validator);
        Ok(id)
    }

    /// Reserves a slot a recursive type can refer back to while its fields are
    /// walked; [`fill`](Self::fill) replaces the placeholder.
    pub(crate) fn reserve(&mut self, vm: &mut VM<'_>) -> RunResult<ValidatorId> {
        self.push(Validator::Any, vm)
    }

    pub(crate) fn fill(&mut self, id: ValidatorId, validator: Validator) {
        // drop-lint: ignore drop modules::pydantic::arena::Validator -- TODO: triage
        self.validators[id.index()] = validator;
    }

    /// pydantic's name for a validator: the type for a leaf, `list[int]` and
    /// the like for containers, the class name for a dataclass. Names are the
    /// `ValidationError` title and the location of a union member's errors.
    pub(crate) fn name(&self, id: ValidatorId, tracker: &ResourceTracker) -> RunResult<String> {
        let mut out = StringBuilder::new(tracker);
        self.write_name(id, 1, &mut out)?;
        out.finish_raw()
    }

    /// Lazily shares each union location label across failed inputs.
    pub(crate) fn union_member_name(&self, id: ValidatorId, tracker: &ResourceTracker) -> RunResult<Rc<String>> {
        let mut names = self.union_member_names.borrow_mut();
        if let Some(name) = names.get(&id) {
            Ok(Rc::clone(name))
        } else {
            let name = Rc::new(self.name(id, tracker)?);
            names.insert(id, Rc::clone(&name));
            Ok(name)
        }
    }

    /// Writes nested names without allocating a temporary string for each member.
    fn write_name(&self, id: ValidatorId, depth: usize, out: &mut StringBuilder<'_>) -> RunResult<()> {
        if depth > MAX_NATIVE_DEPTH {
            return Err(ResourceError::Recursion {
                limit: MAX_NATIVE_DEPTH,
                depth,
            }
            .into());
        }
        let (prefix, items, sep, variadic): (&str, &[ValidatorId], &str, bool) = match self.get(id) {
            Validator::List(item) => ("list[", slice::from_ref(item), ",", false),
            Validator::Set(item) => ("set[", slice::from_ref(item), ",", false),
            Validator::FrozenSet(item) => ("frozenset[", slice::from_ref(item), ",", false),
            Validator::Tuple { items, variadic } => ("tuple[", items, ", ", *variadic),
            Validator::Union(choices) => ("union[", choices, ",", false),
            Validator::Nullable(inner) => ("nullable[", slice::from_ref(inner), ",", false),
            Validator::Dict { key, value } => {
                out.push_str("dict[")?;
                self.write_name(*key, depth + 1, out)?;
                out.push(',')?;
                self.write_name(*value, depth + 1, out)?;
                return Ok(out.push(']')?);
            }
            leaf => {
                return Ok(out.push_str(match leaf {
                    Validator::Any => "any",
                    Validator::None => "none",
                    Validator::Bool => "bool",
                    Validator::Int => "int",
                    Validator::Float => "float",
                    Validator::Str => "str",
                    Validator::Bytes => "bytes",
                    Validator::DateTime => "datetime",
                    Validator::Date => "date",
                    Validator::Time => "time",
                    Validator::TimeDelta => "timedelta",
                    Validator::Decimal => "decimal",
                    Validator::Literal(literal) => &literal.name,
                    Validator::Dataclass(dataclass) => &dataclass.name,
                    Validator::NamedTuple(named_tuple) => &named_tuple.name,
                    _ => unreachable!("container names are handled above"),
                })?);
            }
        };
        out.push_str(prefix)?;
        for (index, item) in items.iter().enumerate() {
            if index != 0 {
                out.push_str(sep)?;
            }
            self.write_name(*item, depth + 1, out)?;
        }
        if variadic {
            out.push_str(", ...")?;
        }
        Ok(out.push(']')?)
    }

    /// Invokes `on_child` for every heap id the arena owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for validator in &self.validators {
            validator.for_each_value(&mut |value| {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            });
        }
    }

    /// Hands every owned value to the heap's cleanup stack.
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        for validator in &mut self.validators {
            validator.for_each_value_mut(&mut |value| value.py_dec_ref_ids(stack));
        }
    }

    /// A copy owning its own references to the same values, for `copy.copy`
    /// of a `TypeAdapter`: each adapter must own its arena outright.
    pub(crate) fn clone_with_heap(&self, vm: &VM<'_>) -> RunResult<Self> {
        vm.heap
            .tracker()
            .check_allocation(self.validators.len().saturating_mul(size_of::<Validator>()))?;
        Ok(Self {
            validators: self
                .validators
                .iter()
                .map(|validator| validator.clone_with_heap(vm))
                .collect(),
            union_member_names: RefCell::default(),
        })
    }
}

impl Validator {
    /// A copy holding new references to the values this validator owns.
    fn clone_with_heap(&self, vm: &VM<'_>) -> Self {
        let clone = |value: &Value| value.clone_with_heap(vm.heap);
        match self {
            Self::Any => Self::Any,
            Self::None => Self::None,
            Self::Bool => Self::Bool,
            Self::Int => Self::Int,
            Self::Float => Self::Float,
            Self::Str => Self::Str,
            Self::Bytes => Self::Bytes,
            Self::DateTime => Self::DateTime,
            Self::Date => Self::Date,
            Self::Time => Self::Time,
            Self::TimeDelta => Self::TimeDelta,
            Self::Decimal => Self::Decimal,
            Self::List(item) => Self::List(*item),
            Self::Set(item) => Self::Set(*item),
            Self::FrozenSet(item) => Self::FrozenSet(*item),
            Self::Tuple { items, variadic } => Self::Tuple {
                items: items.clone(),
                variadic: *variadic,
            },
            Self::Dict { key, value } => Self::Dict {
                key: *key,
                value: *value,
            },
            Self::Union(choices) => Self::Union(choices.clone()),
            Self::Nullable(inner) => Self::Nullable(*inner),
            Self::Literal(literal) => Self::Literal(LiteralValidator {
                choices: literal.choices.iter().map(clone).collect(),
                expected: literal.expected.clone(),
                name: literal.name.clone(),
            }),
            Self::Dataclass(dataclass) => Self::Dataclass(DataclassValidator {
                class: clone(&dataclass.class),
                name: dataclass.name.clone(),
                fields: dataclass
                    .fields
                    .iter()
                    .map(|field| FieldValidator {
                        name: field.name,
                        validator: field.validator,
                        default: match &field.default {
                            FieldDefault::Required => FieldDefault::Required,
                            FieldDefault::Value(value) => FieldDefault::Value(clone(value)),
                            FieldDefault::Factory(factory) => FieldDefault::Factory(clone(factory)),
                        },
                    })
                    .collect(),
                post_init: dataclass.post_init,
            }),
            Self::NamedTuple(named_tuple) => Self::NamedTuple(NamedTupleValidator {
                class: clone(&named_tuple.class),
                name: named_tuple.name.clone(),
                field_names: named_tuple.field_names.clone(),
                defaults: named_tuple.defaults,
            }),
        }
    }

    /// Visits every `Value` the validator owns, mutably.
    fn for_each_value_mut(&mut self, visit: &mut impl FnMut(&mut Value)) {
        match self {
            Self::Literal(literal) => literal.choices.iter_mut().for_each(&mut *visit),
            Self::Dataclass(dataclass) => {
                visit(&mut dataclass.class);
                for field in &mut dataclass.fields {
                    if let FieldDefault::Value(value) | FieldDefault::Factory(value) = &mut field.default {
                        visit(value);
                    }
                }
            }
            Self::NamedTuple(named_tuple) => visit(&mut named_tuple.class),
            _ => {}
        }
    }

    /// Visits every `Value` the validator owns.
    fn for_each_value(&self, visit: &mut impl FnMut(&Value)) {
        match self {
            Self::Literal(literal) => literal.choices.iter().for_each(&mut *visit),
            Self::Dataclass(dataclass) => {
                visit(&dataclass.class);
                for field in &dataclass.fields {
                    if let FieldDefault::Value(value) | FieldDefault::Factory(value) = &field.default {
                        visit(value);
                    }
                }
            }
            Self::NamedTuple(named_tuple) => visit(&named_tuple.class),
            _ => {}
        }
    }
}

/// Releases a validator abandoned before it reached the heap; one stored in a
/// `TypeAdapter` is freed through [`Arena::py_dec_ref_ids`].
impl<C: ContainsHeap> DropWithContext<C> for Validator {
    fn drop_with(self, ctx: &mut C) {
        match self {
            Self::Literal(literal) => literal.choices.drop_with(ctx),
            Self::Dataclass(dataclass) => {
                dataclass.class.drop_with(ctx);
                dataclass.fields.drop_with(ctx);
            }
            Self::NamedTuple(named_tuple) => named_tuple.class.drop_with(ctx),
            _ => {}
        }
        // drop-lint: ignore drop Validator -- TODO: triage
    }
}

impl<C: ContainsHeap> DropWithContext<C> for FieldDefault {
    fn drop_with(self, ctx: &mut C) {
        if let Self::Value(value) | Self::Factory(value) = self {
            value.drop_with(ctx);
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for FieldValidator {
    fn drop_with(self, ctx: &mut C) {
        self.default.drop_with(ctx);
    }
}

impl<C: ContainsHeap> DropWithContext<C> for Arena {
    fn drop_with(self, ctx: &mut C) {
        self.validators.drop_with(ctx);
    }
}
