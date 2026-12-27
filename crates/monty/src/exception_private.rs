use std::{
    borrow::Cow,
    fmt::{self, Display, Write},
    mem,
    sync::Arc,
};

use monty_types::{
    ExcData, JsonErrorData, MontyException, StackFrame, UnicodeErrorData, UnicodeErrorObject, ValidationErrorData,
};

use crate::{
    args::ArgValues,
    builtins::{Builtins, BuiltinsFunctions, base_exception::init_exception_instance},
    bytecode::{CallResult, VM},
    comparison::RichCompareOp,
    defer_drop,
    fstring::{FormatError, ascii_escape},
    hash::{HashValue, identity_hash},
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapObjectRead, HeapRead, HeapReadOutput},
    intern::{Interns, StaticStrings, StringId},
    modules::{
        copy::{Memo, PyDeepCopy, deep_copy, deep_copy_pair},
        dataclasses, pydantic,
    },
    parse::CodeRange,
    py_value::PyValue,
    source_map::{SourceMap, StackFrameExt},
    string_builder::StringBuilder,
    types::{
        BoundMethod, Dict, LazyHeapSet, OwnedTypeRef, PyTrait, Tuple, TupleVec, Type, TypeRef, descriptor,
        dict::DictEntry,
        hash_table::{PyHashTable, TableCursor, TableSource},
        instance::{
            InstanceCallee, class_dunder, class_instance_hash, class_instance_richcompare, instance_call_copy_hook,
            instance_call_str_dunder,
        },
        iter::collect_owned_iterable,
        long_int::INT_MAX_STR_DIGITS,
        str::{PyStr, StringRepr, string_repr_fmt},
    },
    value::{VALUE_SIZE, Value},
};

/// Result type alias for operations that can produce a runtime error.
pub type RunResult<T> = Result<T, RunError>;

pub use monty_types::{ExcType, unicode_decode_error_msg};

/// Charges diagnostic growth to the tracker and transfers the buffer to the exception.
pub(crate) fn checked_type_error<T>(vm: &VM<'_>, args: fmt::Arguments<'_>) -> RunResult<T> {
    let mut message = StringBuilder::new(vm.heap.tracker());
    message.push_fmt(args)?;
    Err(SimpleException::new(ExcType::TypeError, Some(message.finish_raw()?)).into())
}

/// Crate-internal error constructors on [`ExcType`].
///
/// `ExcType` itself lives in `monty-types`; these constructors build
/// interpreter-side [`RunError`]s (which carry raw stack frames), so they
/// stay in `monty` as a `pub(crate)` extension trait with default bodies.
/// Import the trait to call them as `ExcType::type_error(...)`.
pub(crate) trait ExcTypeExt: Sized {
    /// Mutation-only descriptors report the missing protocol hook by name.
    fn attribute_error_descriptor_hook(name: &str) -> RunError {
        SimpleException::new_msg(ExcType::AttributeError, name).into()
    }

    /// CPython names the property, when available, and the actual receiver's class.
    fn attribute_error_property(name_repr: Option<&str>, owner: &str, accessor: &str) -> RunError {
        let name = name_repr.map_or_else(String::new, |name| format!(" {name}"));
        SimpleException::new_msg(
            ExcType::AttributeError,
            format!("property{name} of '{owner}' object has no {accessor}"),
        )
        .into()
    }
    /// Creates an AttributeError for when an attribute is not found (GET operation).
    ///
    /// Sets `hide_caret: true` because CPython doesn't show carets for attribute GET errors.
    #[must_use]
    fn attribute_error(type_name: impl Display, attr: &str) -> RunError {
        let exc = SimpleException::new_msg(
            ExcType::AttributeError,
            format!("'{type_name}' object has no attribute '{attr}'"),
        );
        RunError::Exc(ExceptionRaise {
            exc,
            instance: None,
            frame: None,
            snippet_frame: None,
            hide_caret: true, // CPython doesn't show carets for attribute GET errors
        })
    }

