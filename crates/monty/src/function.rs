#[cfg(feature = "jit")]
use std::hash::{DefaultHasher, Hash, Hasher};
use std::{
    borrow::Cow,
    cell::OnceCell,
    fmt::{self, Write},
};

use crate::{
    args::Signature,
    bytecode::{Code, VM},
    expressions::Identifier,
    heap::{HeapData, HeapId},
    intern::{FunctionId, Interns, StaticStrings, StringId},
    namespace::NamespaceId,
    value::Value,
};

/// How an exact positional call can bypass argument binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExactPositionalCall {
    /// Arguments can remain on the VM stack as synchronous frame locals.
    Sync(usize),
    /// Arguments can move directly from the VM stack into a coroutine namespace.
    Async(usize),
}

/// Import target recorded without executing the resolver.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct LazyImportSpec {
    /// Full path, including leading dots for a relative import.
    pub module: StringId,
    pub attribute: Option<StringId>,
    /// An unaliased dotted import binds only the root; each child is looked up separately.
    pub binds_root: bool,
}

/// A defined function once compiled and ready for execution.
///
/// Contains compiled code, parameter metadata and closure layout.
/// Committed functions have stable addresses in `Interns` and are referenced by `FunctionId`.
///
/// # Namespace Layout
///
/// Parameters occupy slots `0..signature.param_count()` (see `Signature`).
/// Cell variables, captured free variables, and ordinary locals follow, but
/// their slots are **explicit** (carried in `cell_var_slots` / `free_var_slots`)
/// rather than positional: a transitively captured (pass-through) free variable
/// is discovered late during preparation and is assigned a slot in the locals
/// region, so the old contiguous `[params][cells][free][locals]` invariant no
/// longer holds. Each cell/free slot is therefore placed individually at frame
/// setup (see `install_closure_cells`).
///
/// # Closure Support
///
/// - `free_var_enclosing_slots[i]`: legacy compiler record of the enclosing
///   slot for captured cell `i`; runtime closure creation uses bytecode.
/// - `free_var_slots[i]`: slot in *this* frame where that captured cell is
///   installed at call time (parallel to `free_var_enclosing_slots`).
/// - `cell_var_slots[i]`: slot in this frame for an owned cell (a local captured
///   by a nested function); a fresh cell is created there at call time.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Function {
    /// The function name (used for error messages and repr).
    #[serde(rename = "N")]
    pub name: Identifier,
    /// The function signature.
    #[serde(rename = "S")]
    pub signature: Signature,
    /// Size of the initial namespace (number of local variable slots).
    #[serde(rename = "Z")]
    pub namespace_size: usize,
    /// Legacy compiler record of enclosing slots; closure creation uses bytecode.
    #[serde(rename = "E")]
    pub free_var_enclosing_slots: Vec<NamespaceId>,
    /// This frame's slots that receive the captured free-var cells, parallel to
    /// [`Self::free_var_enclosing_slots`]. Explicit (not positional) so
    /// late-allocated pass-through slots land correctly.
    #[serde(rename = "F")]
    pub free_var_slots: Vec<NamespaceId>,
    /// This frame's slots for owned cell variables (locals captured by nested
    /// functions); a fresh cell is created for each at call time. Parallel to
    /// [`Self::cell_param_indices`].
    #[serde(rename = "C")]
    pub cell_var_slots: Vec<NamespaceId>,
    /// Maps each cell variable (parallel to [`Self::cell_var_slots`]) to its
    /// parameter index when the cell is for a captured parameter, so the bound
    /// value can be copied in; `None` means the cell starts `Undefined`.
    #[serde(rename = "P")]
    pub cell_param_indices: Vec<Option<usize>>,
    /// Number of default parameter values.
    ///
    /// At function definition time, this many default values are evaluated and stored
    /// in a separate defaults array. The signature indicates how these map to parameters.
    #[serde(rename = "D")]
    pub defaults_count: usize,
    /// Whether this is an async function (`async def`).
    ///
    /// When true, calling this function creates a `Coroutine` object instead of
    /// immediately pushing a frame. The coroutine captures the bound arguments
    /// and starts execution only when awaited.
    #[serde(rename = "A")]
    pub is_async: bool,
    /// Whether the body yields: calling it binds the arguments into a `Generator`
    /// whose frame runs only when advanced. Never set together with `is_async`.
    #[serde(rename = "Y", default)]
    pub is_generator: bool,
    /// Cached binder-free call plan, derived from the fields above and cached
    /// via [`Self::exact_positional_call`].
    ///
    /// Never serialized: a function loaded from a REPL dump starts with this
    /// empty and derives it fresh on first call, so staleness with respect to
    /// an older binary's derivation logic is structurally impossible rather
    /// than merely checked.
    #[serde(skip)]
    exact_positional_call: OnceCell<Option<ExactPositionalCall>>,
    /// Cached [`Self::jit_fingerprint`].
    #[cfg(feature = "jit")]
    #[serde(skip)]
    jit_fingerprint: OnceCell<u64>,
    /// The compiled `__annotate__(format)` of an annotated `def` (PEP 649), run
    /// for `f.__annotations__` and `typing.get_type_hints()`; `None` when unannotated.
    #[serde(rename = "T", default, skip_serializing_if = "Option::is_none")]
    pub annotate: Option<FunctionId>,
    /// What precedes the name in its `__qualname__` (`C.`, `f.<locals>.`), shared by every function
    /// defined in the same scope; `None` when the qualname is the bare name.
    #[serde(rename = "Q", default, skip_serializing_if = "Option::is_none")]
    pub qualname_prefix: Option<StringId>,
    /// `__doc__`: the cleaned docstring, `None` without one (or from a dump that predates it).
    #[serde(rename = "O", default, skip_serializing_if = "Option::is_none")]
    pub doc: Option<StringId>,
    #[serde(rename = "L", default, skip_serializing_if = "Option::is_none")]
    pub lazy_import: Option<Box<LazyImportSpec>>,
    /// Compiled body borrowed by active frames, which track body-relative instruction offsets.
    #[serde(rename = "B")]
    pub code: Code,
}

