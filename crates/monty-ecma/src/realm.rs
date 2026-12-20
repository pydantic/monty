//! The realm: the intrinsic objects a session's code runs against.

use std::collections::BTreeMap;

use ahash::AHashMap;
use serde::{Deserialize, Serialize};

use crate::{heap::HeapId, intern::AtomId, value::JsValue};

/// Heap ids of the intrinsics, created once per session by `builtins::create_realm`.
///
/// The realm owns one reference to each and never releases it: the objects
/// live as long as the heap does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Realm {
    pub global: HeapId,
    /// `Array.prototype.values`, which `arguments` objects iterate with.
    pub array_values: HeapId,
    pub object_prototype: HeapId,
    pub function_prototype: HeapId,
    pub array_prototype: HeapId,
    pub string_prototype: HeapId,
    pub number_prototype: HeapId,
    pub boolean_prototype: HeapId,
    pub symbol_prototype: HeapId,
    pub iterator_prototype: HeapId,
    pub array_iterator_prototype: HeapId,
    pub error_prototype: HeapId,
    pub type_error_prototype: HeapId,
    pub range_error_prototype: HeapId,
    pub reference_error_prototype: HeapId,
    pub syntax_error_prototype: HeapId,
    pub eval_error_prototype: HeapId,
    pub uri_error_prototype: HeapId,
    pub aggregate_error_prototype: HeapId,
    pub map_prototype: HeapId,
    pub set_prototype: HeapId,
    pub weak_map_prototype: HeapId,
    pub weak_set_prototype: HeapId,
    pub map_iterator_prototype: HeapId,
    pub set_iterator_prototype: HeapId,
    pub regexp_prototype: HeapId,
    pub regexp_string_iterator_prototype: HeapId,
    /// The prototype of the iterators `map`, `filter`, `take`... return.
    pub iterator_helper_prototype: HeapId,
    /// `Iterator`, which `Iterator.prototype.constructor`'s getter returns.
    pub iterator_constructor: HeapId,
    pub generator_prototype: HeapId,
    /// `%GeneratorFunction.prototype%`: the prototype of every `function*` object.
    pub generator_function_prototype: HeapId,
    pub promise_prototype: HeapId,
    /// `%AsyncFunction.prototype%`: the prototype of every async function object.
    pub async_function_prototype: HeapId,
    pub date_prototype: HeapId,
    pub array_buffer_prototype: HeapId,
    /// `%TypedArray%.prototype`, which every kind's prototype inherits from.
    pub typed_array_prototype: HeapId,
    /// Each typed array kind's prototype, in `typed_array::KINDS` order.
    pub typed_array_prototypes: [HeapId; 9],
    pub text_encoder_prototype: HeapId,
    pub text_decoder_prototype: HeapId,
    pub url_prototype: HeapId,
    pub url_search_params_prototype: HeapId,
    pub dom_exception_prototype: HeapId,
    /// The `jsx` function JSX elements lower to (`Opcode::LoadIntrinsic`).
    pub jsx_function: HeapId,
    /// `Fragment`: the element type of `<>…</>`.
    pub jsx_fragment: HeapId,
    /// The function a tagged template calls to freeze its strings array.
    pub template_object: HeapId,
    /// Each tagged template site's strings array (owned), so a site passes the same one every time.
    #[serde(default)]
    pub template_cache: BTreeMap<u64, HeapId>,
}