    /// Creates an AttributeError for an unknown *method*, releasing the
    /// arguments the call has already evaluated.
    ///
    /// Prefer this over [`attribute_error`](Self::attribute_error) anywhere the
    /// arguments are already owned: that one releases nothing, so calling it from
    /// a `py_call_attr` fall-through leaks a reference per call — something
    /// sandboxed code can repeat in a loop.
    #[must_use]
    fn attribute_error_method<'h>(
        type_name: impl Display,
        attr: &PyStr<'h>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunError {
        args.drop_with(vm);
        Self::attribute_error(type_name, attr.as_str(vm))
    }

    /// Creates an AttributeError for a missing attribute on a class object.
    ///
    /// Matches CPython's wording for type objects: `type object 'Foo' has no
    /// attribute 'nope'` (instances use [`Self::attribute_error`] instead).
    /// Sets `hide_caret: true` because CPython doesn't show carets for attribute GET errors.
    #[must_use]
    fn attribute_error_type(class_name: &str, attr: &str) -> RunError {
        let exc = SimpleException::new_msg(
            ExcType::AttributeError,
            format!("type object '{class_name}' has no attribute '{attr}'"),
        );
        RunError::Exc(ExceptionRaise {
            exc,
            instance: None,
            frame: None,
            snippet_frame: None,
            hide_caret: true, // CPython doesn't show carets for attribute GET errors
        })
    }

    /// Creates an AttributeError for attribute assignment on types that don't support it.
    ///
    /// Matches CPython's format for setting attributes on built-in types.
    #[must_use]
    fn attribute_error_no_setattr(type_: &str, attr_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::AttributeError,
            format!("'{type_}' object has no attribute '{attr_name}' and no __dict__ for setting new attributes"),
        )
        .into()
    }

    /// The `AttributeError` for assigning to a read-only data attribute such as `complex.real`.
    #[must_use]
    fn attribute_error_readonly() -> RunError {
        SimpleException::new_msg(ExcType::AttributeError, "readonly attribute").into()
    }

    /// Creates an AttributeError for a missing module attribute.
    ///
    /// Matches CPython's format: `AttributeError: module 'name' has no attribute 'attr'`,
    /// or `module has no attribute 'attr'` when `__name__` is not a `str`.
    /// Sets `hide_caret: true` because CPython doesn't show carets for attribute GET errors.
    #[must_use]
    fn attribute_error_module(module_name: Option<&str>, attr_name: &str) -> RunError {
        let msg = match module_name {
            Some(module_name) => format!("module '{module_name}' has no attribute '{attr_name}'"),
            None => format!("module has no attribute '{attr_name}'"),
        };
        let exc = SimpleException::new_msg(ExcType::AttributeError, msg);
        RunError::Exc(ExceptionRaise {
            exc,
            instance: None,
            frame: None,
            snippet_frame: None,
            hide_caret: true, // CPython doesn't show carets for attribute GET errors
        })
    }

    #[must_use]
    fn type_error_not_sub(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not subscriptable")).into()
    }

    /// Creates the TypeError for subscripting a type that defines no
    /// `__class_getitem__`: `type 'int' is not subscriptable`.
    #[must_use]
    fn type_error_type_not_subscriptable(type_: &str) -> RunError {
        Self::type_error(format!("type '{type_}' is not subscriptable"))
    }

    /// Creates the TypeError for subscripting a `types.GenericAlias` again
    /// (`list[int][str]`), `repr` being the alias's own.
    #[must_use]
    fn type_error_not_generic_class(repr: &str) -> RunError {
        Self::type_error(format!("{repr} is not a generic class"))
    }

    /// Creates the ValueError `dict.update()` raises for a pair of the wrong
    /// length: `dictionary update sequence element #1 has length 3; 2 is required`.
    #[must_use]
    fn value_error_update_sequence_length(index: usize, length: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::ValueError,
            format!("dictionary update sequence element #{index} has length {length}; 2 is required"),
        )
        .into()
    }

    /// Creates the TypeError for `typing.Union[()]`.
    #[must_use]
    fn union_of_no_types() -> RunError {
        Self::type_error("Cannot take a Union of no types.")
    }

    /// Creates the TypeError for `typing.Optional[a, b]`, `repr` being the
    /// tuple's.
    #[must_use]
    fn optional_requires_single_type(repr: &str) -> RunError {
        Self::type_error(format!("typing.Optional requires a single type. Got {repr}."))
    }

    /// Creates the TypeError `isinstance()` raises for a `types.GenericAlias`
    /// second argument, which CPython refuses to check against.
    #[must_use]
    fn isinstance_parameterized_generic() -> RunError {
        Self::type_error("isinstance() argument 2 cannot be a parameterized generic")
    }

    /// Creates the TypeError `issubclass()` raises for a `types.GenericAlias`
    /// second argument.
    #[must_use]
    fn issubclass_parameterized_generic() -> RunError {
        Self::type_error("issubclass() argument 2 cannot be a parameterized generic")
    }

    /// Creates the TypeError `issubclass()` raises when its first argument is not a class.
    #[must_use]
    fn issubclass_arg1_error() -> RunError {
        Self::type_error("issubclass() arg 1 must be a class")
    }

    /// Creates the TypeError `issubclass()` raises for an invalid second argument.
    #[must_use]
    fn issubclass_arg2_error() -> RunError {
        Self::type_error("issubclass() arg 2 must be a class, a tuple of classes, or a union")
    }

    /// Creates the TypeError `typing.get_type_hints()` raises for an object that
    /// is neither annotated nor callable: `5 does not have annotations`.
    fn no_annotations(obj: &Value, vm: &mut VM<'_>) -> RunError {
        match obj.py_repr(vm) {
            Ok(repr_value) => {
                defer_drop!(repr_value, vm);
                let repr = repr_value
                    .as_str(vm)
                    .map_or_else(|| format!("<{}>", obj.py_type_name(vm)), str::to_owned);
                Self::type_error(format!("{repr} does not have annotations"))
            }
            Err(err) => err,
        }
    }

    /// Creates the SyntaxError `typing.get_type_hints()` raises for a forward
    /// reference that does not compile as an expression, e.g. `' int'` or `'x = 1'`.
    fn forward_ref_not_expression(source: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::SyntaxError,
            format!("Forward reference must be an expression -- got {}", StringRepr(source)),
        )
        .into()
    }

    /// Creates the TypeError for an ordering comparison (`<`, `<=`, `>`, `>=`)
    /// between values whose types define no ordering, e.g. `1 < 'a'` or two
    /// instances of a user class without comparison dunders.
    ///
    /// Matches CPython's format:
    /// `TypeError: '{op}' not supported between instances of '{left}' and '{right}'`
    #[must_use]
    fn type_error_ordering(operator: &str, left_type: &str, right_type: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("'{operator}' not supported between instances of '{left_type}' and '{right_type}'"),
        )
        .into()
    }

    /// Creates a TypeError for awaiting a non-awaitable object.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object can't be awaited`
    #[must_use]
    fn object_not_awaitable(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object can't be awaited")).into()
    }

    /// Creates the `RuntimeError` for a zero-argument `super()` with no usable frame context.
    fn runtime_error_super(message: impl Display) -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, format!("super(): {message}")).into()
    }

    /// Creates the canonical `RuntimeError: cannot reuse already awaited coroutine`,
    /// raised on direct re-await and on cross-gather coroutine reuse.
    #[must_use]
    fn cannot_reuse_already_awaited_coroutine() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "cannot reuse already awaited coroutine").into()
    }

    /// Creates the canonical `RuntimeError: cannot reuse already awaited future`,
    /// raised when an already-consumed future or task is awaited again.
    #[must_use]
    fn cannot_reuse_already_awaited_future() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "cannot reuse already awaited future").into()
    }

    /// `RuntimeError: coroutine is being awaited already` — a second task
    /// awaiting a coroutine-like awaitable that another await is still driving.
    #[must_use]
    fn coroutine_being_awaited_already() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "coroutine is being awaited already").into()
    }

    /// `ValueError: Set of Tasks/Futures is empty.` — `asyncio.wait` given no inputs.
    #[must_use]
    fn wait_empty_input() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "Set of Tasks/Futures is empty.").into()
    }

    /// `AttributeError: '<type>' object has no attribute 'add_done_callback'` —
    /// an `asyncio.wait` input that is neither a task nor a future. CPython
    /// fails on the first callback it tries to attach.
    #[must_use]
    fn wait_input_not_future(type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::AttributeError,
            format!("'{type_name}' object has no attribute 'add_done_callback'"),
        )
        .into()
    }

    /// `ValueError: generator already executing` — a generator advanced from
    /// inside its own step, e.g. by an `os.walk` `onerror` callback.
    #[must_use]
    fn generator_already_executing() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "generator already executing").into()
    }

    /// Creates a TypeError for item assignment on types that don't support it.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object does not support item assignment`
    #[must_use]
    fn type_error_not_sub_assignment(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("'{type_}' object does not support item assignment"),
        )
        .into()
    }

    /// Creates the TypeError for `del obj[key]` on an unsupported type.
    #[must_use]
    fn type_error_not_sub_deletion(type_: &str, contracted: bool) -> RunError {
        let negative = if contracted { "doesn't" } else { "does not" };
        Self::type_error(format!("'{type_}' object {negative} support item deletion"))
    }

    /// Creates a TypeError for unhashable types when calling `hash()`.
    ///
    /// This matches Python 3.14's error message: `TypeError: unhashable type: 'list'`
    #[must_use]
    fn type_error_unhashable(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, unhashable_type_message(type_)).into()
    }

    /// Creates CPython's TypeError for a dict key that will not hash, e.g.
    /// `cannot use 'tuple' as a dict key (unhashable type: 'list')`.
    ///
    /// `reason` is the message of the hashing `TypeError`; see [`unhashable_type_message`].
    #[must_use]
    fn type_error_unhashable_dict_key(key_type: &str, reason: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("cannot use '{key_type}' as a dict key ({reason})"),
        )
        .into()
    }

    /// Creates CPython's TypeError for a set element that will not hash, e.g.
    /// `cannot use 'tuple' as a set element (unhashable type: 'list')`.
    ///
    /// `reason` is the message of the hashing `TypeError`; see [`unhashable_type_message`].
    #[must_use]
    fn type_error_unhashable_set_element(element_type: &str, reason: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("cannot use '{element_type}' as a set element ({reason})"),
        )
        .into()
    }

    /// Creates a KeyError for a missing dict key.
    ///
    /// For string keys, uses the raw string value without extra quoting.
    /// If the key's string conversion fails (e.g. huge LongInt exceeding
    /// `INT_MAX_STR_DIGITS`), falls back to the type name so that a
    /// `KeyError` is always raised rather than a spurious `ValueError`.
    /// An uncatchable error (a resource limit hit inside a user `__str__`) is
    /// returned as is, so it cannot become a catchable `KeyError`.
    fn key_error(key: &Value, vm: &mut VM<'_>) -> RunError {
        match key.py_str(vm) {
            Ok(key_value) => {
                // `key_value` is a heap `str` `Value`; extract its text and drop it.
                defer_drop!(key_value, vm);
                let key_str = if let Some(s) = key_value.as_str(vm) {
                    s.to_owned()
                } else {
                    format!("<{}>", key.py_type_name(vm))
                };
                SimpleException::new_msg(ExcType::KeyError, key_str).into()
            }
            Err(err @ RunError::UncatchableExc(_)) => err,
            Err(_) => SimpleException::new_msg(ExcType::KeyError, format!("<{}>", key.py_type_name(vm))).into(),
            // drop-lint: ignore drop exception_private::RunError -- TODO: triage RunError discard
        }
    }

    /// Creates a KeyError for popping from an empty set.
    ///
    /// Matches CPython's error format: `KeyError: 'pop from an empty set'`
    #[must_use]
    fn key_error_pop_empty_set() -> RunError {
        SimpleException::new_msg(ExcType::KeyError, "pop from an empty set").into()
    }

    /// Creates a TypeError for when a function receives the wrong number of arguments.
    ///
    /// Matches CPython's error format exactly:
    /// - For 1 expected arg: `{name}() takes exactly one argument ({actual} given)`
    /// - For N expected args: `{name} expected {expected} arguments, got {actual}`
    ///
    /// # Arguments
    /// * `name` - The function name (e.g., "len" for builtins, "list.append" for methods)
    /// * `expected` - Number of expected arguments
    /// * `actual` - Number of arguments actually provided
    #[must_use]
    fn type_error_arg_count(name: &str, expected: usize, actual: usize) -> RunError {
        if expected == 1 {
            // CPython: "len() takes exactly one argument (2 given)"
            SimpleException::new_msg(
                ExcType::TypeError,
                format!("{name}() takes exactly one argument ({actual} given)"),
            )
            .into()
        } else {
            // CPython: "insert expected 2 arguments, got 1"
            SimpleException::new_msg(
                ExcType::TypeError,
                format!("{name} expected {expected} arguments, got {actual}"),
            )
            .into()
        }
    }

    /// Creates a TypeError for when a method that takes no arguments receives some.
    ///
    /// Matches CPython's format: `{name}() takes no arguments ({actual} given)`
    ///
    /// # Arguments
    /// * `name` - The method name (e.g., "dict.keys")
    /// * `actual` - Number of arguments actually provided
    #[must_use]
    fn type_error_no_args(name: &str, actual: usize) -> RunError {
        // CPython: "dict.keys() takes no arguments (1 given)"
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() takes no arguments ({actual} given)"),
        )
        .into()
    }

    /// Creates a TypeError for when a function receives fewer arguments than required.
    ///
    /// Matches CPython's format: `{name} expected at least {min} argument, got {actual}`
    ///
    /// # Arguments
    /// * `name` - The function name (e.g., "get", "pop")
    /// * `min` - Minimum number of required arguments
    /// * `actual` - Number of arguments actually provided
    #[must_use]
    fn type_error_at_least(name: &str, min: usize, actual: usize) -> RunError {
        // CPython: "get expected at least 1 argument, got 0"
        let plural = if min == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name} expected at least {min} argument{plural}, got {actual}"),
        )
        .into()
    }

    /// Creates a TypeError for when a function receives more arguments than allowed.
    ///
    /// Matches CPython's `PyArg_UnpackTuple` format:
    /// - `{name} expected at most {max} argument, got {actual}` (singular when max=1)
    /// - `{name} expected at most {max} arguments, got {actual}` (plural otherwise)
    ///
    /// # Arguments
    /// * `name` - The function name (e.g., "get", "pop")
    /// * `max` - Maximum number of allowed arguments
    /// * `actual` - Number of arguments actually provided
    #[must_use]
    fn type_error_at_most(name: &str, max: usize, actual: usize) -> RunError {
        let plural = if max == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name} expected at most {max} argument{plural}, got {actual}"),
        )
        .into()
    }

    /// Creates a TypeError for a `startswith`/`endswith` affix argument that is
    /// neither the expected string type nor a tuple.
    ///
    /// Matches CPython: `{method} first arg must be {expected} or a tuple of {expected}, not {type}`
    /// (`expected` is `str` for `str` methods, `bytes` for `bytes` methods).
    #[must_use]
    fn type_error_affix_arg(method: &str, expected: &str, type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{method} first arg must be {expected} or a tuple of {expected}, not {type_name}"),
        )
        .into()
    }

    /// Creates a TypeError for a non-string element in a `startswith`/`endswith`
    /// affix tuple.
    ///
    /// Matches CPython: `tuple for {method} must only contain {expected}, not {type}`.
    /// Raised lazily while matching — elements after a successful match are never checked.
    #[must_use]
    fn type_error_affix_tuple_item(method: &str, expected: &str, type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("tuple for {method} must only contain {expected}, not {type_name}"),
        )
        .into()
    }

    /// Creates a TypeError for too many arguments to a method or named function.
    ///
    /// Matches CPython's format for method-style calls:
    /// `{name}() takes at most {max} argument ({actual} given)` (singular when max=1)
    /// `{name}() takes at most {max} arguments ({actual} given)` (plural otherwise)
    ///
    /// Both C parsers insert `keyword ` before `argument` when the call passed
    /// no positionals at all (`nargs == 0` in `vgetargskeywords` /
    /// `vgetargskeywordsfast_impl`), so pass `all_keyword` accordingly:
    /// `fspath() takes at most 1 keyword argument (2 given)`.
    ///
    /// Use this instead of `type_error_at_most` for methods and type constructors that
    /// CPython formats with parentheses, e.g. `now()`, `timezone()`, `expandtabs()`.
    #[must_use]
    fn type_error_method_at_most(name: &str, max: usize, actual: usize, all_keyword: bool) -> RunError {
        let kind = if all_keyword { "keyword " } else { "" };
        let plural = if max == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() takes at most {max} {kind}argument{plural} ({actual} given)"),
        )
        .into()
    }

    /// `PyArg_ParseTuple`'s wording for a fixed arity, which it uses whenever
    /// min == max: `{name}() takes exactly {n} argument ({actual} given)`
    /// (plural for `n != 1`; the digit, unlike `METH_O`'s `exactly one`).
    #[must_use]
    fn type_error_method_exact(name: &str, n: usize, actual: usize) -> RunError {
        let plural = if n == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() takes exactly {n} argument{plural} ({actual} given)"),
        )
        .into()
    }

    /// Creates a TypeError for too few arguments to a `PyArg_ParseTuple` call:
    /// `{name}() takes at least {min} argument(s) ({actual} given)`. Unlike
    /// [`type_error_at_least_positional`] there is no `positional` qualifier —
    /// these functions accept no keywords, so CPython never distinguishes.
    #[must_use]
    fn type_error_method_at_least(name: &str, min: usize, actual: usize) -> RunError {
        let plural = if min == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() takes at least {min} argument{plural} ({actual} given)"),
        )
        .into()
    }

    /// Creates a TypeError for too few positional arguments to a method-style call.
    ///
    /// Matches CPython's format used by methods like `str.replace`:
    /// `{name}() takes at least {min} positional argument ({actual} given)` (singular when min=1)
    /// `{name}() takes at least {min} positional arguments ({actual} given)` (plural otherwise)
    ///
    /// Distinct from [`type_error_at_least`] which uses CPython's
    /// `PyArg_UnpackTuple` wording (no parens, no "positional"). Emitted by
    /// `FromArgs` for any struct with required positional-only fields,
    /// matching CPython's C-method `_PyArg_UnpackKeywords` dispatch.
    #[must_use]
    fn type_error_at_least_positional(name: &str, min: usize, actual: usize) -> RunError {
        let plural = if min == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() takes at least {min} positional argument{plural} ({actual} given)"),
        )
        .into()
    }

    /// Creates the bespoke `map()` arity error that CPython hard-codes.
    ///
    /// CPython's `map()` uses a single fixed message regardless of whether
    /// 0 or 1 args were given: `map() must have at least two arguments.`
    /// (note the trailing period). We mirror it here so `map()` / `map(f)`
    /// match byte-for-byte rather than falling through to the generic
    /// "missing N required positional arguments" wording the macro would
    /// otherwise emit.
    #[must_use]
    fn type_error_map_arity() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "map() must have at least two arguments.".to_owned()).into()
    }

    /// Creates a TypeError for exact-arity functions reporting too many *or* too few.
    ///
    /// Matches CPython's `PyArg_UnpackTuple` wording for fixed-arity callables
    /// (e.g. `sorted`):
    /// `{name} expected {exact} argument, got {actual}` (singular when exact=1)
    /// `{name} expected {exact} arguments, got {actual}` (plural otherwise)
    ///
    /// Use this for the macro's `expected_exact` attribute.
    #[must_use]
    fn type_error_expected_exact(name: &str, exact: usize, actual: usize) -> RunError {
        let plural = if exact == 1 { "" } else { "s" };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name} expected {exact} argument{plural}, got {actual}"),
        )
        .into()
    }

    /// Creates a TypeError for missing positional arguments.
    ///
    /// Matches CPython's format: `{name}() missing {count} required positional argument(s): 'a' and 'b'`
    #[must_use]
    fn type_error_missing_positional_with_names(name: &str, missing_names: &[&str]) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, Self::missing_positional_msg(name, missing_names)).into()
    }

    /// Message body for [`type_error_missing_positional_with_names`], exposed
    /// separately so `args/bind_python.rs` can attach a call position to the same
    /// CPython-exact wording.
    #[must_use]
    fn missing_positional_msg(name: &str, missing_names: &[&str]) -> String {
        let count = missing_names.len();
        let names_str = format_param_names(missing_names);
        if count == 1 {
            format!("{name}() missing 1 required positional argument: {names_str}")
        } else {
            format!("{name}() missing {count} required positional arguments: {names_str}")
        }
    }

    /// Creates a TypeError for missing keyword-only arguments.
    ///
    /// Matches CPython's format: `{name}() missing {count} required keyword-only argument(s): 'a' and 'b'`
    #[must_use]
    fn type_error_missing_kwonly_with_names(name: &str, missing_names: &[&str]) -> RunError {
        let count = missing_names.len();
        let names_str = format_param_names(missing_names);
        if count == 1 {
            SimpleException::new_msg(
                ExcType::TypeError,
                format!("{name}() missing 1 required keyword-only argument: {names_str}"),
            )
            .into()
        } else {
            SimpleException::new_msg(
                ExcType::TypeError,
                format!("{name}() missing {count} required keyword-only arguments: {names_str}"),
            )
            .into()
        }
    }

    /// Creates a TypeError for too many positional arguments to a callable whose
    /// positional count is a range (some positional parameters have defaults).
    ///
    /// Matches CPython's pure-Python `def` wording: when `min == max` it emits
    /// `{name}() takes {max} positional argument(s) but {actual} was/were given`;
    /// otherwise `{name}() takes from {min} to {max} positional arguments but
    /// {actual} were given` (always-plural "arguments" in the range form). Both
    /// get the `(and N keyword-only argument(s))` suffix when `kwonly_given > 0`.
    /// Used by `FromArgs` structs marked `py_def` and by user `def` bindings.
    #[must_use]
    fn type_error_too_many_positional_range(
        name: &str,
        min: usize,
        max: usize,
        actual: usize,
        kwonly_given: usize,
    ) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            Self::too_many_positional_range_msg(name, min, max, actual, kwonly_given),
        )
        .into()
    }

    /// Message body for [`type_error_too_many_positional_range`], exposed
    /// separately so `args/bind_python.rs` can attach a call position to the same
    /// CPython-exact wording.
    #[must_use]
    fn too_many_positional_range_msg(name: &str, min: usize, max: usize, actual: usize, kwonly_given: usize) -> String {
        let takes = if min == max {
            // `max == 0` still reads "0 positional arguments" (plural) in CPython.
            let takes_word = if max == 1 { "argument" } else { "arguments" };
            format!("{max} positional {takes_word}")
        } else {
            format!("from {min} to {max} positional arguments")
        };
        if kwonly_given > 0 {
            // CPython includes keyword-only args in the "given" part when present
            let given_word = if actual == 1 { "argument" } else { "arguments" };
            let kwonly_word = if kwonly_given == 1 { "argument" } else { "arguments" };
            format!(
                "{name}() takes {takes} but {actual} positional {given_word} (and {kwonly_given} keyword-only {kwonly_word}) were given"
            )
        } else {
            let was_were = if actual == 1 { "was" } else { "were" };
            format!("{name}() takes {takes} but {actual} {was_were} given")
        }
    }

    /// Reports positional-only parameters passed by keyword, with `params` comma-separated in declaration order.
    #[must_use]
    fn type_error_positional_only(name: &str, params: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() got some positional-only arguments passed as keyword arguments: '{params}'"),
        )
        .into()
    }

    /// Creates a TypeError for duplicate argument.
    ///
    /// Matches CPython's format: `{name}() got multiple values for argument '{param}'`
    #[must_use]
    fn type_error_duplicate_arg(name: &str, param: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() got multiple values for argument '{param}'"),
        )
        .into()
    }

    /// Creates a TypeError for duplicate keyword argument.
    ///
    /// Matches CPython's format: `{name}() got multiple values for keyword argument '{key}'`
    #[must_use]
    fn type_error_multiple_values(name: &str, key: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() got multiple values for keyword argument '{key}'"),
        )
        .into()
    }

    /// Creates a TypeError for when a positional argument conflicts with a keyword argument
    /// of the same name in a C-implemented type constructor.
    ///
    /// Matches CPython's `PyArg_ParseTupleAndKeywords` format:
    /// `argument for function given by name ('{key}') and position ({pos})`
    ///
    /// The position is 1-indexed, matching CPython's convention. The `func_descriptor` is
    /// typically `"function"` for most C types (like `datetime`), matching CPython's generic
    /// wording for `PyArg_ParseTupleAndKeywords`.
    #[must_use]
    fn type_error_positional_keyword_conflict(func_descriptor: &str, key: &str, pos: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("argument for {func_descriptor} given by name ('{key}') and position ({pos})"),
        )
        .into()
    }

    /// Creates a TypeError for unexpected keyword argument.
    ///
    /// Matches CPython's format: `{name}() got an unexpected keyword argument '{key}'`
    #[must_use]
    fn type_error_unexpected_keyword(name: &str, key: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() got an unexpected keyword argument '{key}'"),
        )
        .into()
    }

    /// Creates a TypeError for unexpected keyword argument in C-implemented types.
    ///
    /// Matches CPython's `PyArg_ParseTupleAndKeywords` format:
    /// `this function got an unexpected keyword argument '{key}'`
    #[must_use]
    fn type_error_c_unexpected_keyword(key: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("this function got an unexpected keyword argument '{key}'"),
        )
        .into()
    }

    /// Creates a TypeError for too many arguments to a C-implemented type.
    ///
    /// Matches CPython's `PyArg_ParseTupleAndKeywords` format:
    /// `function takes at most {max} arguments ({actual} given)`
    #[must_use]
    fn type_error_c_at_most(max: usize, actual: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("function takes at most {max} arguments ({actual} given)"),
        )
        .into()
    }

    /// Variant of [`type_error_c_at_most`] used by C constructors that explicitly
    /// say "positional arguments" (e.g. `datetime`):
    /// `function takes at most {max} positional arguments ({actual} given)`
    #[must_use]
    fn type_error_c_at_most_positional(max: usize, actual: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("function takes at most {max} positional arguments ({actual} given)"),
        )
        .into()
    }

    /// Hybrid wording used by C constructors that mix positional-or-keyword
    /// slots with keyword-only slots (e.g. `datetime`, where `fold` is
    /// keyword-only). CPython's `PyArg_ParseTupleAndKeywords` emits two
    /// distinct messages depending on whether the caller could conceivably
    /// have meant the overflow args to fill the keyword-only tail:
    ///
    /// - `actual <= max_total`: the extra positionals *could* have filled the
    ///   trailing keyword-only slots, so the error pins blame on positional
    ///   overflow specifically — `function takes at most {max_pos} positional
    ///   arguments ({actual} given)`.
    /// - `actual > max_total`: there is no slot of any kind for the extras,
    ///   so the error reports the total slot count without the "positional"
    ///   qualifier — `function takes at most {max_total} arguments ({actual}
    ///   given)`.
    ///
    /// `max_pos` is the number of positional-or-keyword slots; `max_total`
    /// adds the trailing keyword-only slot count. When `max_total == max_pos`
    /// (no kw-only fields) this collapses to [`type_error_c_at_most_positional`].
    #[must_use]
    fn type_error_c_at_most_positional_or_total(max_pos: usize, max_total: usize, actual: usize) -> RunError {
        if actual > max_total && max_total > max_pos {
            Self::type_error_c_at_most(max_total, actual)
        } else {
            Self::type_error_c_at_most_positional(max_pos, actual)
        }
    }

    /// Creates a TypeError for a missing required argument in a C-implemented type.
    ///
    /// Matches CPython's `PyArg_ParseTupleAndKeywords` format:
    /// `function missing required argument '{arg_name}' (pos {pos})`
    #[must_use]
    fn type_error_c_missing_required(arg_name: &str, pos: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("function missing required argument '{arg_name}' (pos {pos})"),
        )
        .into()
    }

    /// Creates a TypeError for a missing required argument in a C-implemented type,
    /// with a function name prefix.
    ///
    /// Matches CPython's format for types like `timezone`:
    /// `{name}() missing required argument '{arg_name}' (pos {pos})`
    #[must_use]
    fn type_error_c_missing_required_named(name: &str, arg_name: &str, pos: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() missing required argument '{arg_name}' (pos {pos})"),
        )
        .into()
    }

    /// Named positional-overflow wording used by clinic functions with
    /// keyword-only slots (e.g. `os.stat`/`os.mkdir`): `{name}() takes
    /// {exactly|at most} {max} positional argument{s} ({actual} given)` —
    /// "exactly" when every positional param is required, and `takes no
    /// positional arguments` when there are none (`DirEntry.is_dir`).
    #[must_use]
    fn type_error_named_positional(name: &str, max: usize, actual: usize, exact: bool) -> RunError {
        let message = if max == 0 {
            // `_PyArg_UnpackKeywords` drops the count for keyword-only signatures.
            format!("{name}() takes no positional arguments")
        } else {
            let qualifier = if exact { "exactly" } else { "at most" };
            let plural = if max == 1 { "" } else { "s" };
            format!("{name}() takes {qualifier} {max} positional argument{plural} ({actual} given)")
        };
        SimpleException::new_msg(ExcType::TypeError, message).into()
    }

    /// Creates a TypeError matching the `os` module's `path_t` converter:
    /// `{func}: {arg} should be {accepted}, not {type}` — `accepted` is the
    /// per-function accepted-types phrase (e.g. `string, bytes or os.PathLike`).
    #[must_use]
    fn type_error_os_path(func: &str, arg: &str, accepted: &str, type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{func}: {arg} should be {accepted}, not {type_name}"),
        )
        .into()
    }

    /// Creates `FileNotFoundError: [Errno 2] No such file or directory: '{path}'`,
    /// as raised for an empty path without consulting the host.
    #[must_use]
    fn file_not_found_error(path: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::FileNotFoundError,
            format!("[Errno 2] No such file or directory: {}", StringRepr(path)),
        )
        .into()
    }

    /// Creates `FileNotFoundError: [Errno 2] No such file or directory: '{src}' -> '{dst}'`,
    /// CPython's two-path form for `os.rename` / `os.replace` with an empty path.
    #[must_use]
    fn file_not_found_error_pair(src: &str, dst: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::FileNotFoundError,
            format!(
                "[Errno 2] No such file or directory: {} -> {}",
                StringRepr(src),
                StringRepr(dst)
            ),
        )
        .into()
    }

    /// Creates `NotADirectoryError: [Errno 20] Not a directory: '{path}'`, as
    /// raised by `os.chdir` when the host's stat result is not a directory.
    #[must_use]
    fn not_a_directory_error(path: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::NotADirectoryError,
            format!("[Errno 20] Not a directory: {}", StringRepr(path)),
        )
        .into()
    }

    /// Creates `genericpath._check_arg_types`'s TypeError for an `os.path`
    /// argument that is neither `str` nor `bytes`:
    /// `{func}() argument must be str, bytes, or os.PathLike object, not '{type}'`
    #[must_use]
    fn type_error_path_argument(func: &str, type_name: &str) -> RunError {
        Self::type_error(format!(
            "{func}() argument must be str, bytes, or os.PathLike object, not '{type_name}'"
        ))
    }

    /// Creates `genericpath._check_arg_types`'s TypeError for `os.path`
    /// arguments mixing `str` and `bytes`:
    /// `Can't mix strings and bytes in path components`
    #[must_use]
    fn type_error_mixed_path_components() -> RunError {
        Self::type_error("Can't mix strings and bytes in path components")
    }

    /// `object of type '{type}' has no len()`
    #[must_use]
    fn type_error_no_len(type_name: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("object of type '{type_name}' has no len()")).into()
    }

    /// Creates the `os.fspath` TypeError, also raised by pure-Python `os`
    /// functions that call `fspath` internally (e.g. `os.makedirs`):
    /// `expected str, bytes or os.PathLike object, not {type}`.
    ///
    /// `bytes`, which CPython accepts and Monty refuses, gets the phrase
    /// narrowed to what Monty takes, as the `os` path converter does.
    #[must_use]
    fn type_error_fspath(type_name: &str) -> RunError {
        let accepted = if type_name == "bytes" {
            "str or os.PathLike"
        } else {
            "str, bytes or os.PathLike"
        };
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("expected {accepted} object, not {type_name}"),
        )
        .into()
    }

    /// Creates CPython's `PurePath` segment TypeError:
    /// `argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{type}'`.
    #[must_use]
    fn type_error_pathlike_str(type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!(
                "argument should be a str or an os.PathLike object where __fspath__ returns a str, not '{type_name}'"
            ),
        )
        .into()
    }

    /// Creates the `dir_fd` converter TypeError:
    /// `argument should be integer or None, not {type}`
    #[must_use]
    fn type_error_dir_fd(type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("argument should be integer or None, not {type_name}"),
        )
        .into()
    }

    /// Creates the fd converter's OverflowError for fds above C `int` range:
    /// `fd is greater than maximum` (CPython's `_fd_converter`).
    #[must_use]
    fn overflow_fd_maximum() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "fd is greater than maximum").into()
    }

    /// Creates the fd converter's OverflowError for fds below C `int` range:
    /// `fd is less than minimum` (CPython's `_fd_converter`).
    #[must_use]
    fn overflow_fd_minimum() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "fd is less than minimum").into()
    }

    /// Creates `OSError: [Errno 9] Bad file descriptor`, naming the fd when
    /// the call does (`os.stat(fd)` does, `os.listdir(fd)` does not). Every
    /// fd is closed in the sandbox, so this is what an int path fails with.
    #[must_use]
    fn bad_file_descriptor(fd: Option<&str>) -> RunError {
        let msg = match fd {
            Some(fd) => format!("[Errno 9] Bad file descriptor: {fd}"),
            None => "[Errno 9] Bad file descriptor".to_owned(),
        };
        SimpleException::new_msg(ExcType::OSError, msg).into()
    }

    /// Creates the NotImplementedError CPython raises when an `os` argument is
    /// unsupported on the platform (`argument_unavailable_error`):
    /// `{func}: {arg} unavailable on this platform`, or just
    /// `{arg} unavailable on this platform` when `func` is `None`.
    /// Monty raises it for `dir_fd`/`follow_symlinks`, which it never supports.
    #[must_use]
    fn not_implemented_os_arg(func: Option<&str>, arg: &str) -> RunError {
        let msg = match func {
            Some(func) => format!("{func}: {arg} unavailable on this platform"),
            None => format!("{arg} unavailable on this platform"),
        };
        Self::not_implemented(msg).into()
    }

    /// Creates a TypeError for a missing required argument without a position,
    /// as raised by hand-written vectorcall fast paths like `enumerate`:
    /// `{name}() missing required argument '{arg_name}'`
    #[must_use]
    fn type_error_missing_required_no_pos(name: &str, arg_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() missing required argument '{arg_name}'"),
        )
        .into()
    }

    /// Creates a TypeError for a keyword rejected by a hand-written vectorcall
    /// fast path (CPython's `enumerate` wording, distinct from the parser
    /// families' "unexpected keyword argument"):
    /// `'{key}' is an invalid keyword argument for {name}()`
    #[must_use]
    fn type_error_invalid_keyword_argument(name: &str, key: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("'{key}' is an invalid keyword argument for {name}()"),
        )
        .into()
    }

    /// Creates a TypeError matching CPython's `_PyArg_BadArgument`
    /// positional-style wording: `{name}() argument {pos} must be
    /// {expected}, not {got}`.
    ///
    /// Used by the `#[derive(FromArgs)]` macro when the struct opts into
    /// `bad_arg` errors — emitted in place of the inner [`FromValue`]
    /// failure so the caller sees the same wording as CPython's C-implemented
    /// functions (e.g. `strftime() argument 1 must be str, not None`).
    ///
    /// The `got` type label should come from `Type::cpython_arg_name` so
    /// that `NoneType` becomes `"None"` to match CPython's special case.
    ///
    /// [`FromValue`]: crate::args::FromValue
    #[must_use]
    fn type_error_bad_arg_pos(name: &str, pos: usize, expected: &str, got: impl fmt::Display) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() argument {pos} must be {expected}, not {got}"),
        )
        .into()
    }

    /// Creates a TypeError matching CPython's `_PyArg_BadArgument`
    /// named-style wording: `{name}() argument '{arg_name}' must be
    /// {expected}, not {got}`.
    ///
    /// CPython uses this form for C-implemented functions that register
    /// their arguments by name (`open`, `str.encode`, `bytes.decode`, …).
    /// Sibling to [`type_error_bad_arg_pos`]; pick the variant matching the
    /// CPython output for the function being modelled.
    #[must_use]
    fn type_error_bad_arg_named(name: &str, arg_name: &str, expected: &str, got: impl fmt::Display) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("{name}() argument '{arg_name}' must be {expected}, not {got}"),
        )
        .into()
    }

    /// Creates a TypeError for **kwargs argument that is not a mapping.
    ///
    #[must_use]
    fn type_error_kwargs_not_mapping(type_name: &str) -> RunError {
        Self::type_error(format!("Value after ** must be a mapping, not {type_name}"))
    }

    /// Creates a TypeError for `{**x}` dict-literal unpacking where `x` is not a mapping.
    ///
    /// Matches CPython's format: `'{type_name}' object is not a mapping`
    ///
    /// Unlike [`Self::type_error_kwargs_not_mapping`], this is for literals rather than calls.
    #[must_use]
    fn type_error_not_mapping(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not a mapping")).into()
    }

    /// Creates a TypeError for **kwargs with non-string keys.
    ///
    /// Matches CPython exactly: `keywords must be strings`, unqualified — the
    /// call machinery raises before the callee is entered, so no name is shown.
    #[must_use]
    fn type_error_kwargs_nonstring_key() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "keywords must be strings").into()
    }

    /// Creates a TypeError for an invalid `tzinfo` argument.
    ///
    /// Matches CPython: `tzinfo argument must be None or of a tzinfo subclass, not type 'int'`
    #[must_use]
    fn type_error_tzinfo(ty: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("tzinfo argument must be None or of a tzinfo subclass, not type '{ty}'"),
        )
        .into()
    }

    /// Creates a simple TypeError with a custom message.
    #[must_use]
    fn type_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, msg).into()
    }

    /// The buffer protocol's type error for an unsupported argument.
    #[must_use]
    fn type_error_bytes_like(type_name: impl fmt::Display) -> RunError {
        Self::type_error(format_args!("a bytes-like object is required, not '{type_name}'"))
    }

    /// Creates the TypeError raised when a `with` statement's context expression
    /// does not implement the context-manager protocol.
    ///
    /// Matches CPython 3.14's wording, which names the specific missing dunder:
    /// `__exit__` when the protocol check fails outright (`BeforeWith`'s
    /// [`py_is_context_manager`](crate::types::PyTrait::py_is_context_manager)
    /// gate), `__enter__` when a user class defines `__exit__` but not
    /// `__enter__`.
    #[must_use]
    fn type_error_not_context_manager(type_name: impl Display, missing_dunder: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!(
                "'{type_name}' object does not support the context manager protocol (missed {missing_dunder} method)"
            ),
        )
        .into()
    }

    /// Reports which constructor to use when `object.__new__` rejects a type.
    #[must_use]
    fn type_error_unsafe_object_new(name: &str, base: &str) -> RunError {
        Self::type_error(format_args!("object.__new__({name}) is not safe, use {base}.__new__()"))
    }

    /// Creates a TypeError for `__init__` returning a value other than `None`.
    ///
    /// Matches CPython's format: `TypeError: __init__() should return None, not '{type}'`
    #[must_use]
    fn type_error_init_return(type_name: impl Display) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("__init__() should return None, not '{type_name}'"),
        )
        .into()
    }

    /// `ValueError: mapping pattern checks duplicate key (<repr>)`: two keys of
    /// one mapping pattern compared equal at run time (`case {A: x, B: y}` with
    /// `A == B`), as CPython's `MATCH_KEYS` reports it.
    fn value_error_duplicate_mapping_key(key: &Value, vm: &mut VM<'_>) -> RunError {
        let repr = match key.py_repr(vm) {
            Ok(repr_value) => {
                defer_drop!(repr_value, vm);
                // drop-lint: ignore call std::result::Result<&str, exception_private::RunError> -- TODO: triage
                repr_value
                    .try_as_str(vm)
                    // drop-lint: ignore drop RunError -- TODO: triage
                    .map_or_else(|_| format!("<{}>", key.py_type_name(vm)), str::to_owned)
            }
            Err(err) => return err,
        };
        SimpleException::new_msg(
            ExcType::ValueError,
            format!("mapping pattern checks duplicate key ({repr})"),
        )
        .into()
    }

    /// Creates a generic `ValueError` with a custom message.
    fn value_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::ValueError, msg).into()
    }

    /// A datetime or time component outside Python's non-leap-second range.
    fn second_out_of_range(second: impl fmt::Display) -> RunError {
        Self::value_error(format_args!("second must be in 0..59, not {second}"))
    }

    /// A bytearray cannot change size while a caller holds its buffer.
    fn buffer_error_resize() -> RunError {
        SimpleException::new_msg(
            ExcType::BufferError,
            "Existing exports of data: object cannot be re-sized",
        )
        .into()
    }

    /// Reading or assigning a byte outside the buffer.
    fn index_error_bytearray_out_of_range() -> RunError {
        Self::index_error("bytearray index out of range")
    }

    /// Creates a generic `IndexError` with a custom message.
    fn index_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::IndexError, msg).into()
    }

    /// `random.seed()` / `random.Random()` given something other than
    /// `None`, an int, a float, a `str` or `bytes`.
    fn random_seed_type() -> RunError {
        Self::type_error("The only supported seed types are:\nNone, int, float, str, bytes, and bytearray.")
    }

    /// The `OverflowError` `time.sleep()` raises for a length past the roughly
    /// 292 years `PyTime_t` can represent: `timestamp out of range for C PyTime_t`.
    #[must_use]
    fn sleep_too_long() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "timestamp out of range for C PyTime_t").into()
    }

    /// The `OverflowError` the `time` conversion functions and `fromtimestamp()`
    /// raise for epoch seconds outside the range a broken-down time can hold:
    /// `timestamp out of range for platform time_t`.
    #[must_use]
    fn timestamp_out_of_range() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "timestamp out of range for platform time_t").into()
    }

    /// The `ValueError` CPython's time conversions raise for a NaN length or
    /// timestamp: `Invalid value NaN (not a number)`.
    #[must_use]
    fn invalid_nan() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "Invalid value NaN (not a number)").into()
    }

    /// `time.mktime()`'s `OverflowError` for a wall clock it cannot place on
    /// the epoch: `mktime argument out of range`.
    #[must_use]
    fn mktime_out_of_range() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "mktime argument out of range").into()
    }

    /// `strptime()`'s `ValueError` for a directive missing from its table, quoted
    /// with bare `'` as CPython does: `'{directive}' is a bad directive in format '{format}'`.
    #[must_use]
    fn strptime_bad_directive(directive: &str, format: &str) -> RunError {
        Self::value_error(format_args!("'{directive}' is a bad directive in format '{format}'"))
    }

    /// `strptime()`'s `ValueError` for a `%` with nothing, or only whitespace,
    /// after it: `stray % in format '{format}'`.
    #[must_use]
    fn strptime_stray_percent(format: &str) -> RunError {
        Self::value_error(format_args!("stray % in format '{format}'"))
    }

    /// The `ValueError` the `time` conversion functions raise for a time tuple
    /// field outside its range: `{field} out of range`.
    #[must_use]
    fn time_field_out_of_range(field: &str) -> RunError {
        Self::value_error(format_args!("{field} out of range"))
    }

    /// The `TypeError` the `time` conversion functions raise for a time tuple of
    /// the wrong length: `{name}(): illegal time tuple argument`.
    #[must_use]
    fn illegal_time_tuple(name: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("{name}(): illegal time tuple argument")).into()
    }

    /// Creates a TypeError for bytes() constructor with invalid type.
    ///
    /// Matches CPython's format: `TypeError: cannot convert '{type}' object to bytes`
    #[must_use]
    fn type_error_bytes_init(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("cannot convert '{type_}' object to bytes")).into()
    }

    /// Creates a TypeError for calling a non-callable type.
    ///
    /// Matches CPython's format: `TypeError: cannot create '{type}' instances`
    #[must_use]
    fn type_error_not_callable(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("cannot create '{type_}' instances")).into()
    }

    /// Creates a TypeError for calling a non-callable object.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object is not callable`
    #[must_use]
    fn type_error_not_callable_object(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not callable")).into()
    }

    /// Creates a TypeError for non-iterable type in list/tuple/etc constructors.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object is not iterable`
    #[must_use]
    fn type_error_not_iterable(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not iterable")).into()
    }

    /// Creates the ValueError `itertools.islice(it, stop)` raises for a `stop`
    /// that is neither `None` nor an index — the two-argument wording, which
    /// names the stop argument specifically.
    #[must_use]
    fn islice_bad_stop() -> RunError {
        Self::value_error("Stop argument for islice() must be None or an integer: 0 <= x <= sys.maxsize.")
    }

    /// Creates the ValueError `itertools.islice` raises for a bad `start` or
    /// `stop` in the three-or-more argument form, where CPython stops naming
    /// which of them was at fault.
    #[must_use]
    fn islice_bad_indices() -> RunError {
        Self::value_error("Indices for islice() must be None or an integer: 0 <= x <= sys.maxsize.")
    }

    /// Creates the ValueError `itertools.batched` raises when `n` is below one.
    #[must_use]
    fn batched_bad_n() -> RunError {
        Self::value_error("n must be at least one")
    }

    /// Creates the ValueError `itertools.batched(..., strict=True)` raises when
    /// the source runs out part-way through a batch.
    #[must_use]
    fn batched_incomplete() -> RunError {
        Self::value_error("batched(): incomplete batch")
    }

    /// Creates the ValueError the combinatoric `itertools` constructors raise
    /// for a negative `r`.
    #[must_use]
    fn combinatoric_negative_r() -> RunError {
        Self::value_error("r must be non-negative")
    }

    /// Creates the TypeError `itertools.permutations` raises for an `r` that is
    /// neither `None` nor an `int` — it checks the type rather than `__index__`.
    #[must_use]
    fn permutations_bad_r() -> RunError {
        Self::type_error("Expected int as r")
    }

    /// Creates the RuntimeError a `tee` raises when one of its iterators is
    /// stepped from inside the source read of another.
    #[must_use]
    fn tee_reentered() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "cannot re-enter the tee iterator").into()
    }

    /// Creates the ValueError `itertools.tee` raises for a negative `n`.
    #[must_use]
    fn tee_negative_n() -> RunError {
        Self::value_error("n cannot be negative")
    }

    /// Creates the ValueError `itertools.product` raises for a negative `repeat`.
    #[must_use]
    fn product_negative_repeat() -> RunError {
        Self::value_error("repeat argument cannot be negative")
    }

    /// Creates the OverflowError `itertools.product` raises when `repeat` puts
    /// its index array beyond what a `Py_ssize_t` can address.
    #[must_use]
    fn product_repeat_too_large() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "repeat argument too large").into()
    }

    /// Creates the message-less `MemoryError` CPython raises when an allocation
    /// is too large to attempt at all, rather than merely too large to fit the
    /// sandbox's budget — `combinations_with_replacement('a', 2**62)`.
    #[must_use]
    fn allocation_too_large() -> RunError {
        SimpleException::new(ExcType::MemoryError, None).into()
    }

    /// Creates the OverflowError CPython raises when `str * n` would exceed
    /// `Py_ssize_t` bytes (`'ab' * 2**62`).
    #[must_use]
    fn repeated_string_too_long() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "repeated string is too long").into()
    }

    /// Creates the OverflowError CPython raises when `bytes * n` would exceed
    /// `Py_ssize_t` bytes (`b'ab' * 2**62`).
    #[must_use]
    fn repeated_bytes_too_long() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "repeated bytes are too long").into()
    }

    /// Creates the ValueError `itertools.islice` raises for a non-positive or
    /// non-integer `step`.
    #[must_use]
    fn islice_bad_step() -> RunError {
        Self::value_error("Step for islice() must be a positive integer or None.")
    }

    /// Creates the TypeError `functools.partial()` raises when called with no
    /// positional argument, so there is no callable to wrap.
    #[must_use]
    fn partial_needs_argument() -> RunError {
        Self::type_error("type 'partial' takes at least one argument")
    }

    /// Creates the TypeError `functools.partial()` raises for a first argument
    /// that is not callable.
    #[must_use]
    fn partial_not_callable() -> RunError {
        Self::type_error("the first argument must be callable")
    }

    /// Creates the TypeError `collections.defaultdict()` raises for a
    /// `default_factory` that is neither callable nor `None` — raised both when
    /// constructing one and when `deepcopy` rebuilds the factory.
    #[must_use]
    fn defaultdict_factory_not_callable() -> RunError {
        Self::type_error("first argument must be callable or None")
    }

    /// Creates a TypeError for the right operand of `in` / `not in` supporting
    /// neither `__contains__` nor iteration.
    ///
    /// Matches CPython's format: `TypeError: argument of type '{type}' is not a
    /// container or iterable`
    #[must_use]
    fn type_error_not_container(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("argument of type '{type_}' is not a container or iterable"),
        )
        .into()
    }

    /// Creates a TypeError for a class opting out of `in` with
    /// `__contains__ = None`.
    ///
    /// Matches CPython's `slot_sq_contains` format: `TypeError: '{type}' object
    /// is not a container` — deliberately distinct from
    /// [`type_error_not_container`], which covers a type that never had
    /// `__contains__` at all.
    #[must_use]
    fn type_error_object_not_container(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not a container")).into()
    }

    /// Creates a TypeError when `next()` receives a non-iterator.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object is not an iterator`
    #[must_use]
    fn type_error_not_iterator(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not an iterator")).into()
    }

    /// Creates a TypeError for a user `__iter__` returning a non-iterator.
    #[must_use]
    fn type_error_iter_returned_non_iterator(iterable: Option<&str>, result: &str) -> RunError {
        Self::type_error(if let Some(iterable) = iterable {
            format!("{iterable}.__iter__() must return an iterator, not {result}")
        } else {
            format!("iter() returned non-iterator of type '{result}'")
        })
    }

    /// Creates a TypeError for non-iterable type in PEP 448 `*value` literal unpack.
    ///
    /// Used when `[*expr]`, `(*expr,)` literal unpack encounters a non-iterable — distinct
    /// from [`type_error_not_iterable`] because CPython uses a different message for this context.
    ///
    /// Matches CPython's format: `TypeError: Value after * must be an iterable, not {type}`
    #[must_use]
    fn type_error_value_after_star(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("Value after * must be an iterable, not {type_}"),
        )
        .into()
    }

    /// Creates a TypeError for int() constructor with invalid type.
    ///
    /// Matches CPython's format: `TypeError: int() argument must be a string, a bytes-like object or a real number, not '{type}'`
    #[must_use]
    fn type_error_int_conversion(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("int() argument must be a string, a bytes-like object or a real number, not '{type_}'"),
        )
        .into()
    }

    /// Reports an absent rounding or truncation hook without coercing the operand.
    #[must_use]
    fn type_error_missing_numeric_dunder(type_: &str, dunder: &str) -> RunError {
        Self::type_error(format!("type {type_} doesn't define {dunder} method"))
    }

    /// Reports an invalid result from an integer conversion hook.
    #[must_use]
    fn type_error_bad_dunder_return(
        owner: impl fmt::Display,
        dunder: &str,
        expected: &str,
        got: impl fmt::Display,
    ) -> RunError {
        Self::type_error(format!("{owner}.{dunder}() must return {expected}, not {got}"))
    }

    /// Reports a non-numeric argument to a real-valued math function.
    #[must_use]
    fn type_error_not_real_number(type_: &str) -> RunError {
        Self::type_error(format!("must be real number, not {type_}"))
    }

    /// Creates a TypeError for float() constructor with invalid type.
    ///
    /// Matches CPython's format: `TypeError: float() argument must be a string or a real number, not '{type}'`
    #[must_use]
    fn type_error_float_conversion(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("float() argument must be a string or a real number, not '{type_}'"),
        )
        .into()
    }

    /// Creates a ValueError for negative count in bytes().
    ///
    /// Matches CPython's format: `ValueError: negative count`
    #[must_use]
    fn value_error_negative_bytes_count() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "negative count").into()
    }

    /// Creates a ValueError when an integer in a bytes iterable is outside 0..=255.
    ///
    /// Matches CPython's format: `ValueError: bytes must be in range(0, 256)`
    #[must_use]
    fn value_error_bytes_range() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "bytes must be in range(0, 256)").into()
    }

    /// Creates the `ValueError` CPython's float-to-string conversion raises for a
    /// precision above `MAX_FLOAT_PRECISION` (`INT_MAX - 1024`).
    ///
    /// Matches CPython's format: `ValueError: precision too big`
    #[must_use]
    fn value_error_precision_too_big() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "precision too big").into()
    }

    /// Creates a TypeError for isinstance() arg 2.
    ///
    /// Matches CPython's format: `TypeError: isinstance() arg 2 must be a type, a tuple of types, or a union`
    #[must_use]
    fn isinstance_arg2_error() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "isinstance() arg 2 must be a type, a tuple of types, or a union",
        )
        .into()
    }

    /// Creates a TypeError for invalid exception type in except clause.
    ///
    /// Matches CPython's format: `TypeError: catching classes that do not inherit from BaseException is not allowed`
    #[must_use]
    fn except_invalid_type_error() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "catching classes that do not inherit from BaseException is not allowed",
        )
        .into()
    }

    /// Creates a ValueError for range() step argument being zero.
    ///
    /// Matches CPython's format: `ValueError: range() arg 3 must not be zero`
    #[must_use]
    fn value_error_range_step_zero() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "range() arg 3 must not be zero").into()
    }

    /// Creates a ValueError for slice step being zero.
    ///
    /// Matches CPython's format: `ValueError: slice step cannot be zero`
    #[must_use]
    fn value_error_slice_step_zero() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "slice step cannot be zero").into()
    }

    /// Creates a RuntimeError for dict mutation during iteration.
    ///
    /// Matches CPython's format: `RuntimeError: dictionary changed size during iteration`
    #[must_use]
    fn runtime_error_dict_changed_size() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "dictionary changed size during iteration").into()
    }

    /// Creates a RuntimeError for a dict whose keys were replaced mid-iteration.
    ///
    /// CPython's second iteration guard: the size never changed, but a delete
    /// plus an insert renumbered the table under the cursor.
    ///
    /// Matches CPython's format: `RuntimeError: dictionary keys changed during iteration`
    #[must_use]
    fn runtime_error_dict_changed_keys() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "dictionary keys changed during iteration").into()
    }

    /// Creates a TypeError for `reversed()` on a non-reversible object.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object is not reversible`
    #[must_use]
    fn type_error_not_reversible(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("'{type_}' object is not reversible")).into()
    }

    /// Creates a RuntimeError for set mutation during iteration.
    ///
    /// Matches CPython's format: `RuntimeError: Set changed size during iteration`
    #[must_use]
    fn runtime_error_set_changed_size() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "Set changed size during iteration").into()
    }

    /// Creates the RuntimeError a `StopIteration` escaping a generator or coroutine
    /// becomes (PEP 479); `kind` is `generator` or `coroutine`.
    ///
    /// Matches CPython's format: `RuntimeError: generator raised StopIteration`
    #[must_use]
    fn runtime_error_raised_stop_iteration(kind: &str) -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, format!("{kind} raised StopIteration")).into()
    }

    /// Creates a TypeError for functions that don't accept keyword arguments.
    ///
    /// Matches CPython's `PyArg_NoKeywords` format: `TypeError: {name}() takes
    /// no keyword arguments`. CPython checks keywords before the positional
    /// count, so a no-argument method given only a kwarg reports this rather
    /// than `(0 given)`.
    #[must_use]
    fn type_error_no_kwargs(name: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("{name}() takes no keyword arguments")).into()
    }

    /// `TypeError: BaseException.__new__(): not enough arguments`
    #[must_use]
    fn type_error_base_exception_new_not_enough_args() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "BaseException.__new__(): not enough arguments").into()
    }

    /// `TypeError: BaseException.__new__(X): X is not a type object ({actual})`
    #[must_use]
    fn type_error_base_exception_new_not_type(actual: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("BaseException.__new__(X): X is not a type object ({actual})"),
        )
        .into()
    }

    /// `TypeError: BaseException.__new__({name}): {name} is not a subtype of BaseException`
    #[must_use]
    fn type_error_base_exception_new_not_subtype(name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("BaseException.__new__({name}): {name} is not a subtype of BaseException"),
        )
        .into()
    }

    /// `TypeError: descriptor '{descriptor}' of '{target}' object needs an argument`
    #[must_use]
    fn type_error_descriptor_needs_arg(descriptor: &str, target: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("descriptor '{descriptor}' of '{target}' object needs an argument"),
        )
        .into()
    }

    /// `TypeError: descriptor '{descriptor}' requires a '{target}' object but received a '{actual}'`
    #[must_use]
    fn type_error_descriptor_requires(descriptor: &str, target: &str, actual: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("descriptor '{descriptor}' requires a '{target}' object but received a '{actual}'"),
        )
        .into()
    }

    /// Creates a NotImplementedError for functions that don't accept keyword arguments.
    #[must_use]
    fn kwargs_not_implemented(name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::NotImplementedError,
            format!("{name}() does not yet support keyword arguments"),
        )
        .into()
    }

    /// A `_csv.Error` with the given message.
    fn csv_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::CsvError, msg).into()
    }

    /// The `_csv.Error` for a dialect name that is not registered.
    fn csv_unknown_dialect() -> RunError {
        Self::csv_error("unknown dialect")
    }

    /// A `statistics.StatisticsError` with the given message.
    fn statistics_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::StatisticsError, msg).into()
    }

    /// The `ValueError` `math.isqrt` raises for a negative argument; `statistics.stdev` reaches it too.
    fn isqrt_negative_error() -> RunError {
        Self::value_error("isqrt() argument must be nonnegative")
    }

    /// A trapped `decimal` signal: the class plus C `_decimal`'s list of conditions,
    /// `[<class 'decimal.DivisionByZero'>]`.
    fn decimal_signal(exc_type: ExcType, message: String) -> RunError {
        SimpleException::new_msg(exc_type, message).into()
    }

    /// The `TypeError` for an operand a `decimal` method cannot convert implicitly.
    fn decimal_conversion(type_name: &str) -> RunError {
        Self::type_error(format!("conversion from {type_name} to Decimal is not supported"))
    }

    /// The `TypeError` for a `context` argument that is not a `decimal.Context`.
    fn decimal_optional_context() -> RunError {
        Self::type_error("optional argument must be a context")
    }

    /// The `TypeError` for a rounding mode that is not one of the eight `ROUND_*` strings.
    fn decimal_invalid_rounding() -> RunError {
        Self::type_error(
            "valid values for rounding are:\n  [ROUND_CEILING, ROUND_FLOOR, ROUND_UP, ROUND_DOWN,\n   \
             ROUND_HALF_UP, ROUND_HALF_DOWN, ROUND_HALF_EVEN,\n   ROUND_05UP]",
        )
    }

    /// The `KeyError` for a `flags` / `traps` key that is not one of the nine signals.
    fn decimal_invalid_signal() -> RunError {
        SimpleException::new_msg(
            ExcType::KeyError,
            "valid values for signals are:\n  [InvalidOperation, FloatOperation, DivisionByZero,\n   \
             Overflow, Underflow, Subnormal, Inexact, Rounded,\n   Clamped]",
        )
        .into()
    }

    /// The `KeyError` for a dict assigned to `flags` / `traps` without exactly the nine signals.
    fn decimal_invalid_signal_dict() -> RunError {
        SimpleException::new_msg(ExcType::KeyError, "invalid signal dict").into()
    }

    /// Unpacking a sequence of the wrong length: `not enough values to unpack
    /// (expected 2, got 1)` or `too many values to unpack (expected 2, got 3)`.
    fn unpack_size_error(expected: usize, actual: usize) -> RunError {
        let message = if actual < expected {
            format!("not enough values to unpack (expected {expected}, got {actual})")
        } else {
            format!("too many values to unpack (expected {expected}, got {actual})")
        };
        SimpleException::new_msg(ExcType::ValueError, message).into()
    }

    /// Creates an IndexError for list index out of range (getitem).
    ///
    /// Matches CPython's format: `IndexError('list index out of range')`
    #[must_use]
    fn list_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "list index out of range").into()
    }

    /// Creates an IndexError for list assignment index out of range (setitem).
    ///
    /// Matches CPython's format: `IndexError('list assignment index out of range')`
    #[must_use]
    fn list_assignment_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "list assignment index out of range").into()
    }

    /// Creates an IndexError for tuple index out of range.
    ///
    /// Matches CPython's format: `IndexError('tuple index out of range')`
    #[must_use]
    fn tuple_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "tuple index out of range").into()
    }

    /// Creates an IndexError for string index out of range.
    ///
    /// Matches CPython's format: `IndexError('string index out of range')`
    #[must_use]
    fn str_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "string index out of range").into()
    }

    /// Creates an IndexError for bytes index out of range.
    ///
    /// Matches CPython's format: `IndexError('index out of range')`
    #[must_use]
    fn bytes_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "index out of range").into()
    }

    /// Creates an IndexError for range index out of range.
    ///
    /// Matches CPython's format: `IndexError('range object index out of range')`
    #[must_use]
    fn range_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "range object index out of range").into()
    }

    /// Creates an IndexError for `re.Match` group index out of range.
    ///
    /// Matches CPython's format: `IndexError('no such group')`
    #[must_use]
    fn re_match_group_index_error() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "no such group").into()
    }

    /// Creates a TypeError for subscripting a sequence with a non-integer key.
    ///
    /// CPython words this per type: `list indices must be integers or slices, not str`
    /// for `list`, `tuple` and `range`, the same with `byte` for `bytes`, and
    /// `string indices must be integers, not 'str'` for `str`.
    #[must_use]
    fn type_error_indices(container: Type, index_type: &str) -> RunError {
        let message = match container {
            Type::Str => format!("string indices must be integers, not '{index_type}'"),
            Type::Bytes => format!("byte indices must be integers or slices, not {index_type}"),
            Type::Deque => return Self::type_error_sequence_index(index_type),
            _ => format!("{container} indices must be integers or slices, not {index_type}"),
        };
        SimpleException::new_msg(ExcType::TypeError, message).into()
    }

    /// Creates a NameError for accessing a free variable (nonlocal/closure) before it's assigned.
    ///
    /// Matches CPython's format: `NameError: cannot access free variable 'x' where it is not
    /// associated with a value in enclosing scope`
    #[must_use]
    fn name_error_free_variable(name: &str) -> SimpleException {
        SimpleException::new_msg(
            ExcType::NameError,
            format!("cannot access free variable '{name}' where it is not associated with a value in enclosing scope"),
        )
        .with_name(name)
    }

    /// Creates a NameError for accessing an undefined variable.
    ///
    /// Matches CPython's format: `NameError: name 'x' is not defined`
    #[must_use]
    fn name_error(name: &str) -> SimpleException {
        let mut msg = format!("name '{name}' is not defined");
        // add the same suffix as cpython, but only for the modules supported by Monty
        if matches!(name, "asyncio" | "sys" | "typing" | "types" | "re" | "json") {
            write!(&mut msg, ". Did you forget to import '{name}'?").unwrap();
        }
        SimpleException::new_msg(ExcType::NameError, msg).with_name(name)
    }

    /// Creates an UnboundLocalError for accessing a local variable before assignment.
    ///
    /// Matches CPython's format: `UnboundLocalError: cannot access local variable 'x' where it is not associated with a value`
    #[must_use]
    fn unbound_local_error(name: &str) -> SimpleException {
        SimpleException::new_msg(
            ExcType::UnboundLocalError,
            format!("cannot access local variable '{name}' where it is not associated with a value"),
        )
    }

    /// Creates `ModuleNotFoundError: No module named 'name'`, with
    /// `; 'parent' is not a package` when a dotted import failed below a
    /// module (see `StandardLib::missing_module`).
    /// Sets `hide_caret: true` because CPython doesn't show carets for module not found errors.
    #[must_use]
    fn module_not_found_error(module_name: &str, parent: Option<&str>) -> RunError {
        let msg = match parent {
            Some(parent) => format!("{}; '{parent}' is not a package", no_module_named(module_name)),
            None => no_module_named(module_name),
        };
        let exc = SimpleException::new_msg(ExcType::ModuleNotFoundError, msg).with_name(module_name);
        RunError::Exc(ExceptionRaise {
            exc,
            instance: None,
            frame: None,
            snippet_frame: None,
            hide_caret: true, // CPython doesn't show carets for module not found errors
        })
    }

    /// Creates a NotImplementedError for an unimplemented Python feature.
    ///
    /// For syntax Monty cannot parse ("The monty syntax parser does not yet support
    /// {feature}") and for runtime features it refuses rather than approximates (a
    /// `@dataclass` body it cannot honour). Reserve it for "Monty has not built this
    /// yet" — a call CPython would also reject belongs in the matching CPython type.
    #[must_use]
    fn not_implemented(msg: impl fmt::Display) -> SimpleException {
        SimpleException::new_msg(ExcType::NotImplementedError, msg)
    }

    /// Reports a host call rejected by a synchronous VM boundary; the traceback identifies the caller.
    #[must_use]
    fn not_implemented_synchronous_call(kind: &str, name: &str) -> SimpleException {
        Self::not_implemented(format!("{kind} '{name}' cannot suspend in this synchronous context"))
    }

    /// Creates a ZeroDivisionError for division by zero.
    ///
    /// Matches CPython 3.14's format: `ZeroDivisionError('division by zero')`
    #[must_use]
    fn zero_division() -> SimpleException {
        SimpleException::new_msg(ExcType::ZeroDivisionError, "division by zero")
    }

    /// A user `__len__` returned a negative integer, including one beyond i64.
    fn value_error_negative_len() -> RunError {
        Self::value_error("__len__() should return >= 0")
    }

    /// An explicit `__bool__ = None` opts out of truth testing.
    fn type_error_not_boolean(type_name: &str) -> RunError {
        Self::type_error(format!("'{type_name}' cannot be interpreted as a boolean"))
    }

    /// Creates an OverflowError for an int too large for an index-sized integer.
    ///
    /// This is CPython's `PyNumber_AsSsize_t` wording, used wherever a count or
    /// size goes through `__index__` (repetition counts, `bytes(n)`) — unlike
    /// [`Self::overflow_c_ssize_t`], which is `PyLong_AsSsize_t`'s.
    #[must_use]
    fn overflow_index_sized_int() -> SimpleException {
        SimpleException::new_msg(ExcType::OverflowError, "cannot fit 'int' into an index-sized integer")
    }

    /// Creates an IndexError for when an integer index is too large to fit in i64.
    ///
    /// Matches CPython's format: `IndexError: cannot fit 'int' into an index-sized integer`
    #[must_use]
    fn index_error_int_too_large() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "cannot fit 'int' into an index-sized integer").into()
    }

    /// [`Self::index_error_int_too_large`] for a value that supplied the index
    /// through `__index__`.
    ///
    /// CPython names the object it asked, not the `int` it got back, so an
    /// instance reports its own class here.
    #[must_use]
    fn index_error_cannot_fit(type_name: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::IndexError,
            format!("cannot fit '{type_name}' into an index-sized integer"),
        )
        .into()
    }

    /// Creates an ImportError for when a name cannot be imported from a module.
    ///
    /// Matches CPython's format, which names the file a module was loaded from:
    /// `ImportError: cannot import name 'name' from 'module' (unknown location)`
    ///
    /// Sets `hide_caret: true` because CPython doesn't show carets for import errors.
    #[must_use]
    fn cannot_import_name(name: &str, module_name: &str, origin: Option<&str>) -> RunError {
        let origin = origin.unwrap_or("unknown location");
        without_caret(
            SimpleException::new_msg(
                ExcType::ImportError,
                format!("cannot import name '{name}' from '{module_name}' ({origin})"),
            )
            .with_name(module_name),
        )
    }

    /// The `RuntimeError` for a host answering anything but an `import` call
    /// with a module file.
    #[must_use]
    fn module_file_for_non_import() -> RunError {
        SimpleException::new_msg(
            ExcType::RuntimeError,
            "only an import can be answered with a module file",
        )
        .into()
    }

    /// The `ImportError` for `from module import name` while `module`'s body is
    /// still running, CPython's hint at a circular import.
    #[must_use]
    fn cannot_import_name_partial(name: &str, module_name: &str, origin: &str) -> RunError {
        without_caret(
            SimpleException::new_msg(
                ExcType::ImportError,
                format!(
                    "cannot import name '{name}' from partially initialized module '{module_name}' \
                     (most likely due to a circular import) ({origin})"
                ),
            )
            .with_name(module_name),
        )
    }

    /// The `ImportError` for a relative import in a module with no `__package__`,
    /// such as the main script or a top-level module.
    #[must_use]
    fn relative_import_no_parent() -> RunError {
        import_error_without_caret("attempted relative import with no known parent package".to_owned())
    }

    /// The `ImportError` for a relative import with more dots than `__package__` has components.
    #[must_use]
    fn relative_import_beyond_top_level() -> RunError {
        import_error_without_caret("attempted relative import beyond top-level package".to_owned())
    }

    /// The `TypeError` for a non-`str` name `from module import *` would bind:
    /// an item of `__all__`, or a key of the module's namespace without one.
    /// Like every star-import error, CPython shows it without carets.
    #[must_use]
    fn import_star_name_type(module_name: &str, from_all: bool, type_name: &str) -> RunError {
        let source = if from_all { "Item in" } else { "Key in" };
        let container = if from_all { "__all__" } else { "__dict__" };
        without_caret(SimpleException::new_msg(
            ExcType::TypeError,
            format!("{source} {module_name}.{container} must be str, not {type_name}"),
        ))
    }

    /// The `TypeError` for a module `__all__` that is not a sequence (see
    /// [`sequence_index_error`](Self::sequence_index_error)), shown without carets.
    #[must_use]
    fn import_star_all_not_sequence(error: SimpleException) -> RunError {
        without_caret(error)
    }

    /// The `TypeError` for a non-`str` name `from module import *` would bind,
    /// when the module has set `__name__` to a non-`str`.
    #[must_use]
    fn import_star_module_name_type(type_name: &str) -> RunError {
        without_caret(SimpleException::new_msg(
            ExcType::TypeError,
            format!("module __name__ must be a string, not {type_name}"),
        ))
    }

    /// CPython's `PySequence_GetItem` `TypeError` for a built-in value it
    /// cannot index, or `None` when its type has `sq_item`. Mappings are "not
    /// a sequence". `Counter` indexes since, being a Python subclass of
    /// `dict` in CPython, it gains `sq_item`. Instances are the caller's to check.
    #[must_use]
    fn sequence_index_error(value: &Value, vm: &VM<'_>) -> Option<SimpleException> {
        match value.py_type(vm).native() {
            Some(
                Type::List
                | Type::Tuple
                | Type::NamedTuple
                | Type::Str
                | Type::Bytes
                | Type::Range
                | Type::Deque
                | Type::Counter,
            ) => None,
            Some(Type::Dict | Type::DefaultDict) => Some(SimpleException::new_msg(
                ExcType::TypeError,
                format!("{} is not a sequence", value.py_type_name(vm)),
            )),
            _ => Some(SimpleException::new_msg(
                ExcType::TypeError,
                format!("'{}' object does not support indexing", value.py_type_name(vm)),
            )),
        }
    }

    /// The `ImportError` for `from x import *` when the import produced a value
    /// that is not a module, so has no namespace to list.
    #[must_use]
    fn import_star_without_namespace() -> RunError {
        import_error_without_caret("from-import-* object has no __dict__ and no __all__".to_owned())
    }

    /// Creates a ValueError when an integer is too large to convert to a decimal string.
    ///
    /// Matches CPython 3.11+'s `sys.int_max_str_digits` error message.
    #[must_use]
    fn value_error_int_too_large_for_str() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, Self::int_too_large_for_str_message()).into()
    }

    /// The message of [`value_error_int_too_large_for_str`](Self::value_error_int_too_large_for_str),
    /// for errors that quote it.
    #[must_use]
    fn int_too_large_for_str_message() -> String {
        format!(
            "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion; use sys.set_int_max_str_digits() to increase the limit"
        )
    }

    /// Creates a ValueError when a decimal string has too many digits for `int()` conversion.
    ///
    /// Includes the actual digit count to help users diagnose the issue.
    #[must_use]
    fn value_error_int_str_too_large(digit_count: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::ValueError,
            format!(
                "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion: value has {digit_count} digits; use sys.set_int_max_str_digits() to increase the limit"
            ),
        )
        .into()
    }

    /// Creates a ValueError for `int()` when a string cannot be parsed as an integer.
    ///
    /// Matches CPython's format: `invalid literal for int() with base {N}: '...'`.
    /// `base` is the base the caller passed (0 included, before auto-detection);
    /// the caller provides the value pre-formatted (e.g. via `StringRepr`).
    #[must_use]
    fn value_error_invalid_literal_for_int(base: u32, value: impl fmt::Display) -> RunError {
        SimpleException::new_msg(
            ExcType::ValueError,
            format!("invalid literal for int() with base {base}: {value}"),
        )
        .into()
    }

    /// Creates a ValueError for an `int()` base outside `{0} ∪ 2..=36`.
    ///
    /// Matches CPython's message: `int() base must be >= 2 and <= 36, or 0`.
    #[must_use]
    fn value_error_int_base_range() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "int() base must be >= 2 and <= 36, or 0").into()
    }

    /// Creates a TypeError for `int(base=N)` with no value to convert.
    ///
    /// Matches CPython's message: `int() missing string argument`. Raised
    /// before the base is validated, matching `long_new_impl`'s ordering.
    #[must_use]
    fn type_error_int_missing_string_argument() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "int() missing string argument").into()
    }

    /// Creates a TypeError for `int(x, base)` where `x` is not str/bytes.
    ///
    /// Matches CPython's message: `int() can't convert non-string with explicit base`.
    #[must_use]
    fn type_error_int_non_string_with_base() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "int() can't convert non-string with explicit base").into()
    }

    /// Creates a ValueError for negative shift count in bitwise shift operations.
    ///
    /// Matches CPython's format: `ValueError: negative shift count`
    #[must_use]
    fn value_error_negative_shift_count() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "negative shift count").into()
    }

    /// Creates an OverflowError when converting values to C ssize_t (i64) for operations like length checks.
    ///
    /// Matches CPython's format: `OverflowError: Python int too large to convert to C ssize_t`
    /// Note: CPython uses this message because it tries to convert to ssize_t for the shift amount.
    #[must_use]
    fn overflow_c_ssize_t() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "Python int too large to convert to C ssize_t").into()
    }

    /// Creates the OverflowError for an argument clinic converts to `uint64_t`
    /// (`random.getrandbits`), which CPython names differently from `ssize_t`.
    #[must_use]
    fn overflow_c_uint64() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "Python int too large for C uint64_t").into()
    }

    /// Creates an OverflowError when a Python int doesn't fit into a C `int` (i32).
    ///
    /// Matches CPython's format: `OverflowError: Python int too large to convert to C int`
    /// Used by builtins (e.g. `bytes.hex`) that parse arguments via the `i` format code.
    #[must_use]
    fn overflow_c_int() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "Python int too large to convert to C int").into()
    }

    /// Creates an OverflowError when a Python int doesn't fit into a C `long` (i64).
    ///
    /// Matches CPython's format: `OverflowError: Python int too large to convert to C long`
    /// CPython's `i` format code converts through C long first, so ints beyond
    /// i64 report this even for C-int parameters (e.g. `datetime.date(2**100, 1, 1)`).
    #[must_use]
    fn overflow_c_long() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "Python int too large to convert to C long").into()
    }

    /// CPython's `i` format for an `i64` outside a C `int`:
    /// `signed integer is less than minimum` / `signed integer is greater than maximum`.
    #[must_use]
    fn overflow_signed_c_int(value: i64) -> RunError {
        let msg = if value < 0 {
            "signed integer is less than minimum"
        } else {
            "signed integer is greater than maximum"
        };
        SimpleException::new_msg(ExcType::OverflowError, msg).into()
    }

    /// `OverflowError: Python int too large for C size_t`, from Argument Clinic.
    fn overflow_c_size_t() -> RunError {
        Self::overflow_error("Python int too large for C size_t")
    }

    /// `OverflowError: Python int too large for C unsigned long`, from Argument
    /// Clinic's `unsigned_long` converter on an int beyond `u64`.
    #[must_use]
    fn overflow_c_unsigned_long() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "Python int too large for C unsigned long").into()
    }

    /// `ValueError: Cannot convert negative int`, which the unsigned Argument
    /// Clinic converters raise before checking an int's width.
    #[must_use]
    fn value_error_negative_int() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "Cannot convert negative int").into()
    }

    /// Creates the TypeError for three-argument `pow()` with a non-integer operand and no
    /// float among them: `unsupported operand type(s) for ** or pow(): '{base}', '{exp}', '{modulus}'`.
    #[must_use]
    fn ternary_pow_type_error(base: impl Display, exp: impl Display, modulus: impl Display) -> RunError {
        Self::type_error(format!(
            "unsupported operand type(s) for ** or pow(): '{base}', '{exp}', '{modulus}'"
        ))
    }

    /// Creates a TypeError for unsupported binary operations.
    ///
    /// For `+` or `+=` with str/list on the left side, uses CPython's special format:
    /// `can only concatenate {type} (not "{other}") to {type}`
    ///
    /// For other cases, uses the generic format:
    /// `unsupported operand type(s) for {op}: '{left}' and '{right}'`
    #[must_use]
    fn binary_type_error(op: &str, lhs_type: TypeRef, lhs_name: impl Display, rhs_name: impl Display) -> RunError {
        let message = if (op == "+" || op == "+=") && lhs_type == Type::Deque {
            // CPython hardcodes the bare "deque" here even though tp_name is the
            // qualified "collections.deque", so this can't share the branch below.
            format!("can only concatenate deque (not \"{rhs_name}\") to deque")
        } else if (op == "+" || op == "+=") && matches!(lhs_type.native(), Some(Type::Str | Type::List)) {
            format!("can only concatenate {lhs_name} (not \"{rhs_name}\") to {lhs_name}")
        } else {
            format!("unsupported operand type(s) for {op}: '{lhs_name}' and '{rhs_name}'")
        };
        SimpleException::new_msg(ExcType::TypeError, message).into()
    }

    /// Reports an invalid repetition count after both multiplication implementations decline.
    #[must_use]
    fn type_error_sequence_repeat(type_name: impl Display) -> RunError {
        Self::type_error(format!("can't multiply sequence by non-int of type '{type_name}'"))
    }

    /// Float power slots reject a modulus before coercing the other operands.
    #[must_use]
    fn type_error_pow_modulo() -> RunError {
        Self::type_error("pow() 3rd argument not allowed unless all arguments are integers")
    }

    /// Creates a TypeError for unsupported unary operations.
    ///
    /// Uses CPython's format: `bad operand type for unary {op}: '{type}'`
    #[must_use]
    fn unary_type_error(op: &str, value_type: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("bad operand type for unary {op}: '{value_type}'"),
        )
        .into()
    }

    /// Creates a TypeError for functions that require an integer argument.
    ///
    /// Matches CPython's format: `TypeError: '{type}' object cannot be interpreted as an integer`
    #[must_use]
    fn type_error_not_integer(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("'{type_}' object cannot be interpreted as an integer"),
        )
        .into()
    }

    /// Creates a ZeroDivisionError for zero raised to a negative power.
    ///
    /// Matches CPython's format: `ZeroDivisionError: zero to a negative power`
    /// Note: CPython uses the same message for both int and float zero ** negative.
    #[must_use]
    fn zero_negative_power() -> RunError {
        SimpleException::new_msg(ExcType::ZeroDivisionError, "zero to a negative power").into()
    }

    /// The `ZeroDivisionError` for `0j ** w` with a negative or non-real `w`.
    #[must_use]
    fn zero_division_complex_power() -> RunError {
        SimpleException::new_msg(ExcType::ZeroDivisionError, "zero to a negative or complex power").into()
    }

    /// The `ValueError` for three-argument `pow()` with a complex operand.
    #[must_use]
    fn value_error_complex_modulo() -> RunError {
        Self::value_error("complex modulo")
    }

    /// Creates a generic `OverflowError` with a custom message.
    #[must_use]
    fn overflow_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, msg).into()
    }

    /// Creates an OverflowError for exponents that are too large.
    ///
    /// Matches CPython's format: `OverflowError: exponent too large`
    #[must_use]
    fn overflow_exponent_too_large() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "exponent too large").into()
    }

    /// Creates an OverflowError when an integer cannot be represented as a float.
    #[must_use]
    fn overflow_int_to_float() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "int too large to convert to float").into()
    }

    /// Creates the OverflowError raised when a math function overflows on a finite input.
    #[must_use]
    fn overflow_math_range() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "math range error").into()
    }

    /// Creates the OverflowError raised when a float power overflows.
    ///
    /// CPython reports C's `ERANGE` through `strerror`, whose wording depends on the host libc;
    /// Monty always uses glibc's so sandboxed code sees the same message on every platform.
    #[must_use]
    fn overflow_float_pow() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "(34, 'Numerical result out of range')").into()
    }

    /// Creates the OverflowError raised when `int / int` has a quotient beyond the float range.
    #[must_use]
    fn overflow_int_division_to_float() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "integer division result too large for a float").into()
    }

    /// Creates the OverflowError raised when converting an infinite float to an integer.
    #[must_use]
    fn overflow_float_infinity_to_integer() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "cannot convert float infinity to integer").into()
    }

    /// Creates the ValueError raised when converting NaN to an integer.
    #[must_use]
    fn value_error_float_nan_to_integer() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "cannot convert float NaN to integer").into()
    }

    /// Creates a ValueError for a zero modulus passed to `pow`.
    #[must_use]
    fn value_error_pow_modulus_zero() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "pow() 3rd argument cannot be 0").into()
    }

    /// Creates a ValueError when modular `pow` needs an inverse that does not exist.
    #[must_use]
    fn value_error_pow_not_invertible() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "base is not invertible for the given modulus").into()
    }

    /// Creates a TypeError for str.join() when an item is not a string.
    ///
    /// Matches CPython's format: `TypeError: sequence item {index}: expected str instance, {type} found`
    #[must_use]
    fn type_error_join_item(index: usize, item_type: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("sequence item {index}: expected str instance, {item_type} found"),
        )
        .into()
    }

    /// Creates a TypeError when a bytes join encounters an incompatible item.
    #[must_use]
    fn type_error_bytes_join_item(index: usize, item_type: &str) -> RunError {
        Self::type_error(format!(
            "sequence item {index}: expected a bytes-like object, {item_type} found"
        ))
    }

    /// Creates a TypeError for `str.translate()` when a mapping returns something other than an int, `None` or str.
    ///
    /// Matches CPython's format: `TypeError: character mapping must return integer, None or str`
    #[must_use]
    fn type_error_translate_value() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "character mapping must return integer, None or str").into()
    }

    /// Creates a ValueError for `str.translate()` when a mapped int is not a code point.
    ///
    /// Matches CPython's format: `ValueError: character mapping must be in range(0x110000)`
    #[must_use]
    fn value_error_translate_range() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "character mapping must be in range(0x110000)").into()
    }

    /// Creates a ValueError for `str.maketrans(x, y)` when `x` and `y` differ in length.
    ///
    /// Matches CPython's format: `ValueError: the first two maketrans arguments must have equal length`
    #[must_use]
    fn value_error_maketrans_lengths() -> RunError {
        SimpleException::new_msg(
            ExcType::ValueError,
            "the first two maketrans arguments must have equal length",
        )
        .into()
    }

    /// Creates a ValueError for a `str.maketrans(dict)` key that is not one character long (typo is CPython's).
    ///
    /// Matches CPython's format: `ValueError: string keys in translatetable must be of length 1`
    #[must_use]
    fn value_error_maketrans_key_length() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "string keys in translatetable must be of length 1").into()
    }

    /// Creates a TypeError for `str.maketrans(x)` when `x` is not a dict.
    ///
    /// Matches CPython's format: `TypeError: if you give only one argument to maketrans it must be a dict`
    #[must_use]
    fn type_error_maketrans_dict() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "if you give only one argument to maketrans it must be a dict",
        )
        .into()
    }

    /// Creates a TypeError for `str.maketrans(x, y)` when `x` is not a str.
    ///
    /// Matches CPython's format: `TypeError: first maketrans argument must be a string if there is a second argument`
    #[must_use]
    fn type_error_maketrans_first_str() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "first maketrans argument must be a string if there is a second argument",
        )
        .into()
    }

    /// Creates a TypeError for a `str.maketrans(dict)` key that is neither a str nor an int (typo is CPython's).
    ///
    /// Matches CPython's format: `TypeError: keys in translate table mustbe strings or integers`
    #[must_use]
    fn type_error_maketrans_key_type() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "keys in translate table mustbe strings or integers").into()
    }

    /// Creates a TypeError for str.join() when the argument is not iterable.
    ///
    /// Matches CPython's format: `TypeError: can only join an iterable`
    #[must_use]
    fn type_error_join_not_iterable() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "can only join an iterable").into()
    }

    /// Creates a ValueError for str.index()/str.rindex() when substring is not found.
    ///
    /// Matches CPython's format: `ValueError: substring not found`
    #[must_use]
    fn value_error_substring_not_found() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "substring not found").into()
    }

    /// Creates a ValueError for str.partition()/str.rpartition() with empty separator.
    ///
    /// Matches CPython's format: `ValueError: empty separator`
    #[must_use]
    fn value_error_empty_separator() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "empty separator").into()
    }

    /// Creates a TypeError for fillchar argument that is not a single character.
    ///
    /// Matches CPython's format: `TypeError: The fill character must be exactly one character long`
    #[must_use]
    fn type_error_fillchar_must_be_single_char() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "The fill character must be exactly one character long",
        )
        .into()
    }

    /// Creates a StopIteration exception for when an iterator is exhausted.
    ///
    /// Matches CPython's format: `StopIteration`
    #[must_use]
    fn stop_iteration() -> RunError {
        SimpleException::new_none(ExcType::StopIteration).into()
    }

    /// Creates a ValueError for list.index() when item is not found.
    ///
    /// Matches CPython's format: `ValueError: list.index(x): x not in list`
    #[must_use]
    fn value_error_not_in_list() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "list.index(x): x not in list").into()
    }

    /// Creates a ValueError for tuple.index() when item is not found.
    ///
    /// Matches CPython's format: `ValueError: tuple.index(x): x not in tuple`
    #[must_use]
    fn value_error_not_in_tuple() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "tuple.index(x): x not in tuple").into()
    }

    /// Creates a ValueError for range.index() when an integer is not found.
    #[must_use]
    fn value_error_not_in_range() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "range.index(x): x not in range").into()
    }

    /// Creates a ValueError for sequence.index() when generic equality finds no match.
    #[must_use]
    fn value_error_not_in_sequence() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "sequence.index(x): x not in sequence").into()
    }

    /// Creates a ValueError for list.remove() when item is not found.
    ///
    /// Matches CPython's format: `ValueError: list.remove(x): x not in list`
    #[must_use]
    fn value_error_remove_not_in_list() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "list.remove(x): x not in list").into()
    }

    /// Creates an IndexError for popping from an empty list.
    ///
    /// Matches CPython's format: `IndexError: pop from empty list`
    #[must_use]
    fn index_error_pop_empty_list() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "pop from empty list").into()
    }

    /// Creates an IndexError for list.pop(index) with invalid index.
    ///
    /// Matches CPython's format: `IndexError: pop index out of range`
    #[must_use]
    fn index_error_pop_out_of_range() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "pop index out of range").into()
    }

    /// Creates a KeyError for popping from an empty dict.
    ///
    /// Matches CPython's format: `KeyError: 'popitem(): dictionary is empty'`
    #[must_use]
    fn key_error_popitem_empty_dict() -> RunError {
        SimpleException::new_msg(ExcType::KeyError, "'popitem(): dictionary is empty'").into()
    }

    /// Creates a LookupError for unknown encoding.
    ///
    /// Matches CPython's format: `LookupError: unknown encoding: {encoding}`
    #[must_use]
    fn lookup_error_unknown_encoding(encoding: &str) -> RunError {
        SimpleException::new_msg(ExcType::LookupError, format!("unknown encoding: {encoding}")).into()
    }

    /// Creates a TypeError for `str(s, encoding=...)` with a str object.
    ///
    /// Matches CPython's message: `decoding str is not supported`.
    #[must_use]
    fn type_error_decoding_str_not_supported() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "decoding str is not supported").into()
    }

    /// Creates a TypeError for `str(x, encoding=...)` with a non-bytes object.
    ///
    /// Matches CPython's format: `decoding to str: need a bytes-like object, {type} found`.
    #[must_use]
    fn type_error_decoding_need_bytes(type_: impl Display) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("decoding to str: need a bytes-like object, {type_} found"),
        )
        .into()
    }

    /// Creates a TypeError for `bytes(s)` with a str source and no encoding.
    ///
    /// Matches CPython's message: `string argument without an encoding`.
    #[must_use]
    fn type_error_string_without_encoding() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "string argument without an encoding").into()
    }

    /// Creates a TypeError for `bytes(x, encoding=...)` with a non-str source.
    ///
    /// Matches CPython's message: `encoding without a string argument`.
    #[must_use]
    fn type_error_encoding_without_string() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "encoding without a string argument").into()
    }

    /// Creates a TypeError for `bytes(x, errors=...)` with a non-str source.
    ///
    /// Matches CPython's message: `errors without a string argument`.
    #[must_use]
    fn type_error_errors_without_string() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "errors without a string argument").into()
    }

    /// Creates a TypeError for `sum()` rejecting a str/bytes `start` value.
    ///
    /// Matches CPython: `sum() can't sum {kind} [use {join}.join(seq) instead]`
    /// — `("strings", "''")` for str, `("bytes", "b''")` for bytes.
    #[must_use]
    fn type_error_sum_start(kind: &str, join: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("sum() can't sum {kind} [use {join}.join(seq) instead]"),
        )
        .into()
    }

    /// Creates a UnicodeEncodeError for a run of `start..end` consecutive
    /// characters (character indices, not byte offsets) of `object` — the
    /// full string being encoded — that can't be represented in the target
    /// `codec`. `first_char` is the character at `start`, used for the
    /// single-character message form.
    ///
    /// Matches CPython's format, which differs for a single character vs. a run:
    /// `UnicodeEncodeError: 'ascii' codec can't encode character '\xe9' in
    /// position 1: ordinal not in range(128)` or `... can't encode characters
    /// in position 1-2: ordinal not in range(128)`.
    #[must_use]
    fn unicode_encode_error(
        codec: &str,
        object: &str,
        first_char: char,
        start: usize,
        end: usize,
        reason: &str,
    ) -> RunError {
        // Callers must pass a non-empty range; checked in debug builds only so
        // a wrong caller can't panic the VM in release (it gets a garbled
        // message position instead, which is harmless).
        debug_assert!(
            end > start,
            "unicode_encode_error: end ({end}) must be > start ({start})"
        );
        let msg = if end - start == 1 {
            format!(
                "'{codec}' codec can't encode character '{}' in position {start}: {reason}",
                ascii_escape(&first_char.to_string())
            )
        } else {
            let last = end - 1;
            format!("'{codec}' codec can't encode characters in position {start}-{last}: {reason}")
        };
        SimpleException::new_msg(ExcType::UnicodeEncodeError, msg)
            .with_data(UnicodeErrorData::encode(codec, object, start, end, reason))
            .into()
    }

    /// Creates a UnicodeDecodeError for the undecodable byte range `start..end`
    /// (byte offsets into `object` — the full input being decoded).
    ///
    /// Matches CPython's format, which differs for a single byte vs. a run:
    /// `UnicodeDecodeError: 'ascii' codec can't decode byte 0xe9 in position 6:
    /// ordinal not in range(128)` or `'utf-8' codec can't decode bytes in
    /// position 0-1: unexpected end of data`.
    #[must_use]
    fn unicode_decode_error(codec: &str, object: &[u8], start: usize, end: usize, reason: &str) -> RunError {
        // Defensive `get`: `start` always indexes a real byte for the errors
        // Monty produces, but a wrong caller must not be able to panic the VM.
        let first_byte = object.get(start).copied().unwrap_or(0);
        SimpleException::new_msg(
            ExcType::UnicodeDecodeError,
            unicode_decode_error_msg(codec, first_byte, start, end, reason),
        )
        .with_data(UnicodeErrorData::decode(codec, object, start, end, reason))
        .into()
    }

    /// Creates a ValueError for subsequence not found in bytes/str.
    ///
    /// Matches CPython's format: `ValueError: subsection not found`
    #[must_use]
    fn value_error_subsequence_not_found() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "subsection not found").into()
    }

    /// Creates a LookupError for unknown error handler.
    ///
    /// Matches CPython's format: `LookupError: unknown error handler name '{name}'`
    #[must_use]
    fn lookup_error_unknown_error_handler(name: &str) -> RunError {
        SimpleException::new_msg(ExcType::LookupError, format!("unknown error handler name '{name}'")).into()
    }

    /// Creates a TypeError for an encode-only error handler (`xmlcharrefreplace`,
    /// `namereplace`) invoked for a decode error.
    ///
    /// Matches CPython's format: `TypeError: don't know how to handle
    /// UnicodeDecodeError in error callback`
    #[must_use]
    fn type_error_decode_error_callback() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "don't know how to handle UnicodeDecodeError in error callback",
        )
        .into()
    }

    /// Creates a NotImplementedError for a decode error handler that would
    /// produce lone surrogates (`surrogateescape` always; `surrogatepass` when
    /// the input actually contains an encoded surrogate).
    ///
    /// CPython's handlers put lone surrogates (e.g. U+DC80–U+DCFF for
    /// `surrogateescape`) in the resulting string. Monty strings are strict
    /// UTF-8 and cannot represent lone surrogates, so these cases cannot be
    /// supported — see `limitations/encoding.md`.
    #[must_use]
    fn not_implemented_surrogate_handler_decode(handler: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::NotImplementedError,
            format!(
                "the '{handler}' error handler is not supported by Monty for decoding: \
                 Monty strings cannot contain the lone surrogate characters it produces"
            ),
        )
        .into()
    }

    /// Creates a `re.PatternError` for an invalid regex pattern or unsupported regex feature.
    ///
    /// Matches CPython's exception type: `re.PatternError: {message}`
    #[must_use]
    fn re_pattern_error(msg: impl fmt::Display) -> RunError {
        SimpleException::new_msg(ExcType::RePatternError, msg).into()
    }

    /// The error for a regex subject that is neither a string nor a bytes-like object.
    #[must_use]
    fn re_subject_type(type_name: impl fmt::Display) -> RunError {
        Self::type_error(format_args!("expected string or bytes-like object, got '{type_name}'"))
    }

    /// Creates the mixed `str`/`bytes` error raised by regex matching.
    #[must_use]
    fn re_subject_mismatch(bytes_pattern: bool) -> RunError {
        let msg = if bytes_pattern {
            "cannot use a bytes pattern on a string-like object"
        } else {
            "cannot use a string pattern on a bytes-like object"
        };
        Self::type_error(msg)
    }

    /// Creates a `json.JSONDecodeError` with CPython-compatible location suffix,
    /// formatted as `{message}: line {line} column {column} (char {index})`.
    ///
    /// The fields also travel in a structured [`JsonErrorData`] payload
    /// (with `doc` capped) so hosts can rebuild the real `json.JSONDecodeError`
    /// with its `msg`/`doc`/`pos`/`lineno`/`colno` attributes.
    ///
    /// # Arguments
    ///
    /// * `message` - The bare error message, without the location suffix
    /// * `doc` - The document being parsed (CPython's `exc.doc`)
    /// * `line` - 1-based line of the error (CPython's `exc.lineno`)
    /// * `column` - 1-based column of the error (CPython's `exc.colno`)
    /// * `index` - Character index of the error in `doc` (CPython's `exc.pos`)
    #[must_use]
    fn json_decode_error(message: &str, doc: &[u8], line: usize, column: usize, index: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::JsonDecodeError,
            format!("{message}: line {line} column {column} (char {index})"),
        )
        .with_data(JsonErrorData::build(message, doc, index, line, column))
        .into()
    }

    /// Creates a `tomllib.TOMLDecodeError`, formatted as CPython does:
    /// `{message} (at line {line}, column {column})`, or `(at end of document)`
    /// when `at_end` (the caller knows from the byte offset whether `index`
    /// reached the end of `doc`, so the document is not rescanned).
    ///
    /// `doc` is the `\r\n`-normalised source and `index` a character offset into
    /// it; the five fields travel in the same [`JsonErrorData`] payload as
    /// `json.JSONDecodeError`, since the two exceptions define the same attributes.
    #[must_use]
    fn toml_decode_error(message: &str, doc: &str, index: usize, line: usize, column: usize, at_end: bool) -> RunError {
        let location = if at_end {
            "end of document".to_owned()
        } else {
            format!("line {line}, column {column}")
        };
        SimpleException::new_msg(ExcType::TomlDecodeError, format!("{message} (at {location})"))
            .with_data(JsonErrorData::build(message, doc.as_bytes(), index, line, column))
            .into()
    }

    /// Creates the `TypeError` used by `tomllib.loads()` for non-`str` input.
    ///
    /// Matches CPython's format: `Expected str object, not '{type}'`
    #[must_use]
    fn toml_loads_type_error(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("Expected str object, not '{type_}'")).into()
    }

    /// Creates the `TypeError` used by `tomllib.load()` for a text-mode file.
    ///
    /// Matches CPython's message: ``File must be opened in binary mode, e.g. use `open('foo.toml', 'rb')` ``
    #[must_use]
    fn toml_load_text_mode_error() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "File must be opened in binary mode, e.g. use `open('foo.toml', 'rb')`",
        )
        .into()
    }

    /// Creates the `TypeError` used by `json.loads()` for unsupported input types.
    ///
    /// Matches CPython's format:
    /// `the JSON object must be str, bytes or bytearray, not {type}`
    #[must_use]
    fn json_loads_type_error(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("the JSON object must be str, bytes or bytearray, not {type_}"),
        )
        .into()
    }

    /// Creates the `ValueError` used by `json.dumps()` for circular containers.
    ///
    /// Matches CPython's format: `Circular reference detected`
    #[must_use]
    fn json_circular_reference_error() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "Circular reference detected").into()
    }

    /// Creates the `TypeError` used by `json.dumps()` for unsupported object types.
    ///
    /// Matches CPython's format:
    /// `Object of type {type} is not JSON serializable`
    #[must_use]
    fn json_not_serializable_error(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("Object of type {type_} is not JSON serializable"),
        )
        .into()
    }

    /// Creates the `TypeError` used by `json.dumps()` for unsupported dict keys.
    ///
    /// Matches CPython's format:
    /// `keys must be str, int, float, bool or None, not {type}`
    #[must_use]
    fn json_invalid_key_error(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("keys must be str, int, float, bool or None, not {type_}"),
        )
        .into()
    }

    /// Creates the `ValueError` used by `json.dumps(..., allow_nan=False)`.
    ///
    /// Matches CPython's format:
    /// `Out of range float values are not JSON compliant: {value}`
    #[must_use]
    fn json_nan_error(value: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::ValueError,
            format!("Out of range float values are not JSON compliant: {value}"),
        )
        .into()
    }

    /// `AttributeError: attribute 'X' of 'Y' objects is not writable`.
    ///
    /// CPython distinguishes a read-only C-level attribute (`deque.maxlen`) from an
    /// attribute that simply does not exist, which gets
    /// [`attribute_error_no_setattr`](ExcType::attribute_error_no_setattr) instead.
    #[must_use]
    fn attribute_error_not_writable(attr_name: &str, type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::AttributeError,
            format!("attribute '{attr_name}' of '{type_}' objects is not writable"),
        )
        .into()
    }

    /// Creates a TypeError for an invalid slice index or sequence-search bound.
    #[must_use]
    fn type_error_slice_indices() -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            "slice indices must be integers or have an __index__ method",
        )
        .into()
    }

    /// `RuntimeError: deque mutated during iteration`.
    ///
    /// Monty tracks a per-deque mutation counter, mirroring CPython's internal
    /// state, so any structural change during iteration invalidates the iterator
    /// — including `rotate()` and a length-preserving `append()`/`popleft()` pair,
    /// which a bare length check would miss.
    #[must_use]
    fn runtime_error_deque_mutated() -> RunError {
        SimpleException::new_msg(ExcType::RuntimeError, "deque mutated during iteration").into()
    }

    /// Creates an IndexError for a user `__eq__` mutating a deque during
    /// `deque.remove` — CPython quirkily raises IndexError there, with the
    /// same message its RuntimeError sibling uses.
    #[must_use]
    fn index_error_deque_mutated() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "deque mutated during iteration").into()
    }

    /// `IndexError: deque index out of range` — indexing or assigning out of bounds.
    #[must_use]
    fn index_error_deque_out_of_range() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "deque index out of range").into()
    }

    /// `IndexError: pop from an empty deque` — shared by `pop()` and `popleft()`.
    #[must_use]
    fn index_error_pop_from_empty_deque() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "pop from an empty deque").into()
    }

    /// `IndexError: deque already at its maximum size` — `insert()` into a full deque.
    #[must_use]
    fn index_error_deque_full() -> RunError {
        SimpleException::new_msg(ExcType::IndexError, "deque already at its maximum size").into()
    }

    /// `ValueError: deque.remove(x): x not in deque`.
    #[must_use]
    fn value_error_deque_remove() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "deque.remove(x): x not in deque").into()
    }

    /// `ValueError: deque.index(x): x not in deque`.
    #[must_use]
    fn value_error_deque_index() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "deque.index(x): x not in deque").into()
    }

    /// `ValueError: maxlen must be non-negative`.
    #[must_use]
    fn value_error_maxlen_negative() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "maxlen must be non-negative").into()
    }

    /// `TypeError: an integer is required` — a non-integer `maxlen`.
    #[must_use]
    fn type_error_integer_required() -> RunError {
        SimpleException::new_msg(ExcType::TypeError, "an integer is required").into()
    }

    /// `TypeError: 'X' object cannot be interpreted as an integer`.
    #[must_use]
    fn type_error_not_an_integer(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("'{type_}' object cannot be interpreted as an integer"),
        )
        .into()
    }

    /// `TypeError: sequence index must be integer, not 'X'` — deque indexing with a
    /// slice or other non-integer key.
    #[must_use]
    fn type_error_sequence_index(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("sequence index must be integer, not '{type_}'"),
        )
        .into()
    }

    /// `TypeError: deque() takes at most 2 arguments (N given)` — CPython's own
    /// wording, which no `FromArgs` style reproduces.
    #[must_use]
    fn type_error_deque_too_many_args(given: usize) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("deque() takes at most 2 arguments ({given} given)"),
        )
        .into()
    }

    /// `ValueError: I/O operation on closed file.` — the wording of `IOBase`
    /// methods and of `BytesIO`, `open()` files and text-mode reads.
    #[must_use]
    fn value_error_closed_file() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "I/O operation on closed file.").into()
    }

    /// `ValueError: I/O operation on closed file` — no full stop, as
    /// `StringIO`'s own methods word it.
    #[must_use]
    fn value_error_closed_string_io() -> RunError {
        SimpleException::new_msg(ExcType::ValueError, "I/O operation on closed file").into()
    }

    /// `io.UnsupportedOperation: {message}`, e.g. `fileno` on an in-memory stream or
    /// `read()` on a write-only `open()` file.
    #[must_use]
    fn unsupported_operation(message: &str) -> RunError {
        SimpleException::new_msg(ExcType::UnsupportedOperation, message).into()
    }

    /// `TypeError: argument should be integer or None, not 'X'` — CPython's
    /// `_Py_convert_optional_to_ssize_t`, behind the io `size` arguments.
    #[must_use]
    fn type_error_integer_or_none(type_: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("argument should be integer or None, not '{type_}'"),
        )
        .into()
    }

    /// `TypeError: 'X' object is not an instance of 'Y'`, PyO3's wording for a
    /// failed downcast in pydantic-core; `None` reads `'None' is not an instance of 'Y'`.
    #[must_use]
    fn type_error_not_instance(type_: &str, expected: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, not_instance_msg(type_, expected)).into()
    }

    /// `TypeError: integer argument expected, got 'X'` — `BytesIO.readlines(hint)`.
    #[must_use]
    fn type_error_integer_argument_expected(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("integer argument expected, got '{type_}'")).into()
    }

    /// `TypeError: string argument expected, got 'X'` — `StringIO.write()`.
    #[must_use]
    fn type_error_string_argument_expected(type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("string argument expected, got '{type_}'")).into()
    }

    /// `TypeError: {arg} must be str or None, not X` — `StringIO()`'s
    /// `initial_value` and `newline`.
    #[must_use]
    fn type_error_str_or_none(arg: &str, type_: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("{arg} must be str or None, not {type_}")).into()
    }

    /// `ValueError: illegal newline value: 'x'`.
    #[must_use]
    fn value_error_illegal_newline(value: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::ValueError,
            format!("illegal newline value: {}", StringRepr(value)),
        )
        .into()
    }

    /// `ValueError: Invalid whence (N, should be 0, 1 or 2)` (`StringIO`), or
    /// the lower-case `invalid whence` `BytesIO` uses.
    #[must_use]
    fn value_error_invalid_whence(whence: i64, capitalised: bool) -> RunError {
        let word = if capitalised { "Invalid" } else { "invalid" };
        SimpleException::new_msg(
            ExcType::ValueError,
            format!("{word} whence ({whence}, should be 0, 1 or 2)"),
        )
        .into()
    }

    /// `OSError: Can't do nonzero cur-relative seeks` — a text stream's
    /// `seek()` with a nonzero offset from the current position or the end.
    #[must_use]
    fn os_error_nonzero_relative_seek() -> RunError {
        SimpleException::new_msg(ExcType::OSError, "Can't do nonzero cur-relative seeks").into()
    }

    /// `OverflowError: new position too large` — `BytesIO.seek()` or a `StringIO`
    /// write past `ssize_t`.
    #[must_use]
    fn overflow_new_position_too_large() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "new position too large").into()
    }

    /// `OverflowError: new buffer size too large` — a `BytesIO` write ending past `ssize_t`.
    #[must_use]
    fn overflow_new_buffer_size_too_large() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "new buffer size too large").into()
    }

    /// `TypeError: {name}() takes no arguments`, without the count `type_error_no_args` adds.
    #[must_use]
    fn type_error_takes_no_arguments(name: &str) -> RunError {
        SimpleException::new_msg(ExcType::TypeError, format!("{name}() takes no arguments")).into()
    }

    /// `OverflowError: can't convert negative int to unsigned`, for a negative unsigned argument.
    #[must_use]
    fn overflow_error_negative_unsigned() -> RunError {
        SimpleException::new_msg(ExcType::OverflowError, "can't convert negative int to unsigned").into()
    }

    /// [`Self::type_error_not_instance`] for a named argument: `argument 'a': 'X' object is not ...`.
    #[must_use]
    fn type_error_arg_not_instance(arg: &str, type_: &str, expected: &str) -> RunError {
        SimpleException::new_msg(
            ExcType::TypeError,
            format!("argument '{arg}': {}", not_instance_msg(type_, expected)),
        )
        .into()
    }
}