impl Function {
    /// Create a new compiled function.
    ///
    /// This is typically called by the bytecode compiler after compiling a `PreparedFunctionDef`.
    ///
    /// # Arguments
    /// * `name` - The function name identifier
    /// * `signature` - The function signature with parameter names and defaults
    /// * `namespace_size` - Number of local variable slots needed
    /// * `free_var_enclosing_slots` - Enclosing-frame slots for captured cells
    /// * `free_var_slots` - This frame's slots receiving the captured cells
    /// * `cell_var_slots` - This frame's slots for owned cells
    /// * `cell_param_indices` - Maps each owned cell to a parameter index, if any
    /// * `defaults_count` - Number of default parameter values
    /// * `is_async` - Whether this is an async function
    /// * `code` - The compiled bytecode for the function body
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        name: Identifier,
        signature: Signature,
        namespace_size: usize,
        free_var_enclosing_slots: Vec<NamespaceId>,
        free_var_slots: Vec<NamespaceId>,
        cell_var_slots: Vec<NamespaceId>,
        cell_param_indices: Vec<Option<usize>>,
        defaults_count: usize,
        is_async: bool,
        code: Code,
    ) -> Self {
        Self {
            name,
            signature,
            namespace_size,
            free_var_enclosing_slots,
            free_var_slots,
            cell_var_slots,
            cell_param_indices,
            defaults_count,
            is_async,
            is_generator: false,
            exact_positional_call: OnceCell::new(),
            #[cfg(feature = "jit")]
            jit_fingerprint: OnceCell::new(),
            annotate: None,
            qualname_prefix: None,
            doc: None,
            lazy_import: None,
            code,
        }
    }

    /// Marks the function as a generator, so a call creates a `Generator`.
    #[must_use]
    pub fn with_generator(mut self, is_generator: bool) -> Self {
        self.is_generator = is_generator;
        self
    }

    /// Attaches the compiled `__annotate__` function.
    #[must_use]
    pub fn with_annotate(mut self, annotate: Option<FunctionId>) -> Self {
        self.annotate = annotate;
        self
    }

    /// Attaches the parsed `__qualname__` prefix; `None` means the qualname is the name.
    #[must_use]
    pub fn with_qualname_prefix(mut self, prefix: Option<StringId>) -> Self {
        self.qualname_prefix = prefix;
        self
    }

    /// Attaches the cleaned docstring.
    #[must_use]
    pub fn with_doc(mut self, doc: Option<StringId>) -> Self {
        self.doc = doc;
        self
    }

    /// The `__qualname__`, which `repr()` shows, built only when read.
    pub(crate) fn qualname(&self) -> Qualname {
        Qualname {
            prefix: self.qualname_prefix,
            name: self.name.name_id,
        }
    }

    /// Returns the binder-free call plan for this function, deriving and
    /// caching it on first use.
    pub(crate) fn exact_positional_call(&self) -> Option<ExactPositionalCall> {
        *self
            .exact_positional_call
            .get_or_init(|| self.derive_exact_positional_call())
    }

    /// Hash of everything native code compiled from this function depends on.
    ///
    /// Sessions cloned from one program can give the same `FunctionId` to different functions,
    /// while sharing compiled code, so callers of native code compare this and not the ID.
    #[cfg(feature = "jit")]
    pub(crate) fn jit_fingerprint(&self) -> u64 {
        *self.jit_fingerprint.get_or_init(|| {
            let mut hasher = DefaultHasher::new();
            self.code.bytecode().hash(&mut hasher);
            for constant in self.code.constants() {
                match constant {
                    Value::Int(value) => (0u8, *value).hash(&mut hasher),
                    Value::Float(value) => (1u8, value.to_bits()).hash(&mut hasher),
                    Value::Bool(value) => (2u8, *value).hash(&mut hasher),
                    Value::None => 3u8.hash(&mut hasher),
                    // Native code leaves before any instruction that loads another constant.
                    _ => 4u8.hash(&mut hasher),
                }
            }
            let plan = self.exact_positional_call().is_none();
            (plan, self.is_async, self.signature.exact_positional_count()).hash(&mut hasher);
            hasher.finish()
        })
    }

    /// Derives the binder-free call plan from authoritative function metadata.
    fn derive_exact_positional_call(&self) -> Option<ExactPositionalCall> {
        // A generator call never pushes a frame, so it takes the ordinary binding path.
        if !self.is_generator && self.cell_var_slots.is_empty() && self.free_var_slots.is_empty() {
            self.signature.exact_positional_count().map(|count| {
                if self.is_async {
                    ExactPositionalCall::Async(count)
                } else {
                    ExactPositionalCall::Sync(count)
                }
            })
        } else {
            None
        }
    }

    /// Writes the Python repr() string for this function to a formatter, as
    /// CPython does: `<function qualname at 0x...>`, with the name unquoted.
    pub fn py_repr_fmt<W: Write>(&self, f: &mut W, interns: &Interns, py_id: impl fmt::LowerHex) -> fmt::Result {
        write!(f, "<function {} at 0x{:x}>", self.qualname().render(interns), py_id)
    }
}