impl Realm {
    /// Every intrinsic the realm holds, as roots for the leak detector.
    #[cfg(feature = "ref-count-return")]
    pub fn ids(&self) -> impl Iterator<Item = HeapId> + '_ {
        [
            self.global,
            self.array_values,
            self.object_prototype,
            self.function_prototype,
            self.array_prototype,
            self.string_prototype,
            self.number_prototype,
            self.boolean_prototype,
            self.symbol_prototype,
            self.iterator_prototype,
            self.array_iterator_prototype,
            self.error_prototype,
            self.type_error_prototype,
            self.range_error_prototype,
            self.reference_error_prototype,
            self.syntax_error_prototype,
            self.eval_error_prototype,
            self.uri_error_prototype,
            self.aggregate_error_prototype,
            self.map_prototype,
            self.set_prototype,
            self.weak_map_prototype,
            self.weak_set_prototype,
            self.map_iterator_prototype,
            self.set_iterator_prototype,
            self.regexp_prototype,
            self.regexp_string_iterator_prototype,
            self.iterator_helper_prototype,
            self.iterator_constructor,
            self.generator_prototype,
            self.generator_function_prototype,
            self.promise_prototype,
            self.async_function_prototype,
            self.date_prototype,
            self.jsx_function,
            self.jsx_fragment,
            self.template_object,
            self.array_buffer_prototype,
            self.typed_array_prototype,
            self.text_encoder_prototype,
            self.text_decoder_prototype,
            self.url_prototype,
            self.url_search_params_prototype,
            self.dom_exception_prototype,
        ]
        .into_iter()
        .chain(self.typed_array_prototypes)
        .chain(self.template_cache.values().copied())
    }

    /// A realm whose every id is entry zero, for a session under construction:
    /// `builtins::create_realm` fills the fields before any of them is read.
    pub fn placeholder() -> Self {
        let zero = HeapId::from_index(0);
        Self {
            global: zero,
            array_values: zero,
            object_prototype: zero,
            function_prototype: zero,
            array_prototype: zero,
            string_prototype: zero,
            number_prototype: zero,
            boolean_prototype: zero,
            symbol_prototype: zero,
            iterator_prototype: zero,
            array_iterator_prototype: zero,
            error_prototype: zero,
            type_error_prototype: zero,
            range_error_prototype: zero,
            reference_error_prototype: zero,
            syntax_error_prototype: zero,
            eval_error_prototype: zero,
            uri_error_prototype: zero,
            aggregate_error_prototype: zero,
            map_prototype: zero,
            set_prototype: zero,
            weak_map_prototype: zero,
            weak_set_prototype: zero,
            map_iterator_prototype: zero,
            set_iterator_prototype: zero,
            regexp_prototype: zero,
            regexp_string_iterator_prototype: zero,
            iterator_helper_prototype: zero,
            iterator_constructor: zero,
            generator_prototype: zero,
            generator_function_prototype: zero,
            promise_prototype: zero,
            async_function_prototype: zero,
            date_prototype: zero,
            jsx_function: zero,
            jsx_fragment: zero,
            template_object: zero,
            template_cache: BTreeMap::new(),
            array_buffer_prototype: zero,
            typed_array_prototype: zero,
            typed_array_prototypes: [zero; 9],
            text_encoder_prototype: zero,
            text_decoder_prototype: zero,
            url_prototype: zero,
            url_search_params_prototype: zero,
            dom_exception_prototype: zero,
        }
    }

    /// The prototype of a builtin error kind.
    pub fn error_prototype(&self, kind: ErrorKind) -> HeapId {
        match kind {
            ErrorKind::Error => self.error_prototype,
            ErrorKind::TypeError => self.type_error_prototype,
            ErrorKind::RangeError => self.range_error_prototype,
            ErrorKind::ReferenceError => self.reference_error_prototype,
            ErrorKind::SyntaxError => self.syntax_error_prototype,
            ErrorKind::EvalError => self.eval_error_prototype,
            ErrorKind::UriError => self.uri_error_prototype,
            ErrorKind::AggregateError => self.aggregate_error_prototype,
        }
    }

    /// The builtin error kind whose prototype `proto` is, if any.
    pub fn error_kind_of(&self, proto: HeapId) -> Option<ErrorKind> {
        ErrorKind::ALL
            .iter()
            .copied()
            .find(|kind| self.error_prototype(*kind) == proto)
    }
}

/// The intrinsics bytecode names directly, as `Opcode::LoadIntrinsic` operands.
///
/// JSX lowers to calls of `jsx` with `Fragment` as a type; loading them by
/// name would let a script-level `const jsx = …` capture every element, so the
/// compiler emits these instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Intrinsic {
    Jsx = 0,
    Fragment = 1,
    TemplateObject = 2,
}

impl Intrinsic {
    /// Decodes an operand; the compiler only emits the variants above.
    pub fn from_operand(operand: u8) -> Self {
        match operand {
            0 => Self::Jsx,
            1 => Self::Fragment,
            _ => Self::TemplateObject,
        }
    }

    /// The realm's object for this intrinsic (a borrowed id).
    pub fn id(self, realm: &Realm) -> HeapId {
        match self {
            Self::Jsx => realm.jsx_function,
            Self::Fragment => realm.jsx_fragment,
            Self::TemplateObject => realm.template_object,
        }
    }
}