/// The body of PyO3's downcast error, which names `None` without "object".
fn not_instance_msg(type_: &str, expected: &str) -> String {
    if type_ == "NoneType" {
        format!("'None' is not an instance of '{expected}'")
    } else {
        format!("'{type_}' object is not an instance of '{expected}'")
    }
}

impl ExcTypeExt for ExcType {}

/// The constructor of every native exception class, for the native type table.
pub(crate) fn exc_new(ty: Type, vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let exc_type = ty.exc_type().expect("exception types carry their ExcType");
    if matches!(
        exc_type,
        ExcType::PydanticUserError | ExcType::PydanticSchemaGenerationError
    ) {
        let exc = pydantic::errors::new_user_error(exc_type, args, vm)?;
        return Ok(Value::allocate(PyException::from_simple_exception(&exc, vm), vm.heap));
    }
    let (pos_vec, kwargs) = args.into_vec_parts();
    let exc = PyException {
        class: OwnedTypeRef::Native(ty),
        exc_type,
        args: ExceptionArgs::Empty,
        data: ExcData::None,
        chain: None,
        attrs: None,
    };
    let heap_id = vm.heap.allocate(HeapData::Exception(Box::new(exc)));
    if let Err(err) = init_exception_instance(heap_id, pos_vec, kwargs, vm) {
        vm.heap.dec_ref(heap_id);
        return Err(err);
    }
    Ok(Value::Ref(heap_id))
}