/// A function's `__qualname__` as its shared scope prefix and its own name, so that error
/// paths can carry it cheaply and build the string only when they report it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Qualname {
    pub prefix: Option<StringId>,
    pub name: StringId,
}

impl Qualname {
    /// The `__qualname__` text.
    pub fn render(self, interns: &Interns) -> Cow<'_, str> {
        let name = interns.get_str(self.name);
        match self.prefix {
            None => Cow::Borrowed(name),
            Some(prefix) => Cow::Owned(format!("{}{name}", interns.get_str(prefix))),
        }
    }
}

/// How CPython's call errors name the `def` or `lambda` `func_id` (`_PyObject_FunctionStr`):
/// `module.qualname`, or the bare `__qualname__` when `__module__` is not a string or is `'builtins'`.
pub(crate) fn display_name(func_id: FunctionId, globals: Option<HeapId>, vm: &VM<'_>) -> String {
    let qualname = vm.interns.get_function(func_id).qualname().render(vm.interns);
    let module = match globals.map(|globals| vm.heap.get(globals)) {
        Some(HeapData::Dict(dict)) => match dict.get_by_str("__name__", vm.heap, vm.interns) {
            Some(Value::InternString(id)) => Some(vm.interns.get_str(*id)),
            Some(Value::InlineString(text)) => Some(text.as_str()),
            Some(Value::Ref(id)) => match vm.heap.get(*id) {
                HeapData::Str(text) => Some(text.as_str()),
                _ => None,
            },
            _ => None,
        },
        _ => Some("__main__"),
    };
    match module {
        Some(module) if module != "builtins" => format!("{module}.{qualname}"),
        _ => qualname.into_owned(),
    }
}

/// `__name__`, `__qualname__`, `__doc__` or `__module__` of the `def` or `lambda` `func_id`,
/// `None` for any other attribute.
///
/// `__module__` is the `__name__` of the globals dict the function was made under (`None`
/// if it has none, as in CPython), or `'__main__'` for module code without one.
pub(crate) fn metadata_attr(func_id: FunctionId, globals: Option<HeapId>, attr: &str, vm: &VM<'_>) -> Option<Value> {
    let function = vm.interns.get_function(func_id);
    match attr {
        "__name__" => Some(Value::InternString(function.name.name_id)),
        "__qualname__" => Some(match function.qualname_prefix {
            None => Value::InternString(function.name.name_id),
            Some(_) => Value::from_str(&*function.qualname().render(vm.interns), vm.heap),
        }),
        "__doc__" => Some(function.doc.map_or(Value::None, Value::InternString)),
        "__module__" => Some(match globals.map(|globals| vm.heap.get(globals)) {
            Some(HeapData::Dict(dict)) => dict
                .get_by_str("__name__", vm.heap, vm.interns)
                .map_or(Value::None, |name| name.clone_with_heap(vm.heap)),
            _ => Value::InternString(vm.interns.intern_static(StaticStrings::DunderMain)),
        }),
        _ => None,
    }
}