/// The builtin `Error` constructors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
pub(crate) enum ErrorKind {
    Error,
    TypeError,
    RangeError,
    ReferenceError,
    SyntaxError,
    EvalError,
    #[strum(serialize = "URIError")]
    UriError,
    AggregateError,
}

impl ErrorKind {
    /// Every kind, in constructor order.
    pub const ALL: [Self; 8] = [
        Self::Error,
        Self::TypeError,
        Self::RangeError,
        Self::ReferenceError,
        Self::SyntaxError,
        Self::EvalError,
        Self::UriError,
        Self::AggregateError,
    ];

    /// The constructor's name, which is also the default `name` property.
    pub fn name(self) -> &'static str {
        self.into()
    }

    /// Decodes a `ThrowError` operand.
    pub fn from_u8(operand: u8) -> Option<Self> {
        Self::ALL.get(usize::from(operand)).copied()
    }
}

/// The session's top-level lexical bindings: `let`, `const` and `class`
/// declared at the top of a feed persist across feeds here, by name.
///
/// A later feed redeclaring a name replaces the binding (devtools behaviour)
/// rather than failing, since each feed is compiled as its own module.
/// `var` and function declarations are `globalThis` properties instead.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ScriptScope {
    /// Binding values by index; `Hole` until the declaration runs.
    pub values: Vec<JsValue>,
    /// The name of each binding and whether it is a `const`, parallel to `values`.
    names: Vec<(AtomId, bool)>,
    /// Bindings an `import` declared: the binding holds the namespace and
    /// a read takes this export from it.
    #[serde(default)]
    imports: BTreeMap<u32, AtomId>,
    #[serde(skip)]
    index: AHashMap<AtomId, u32>,
}

/// What compiling a feed may change in a [`ScriptScope`], to undo a rejected feed.
pub(crate) struct ScriptCheckpoint {
    len: usize,
    consts: Vec<bool>,
    imports: BTreeMap<u32, AtomId>,
}

impl ScriptScope {
    /// Records the bindings before a compile.
    pub fn checkpoint(&self) -> ScriptCheckpoint {
        ScriptCheckpoint {
            len: self.names.len(),
            consts: self.names.iter().map(|(_, is_const)| *is_const).collect(),
            imports: self.imports.clone(),
        }
    }

    /// Forgets what a rejected compile declared: its new bindings are still holes.
    pub fn rollback(&mut self, checkpoint: ScriptCheckpoint) {
        for (name, _) in self.names.drain(checkpoint.len..) {
            self.index.remove(&name);
        }
        debug_assert!(self.values[checkpoint.len..].iter().all(|v| matches!(v, JsValue::Hole)));
        self.values.truncate(checkpoint.len);
        for ((_, is_const), was_const) in self.names.iter_mut().zip(checkpoint.consts) {
            *is_const = was_const;
        }
        self.imports = checkpoint.imports;
    }

    /// Rebuilds the name lookup a dump leaves out.
    pub fn restore_index(&mut self) {
        self.index = self
            .names
            .iter()
            .enumerate()
            .map(|(index, (name, _))| (*name, u32::try_from(index).expect("binding count fits u32")))
            .collect();
    }

    /// The index of `name`, creating a `Hole` binding when it is new; a
    /// redeclaration takes the new constness.
    pub fn declare(&mut self, name: AtomId, is_const: bool) -> u32 {
        if let Some(index) = self.index.get(&name) {
            self.names[*index as usize].1 = is_const;
            self.imports.remove(index);
            *index
        } else {
            let index = u32::try_from(self.values.len()).expect("more than 2**32 script bindings");
            self.values.push(JsValue::Hole);
            self.names.push((name, is_const));
            self.index.insert(name, index);
            index
        }
    }

    /// Declares a constant binding for `import { export as name }`.
    pub fn declare_import(&mut self, name: AtomId, export: AtomId) -> u32 {
        let index = self.declare(name, true);
        self.imports.insert(index, export);
        index
    }

    /// An existing binding's index and constness, for a later feed's reference to it.
    pub fn lookup(&self, name: AtomId) -> Option<(u32, bool)> {
        self.index
            .get(&name)
            .map(|index| (*index, self.names[*index as usize].1))
    }

    /// The export an import binding reads.
    pub fn import_of(&self, index: u32) -> Option<AtomId> {
        self.imports.get(&index).copied()
    }
}