/// Simple lightweight representation of an exception.
///
/// This is used for performance reasons for common exception patterns.
/// Exception messages use `String` for owned storage.
#[derive(Debug, Clone, PartialEq, Hash)]
pub(crate) struct SimpleException {
    pub(crate) exc_type: ExcType,
    pub(crate) arg: Option<String>,
    /// Structured payload (e.g. unicode-error constructor fields), carried
    /// through catch/re-raise so it reaches the public `MontyException` when
    /// the exception escapes the sandbox.
    data: ExcData,
    /// Optional offending name (`NameError`/`ImportError`) and custom class name,
    /// boxed together to keep `SimpleException` at one pointer.
    names: Option<Box<ExceptionNames>>,
}

/// Optional boxed names carried by a [`SimpleException`].
#[derive(Debug, Clone, Default, PartialEq, Hash)]
struct ExceptionNames {
    /// Offending name or module name for VM-raised `NameError` / `ImportError`.
    name: Option<String>,
    /// Custom type name for user-defined exception subclasses.
    custom_type_name: Option<String>,
}

/// Wire/dump shape for [`SimpleException`] preserving flat `"name"` and
/// `"custom_type_name"` keys across v13–v19 dumps.
#[derive(serde::Serialize, serde::Deserialize)]
struct SimpleExceptionSerde<'a> {
    exc_type: ExcType,
    arg: Option<Cow<'a, str>>,
    data: Cow<'a, ExcData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    custom_type_name: Option<Cow<'a, str>>,
}

impl serde::Serialize for SimpleException {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let names = self.names.as_deref();
        SimpleExceptionSerde {
            exc_type: self.exc_type,
            arg: self.arg.as_deref().map(Cow::Borrowed),
            data: Cow::Borrowed(&self.data),
            name: names.and_then(|n| n.name.as_deref()).map(Cow::Borrowed),
            custom_type_name: names.and_then(|n| n.custom_type_name.as_deref()).map(Cow::Borrowed),
        }
        .serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for SimpleException {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = SimpleExceptionSerde::<'de>::deserialize(deserializer)?;
        let names = (raw.name.is_some() || raw.custom_type_name.is_some()).then(|| {
            Box::new(ExceptionNames {
                name: raw.name.map(Cow::into_owned),
                custom_type_name: raw.custom_type_name.map(Cow::into_owned),
            })
        });
        Ok(Self {
            exc_type: raw.exc_type,
            arg: raw.arg.map(Cow::into_owned),
            data: raw.data.into_owned(),
            names,
        })
    }
}

/// An exception's `__cause__`, `__context__` and `__suppress_context__`.
///
/// Both references are owned by the heap-resident exception and released by its
/// `py_dec_ref_ids`.
#[derive(Debug, Default, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct ExceptionChain {
    /// Owned: set by `raise ... from`.
    pub(crate) cause: Option<HeapId>,
    /// Owned: the exception being handled when this one was raised.
    pub(crate) context: Option<HeapId>,
    /// Set by `raise ... from`, hiding the context in a chained traceback.
    pub(crate) suppress_context: bool,
}

impl<C: ContainsHeap> DropWithContext<C> for ExceptionChain {
    fn drop_with(self, ctx: &mut C) {
        let Self { cause, context, .. } = self;
        for id in cause.into_iter().chain(context) {
            ctx.dec_ref(id);
        }
        // drop-lint: ignore drop ExceptionChain -- Both owned IDs were released above.
    }
}

impl fmt::Display for SimpleException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.py_repr_fmt(f)
    }
}
impl From<MontyException> for SimpleException {
    fn from(mut exc: MontyException) -> Self {
        let custom_type_name = exc.custom_type_name().map(str::to_owned);
        Self {
            exc_type: exc.exc_type(),
            data: exc.take_data(),
            names: custom_type_name.map(|c| {
                Box::new(ExceptionNames {
                    name: None,
                    custom_type_name: Some(c),
                })
            }),
            arg: exc.into_message(),
        }
    }
}

impl SimpleException {
    /// Creates a new exception with the given type and optional argument message.
    #[must_use]
    pub fn new(exc_type: ExcType, arg: Option<String>) -> Self {
        Self {
            exc_type,
            arg,
            data: ExcData::None,
            names: None,
        }
    }

    /// Creates a new exception with the given type and argument message.
    #[must_use]
    pub fn new_msg(exc_type: ExcType, arg: impl fmt::Display) -> Self {
        Self {
            exc_type,
            arg: Some(arg.to_string()),
            data: ExcData::None,
            names: None,
        }
    }

    /// Creates a new exception with the given type and no argument message.
    #[must_use]
    pub fn new_none(exc_type: ExcType) -> Self {
        Self {
            exc_type,
            arg: None,
            data: ExcData::None,
            names: None,
        }
    }

    /// Attaches a structured payload — see [`ExcData`].
    #[must_use]
    pub fn with_data(mut self, data: ExcData) -> Self {
        self.data = data;
        self
    }

    /// Attaches the offending name or module name for `NameError` / `ImportError`.
    #[must_use]
    pub fn with_name(mut self, name: &str) -> Self {
        self.names.get_or_insert_with(Box::default).name = Some(name.to_owned());
        self
    }

    /// Attaches a custom type name for user-defined exception subclasses.
    #[must_use]
    pub fn with_custom_type_name(mut self, name: Option<String>) -> Self {
        if let Some(name) = name {
            self.names.get_or_insert_with(Box::default).custom_type_name = Some(name);
        } else if let Some(names) = &mut self.names {
            names.custom_type_name = None;
            if names.name.is_none() {
                self.names = None;
            }
        }
        self
    }
    #[must_use]
    pub fn exc_type(&self) -> ExcType {
        self.exc_type
    }

    /// str() for an exception
    #[must_use]
    pub fn py_str(&self) -> String {
        match (self.exc_type, &self.arg) {
            // KeyError expecificaly uses repr of the key for str(exc)
            (ExcType::KeyError, Some(exc)) => StringRepr(exc).to_string(),
            (_, Some(arg)) => arg.to_owned(),
            (_, None) => String::new(),
        }
    }

    /// Returns the exception formatted as Python would repr it.
    pub fn py_repr_fmt(&self, f: &mut impl Write) -> fmt::Result {
        // pydantic's `ValidationError.__repr__` is its `__str__`: the error listing.
        if self.exc_type == ExcType::ValidationError
            && let Some(message) = &self.arg
        {
            return f.write_str(message);
        }
        // A `PydanticUserError` shows its class name and `message`, without the URL `str()` adds.
        if let ExcData::PydanticUser(data) = &self.data {
            let type_str: &'static str = self.exc_type.into();
            let class_name = type_str.rsplit('.').next().unwrap_or(type_str);
            write!(f, "{class_name}(")?;
            string_repr_fmt(&data.message, f)?;
            return f.write_char(')');
        }
        let type_str: &str = self
            .names
            .as_deref()
            .and_then(|n| n.custom_type_name.as_deref())
            .unwrap_or_else(|| self.exc_type.into());
        write!(f, "{type_str}(")?;

        if let Some(arg) = &self.arg {
            string_repr_fmt(arg, f)?;
        }

        f.write_char(')')
    }

    /// Resolves a rejected snippet's location before its provisional intern IDs are discarded.
    /// Caller frames are still collected from the VM as the error propagates.
    pub(crate) fn with_snippet_position(self, position: CodeRange, source: &str) -> ExceptionRaise {
        let mut frame = StackFrame::from_position(position, "<string>", &mut SourceMap::new(source));
        frame.preview_line = None;
        frame.hide_caret = matches!(self.exc_type, ExcType::ImportError | ExcType::ModuleNotFoundError);
        ExceptionRaise {
            snippet_frame: Some(Box::new(frame)),
            ..self.into()
        }
    }
}

/// Positional arguments of an exception object, inline for 0 or 1 argument.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) enum ExceptionArgs {
    #[default]
    #[serde(rename = "E")]
    Empty,
    /// One `str` argument, the shape every Rust-raised error materializes as.
    #[serde(rename = "S")]
    OneStr(String),
    /// One arbitrary argument (`KeyError(42)`, `StopIteration(val)`). Owned.
    #[serde(rename = "V")]
    OneValue(Value),
    /// Owned `HeapData::Tuple`: 2+ arguments, any `e.args = ...` assignment,
    /// or after the first `e.args` read (so `e.args is e.args`).
    #[serde(rename = "T")]
    Tuple(HeapId),
}

impl ExceptionArgs {
    /// Constructs `ExceptionArgs` from a list of argument values.
    pub(crate) fn from_values(mut values: Vec<Value>, vm: &mut VM<'_>) -> RunResult<Self> {
        match values.len() {
            0 => Ok(Self::Empty),
            1 => Ok(Self::OneValue(values.remove(0))),
            len => {
                let estimated = len.saturating_mul(VALUE_SIZE).saturating_add(mem::size_of::<Tuple>());
                if let Err(err) = vm.heap.tracker().check_allocation(estimated) {
                    values.drop_with(vm);
                    return Err(err.into());
                }
                let items = TupleVec::from_vec(values);
                let tuple_val = Tuple::allocate(items, vm.heap);
                let tuple_id = tuple_val.into_ref_id().expect("tuple is a heap reference");
                Ok(Self::Tuple(tuple_id))
            }
        }
    }

    /// Clones the exception args, incrementing heap refcounts if needed.
    pub(crate) fn clone_with_heap(&self, heap: &impl ContainsHeap) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::OneStr(s) => Self::OneStr(s.clone()),
            Self::OneValue(v) => Self::OneValue(v.clone_with_heap(heap)),
            Self::Tuple(id) => {
                heap.heap().inc_ref(*id);
                Self::Tuple(*id)
            }
        }
    }

    /// Formats the exception arguments into a message string.
    pub(crate) fn format_arg(&self, exc_type: ExcType, vm: &mut VM<'_>) -> RunResult<Option<String>> {
        match self {
            Self::Empty => Ok(None),
            Self::OneStr(s) => Ok(Some(s.clone())),
            Self::OneValue(v) => {
                if let Some(s) = v.as_str(vm) {
                    Ok(Some(s.to_owned()))
                } else {
                    let v_clone = v.clone_with_heap(vm.heap);
                    defer_drop!(v_clone, vm);
                    let res = if exc_type == ExcType::KeyError {
                        v_clone.py_repr(vm)
                    } else {
                        v_clone.py_str(vm)
                    };
                    match res {
                        Ok(s_val) => {
                            defer_drop!(s_val, vm);
                            Ok(s_val.as_str(vm).map(ToOwned::to_owned))
                        }
                        Err(err @ (RunError::UncatchableExc(_) | RunError::Internal(_))) => Err(err),
                        Err(RunError::Exc(exc)) => {
                            exc.drop_with(vm);
                            Ok(Some("<exception str() failed>".to_owned()))
                        }
                    }
                }
            }
            Self::Tuple(tuple_id) => {
                let tuple_id = *tuple_id;
                let slice_len = match vm.heap.get(tuple_id) {
                    HeapData::Tuple(t) => t.as_slice().len(),
                    _ => 0,
                };
                match slice_len {
                    0 => Ok(None),
                    1 => {
                        let item = match vm.heap.get(tuple_id) {
                            HeapData::Tuple(t) => t.as_slice()[0].clone_with_heap(vm.heap),
                            _ => unreachable!(),
                        };
                        defer_drop!(item, vm);
                        if let Some(s) = item.as_str(vm) {
                            Ok(Some(s.to_owned()))
                        } else {
                            let res = if exc_type == ExcType::KeyError {
                                item.py_repr(vm)
                            } else {
                                item.py_str(vm)
                            };
                            match res {
                                Ok(s_val) => {
                                    defer_drop!(s_val, vm);
                                    Ok(s_val.as_str(vm).map(ToOwned::to_owned))
                                }
                                Err(err @ (RunError::UncatchableExc(_) | RunError::Internal(_))) => Err(err),
                                Err(RunError::Exc(exc)) => {
                                    exc.drop_with(vm);
                                    Ok(Some("<exception str() failed>".to_owned()))
                                }
                            }
                        }
                    }
                    _ => {
                        vm.heap.inc_ref(tuple_id);
                        let tuple_val = Value::Ref(tuple_id);
                        defer_drop!(tuple_val, vm);
                        match tuple_val.py_str(vm) {
                            Ok(s_val) => {
                                defer_drop!(s_val, vm);
                                Ok(s_val.as_str(vm).map(ToOwned::to_owned))
                            }
                            Err(err @ (RunError::UncatchableExc(_) | RunError::Internal(_))) => Err(err),
                            Err(RunError::Exc(exc)) => {
                                exc.drop_with(vm);
                                Ok(Some("<exception str() failed>".to_owned()))
                            }
                        }
                    }
                }
            }
        }
        // drop-lint: ignore 3 drop std::result::Result<value::Value, exception_private::RunError> -- inner value/error consumed in every arm
    }
}

impl<C: ContainsHeap> DropWithContext<C> for ExceptionArgs {
    fn drop_with(self, context: &mut C) {
        match self {
            Self::Empty | Self::OneStr(_) => {}
            Self::OneValue(v) => v.drop_with(context),
            Self::Tuple(id) => context.dec_ref(id),
        }
        // drop-lint: ignore drop ExceptionArgs -- DropWithContext::drop_with consumes self
    }
}

/// Heap-resident exception object (`BaseException` instance or subclass).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(from = "DumpedPyException")]
pub(crate) struct PyException {
    /// `Native(ty)` for built-in exceptions, `Class(id)` for user subclasses. Owned.
    #[serde(rename = "C")]
    pub(crate) class: OwnedTypeRef,
    /// Nearest built-in exception type; authoritative for `except` fast paths and the host.
    #[serde(rename = "T")]
    pub(crate) exc_type: ExcType,
    #[serde(rename = "A", default)]
    pub(crate) args: ExceptionArgs,
    #[serde(rename = "D", default)]
    pub(crate) data: ExcData,
    #[serde(rename = "H", default)]
    pub(crate) chain: Option<Box<ExceptionChain>>,
    /// Instance `__dict__`, allocated on first attribute write.
    #[serde(rename = "I", default)]
    pub(crate) attrs: Option<Dict>,
}

#[derive(serde::Deserialize)]
struct DumpedPyException {
    #[serde(rename = "C", default)]
    class: Option<OwnedTypeRef>,
    #[serde(rename = "T", alias = "exc_type")]
    exc_type: ExcType,
    #[serde(rename = "A", default)]
    args: Option<ExceptionArgs>,
    #[serde(rename = "D", alias = "data", default)]
    data: ExcData,
    #[serde(rename = "H", alias = "chain", default)]
    chain: Option<Box<ExceptionChain>>,
    #[serde(rename = "I", default)]
    attrs: Option<Dict>,
    #[serde(default)]
    arg: Option<String>,
    #[serde(rename = "V", default)]
    value: Option<Box<Value>>,
}

impl From<DumpedPyException> for PyException {
    fn from(dumped: DumpedPyException) -> Self {
        let class = dumped
            .class
            .unwrap_or_else(|| OwnedTypeRef::Native(Type::from(dumped.exc_type)));
        let args = if let Some(args) = dumped.args {
            args
        } else if let Some(value) = dumped.value {
            ExceptionArgs::OneValue(*value)
        } else if let Some(s) = dumped.arg {
            ExceptionArgs::OneStr(s)
        } else {
            ExceptionArgs::Empty
        };
        Self {
            class,
            exc_type: dumped.exc_type,
            args,
            data: dumped.data,
            chain: dumped.chain,
            attrs: dumped.attrs,
        }
        // drop-lint: ignore drop std::boxed::Box<value::Value> -- *value moved into ExceptionArgs::OneValue
    }
}

impl PyException {
    /// Creates a new exception with an optional message string.
    #[must_use]
    pub(crate) fn new(exc_type: ExcType, arg: Option<String>) -> Self {
        Self {
            class: OwnedTypeRef::Native(Type::from(exc_type)),
            exc_type,
            args: match arg {
                Some(s) => ExceptionArgs::OneStr(s),
                None => ExceptionArgs::Empty,
            },
            data: ExcData::None,
            chain: None,
            attrs: None,
        }
    }

    /// Constructs an exception from constituent parts.
    #[must_use]
    pub(crate) fn from_parts(class: OwnedTypeRef, exc_type: ExcType, args: ExceptionArgs) -> Self {
        Self {
            class,
            exc_type,
            args,
            data: ExcData::None,
            chain: None,
            attrs: None,
        }
    }

    /// Constructs an exception from a `SimpleException`.
    #[must_use]
    pub(crate) fn from_simple_exception(exc: &SimpleException, vm: &mut VM<'_>) -> Self {
        let mut attrs: Option<Dict> = None;
        if let Some(name) = exc.names.as_deref().and_then(|n| n.name.as_deref()) {
            let dict = attrs.get_or_insert_with(Dict::new);
            let key = Value::from_str("name", vm.heap);
            let val = Value::from_str(name, vm.heap);
            match dict.set_without_growth_check(key, val, vm) {
                Ok(old) => old.drop_with(vm),
                Err(err) => err.drop_with(vm),
            }
        }
        if let Some(arg) = exc.arg.as_deref() {
            let attr_name = match exc.exc_type {
                ExcType::SystemExit => Some("code"),
                ExcType::StopIteration => Some("value"),
                _ => None,
            };
            if let Some(attr_name) = attr_name {
                let dict = attrs.get_or_insert_with(Dict::new);
                let key = Value::from_str(attr_name, vm.heap);
                let val = Value::from_str(arg, vm.heap);
                match dict.set_without_growth_check(key, val, vm) {
                    Ok(old) => old.drop_with(vm),
                    Err(err) => err.drop_with(vm),
                }
            }
        }
        Self {
            class: OwnedTypeRef::Native(Type::from(exc.exc_type)),
            exc_type: exc.exc_type,
            args: match &exc.arg {
                Some(s) => ExceptionArgs::OneStr(s.clone()),
                None => ExceptionArgs::Empty,
            },
            data: exc.data.clone(),
            chain: None,
            attrs,
        }
    }

    /// Converts exception parts to a `SimpleException` for synchronous boundaries.
    pub(crate) fn to_simple_exception_from_parts(
        exc_type: ExcType,
        args: ExceptionArgs,
        data: ExcData,
        vm: &mut VM<'_>,
    ) -> RunResult<SimpleException> {
        let res = args.format_arg(exc_type, vm);
        args.drop_with(vm);
        let arg = match res {
            Ok(s) => s,
            Err(RunError::Exc(exc)) => {
                exc.drop_with(vm);
                Some("<exception str() failed>".to_owned())
            }
            Err(terminal) => return Err(terminal),
        };
        Ok(SimpleException {
            exc_type,
            arg,
            data,
            names: None,
        })
    }

    #[must_use]
    pub(crate) fn exc_type(&self) -> ExcType {
        self.exc_type
    }

    #[must_use]
    pub(crate) fn class(&self) -> OwnedTypeRef {
        self.class
    }

    #[must_use]
    /// The exception's cause (`__cause__`), if any.
    pub(crate) fn cause(&self) -> Option<HeapId> {
        self.chain.as_ref().and_then(|chain| chain.cause)
    }

    /// The exception's context (`__context__`), if any.
    pub(crate) fn context(&self) -> Option<HeapId> {
        self.chain.as_ref().and_then(|chain| chain.context)
    }

    /// Whether context is suppressed (`__suppress_context__`).
    pub(crate) fn suppress_context(&self) -> bool {
        self.chain.as_ref().is_some_and(|chain| chain.suppress_context)
    }

    /// Sets the exception's cause (`__cause__`).
    pub(crate) fn set_cause(&mut self, cause: Option<HeapId>) -> Option<HeapId> {
        let chain = self.chain.get_or_insert_default();
        chain.suppress_context = true;
        mem::replace(&mut chain.cause, cause)
    }

    /// Sets the exception's context (`__context__`).
    pub(crate) fn set_context(&mut self, context: Option<HeapId>) -> Option<HeapId> {
        mem::replace(&mut self.chain.get_or_insert_default().context, context)
    }

    /// Sets whether context is suppressed (`__suppress_context__`).
    pub(crate) fn set_suppress_context(&mut self, suppress: bool) {
        self.chain.get_or_insert_default().suppress_context = suppress;
    }

    /// Yields all heap references owned directly by this exception.
    pub(crate) fn child_ids(&self) -> impl Iterator<Item = HeapId> + '_ {
        let class_id = match self.class {
            OwnedTypeRef::Class(id) => Some(id),
            OwnedTypeRef::Native(_) => None,
        };
        let arg_id = match &self.args {
            ExceptionArgs::OneValue(Value::Ref(id)) => Some(*id),
            ExceptionArgs::Tuple(id) => Some(*id),
            _ => None,
        };
        let chain_ids = self
            .chain
            .as_deref()
            .into_iter()
            .flat_map(|c| c.cause.into_iter().chain(c.context));
        let attr_ids = self.attrs.as_ref().into_iter().flat_map(|attrs| {
            attrs.into_iter().flat_map(|(k, v)| {
                let k_id = match k {
                    Value::Ref(id) => Some(*id),
                    _ => None,
                };
                let v_id = match v {
                    Value::Ref(id) => Some(*id),
                    _ => None,
                };
                k_id.into_iter().chain(v_id)
            })
        });
        class_id.into_iter().chain(arg_id).chain(chain_ids).chain(attr_ids)
    }

    /// Whether this exception needs to be tracked by cycle detection.
    pub(crate) fn is_gc_tracked(&self) -> bool {
        if self.attrs.is_some() || self.chain.is_some() || !matches!(self.class, OwnedTypeRef::Native(_)) {
            return true;
        }
        match &self.args {
            ExceptionArgs::Empty | ExceptionArgs::OneStr(_) => false,
            ExceptionArgs::OneValue(v) => matches!(v, Value::Ref(_)),
            ExceptionArgs::Tuple(_) => true,
        }
    }

    /// A new reference to `StopIteration.value`: the stored value, else the message
    /// of one built from text alone (raised by the host), else `None`.
    pub(crate) fn stop_iteration_value(&self, vm: &VM<'_>) -> Value {
        if let Some(attrs) = &self.attrs
            && let Some(val) = attrs.get_by_str("value", vm.heap, vm.interns)
        {
            return val.clone_with_heap(vm.heap);
        }
        match &self.args {
            ExceptionArgs::OneValue(v) => v.clone_with_heap(vm.heap),
            ExceptionArgs::OneStr(s) => Value::from_str(s.as_str(), vm.heap),
            ExceptionArgs::Tuple(id) => match vm.heap.get(*id) {
                HeapData::Tuple(t) => t.as_slice().first().map_or(Value::None, |v| v.clone_with_heap(vm.heap)),
                _ => Value::None,
            },
            ExceptionArgs::Empty => Value::None,
        }
    }

    /// The `StopIteration` a generator's `return value` raises: no arguments for
    /// `None`, else the value itself, also as the message when it is a string.
    pub(crate) fn stop_iteration(value: Value, vm: &mut VM<'_>) -> Self {
        let is_none = matches!(value, Value::None);
        let (args, attrs) = if is_none {
            value.drop_with(vm);
            (ExceptionArgs::Empty, None)
        } else {
            let mut dict = Dict::new();
            let key = Value::from_str("value", vm.heap);
            match dict.set_without_growth_check(key, value.clone_with_heap(vm.heap), vm) {
                Ok(old) => old.drop_with(vm),
                Err(err) => err.drop_with(vm),
            }
            (ExceptionArgs::OneValue(value), Some(dict))
        };
        Self {
            class: OwnedTypeRef::Native(Type::StopIteration),
            exc_type: ExcType::StopIteration,
            args,
            data: ExcData::None,
            chain: None,
            attrs,
        }
    }
}

struct ExceptionAttrsSource<'a, 'h>(&'a HeapObjectRead<'h, PyException>);

impl<'h> TableSource<'h> for ExceptionAttrsSource<'_, 'h> {
    type Entry = DictEntry;

    fn table<'r>(&'r self, vm: &'r VM<'h>) -> &'r PyHashTable<DictEntry> {
        self.0.get(vm.heap).attrs.as_ref().expect("attrs exist").table()
    }
}

impl<'h> HeapObjectRead<'h, PyException> {
    /// Copies this exception for shallow copying matching CPython's
    /// `BaseException.__reduce__`, keeping type, args, and attrs, but clearing
    /// `__cause__` and `__context__`.
    pub(crate) fn shallow_copy(&self, vm: &mut VM<'h>) -> RunResult<PyException> {
        let (extra_bytes, contains_refs) = {
            let exc = self.get(vm.heap);
            let arg_bytes = match &exc.args {
                ExceptionArgs::OneStr(s) => s.len(),
                _ => 0,
            };
            (
                arg_bytes.saturating_add(exc_data_clone_size(&exc.data)),
                exc.attrs.as_ref().map(Dict::has_refs),
            )
        };
        vm.heap.tracker().check_allocation(extra_bytes)?;
        let attrs = if let Some(contains_refs) = contains_refs {
            let table = ExceptionAttrsSource(self).copy_table(vm)?;
            Some(Dict::from_table(table, contains_refs))
        } else {
            None
        };
        let exc = self.get(vm.heap);
        Ok(PyException {
            class: exc.class.clone_with_heap(vm.heap),
            exc_type: exc.exc_type,
            args: exc.args.clone_with_heap(vm.heap),
            data: exc.data.clone(),
            chain: None,
            attrs,
        })
    }

    /// Computes `str(exc)` as a Python `str` `Value`.
    fn py_str_value(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        vm.heap.tracker().check_memory_time()?;
        let class = self.get(vm.heap).class;
        if let OwnedTypeRef::Class(_) = class
            && let Some(s) = instance_call_str_dunder(self.id(), "__str__", vm)?
        {
            return Ok(s);
        }
        self.base_str_value(vm)
    }

    /// Computes `BaseException.__str__(self)` without dispatching user `__str__` overrides.
    pub(crate) fn base_str_value(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        vm.heap.tracker().check_memory_time()?;
        let (is_key_err, args_copy) = {
            let exc = self.get(vm.heap);
            (
                exc.class
                    .borrow()
                    .is_subclass_of(TypeRef::Native(Type::KeyError), vm.heap),
                exc.args.clone_with_heap(vm.heap),
            )
        };
        defer_drop!(args_copy, vm);
        match args_copy {
            ExceptionArgs::Empty => Ok(Value::from_str("", vm.heap)),
            ExceptionArgs::OneStr(s) => {
                if is_key_err {
                    let repr_str = StringRepr(s).to_string();
                    vm.heap.tracker().check_allocation(repr_str.len())?;
                    Ok(Value::from_str(repr_str, vm.heap))
                } else {
                    vm.heap.tracker().check_allocation(s.len())?;
                    Ok(Value::from_str(s.clone(), vm.heap))
                }
            }
            ExceptionArgs::OneValue(v) => {
                if let Some(s) = v.as_str(vm) {
                    if is_key_err {
                        let repr_str = StringRepr(s).to_string();
                        vm.heap.tracker().check_allocation(repr_str.len())?;
                        Ok(Value::from_str(repr_str, vm.heap))
                    } else {
                        Ok(v.clone_with_heap(vm.heap))
                    }
                } else {
                    let mut guard = vm.recursion_guard()?;
                    let vm = &mut *guard;
                    let v_clone = v.clone_with_heap(vm.heap);
                    defer_drop!(v_clone, vm);
                    if is_key_err {
                        v_clone.py_repr(vm)
                    } else {
                        v_clone.py_str(vm)
                    }
                }
            }
            ExceptionArgs::Tuple(id) => {
                let slice_len = match vm.heap.get(*id) {
                    HeapData::Tuple(t) => t.as_slice().len(),
                    _ => 0,
                };
                match slice_len {
                    0 => Ok(Value::from_str("", vm.heap)),
                    1 => {
                        let item = match vm.heap.get(*id) {
                            HeapData::Tuple(t) => t.as_slice()[0].clone_with_heap(vm.heap),
                            _ => unreachable!(),
                        };
                        defer_drop!(item, vm);
                        if let Some(s) = item.as_str(vm) {
                            if is_key_err {
                                let repr_str = StringRepr(s).to_string();
                                vm.heap.tracker().check_allocation(repr_str.len())?;
                                Ok(Value::from_str(repr_str, vm.heap))
                            } else {
                                Ok(item.clone_with_heap(vm.heap))
                            }
                        } else {
                            let mut guard = vm.recursion_guard()?;
                            let vm = &mut *guard;
                            if is_key_err { item.py_repr(vm) } else { item.py_str(vm) }
                        }
                    }
                    _ => {
                        let mut guard = vm.recursion_guard()?;
                        let vm = &mut *guard;
                        vm.heap.inc_ref(*id);
                        let tuple_val = Value::Ref(*id);
                        defer_drop!(tuple_val, vm);
                        tuple_val.py_str(vm)
                    }
                }
            }
        }
    }

    /// Computes `BaseException.__repr__(self)` without dispatching user `__repr__` overrides.
    pub(crate) fn base_repr_value(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        let mut buf = StringBuilder::new(vm.heap.tracker());
        let mut heap_ids = LazyHeapSet::default();
        buf.push_with(|f| self.base_repr_fmt(f, vm, &mut heap_ids))?;
        buf.finish(vm.heap)
    }

    /// Formats `repr(exc)` into a writer.
    fn repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        vm.heap.tracker().check_memory_time()?;
        let class = self.get(vm.heap).class;
        if let OwnedTypeRef::Class(class_id) = class {
            if let Some(field_names) = dataclasses::generated_fields(class_id, "__repr__", vm) {
                return dataclasses::dataclass_repr_fmt(self.id(), &field_names, f, vm, heap_ids);
            }
            if let Some(r) = instance_call_str_dunder(self.id(), "__repr__", vm)? {
                defer_drop!(r, vm);
                f.write_str(r.as_str(vm).expect("py_repr returns str"))?;
                return Ok(());
            }
        }
        self.base_repr_fmt(f, vm, heap_ids)
    }

    /// Formats `BaseException.__repr__(self)` into a writer.
    fn base_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        vm.heap.tracker().check_memory_time()?;
        let (type_name, args_copy, data_copy) = {
            let exc = self.get(vm.heap);
            let name = match exc.class {
                OwnedTypeRef::Native(ty) => ty.name().to_owned(),
                OwnedTypeRef::Class(id) => match vm.heap.get(id) {
                    HeapData::Class(c) => c.name().as_str(vm.heap, vm.interns).to_owned(),
                    _ => "Exception".to_owned(),
                },
            };
            (name, exc.args.clone_with_heap(vm.heap), exc.data.clone())
        };
        defer_drop!(args_copy, vm);
        // pydantic's `ValidationError.__repr__` is its `__str__`: the error listing.
        if self.get(vm.heap).exc_type == ExcType::ValidationError
            && let ExceptionArgs::OneStr(message) = &args_copy
        {
            return Ok(f.write_str(message)?);
        }
        // A `PydanticUserError` shows its class name and `message`, without the URL `str()` adds.
        if let ExcData::PydanticUser(data) = &data_copy {
            let class_name = type_name.rsplit('.').next().unwrap_or(&type_name);
            write!(f, "{class_name}(")?;
            string_repr_fmt(&data.message, f)?;
            return Ok(f.write_char(')')?);
        }
        write!(f, "{type_name}(")?;
        match args_copy {
            ExceptionArgs::Empty => {}
            ExceptionArgs::OneStr(s) => string_repr_fmt(s, f)?,
            ExceptionArgs::OneValue(v) => {
                if let Some(s) = v.as_str(vm) {
                    string_repr_fmt(s, f)?;
                } else {
                    let mut guard = vm.recursion_guard()?;
                    let vm = &mut *guard;
                    v.py_repr_fmt(f, vm, heap_ids)?;
                }
            }
            ExceptionArgs::Tuple(id) => {
                let len = match vm.heap.get(*id) {
                    HeapData::Tuple(t) => t.as_slice().len(),
                    _ => 0,
                };
                let mut all_strings = true;
                for i in 0..len {
                    vm.heap.tracker().check_memory_time_every(i)?;
                    let is_str = match vm.heap.get(*id) {
                        HeapData::Tuple(t) => t.as_slice()[i].as_str(vm).is_some(),
                        _ => false,
                    };
                    if !is_str {
                        all_strings = false;
                        break;
                    }
                }
                if all_strings {
                    for i in 0..len {
                        vm.heap.tracker().check_memory_time_every(i)?;
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        let s = match vm.heap.get(*id) {
                            HeapData::Tuple(t) => t.as_slice()[i].as_str(vm).unwrap(),
                            _ => unreachable!(),
                        };
                        string_repr_fmt(s, f)?;
                    }
                } else {
                    let mut guard = vm.recursion_guard()?;
                    let vm = &mut *guard;
                    for i in 0..len {
                        vm.heap.tracker().check_memory_time_every(i)?;
                        if i > 0 {
                            f.write_str(", ")?;
                        }
                        let item = match vm.heap.get(*id) {
                            HeapData::Tuple(t) => t.as_slice()[i].clone_with_heap(vm.heap),
                            _ => unreachable!(),
                        };
                        defer_drop!(item, vm);
                        item.py_repr_fmt(f, vm, heap_ids)?;
                    }
                }
            }
        }
        f.write_char(')')?;
        Ok(())
    }

    /// Gets an attribute from this exception.
    fn getattr_inner(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> Option<CallResult> {
        let name = attr.static_string(vm);
        let name_str = attr.as_str(vm);
        let exc = self.get(vm.heap);
        match name {
            Some(StaticStrings::DunderCause) => return Some(CallResult::Value(chained_value(exc.cause(), vm))),
            Some(StaticStrings::DunderContext) => return Some(CallResult::Value(chained_value(exc.context(), vm))),
            Some(StaticStrings::DunderSuppressContext) => {
                return Some(CallResult::Value(Value::Bool(exc.suppress_context())));
            }
            Some(StaticStrings::Args) => {}
            _ if name_str == "args" => {}
            _ if name_str == "__class__" => {
                return Some(CallResult::Value(exc.class.borrow().to_value(vm.heap)));
            }
            _ => {
                let class_ref = exc.class.borrow();
                if matches!(exc.class, OwnedTypeRef::Native(_))
                    && let Some(val) = exc
                        .attrs
                        .as_ref()
                        .and_then(|attrs| attrs.get_by_str(name_str, vm.heap, vm.interns))
                {
                    let val = val.clone_with_heap(vm.heap);
                    return Some(CallResult::Value(val));
                }
                if name_str == "__init__" {
                    let member = Value::Builtin(Builtins::Function(BuiltinsFunctions::BaseExceptionInit));
                    let self_val = self.clone_value(vm.heap);
                    return Some(CallResult::Value(BoundMethod::allocate(self_val, member, vm.heap)));
                }
                if name_str == "value" && class_ref.is_subclass_of(TypeRef::Native(Type::StopIteration), vm.heap) {
                    return Some(CallResult::Value(Value::None));
                }
                if name_str == "code" && class_ref.is_subclass_of(TypeRef::Native(Type::SystemExit), vm.heap) {
                    return Some(CallResult::Value(Value::None));
                }
                if (name_str == "name" || name_str == "obj")
                    && class_ref.is_subclass_of(TypeRef::Native(Type::AttributeError), vm.heap)
                {
                    return Some(CallResult::Value(Value::None));
                }
                if name_str == "name" && class_ref.is_subclass_of(TypeRef::Native(Type::NameError), vm.heap) {
                    return Some(CallResult::Value(Value::None));
                }
                if (name_str == "name" || name_str == "path")
                    && class_ref.is_subclass_of(TypeRef::Native(Type::ImportError), vm.heap)
                {
                    return Some(CallResult::Value(Value::None));
                }
                return match &exc.data {
                    ExcData::Validation(data) => pydantic::errors::getattr(data, attr, vm),
                    ExcData::PydanticUser(data) => pydantic::errors::user_error_getattr(data, attr, vm),
                    _ => None,
                }
                .map(CallResult::Value);
            }
        }

        {
            let exc = self.get(vm.heap);
            match &exc.data {
                ExcData::Validation(_) => return Some(CallResult::Value(vm.heap.get_empty_tuple())),
                ExcData::PydanticUser(data) => {
                    let msg = Value::from_str(data.message.as_str(), vm.heap);
                    return Some(CallResult::Value(Tuple::allocate(smallvec::smallvec![msg], vm.heap)));
                }
                _ => {}
            }
        }

        let old_args = {
            let exc = self.get_mut(vm.heap);
            mem::replace(&mut exc.args, ExceptionArgs::Empty)
        };
        let tuple_val = match old_args {
            ExceptionArgs::Tuple(id) => {
                let exc = self.get_mut(vm.heap);
                mem::replace(&mut exc.args, ExceptionArgs::Tuple(id)).drop_with(vm);
                vm.heap.inc_ref(id);
                Value::Ref(id)
            }
            ExceptionArgs::Empty => {
                let t = vm.heap.get_empty_tuple();
                if let Value::Ref(id) = t {
                    let exc = self.get_mut(vm.heap);
                    mem::replace(&mut exc.args, ExceptionArgs::Tuple(id)).drop_with(vm);
                    vm.heap.inc_ref(id);
                }
                t
            }
            ExceptionArgs::OneStr(s) => {
                let str_val = Value::from_str(s, vm.heap);
                let t = Tuple::allocate(smallvec::smallvec![str_val], vm.heap);
                if let Value::Ref(id) = t {
                    let exc = self.get_mut(vm.heap);
                    mem::replace(&mut exc.args, ExceptionArgs::Tuple(id)).drop_with(vm);
                    vm.heap.inc_ref(id);
                }
                t
            }
            ExceptionArgs::OneValue(val) => {
                let t = Tuple::allocate(smallvec::smallvec![val], vm.heap);
                if let Value::Ref(id) = t {
                    let exc = self.get_mut(vm.heap);
                    mem::replace(&mut exc.args, ExceptionArgs::Tuple(id)).drop_with(vm);
                    vm.heap.inc_ref(id);
                }
                t
            }
        };
        Some(CallResult::Value(tuple_val))
    }

    fn assign_class(&self, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let OwnedTypeRef::Class(self_class_id) = self.get(vm.heap).class else {
            value.drop_with(vm);
            return Err(ExcType::type_error(
                "__class__ assignment only supported for mutable types or ModuleType subclasses",
            ));
        };
        match value {
            Value::Ref(id) if matches!(vm.heap.get(id), HeapData::Class(_)) => {
                let new_class_id = value.into_ref_id().expect("matched a reference");
                let self_nearest = TypeRef::Class(self_class_id).nearest_exc_type(vm.heap);
                let new_nearest = TypeRef::Class(new_class_id).nearest_exc_type(vm.heap);
                if self_nearest.is_some()
                    && self_nearest == new_nearest
                    && !TypeRef::Class(new_class_id).is_metaclass(vm.heap)
                {
                    let previous = {
                        let exc = self.get_mut(vm.heap);
                        let OwnedTypeRef::Class(old) = exc.class else {
                            unreachable!()
                        };
                        exc.class = OwnedTypeRef::Class(new_class_id);
                        old
                    };
                    Value::Ref(previous).drop_with(vm);
                    Ok(())
                } else {
                    let new = TypeRef::Class(new_class_id).name(vm.heap, vm.interns);
                    let old = TypeRef::Class(self_class_id).name(vm.heap, vm.interns);
                    Value::Ref(new_class_id).drop_with(vm);
                    Err(ExcType::type_error(format!(
                        "__class__ assignment: '{new}' object layout differs from '{old}'"
                    )))
                }
            }
            other => {
                defer_drop!(other, vm);
                Err(match TypeRef::from_value(other, vm.heap) {
                    Some(TypeRef::Native(_)) => ExcType::type_error(
                        "__class__ assignment only supported for mutable types or ModuleType subclasses",
                    ),
                    Some(class) => {
                        let new = class.name(vm.heap, vm.interns);
                        let old = TypeRef::Class(self_class_id).name(vm.heap, vm.interns);
                        ExcType::type_error(format!(
                            "__class__ assignment: '{new}' object layout differs from '{old}'"
                        ))
                    }
                    None => ExcType::type_error(format!(
                        "__class__ must be set to a class, not '{}' object",
                        other.py_type_name(vm)
                    )),
                })
            }
        }
    }

    /// Sets an attribute on this exception.
    fn set_attr_inner(&self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        let name_str = name.as_str(vm).to_owned();
        self.set_attr_by_str(&name_str, value, vm)
    }

    /// Sets an attribute on this exception by name string, honoring frozen checks.
    pub(crate) fn set_attr_by_str(&self, name_str: &str, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        self.set_attr_with_frozen(name_str, value, true, vm)
    }

    /// Writes an attribute (including `args`, `__cause__`, `__context__`,
    /// `__suppress_context__`, and `__class__`), bypassing frozen checks.
    pub(crate) fn set_attr_unchecked(&self, name_str: &str, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        self.set_attr_with_frozen(name_str, value, false, vm)
    }

    fn set_attr_with_frozen(&self, name_str: &str, value: Value, check_frozen: bool, vm: &mut VM<'h>) -> RunResult<()> {
        if check_frozen
            && let OwnedTypeRef::Class(class_id) = self.get(vm.heap).class
            && dataclasses::generated_fields(class_id, "__setattr__", vm).is_some()
        {
            let name_val = Value::from_str(name_str, vm.heap);
            let frozen_err = dataclasses::frozen_assignment_error(class_id, &name_val, vm);
            name_val.drop_with(vm);
            if let Some(exc) = frozen_err {
                value.drop_with(vm);
                return Err(exc);
            }
        }
        let shadowed = matches!(
            self.get(vm.heap).class,
            OwnedTypeRef::Class(cid) if class_dunder(cid, name_str, vm).is_some()
        );
        match name_str {
            "args" if !shadowed => {
                let items: TupleVec = collect_owned_iterable(value, vm)?;
                let tuple_val = Tuple::allocate(items, vm.heap);
                let tuple_id = tuple_val.into_ref_id().expect("tuple is a heap reference");
                let old_args = {
                    let exc = self.get_mut(vm.heap);
                    mem::replace(&mut exc.args, ExceptionArgs::Tuple(tuple_id))
                };
                old_args.drop_with(vm);
                Ok(())
            }
            "__cause__" if !shadowed => {
                let cause_id = match value {
                    Value::None => None,
                    Value::Ref(id) if matches!(vm.heap.get(id), HeapData::Exception(_)) => value.into_ref_id(),
                    other => {
                        other.drop_with(vm);
                        return Err(ExcType::type_error(
                            "exception cause must be None or derive from BaseException",
                        ));
                    }
                };
                let old_cause = {
                    let exc = self.get_mut(vm.heap);
                    exc.set_suppress_context(true);
                    exc.set_cause(cause_id)
                };
                if let Some(old_id) = old_cause {
                    Value::Ref(old_id).drop_with(vm);
                }
                Ok(())
            }
            "__context__" if !shadowed => {
                let context_id = match value {
                    Value::None => None,
                    Value::Ref(id) if matches!(vm.heap.get(id), HeapData::Exception(_)) => value.into_ref_id(),
                    other => {
                        other.drop_with(vm);
                        return Err(ExcType::type_error(
                            "exception context must be None or derive from BaseException",
                        ));
                    }
                };
                let old_context = {
                    let exc = self.get_mut(vm.heap);
                    exc.set_context(context_id)
                };
                if let Some(old_id) = old_context {
                    Value::Ref(old_id).drop_with(vm);
                }
                Ok(())
            }
            "__suppress_context__" if !shadowed => {
                let suppress = match value {
                    Value::Bool(b) => b,
                    other => {
                        other.drop_with(vm);
                        return Err(ExcType::type_error("attribute value type must be bool"));
                    }
                };
                {
                    let exc = self.get_mut(vm.heap);
                    exc.set_suppress_context(suppress);
                }
                Ok(())
            }
            "__class__" if !shadowed => self.assign_class(value, vm),
            _ => {
                let key = Value::from_str(name_str, vm.heap);
                let mut attrs = {
                    let exc = self.get_mut(vm.heap);
                    exc.attrs.take().unwrap_or_default()
                };
                let old_val = match attrs.set(key, value, vm) {
                    Ok(old) => old,
                    Err(err) => {
                        let exc = self.get_mut(vm.heap);
                        exc.attrs.replace(attrs).drop_with(vm);
                        return Err(err);
                    }
                };
                {
                    let exc = self.get_mut(vm.heap);
                    exc.attrs.replace(attrs).drop_with(vm);
                }
                if let Some(old) = old_val {
                    old.drop_with(vm);
                }
                Ok(())
            }
        }
    }

    /// Removes an attribute from `attrs` if present, returning its value.
    pub(crate) fn pop_attr(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(mut attrs) = ({
            let exc = self.get_mut(vm.heap);
            exc.attrs.take()
        }) else {
            return Ok(None);
        };
        let removed = match vm.heap.protect_mut(&mut attrs).pop(key, vm) {
            Ok(entry) => entry.map(|(k, v)| {
                k.drop_with(vm);
                v
            }),
            Err(err) => {
                let exc = self.get_mut(vm.heap);
                exc.attrs.replace(attrs).drop_with(vm);
                return Err(err);
            }
        };
        let exc = self.get_mut(vm.heap);
        exc.attrs.replace(attrs).drop_with(vm);
        Ok(removed)
    }
}

/// Calls `str(exc)` on a custom exception, returning `Ok(Some("<exception str() failed>"))`
/// on catchable Python errors and propagating terminal errors.
pub(crate) fn format_custom_exc_str(id: HeapId, vm: &mut VM<'_>) -> RunResult<Option<String>> {
    match PyValue::from_heap(id, vm.heap).py_str(vm) {
        Ok(str_val) => {
            let s = str_val.as_str(vm).map(str::to_owned);
            str_val.drop_with(vm);
            Ok(s)
        }
        Err(err) => match err {
            RunError::Exc(exc) => {
                exc.drop_with(vm);
                Ok(Some("<exception str() failed>".to_owned()))
            }
            terminal => Err(terminal),
        },
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, PyException> {
    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).class.borrow()
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        match self.get(vm.heap).class {
            OwnedTypeRef::Class(_) => class_instance_richcompare(self.id(), other, op, vm),
            OwnedTypeRef::Native(_) => Ok(Value::NotImplemented),
        }
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        match self.get(vm.heap).class {
            OwnedTypeRef::Class(class_id) => class_instance_hash(self.id(), class_id, vm),
            OwnedTypeRef::Native(_) => Ok(Some(identity_hash(self.id()))),
        }
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        self.repr_fmt(f, vm, heap_ids)
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        self.py_str_value(vm)
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        if let OwnedTypeRef::Class(class_id) = self.get(vm.heap).class {
            match descriptor::resolve_instance(self.id(), attr.as_str(vm), vm) {
                descriptor::AttributeResolution::Getter(member) => {
                    let member = member.clone_with_heap(vm.heap);
                    defer_drop!(member, vm);
                    return descriptor::get(member, Some(self.id()), class_id, vm).map(Some);
                }
                descriptor::AttributeResolution::NativeAccessor(accessor) => {
                    let mut view = PyValue::from_heap(self.id(), vm.heap).into_native(vm);
                    return (accessor.get)(&mut view, vm).map(|value| Some(CallResult::Value(value)));
                }
                descriptor::AttributeResolution::Missing => {}
                resolution => return Ok(resolution.into_value(vm).map(CallResult::Value)),
            }
            if matches!(attr.as_str(vm), "__str__" | "__repr__")
                && let Some(member) = Type::BaseException.class_getattr(attr, vm)
            {
                defer_drop!(member, vm);
                return descriptor::get(member, Some(self.id()), class_id, vm).map(Some);
            }
        }
        Ok(self.getattr_inner(attr, vm))
    }

    fn py_set_attr(&mut self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        if let OwnedTypeRef::Class(class_id) = self.get(vm.heap).class
            && let Some(member) = descriptor::data_member(class_id, name.as_str(vm), vm)
        {
            defer_drop!(member, vm);
            vm.heap.inc_ref(self.id());
            let object = Value::Ref(self.id());
            defer_drop!(object, vm);
            let result = descriptor::mutate(member, object, Some(value), vm)?.require_synchronous(vm)?;
            result.drop_with(vm);
            return Ok(());
        }
        self.set_attr_inner(name, value, vm)
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        if matches!(self.get(vm.heap).class, OwnedTypeRef::Class(_)) {
            let callee = InstanceCallee::resolve(self.id(), attr.as_str(vm), vm);
            if !matches!(callee, InstanceCallee::Missing) {
                return callee.call(self.id(), attr, args, vm);
            }
        }
        let attr_str = attr.as_str(vm).to_owned();
        if matches!(self.get(vm.heap).class, OwnedTypeRef::Native(_))
            && let Some(callable) = self
                .get(vm.heap)
                .attrs
                .as_ref()
                .and_then(|attrs| attrs.get_by_str(&attr_str, vm.heap, vm.interns))
        {
            let callable = callable.clone_with_heap(vm.heap);
            defer_drop!(callable, vm);
            return vm.call_function(callable, args);
        }
        match attr_str.as_str() {
            "__init__" => {
                let (pos_vec, kwargs) = args.into_vec_parts();
                init_exception_instance(self.id(), pos_vec, kwargs, vm)?;
                Ok(CallResult::Value(Value::None))
            }
            "__str__" => {
                args.check_zero_args("__str__", vm.heap)?;
                self.base_str_value(vm).map(CallResult::Value)
            }
            "__repr__" => {
                args.check_zero_args("__repr__", vm.heap)?;
                self.base_repr_value(vm).map(CallResult::Value)
            }
            _ => {
                args.drop_with(vm);
                Err(ExcType::attribute_error(self.py_type_name(vm), &attr_str))
            }
        }
    }
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, PyException> {
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let Value::Ref(self_id) = source else {
            unreachable!("PyException is always a heap reference")
        };
        if matches!(self.get(vm.heap).class(), OwnedTypeRef::Class(_))
            && let Some(copy) = instance_call_copy_hook(*self_id, "__deepcopy__", Some(memo.dict_value(vm)), vm)?
        {
            return Ok(copy);
        }
        let (extra_bytes, exc_type, attrs_len) = {
            let exc_ref = self.get(vm.heap);
            let arg_bytes = match &exc_ref.args {
                ExceptionArgs::OneStr(s) => s.len(),
                _ => 0,
            };
            (
                arg_bytes.saturating_add(exc_data_clone_size(&exc_ref.data)),
                exc_ref.exc_type,
                exc_ref.attrs.as_ref().map(Dict::len),
            )
        };
        vm.heap.tracker().check_allocation(extra_bytes)?;
        let (class, args_to_copy, data) = {
            let exc_ref = self.get(vm.heap);
            (
                exc_ref.class.clone_with_heap(vm.heap),
                exc_ref.args.clone_with_heap(vm.heap),
                exc_ref.data.clone(),
            )
        };
        defer_drop!(args_to_copy, vm);

        let shell = PyException::from_parts(class, exc_type, ExceptionArgs::Empty);
        let copy_id = vm.heap.allocate(HeapData::Exception(Box::new(shell)));
        let mut guard = DropGuard::new(Value::Ref(copy_id), vm);
        let (copy, vm) = guard.as_parts_mut();
        memo.insert(source, copy, vm)?;

        // 1. Deep-copy args. In CPython's `BaseException.__reduce__`, arguments are
        // unpacked and copied elementwise into a new tuple rather than deep-copying
        // the tuple container itself.
        let copied_args = match args_to_copy {
            ExceptionArgs::Empty => ExceptionArgs::Empty,
            ExceptionArgs::OneStr(s) => ExceptionArgs::OneStr(s.clone()),
            ExceptionArgs::OneValue(v) => {
                let v_copy = deep_copy(v, memo, vm)?;
                ExceptionArgs::OneValue(v_copy)
            }
            ExceptionArgs::Tuple(tuple_id) => {
                let len = match vm.heap.get(*tuple_id) {
                    HeapData::Tuple(t) => t.as_slice().len(),
                    _ => 0,
                };
                vm.heap.tracker().check_allocation(len.saturating_mul(VALUE_SIZE))?;
                let mut copied_items = TupleVec::with_capacity(len);
                for i in 0..len {
                    if let Err(err) = vm.heap.tracker().check_memory_time_every(i) {
                        copied_items.drop_with(vm);
                        return Err(err.into());
                    }
                    let item = match vm.heap.get(*tuple_id) {
                        HeapData::Tuple(t) => t.as_slice()[i].clone_with_heap(vm.heap),
                        _ => unreachable!(),
                    };
                    defer_drop!(item, vm);
                    let res = deep_copy(item, memo, vm);
                    match res {
                        Ok(copied) => copied_items.push(copied),
                        Err(err) => {
                            copied_items.drop_with(vm);
                            return Err(err);
                        }
                    }
                }
                let tuple_val = Tuple::allocate(copied_items, vm.heap);
                let copied_id = tuple_val.into_ref_id().expect("tuple is a heap reference");
                ExceptionArgs::Tuple(copied_id)
            }
        };

        // Attach args & data early so they are freed on error
        let prev_args = {
            let HeapReadOutput::Exception(copy_exc) = vm.heap.read(copy_id) else {
                unreachable!("allocated an exception");
            };
            let exc_mut = copy_exc.get_mut(vm.heap);
            exc_mut.data = data;
            mem::replace(&mut exc_mut.args, copied_args)
        };
        prev_args.drop_with(vm);

        // 2. Deep-copy attrs if any
        if let Some(expected_len) = attrs_len {
            {
                let HeapReadOutput::Exception(copy_exc) = vm.heap.read(copy_id) else {
                    unreachable!("allocated an exception");
                };
                copy_exc.get_mut(vm.heap).attrs.replace(Dict::new()).drop_with(vm);
            }
            if expected_len > 0 {
                let mut cursor = TableCursor::new(expected_len);
                for index in 0.. {
                    vm.heap.tracker().check_time_every(index)?;
                    let opt_pair = {
                        let exc_ref = self.get(vm.heap);
                        exc_ref
                            .attrs
                            .as_ref()
                            // drop-lint: ignore call std::result::Result<std::option::Option<(value::Value, value::Value)>, exception_private::RunError> -- Option::transpose preserves ownership
                            .and_then(|d| d.clone_next_pair(&mut cursor, vm.heap).transpose())
                    };
                    let Some(pair_res) = opt_pair else {
                        break;
                    };
                    let (key, value) = pair_res?;
                    let (key_copy, value_copy) = deep_copy_pair(key, value, memo, vm)?;
                    let mut attrs = {
                        let HeapReadOutput::Exception(copy_exc) = vm.heap.read(copy_id) else {
                            unreachable!("allocated an exception");
                        };
                        copy_exc.get_mut(vm.heap).attrs.take().unwrap()
                    };
                    let set_res = attrs.set(key_copy, value_copy, vm);
                    {
                        let HeapReadOutput::Exception(copy_exc) = vm.heap.read(copy_id) else {
                            unreachable!("allocated an exception");
                        };
                        copy_exc.get_mut(vm.heap).attrs.replace(attrs).drop_with(vm);
                    }
                    if let Some(replaced) = set_res? {
                        replaced.drop_with(vm);
                    }
                }
            }
        }

        // 3. Chain references: matching CPython's `BaseException.__reduce__`,
        // `__cause__` and `__context__` are cleared to `None` on deepcopy as well.

        let (copy, _) = guard.into_parts();
        Ok(copy)
    }
}

impl<'h> HeapObjectRead<'h, PyException> {
    /// Returns the single string argument if this exception holds one.
    pub(crate) fn simple_arg(&self, vm: &VM<'h>) -> Option<String> {
        let exc = self.get(vm.heap);
        match &exc.args {
            ExceptionArgs::OneStr(s) => Some(s.clone()),
            ExceptionArgs::OneValue(v) => v.as_str(vm).map(str::to_owned),
            ExceptionArgs::Tuple(id) => match vm.heap.get(*id) {
                HeapData::Tuple(t) => match t.as_slice() {
                    [single] => single.as_str(vm).map(str::to_owned),
                    _ => None,
                },
                _ => None,
            },
            ExceptionArgs::Empty => None,
        }
    }

    /// Share the payload so validation methods can allocate while reading it.
    /// Host exceptions without structured data must fail before argument binding.
    pub(crate) fn validation_data(
        &self,
        method: &str,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<(Arc<ValidationErrorData>, ArgValues)> {
        let exc = self.get(vm.heap);
        if let ExcData::Validation(data) = &exc.data {
            Ok((Arc::clone(data), args))
        } else {
            let type_name: &'static str = exc.exc_type.into();
            args.drop_with(vm);
            Err(ExcType::attribute_error(type_name, method))
        }
    }
}

/// A new reference to a chained exception, or `None`.
fn chained_value(id: Option<HeapId>, vm: &VM<'_>) -> Value {
    match id {
        Some(id) => {
            vm.heap.inc_ref(id);
            Value::Ref(id)
        }
        None => Value::None,
    }
}

/// A raised exception with optional stack frame for traceback.
///
/// `instance` is set only while a live heap exception crosses a synchronous
/// Rust boundary (a nested `evaluate_function` call returning `Err`), and must
/// be released with `drop_with` if swallowed.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ExceptionRaise {
    pub exc: SimpleException,
    /// Owned reference to the live exception object, released with `drop_with`.
    #[serde(skip)]
    pub(crate) instance: Option<Box<Value>>,
    /// Innermost executed frame, with callers linked as parents.
    pub frame: Option<RawStackFrame>,
    /// Resolved innermost location of a rejected snippet, independent of its discarded intern IDs.
    pub snippet_frame: Option<Box<StackFrame>>,
    /// Whether to hide the caret marker when creating the stack frame.
    ///
    /// CPython doesn't show carets for attribute GET errors, but does show them
    /// for attribute SET errors. This flag allows error creators to specify
    /// whether the caret should be hidden.
    pub hide_caret: bool,
}

/// Copies never own the instance: a stored or re-raised copy must not become a
/// second, uncounted owner.
impl Clone for ExceptionRaise {
    fn clone(&self) -> Self {
        debug_assert!(
            self.instance.is_none(),
            "cloned an ExceptionRaise that owns its instance"
        );
        Self {
            exc: self.exc.clone(),
            instance: None,
            frame: self.frame.clone(),
            snippet_frame: self.snippet_frame.clone(),
            hide_caret: self.hide_caret,
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for ExceptionRaise {
    fn drop_with(mut self, ctx: &mut C) {
        if let Some(val) = self.instance.take() {
            val.drop_with(ctx);
        }
        // drop-lint: ignore drop ExceptionRaise -- DropWithContext::drop_with consumes self
    }
}

impl From<SimpleException> for ExceptionRaise {
    fn from(exc: SimpleException) -> Self {
        Self {
            exc,
            instance: None,
            frame: None,
            snippet_frame: None,
            hide_caret: false,
        }
    }
}

impl From<MontyException> for ExceptionRaise {
    fn from(exc: MontyException) -> Self {
        Self {
            exc: exc.into(),
            instance: None,
            frame: None,
            snippet_frame: None,
            hide_caret: false,
        }
    }
}

impl ExceptionRaise {
    pub(crate) fn take_instance(&mut self) -> Option<Value> {
        self.instance.take().map(|boxed| *boxed)
    }

    pub(crate) fn set_instance(&mut self, instance: Value) {
        // drop-lint: ignore drop std::option::Option<std::boxed::Box<value::Value>> -- instance is None before set_instance
        self.instance = Some(Box::new(instance));
    }

    /// Clones the exception raise metadata without transferring ownership of `instance`.
    fn clone_without_instance(&self) -> Self {
        Self {
            exc: self.exc.clone(),
            instance: None,
            frame: self.frame.clone(),
            snippet_frame: self.snippet_frame.clone(),
            hide_caret: self.hide_caret,
        }
    }

    /// Heap bytes a clone allocates for the message, structured payload, and frames.
    fn clone_allocation_size(&self) -> usize {
        self.exc
            .arg
            .as_deref()
            .map_or(0, str::len)
            .saturating_add(self.exc.names.as_deref().map_or(0, |n| {
                mem::size_of::<ExceptionNames>()
                    .saturating_add(n.name.as_deref().map_or(0, str::len))
                    .saturating_add(n.custom_type_name.as_deref().map_or(0, str::len))
            }))
            .saturating_add(exc_data_clone_size(&self.exc.data))
            .saturating_add(self.frame.as_ref().map_or(0, RawStackFrame::clone_allocation_size))
            .saturating_add(self.snippet_frame.as_ref().map_or(0, |frame| {
                mem::size_of::<StackFrame>()
                    .saturating_add(frame.filename.len())
                    .saturating_add(frame.frame_name.as_ref().map_or(0, String::len))
            }))
    }

    /// Adds a caller's frame as the outermost frame in the traceback chain.
    ///
    /// This is used when an exception propagates up through call frames.
    /// The new frame becomes the ultimate parent (displayed first in traceback,
    /// since tracebacks show "most recent call last").
    ///
    /// `hide_caret` omits the added frame's carets, as CPython does under an
    /// `import` whose module body raised.
    pub(crate) fn add_caller_frame(&mut self, position: CodeRange, name: StringId, hide_caret: bool) {
        if let Some(ref mut frame) = self.frame {
            // Find the outermost frame (the one with no parent) and add the new frame as its parent
            let mut current = frame;
            while current.parent.is_some() {
                current = current.parent.as_mut().unwrap();
            }
            let mut new_frame = RawStackFrame::new(position, name, None);
            new_frame.hide_caret = hide_caret;
            current.parent = Some(Box::new(new_frame));
        } else {
            // No frame yet - create one
            let mut new_frame = RawStackFrame::new(position, name, None);
            new_frame.hide_caret = hide_caret;
            self.frame = Some(new_frame);
        }
    }

    /// Converts this exception to a `MontyException` for the public API.
    ///
    /// Uses `Interns` to resolve `StringId` references to actual strings.
    /// Extracts preview lines from the source code for traceback display.
    /// Converts this exception into a public `MontyException`, expanding each
    /// stack frame's raw byte offsets into lines/columns/preview text via a
    /// caller-provided source lookup.
    ///
    /// The caller must supply `source_for` so that frames whose `CodeRange`
    /// points into a *different* source than the one currently executing can
    /// still be resolved. In particular, REPL tracebacks can interleave
    /// frames from multiple snippets (e.g. calling into a function defined
    /// in an earlier feed); resolving those byte offsets against only the
    /// current snippet's source would produce wrong line/column/caret
    /// information. `source_for` is called per unique filename encountered
    /// in the traceback and its result is cached, so each source is scanned
    /// at most once regardless of how many frames share it.
    #[must_use]
    pub fn into_python_exception<'s>(
        self,
        interns: &'s Interns,
        source_for: impl Fn(&str) -> Option<&'s str>,
    ) -> MontyException {
        // Per-filename SourceMap cache. Typical tracebacks touch 1-3 unique
        // filenames so a tiny `Vec` beats a HashMap on both allocations and
        // lookup cost.
        let mut cache: Vec<(StringId, SourceMap<'s>)> = Vec::new();
        let mut traceback = self.frame.map_or_default(|frame| {
            let mut frames = Vec::new();
            let mut current = Some(&frame);
            while let Some(f) = current {
                let fname_id = f.position.filename;
                // An `eval()` / `exec()` snippet resolves against its own
                // recorded source, never the host's, and prints no source
                // line: CPython has nothing to read back for `<string>`.
                let eval_source = interns.eval_source(fname_id);
                let sm_idx = if let Some(i) = cache.iter().position(|(k, _)| *k == fname_id) {
                    i
                } else {
                    // An imported file also carries its own source, but shows its lines.
                    let src = eval_source
                        .or_else(|| interns.file_source(fname_id))
                        .unwrap_or_else(|| source_for(interns.get_filename(fname_id)).unwrap_or(""));
                    cache.push((fname_id, SourceMap::new(src)));
                    cache.len() - 1
                };
                let mut stack_frame = StackFrame::from_raw(f, interns, &mut cache[sm_idx].1);
                if eval_source.is_some() {
                    stack_frame.preview_line = None;
                }
                frames.push(stack_frame);
                current = f.parent.as_deref();
            }
            // Reverse so outermost frame is first (Python's "most recent call last" ordering)
            frames.reverse();
            frames
        });
        if let Some(frame) = self.snippet_frame {
            traceback.push(*frame);
        }

        MontyException::with_traceback(self.exc.exc_type, self.exc.arg, traceback)
            .with_data(self.exc.data)
            .with_custom_type_name(self.exc.names.and_then(|n| n.custom_type_name))
        // drop-lint: ignore drop std::option::Option<std::boxed::Box<value::Value>> -- instance is None when escaping sandbox
    }
}

/// Heap bytes a clone of `data` allocates for its boxed structured payload.
fn exc_data_clone_size(data: &ExcData) -> usize {
    match data {
        ExcData::None | ExcData::Validation(_) => 0,
        ExcData::PydanticUser(data) => mem::size_of_val(&**data)
            .saturating_add(data.message.len())
            .saturating_add(data.code.as_ref().map_or(0, String::len)),
        ExcData::Unicode(data) => mem::size_of::<UnicodeErrorData>()
            .saturating_add(data.encoding.len())
            .saturating_add(data.reason.len())
            .saturating_add(match &data.object {
                UnicodeErrorObject::Bytes(bytes) => bytes.len(),
                UnicodeErrorObject::Str(text) => text.len(),
            }),
        ExcData::Json(data) => mem::size_of::<JsonErrorData>()
            .saturating_add(data.msg.len())
            .saturating_add(data.doc.as_ref().map_or(0, String::len)),
    }
}

/// A stack frame for traceback information.
///
/// Stores position information and optional function name as StringId.
/// The actual name string must be looked up externally when formatting the traceback.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RawStackFrame {
    pub position: CodeRange,
    /// The frame's function name, or `<module>` for module-level code; always set.
    pub frame_name: Option<StringId>,
    pub parent: Option<Box<Self>>,
    /// Whether to hide the caret marker in the traceback for this frame.
    ///
    /// Set to `true` for:
    /// - `raise` statements (CPython doesn't show carets for raise)
    /// - `AttributeError` on attribute access (CPython doesn't show carets for these)
    pub hide_caret: bool,
}

impl RawStackFrame {
    /// Heap bytes a clone allocates for this frame and its boxed parents.
    fn clone_allocation_size(&self) -> usize {
        mem::size_of::<Self>().saturating_add(self.parent.as_ref().map_or(0, |parent| parent.clone_allocation_size()))
    }

    pub(crate) fn new(position: CodeRange, frame_name: StringId, parent: Option<&Self>) -> Self {
        Self {
            position,
            frame_name: Some(frame_name),
            parent: parent.map(|p| Box::new(p.clone())),
            hide_caret: false,
        }
    }

    /// Creates a new frame for a raise statement (no caret will be shown).
    pub(crate) fn from_raise(position: CodeRange, frame_name: StringId) -> Self {
        Self {
            position,
            frame_name: Some(frame_name),
            parent: None,
            hide_caret: true,
        }
    }
}

/// Runtime error types that can occur during execution.
///
/// Three variants:
/// - `Internal`: Bug in interpreter implementation (static message)
/// - `Exc`: Python exception that can be caught by try/except (when implemented)
/// - `UncatchableExc`: Python exception from a resource limit or host abort
///
/// `Clone` is implemented so an error can be cached for later re-raising
/// (e.g. a failed `GatherFuture` replaying the same exception on every
/// re-await). Inner data is shallow-clonable: `Cow<'static, str>` is cheap,
/// and `ExceptionRaise` already derives `Clone`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum RunError {
    /// Internal interpreter error - indicates a bug in Monty, not user code.
    Internal(Cow<'static, str>),
    /// Catchable Python exception (e.g., ValueError, TypeError).
    Exc(ExceptionRaise),
    /// Uncatchable Python exception from a resource limit or host abort.
    ///
    /// Displays a normal traceback but bypasses `try`/`except` blocks.
    UncatchableExc(ExceptionRaise),
}

impl<C: ContainsHeap> DropWithContext<C> for RunError {
    fn drop_with(self, heap: &mut C) {
        match self {
            Self::Exc(raise) | Self::UncatchableExc(raise) => raise.drop_with(heap),
            Self::Internal(message) => drop(message),
        }
    }
}

impl From<ExceptionRaise> for RunError {
    fn from(exc: ExceptionRaise) -> Self {
        Self::Exc(exc)
    }
}

impl From<SimpleException> for RunError {
    fn from(exc: SimpleException) -> Self {
        Self::Exc(exc.into())
    }
}

impl From<MontyException> for RunError {
    fn from(exc: MontyException) -> Self {
        Self::Exc(exc.into())
    }
}

impl From<FormatError> for RunError {
    fn from(err: FormatError) -> Self {
        let exc_type = match &err {
            FormatError::Overflow(_) => ExcType::OverflowError,
            FormatError::InvalidAlignment(_) | FormatError::ValueError(_) => ExcType::ValueError,
        };
        Self::Exc(SimpleException::new_msg(exc_type, err).into())
    }
}

impl From<fmt::Error> for RunError {
    /// Converts a `fmt::Error` into a `RunError`.
    ///
    /// A fallible writer can carry more specific information. In particular,
    /// `StringBuilder::finish_raw` returns the original resource error.
    fn from(err: fmt::Error) -> Self {
        Self::internal(format!("unexpected formatting error: {err}"))
    }
}

impl RunError {
    /// Returns a borrowed reference to the live custom exception instance, if any.
    pub(crate) fn instance(&self) -> Option<&Value> {
        match self {
            Self::Exc(raise) => raise.instance.as_deref(),
            Self::UncatchableExc(_) | Self::Internal(_) => None,
        }
    }

    /// Takes ownership of the live custom exception instance, if any.
    pub(crate) fn take_instance(&mut self) -> Option<Value> {
        match self {
            Self::Exc(raise) => raise.take_instance(),
            Self::UncatchableExc(_) | Self::Internal(_) => None,
        }
    }

    /// Attaches a live custom exception instance when this is a catchable `Exc`.
    pub(crate) fn with_instance(mut self, instance: Option<Value>) -> Self {
        if let Some(instance) = instance {
            if let Self::Exc(raise) = &mut self {
                debug_assert!(raise.instance.is_none());
                raise.set_instance(instance);
            } else {
                unreachable!("non-Exc RunError cannot carry a live exception instance");
            }
        }
        self
    }

    /// Clones this error for cached storage without cloning any live `instance`.
    pub(crate) fn clone_without_instance(&self) -> Self {
        match self {
            Self::Exc(raise) => Self::Exc(raise.clone_without_instance()),
            Self::UncatchableExc(raise) => Self::UncatchableExc(raise.clone_without_instance()),
            Self::Internal(msg) => Self::Internal(msg.clone()),
        }
    }

    /// Heap bytes a clone allocates for its exception payload, excluding the inline value.
    pub(crate) fn clone_allocation_size(&self) -> usize {
        match self {
            Self::Internal(message) => match message {
                Cow::Borrowed(_) => 0,
                Cow::Owned(message) => message.len(),
            },
            Self::Exc(exc) | Self::UncatchableExc(exc) => exc.clone_allocation_size(),
        }
    }

    /// Whether this is a catchable `exc_type`, matching only `Exc` so an uncatchable
    /// host or resource error is never swallowed by a guard that expects one.
    pub(crate) fn is_catchable(&self, exc_type: ExcType) -> bool {
        matches!(self, Self::Exc(raise) if raise.exc.exc_type() == exc_type)
    }

    /// Whether this is a catchable `StopIteration` from `__next__`.
    ///
    /// Matching only `Exc` prevents uncatchable errors being mistaken for exhaustion.
    pub(crate) fn is_stop_iteration(&self) -> bool {
        matches!(self, Self::Exc(raise) if matches!(raise.exc.exc_type(), ExcType::StopIteration))
    }

    /// Wraps a host exception so it builds a traceback but bypasses `except`.
    pub(crate) fn uncatchable(exc: MontyException) -> Self {
        Self::UncatchableExc(exc.into())
    }

    /// Converts this runtime error to a `MontyException` for the public API.
    ///
    /// Internal errors are converted to `RuntimeError` exceptions with no traceback.
    /// Converts this runtime error into a public `MontyException`.
    ///
    /// `source_for` is consulted per unique filename referenced by the
    /// traceback — see [`ExceptionRaise::into_python_exception`] for why
    /// this is a lookup rather than a single source string.
    #[must_use]
    pub fn into_python_exception<'s>(
        self,
        interns: &'s Interns,
        source_for: impl Fn(&str) -> Option<&'s str>,
    ) -> MontyException {
        match self {
            Self::Exc(exc) | Self::UncatchableExc(exc) => exc.into_python_exception(interns, source_for),
            Self::Internal(err) => MontyException::runtime_error(format!("Internal error in monty: {err}")),
        }
    }

    pub fn internal(msg: impl Into<Cow<'static, str>>) -> Self {
        Self::Internal(msg.into())
    }
}

/// CPython's `unhashable type: 'T'` message, raised by `hash()` and wrapped by
/// the set element and dict key errors.
pub(crate) fn unhashable_type_message(type_: &str) -> String {
    format!("unhashable type: '{type_}'")
}

/// CPython's `ModuleNotFoundError` message for `module_name`.
fn no_module_named(module_name: &str) -> String {
    format!("No module named '{module_name}'")
}

/// An `ImportError` shown without carets, as CPython shows import errors.
fn import_error_without_caret(msg: String) -> RunError {
    without_caret(SimpleException::new_msg(ExcType::ImportError, msg))
}

/// Raises `exc` with its traceback line shown without carets.
fn without_caret(exc: SimpleException) -> RunError {
    RunError::Exc(ExceptionRaise {
        exc,
        instance: None,
        frame: None,
        snippet_frame: None,
        hide_caret: true,
    })
}

/// Formats a list of parameter names for error messages, matching CPython's
/// `format_missing` joining (note the Oxford comma for three or more names).
///
/// Examples:
/// - `["a"]` -> `'a'`
/// - `["a", "b"]` -> `'a' and 'b'`
/// - `["a", "b", "c"]` -> `'a', 'b', and 'c'`
fn format_param_names(names: &[&str]) -> String {
    match names.len() {
        0 => String::new(),
        1 => format!("'{}'", names[0]),
        2 => format!("'{}' and '{}'", names[0], names[1]),
        _ => {
            let last = names.last().unwrap();
            let rest: Vec<_> = names[..names.len() - 1].iter().map(|n| format!("'{n}'")).collect();
            format!("{}, and '{last}'", rest.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use monty_types::{PrintWriter, ResourceTracker};

    use super::*;
    use crate::{
        defer_drop,
        heap::{Heap, HeapReader},
        modules::copy::Memo,
        run::{CompileOptions, Executor},
        types::Class,
        value::EitherStr,
    };

    #[test]
    fn py_deep_copy_preserves_class_ref_and_refcounts() {
        let mut executor = Executor::new("pass".to_owned(), "test.py", Vec::new(), CompileOptions::default()).unwrap();
        let mut heap = Heap::new(16);
        let tracker = ResourceTracker::default();
        let mut state = executor.execution_state();

        HeapReader::with(
            &mut heap,
            &tracker,
            &mut (&mut executor, &mut state),
            |reader, (executor, state)| {
                let vm = &mut VM::new(
                    state,
                    &mut executor.tables,
                    &executor.program,
                    reader,
                    PrintWriter::Disabled,
                );
                let class = Class::new(EitherStr::new("CustomExc", vm.heap), Dict::new(), vm.heap);
                let class_id = vm.heap.allocate(HeapData::Class(Box::new(class)));
                let exc = PyException::from_parts(
                    OwnedTypeRef::Class(class_id),
                    ExcType::ValueError,
                    ExceptionArgs::OneStr("boom".to_owned()),
                );
                let exc_val = Value::Ref(vm.heap.allocate(HeapData::Exception(Box::new(exc))));
                defer_drop!(exc_val, vm);

                let mut memo = Memo::new(Value::None, vm).unwrap();
                let copied = deep_copy(exc_val, &mut memo, vm).unwrap();
                defer_drop!(copied, vm);
                memo.drop_with(vm);

                let copied_id = copied.ref_id().unwrap();
                assert_ne!(copied_id, exc_val.ref_id().unwrap());
                let HeapData::Exception(copied_exc) = vm.heap.get(copied_id) else {
                    panic!("expected Exception");
                };
                assert_eq!(copied_exc.class(), OwnedTypeRef::Class(class_id));
            },
        );
        state.clear_heap_values(&mut heap);
    }

    #[test]
    fn getattr_and_call_attr_on_class_backed_exception() {
        let mut executor = Executor::new("pass".to_owned(), "test.py", Vec::new(), CompileOptions::default()).unwrap();
        let mut heap = Heap::new(16);
        let tracker = ResourceTracker::default();
        let mut state = executor.execution_state();

        HeapReader::with(
            &mut heap,
            &tracker,
            &mut (&mut executor, &mut state),
            |reader, (executor, state)| {
                let vm = &mut VM::new(
                    state,
                    &mut executor.tables,
                    &executor.program,
                    reader,
                    PrintWriter::Disabled,
                );
                let mut ns = Dict::new();
                let key = Value::from_str("kind", vm.heap);
                let val = Value::from_str("custom", vm.heap);
                ns.set(key, val, vm).unwrap();
                let class = Class::new(EitherStr::new("CustomExc", vm.heap), ns, vm.heap);
                let class_id = vm.heap.allocate(HeapData::Class(Box::new(class)));
                let exc = PyException::from_parts(
                    OwnedTypeRef::Class(class_id),
                    ExcType::ValueError,
                    ExceptionArgs::OneStr("boom".to_owned()),
                );
                let exc_val = Value::Ref(vm.heap.allocate(HeapData::Exception(Box::new(exc))));
                defer_drop!(exc_val, vm);

                let attr_val = Value::from_str("kind", vm.heap);
                defer_drop!(attr_val, vm);
                let attr = PyStr::from_value(attr_val, vm).unwrap();
                let got = exc_val.py_getattr(&attr, vm).unwrap().require_synchronous(vm).unwrap();
                defer_drop!(got, vm);
                assert_eq!(got.as_str(vm), Some("custom"));
            },
        );
        state.clear_heap_values(&mut heap);
    }

    #[test]
    fn dumped_py_exception_decodes_legacy_shapes() {
        #[derive(serde::Serialize)]
        struct LegacyException {
            exc_type: ExcType,
            #[serde(skip_serializing_if = "Option::is_none")]
            arg: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            chain: Option<ExceptionChain>,
            #[serde(rename = "V", skip_serializing_if = "Option::is_none")]
            value: Option<Value>,
        }

        // 1. Legacy empty exception
        let empty_bytes = minicbor_serde::to_vec(&LegacyException {
            exc_type: ExcType::ValueError,
            arg: None,
            chain: None,
            value: None,
        })
        .unwrap();
        let empty_exc: PyException = minicbor_serde::from_slice(&empty_bytes).unwrap();
        assert_eq!(empty_exc.exc_type(), ExcType::ValueError);
        assert_eq!(empty_exc.class(), OwnedTypeRef::Native(Type::ValueError));
        assert!(matches!(empty_exc.args, ExceptionArgs::Empty));
        assert!(empty_exc.chain.is_none());

        // 2. Legacy string `arg` + `chain`
        let chained_bytes = minicbor_serde::to_vec(&LegacyException {
            exc_type: ExcType::RuntimeError,
            arg: Some("boom"),
            chain: Some(ExceptionChain {
                cause: None,
                context: None,
                suppress_context: true,
            }),
            value: None,
        })
        .unwrap();
        let chained_exc: PyException = minicbor_serde::from_slice(&chained_bytes).unwrap();
        assert_eq!(chained_exc.exc_type(), ExcType::RuntimeError);
        assert!(matches!(chained_exc.args, ExceptionArgs::OneStr(ref s) if s == "boom"));
        assert!(chained_exc.suppress_context());

        // 3. Legacy `StopIteration` with both `arg` and `V` prioritizes `V`
        let stop_bytes = minicbor_serde::to_vec(&LegacyException {
            exc_type: ExcType::StopIteration,
            arg: Some("done"),
            chain: None,
            value: Some(Value::Int(42)),
        })
        .unwrap();
        let stop_exc: PyException = minicbor_serde::from_slice(&stop_bytes).unwrap();
        assert_eq!(stop_exc.exc_type(), ExcType::StopIteration);
        assert!(matches!(stop_exc.args, ExceptionArgs::OneValue(Value::Int(42))));
    }
}
