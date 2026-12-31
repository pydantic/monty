//! Implementation of the `re` module.
//!
//! Provides regular expression matching operations.
//! Uses the Rust `fancy-regex` crate.
//!
//! # Supported module-level functions
//!
//! - `re.compile(pattern, flags=0)` → `re.Pattern`
//! - `re.search(pattern, string, flags=0)` → `re.Match` or `None`
//! - `re.match(pattern, string, flags=0)` → `re.Match` or `None`
//! - `re.fullmatch(pattern, string, flags=0)` → `re.Match` or `None`
//! - `re.findall(pattern, string, flags=0)` → `list`
//! - `re.sub(pattern, repl, string, count=0, flags=0)` → `str` or `bytes`
//! - `re.subn(pattern, repl, string, count=0, flags=0)` → `(str or bytes, int)`
//! - `re.split(pattern, string, maxsplit=0, flags=0)` → `list`
//! - `re.finditer(pattern, string, flags=0)` → `list` of `re.Match` (CPython: an iterator)
//! - `re.escape(pattern)` → `str` or `bytes`
//!
//! Like CPython's pure-Python `re` functions, all arguments are accepted
//! positionally or by keyword. `pattern` may be a `str`, `bytes`, or (except for
//! `escape`) an already-compiled `re.Pattern`, for which non-zero `flags` raise `ValueError`.
//! Signature errors use `#[from_args(style = def)]` so their
//! wording matches CPython's `def` binding exactly.
//!
//! # Module attributes
//!
//! - `re.NOFLAG` - no flag (value: 0)
//! - `re.IGNORECASE` / `re.I` — case-insensitive matching (value: 2)
//! - `re.MULTILINE` / `re.M` — `^`/`$` match at line boundaries (value: 8)
//! - `re.DOTALL` / `re.S` — `.` matches newlines (value: 16)
//! - `re.VERBOSE` / `re.X` — whitespace and `#` comments in the pattern are ignored (value: 64)
//! - `re.ASCII` / `re.A` — ASCII-only matching for `\w`, `\d`, `\s` (value: 256)
//! - `re.PatternError` / `re.error` — exception type for invalid patterns

use std::rc::Rc;

use ahash::RandomState;
use monty_types::ResourceTracker;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    frozen::FrozenFunction,
    heap::{ContainsHeap, DropGuard, DropWithContext, Heap},
    intern::StaticStrings,
    modules::ModuleFunctions,
    string_builder::BytesBuilder,
    types::{
        BoundedCompileError, Module, RePattern, Type,
        re_pattern::{extract_count, extract_maxsplit},
        re_text::{ReInput, ReText},
    },
    value::Value,
};

/// The loop behind `re.sub` and `Pattern.sub` with a callable `repl`: `parts` alternates the text
/// between matches with the matches, and `repl` returning `None` adds nothing, as in CPython.
/// `parts[0][:0]` is an empty `str` or `bytes`, matching the subject.
pub(crate) const SUB_SOURCE: &str = r"
def __monty_re_sub(repl, parts):
    pieces = []
    is_match = False
    for part in parts:
        if is_match:
            part = repl(part)
            if part is not None:
                pieces.append(part)
        elif part:
            pieces.append(part)
        is_match = not is_match
    return parts[0][:0].join(pieces)
";

/// [`SUB_SOURCE`] for `subn`. A separate function, so snapshots holding the compiled `sub` loop keep its signature.
pub(crate) const SUBN_SOURCE: &str = r"
def __monty_re_subn(repl, parts):
    pieces = []
    is_match = False
    replaced = 0
    for part in parts:
        if is_match:
            replaced += 1
            part = repl(part)
            if part is not None:
                pieces.append(part)
        elif part:
            pieces.append(part)
        is_match = not is_match
    return parts[0][:0].join(pieces), replaced
";

/// Python regex flag: no flag being applied.
pub(crate) const NOFLAG: u16 = 0;
/// Python regex flag: case-insensitive matching.
pub(crate) const IGNORECASE: u16 = 2;
/// Python regex flag: `^` and `$` match at line boundaries.
pub(crate) const MULTILINE: u16 = 8;
/// Python regex flag: `.` matches newlines.
pub(crate) const DOTALL: u16 = 16;
/// Python regex flag: whitespace and `#` comments outside classes are ignored.
pub(crate) const VERBOSE: u16 = 64;
/// Python regex flag: ASCII-only matching for `\w`, `\b`, `\d`, `\s`.
pub(crate) const ASCII: u16 = 256;

/// Module-level `re` functions (`re.search(pattern, string)`, …), as opposed to the
/// methods on a compiled `re.Pattern`. Uncompiled patterns go through
/// [`RePatternCache`], so repeated calls usually avoid recompiling.
#[monty_macros::explicit_discriminants(checksum = 0x7e38_f6a2_d090_fb4a)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum ReFunctions {
    /// `re.compile(pattern, flags=0)` — compile a pattern into a `re.Pattern` object.
    Compile = 0,
    /// `re.search(pattern, string, flags=0)` — find first match anywhere in the string.
    Search = 1,
    /// `re.match(pattern, string, flags=0)` — match anchored at the start.
    Match = 2,
    /// `re.fullmatch(pattern, string, flags=0)` — match the entire string.
    Fullmatch = 3,
    /// `re.findall(pattern, string, flags=0)` — return all non-overlapping matches.
    Findall = 4,
    /// `re.sub(pattern, repl, string, count=0, flags=0)` — substitute matches.
    Sub = 5,
    /// `re.split(pattern, string, maxsplit=0, flags=0)` — split string by pattern.
    Split = 6,
    /// `re.finditer(pattern, string, flags=0)` — return a list of all matches.
    Finditer = 7,
    /// `re.escape(pattern)` — escape all non-alphanumeric characters in pattern.
    Escape = 8,
    /// `re.subn(pattern, repl, string, count=0, flags=0)` — `sub`, also returning the number of replacements.
    Subn = 9,
}

/// Creates the `re` module: every [`ReFunctions`] variant plus the flag
/// constants.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Re, vm.interns);

    // Functions
    module.set_attr(
        StaticStrings::Compile,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Compile)),
        vm,
    );
    module.set_attr(
        StaticStrings::Search,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Search)),
        vm,
    );
    module.set_attr(
        StaticStrings::Match,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Match)),
        vm,
    );
    module.set_attr(
        StaticStrings::Fullmatch,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Fullmatch)),
        vm,
    );
    module.set_attr(
        StaticStrings::Findall,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Findall)),
        vm,
    );
    module.set_attr(
        StaticStrings::Sub,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Sub)),
        vm,
    );
    module.set_attr(
        StaticStrings::Split,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Split)),
        vm,
    );
    module.set_attr(
        StaticStrings::Subn,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Subn)),
        vm,
    );
    module.set_attr(
        StaticStrings::Finditer,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Finditer)),
        vm,
    );
    module.set_attr(
        StaticStrings::Escape,
        Value::ModuleFunction(ModuleFunctions::Re(ReFunctions::Escape)),
        vm,
    );

    // Flag constants
    module.set_attr(StaticStrings::NoFlag, Value::Int(i64::from(NOFLAG)), vm);
    module.set_attr(StaticStrings::Ignorecase, Value::Int(i64::from(IGNORECASE)), vm);
    module.set_attr(StaticStrings::AsciiI, Value::Int(i64::from(IGNORECASE)), vm);
    module.set_attr(StaticStrings::MultilineFlag, Value::Int(i64::from(MULTILINE)), vm);
    module.set_attr(StaticStrings::AsciiM, Value::Int(i64::from(MULTILINE)), vm);
    module.set_attr(StaticStrings::DotallFlag, Value::Int(i64::from(DOTALL)), vm);
    module.set_attr(StaticStrings::AsciiS, Value::Int(i64::from(DOTALL)), vm);
    module.set_attr(StaticStrings::VerboseFlag, Value::Int(i64::from(VERBOSE)), vm);
    module.set_attr(StaticStrings::AsciiX, Value::Int(i64::from(VERBOSE)), vm);
    module.set_attr(StaticStrings::AsciiFlag, Value::Int(i64::from(ASCII)), vm);
    module.set_attr(StaticStrings::AsciiA, Value::Int(i64::from(ASCII)), vm);

    // Exception types
    module.set_attr(StaticStrings::PatternError, Value::from(Type::RePatternError), vm);
    // `re.error` is the historical alias for `re.PatternError` (still widely used)
    module.set_attr(StaticStrings::Error, Value::from(Type::RePatternError), vm);

    // Constructed types
    module.set_attr(StaticStrings::PatternClass, Value::from(Type::RePattern), vm);
    module.set_attr(StaticStrings::MatchClass, Value::from(Type::ReMatch), vm);

    module
}

/// Dispatches a call to a `re` module function. Always `CallResult::Value` — regex
/// operations never need host involvement.
pub(super) fn call(vm: &mut VM<'_>, function: ReFunctions, args: ArgValues) -> RunResult<CallResult> {
    match function {
        ReFunctions::Compile => call_compile(vm, args).map(CallResult::Value),
        ReFunctions::Search => call_search(vm, args).map(CallResult::Value),
        ReFunctions::Match => call_match(vm, args).map(CallResult::Value),
        ReFunctions::Fullmatch => call_fullmatch(vm, args).map(CallResult::Value),
        ReFunctions::Findall => call_findall(vm, args).map(CallResult::Value),
        ReFunctions::Sub => call_sub(vm, args),
        ReFunctions::Subn => call_subn(vm, args),
        ReFunctions::Split => call_split(vm, args).map(CallResult::Value),
        ReFunctions::Finditer => call_finditer(vm, args).map(CallResult::Value),
        ReFunctions::Escape => call_escape(vm, args).map(CallResult::Value),
    }
}

/// `re.compile(pattern, flags=0)` — returns a reusable `re.Pattern`. An
/// already-compiled pattern passes through unchanged (`re.compile(p) is p`,
/// matching CPython's `_compile`).
fn call_compile(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReCompileArgs { pattern, flags } = ReCompileArgs::from_args(args, vm)?;
    match resolve_pattern(pattern, flags, vm)? {
        ResolvedPattern::Cached(compiled) => {
            Ok(Value::allocate(compiled.clone_for_python(vm.heap.tracker())?, vm.heap))
        }
        // Ownership of the extracted value transfers straight to the caller,
        // so the refcount taken at argument extraction is the caller's.
        ResolvedPattern::Heap(value) => Ok(value),
    }
}

/// `re.search(pattern, string, flags=0)` — scan for a match anywhere in the string,
/// returning a `re.Match` or `None`.
fn call_search(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReSearchArgs { pattern, string, flags } = ReSearchArgs::from_args(args, vm)?;
    defer_drop!(string, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);
    let pattern = resolved.get(vm.heap);
    pattern.search(string, pattern.subject_input(string, vm)?, vm.heap)
}

/// `re.match(pattern, string, flags=0)` — match anchored at position 0, returning a
/// `re.Match` or `None`.
fn call_match(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReMatchArgs { pattern, string, flags } = ReMatchArgs::from_args(args, vm)?;
    defer_drop!(string, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);
    let pattern = resolved.get(vm.heap);
    pattern.match_start(string, pattern.subject_input(string, vm)?, vm.heap)
}

/// `re.fullmatch(pattern, string, flags=0)` — match the whole string, returning a
/// `re.Match` or `None`.
fn call_fullmatch(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReFullmatchArgs { pattern, string, flags } = ReFullmatchArgs::from_args(args, vm)?;
    defer_drop!(string, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);
    let pattern = resolved.get(vm.heap);
    pattern.fullmatch(string, pattern.subject_input(string, vm)?, vm.heap)
}

/// `re.findall(pattern, string, flags=0)` — all non-overlapping matches, as a list of
/// strings or of tuples depending on the capture-group count (as CPython).
fn call_findall(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReFindallArgs { pattern, string, flags } = ReFindallArgs::from_args(args, vm)?;
    defer_drop!(string, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);
    let pattern = resolved.get(vm.heap);
    pattern.findall(pattern.subject_input(string, vm)?, vm.heap)
}

/// `re.sub(pattern, repl, string, count=0, flags=0)` — replace matches; `count=0`
/// replaces all.
fn call_sub(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ReSubArgs {
        pattern,
        repl,
        string,
        count,
        flags,
    } = ReSubArgs::from_args(args, vm)?;
    sub_or_subn(vm, pattern, repl, string, count, flags, false)
}

/// `re.subn(...)` — as [`call_sub`], returning `(result, replacements)`.
fn call_subn(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let ReSubnArgs {
        pattern,
        repl,
        string,
        count,
        flags,
    } = ReSubnArgs::from_args(args, vm)?;
    sub_or_subn(vm, pattern, repl, string, count, flags, true)
}

/// The pattern resolves *before* `count` is validated, so a bad pattern (or flags
/// with a compiled pattern) wins over a bad count — as in CPython, where `_compile`
/// runs before `Pattern.sub` parses its arguments.
fn sub_or_subn(
    vm: &mut VM<'_>,
    pattern: Value,
    repl: Value,
    string: Value,
    count: Option<Value>,
    flags: Value,
    subn: bool,
) -> RunResult<CallResult> {
    defer_drop!(string, vm);
    defer_drop!(repl, vm);
    // `count` must outlive `resolve_pattern`'s `?` (pattern errors win over a
    // bad count, so it cannot be extracted yet) — guard it, then `take` it out.
    defer_drop_mut!(count, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);

    let count = extract_count(count.take(), vm)?;
    let pattern = resolved.get(vm.heap);
    let step = pattern.sub_step(repl, string, count, subn, vm)?;
    finish_sub(step, repl, subn, vm)
}

/// What [`RePattern::sub_step`] leaves for [`finish_sub`].
pub(crate) enum SubStep {
    /// A completed substitution, including a negative count.
    Done(Value),
    /// Alternating subject segments and matches for the replacement callback.
    CallRepl(Value),
}

/// Run callable replacements in a frozen frame so they can suspend.
pub(crate) fn finish_sub(step: SubStep, repl: &Value, subn: bool, vm: &mut VM<'_>) -> RunResult<CallResult> {
    match step {
        SubStep::Done(result) => Ok(CallResult::Value(result)),
        SubStep::CallRepl(parts) => {
            let function = if subn {
                FrozenFunction::ReSubn
            } else {
                FrozenFunction::ReSub
            };
            vm.call_frozen_exact(function, [repl.clone_with_heap(vm.heap), parts])
        }
    }
}

/// `re.split(pattern, string, maxsplit=0, flags=0)` — split on pattern occurrences.
/// A non-zero `maxsplit` caps the splits, leaving the remainder as the final element.
fn call_split(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReSplitArgs {
        pattern,
        string,
        maxsplit,
        flags,
    } = ReSplitArgs::from_args(args, vm)?;
    defer_drop!(string, vm);
    // As in `call_sub`: `maxsplit` must survive a pattern/flags error, so
    // guard it before `resolve_pattern` and `take` it out afterwards.
    defer_drop_mut!(maxsplit, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);

    let maxsplit = extract_maxsplit(maxsplit.take(), vm)?;
    let pattern = resolved.get(vm.heap);
    pattern.split(pattern.subject_input(string, vm)?, maxsplit, vm.heap)
}

/// Argument shape for `re.sub(pattern, repl, string, count=0, flags=0)`.
///
/// `pattern` / `string` need `static_string =` overrides because the `Pattern` /
/// `String` interner entries are taken (by the `re.Pattern` class name and
/// `match.string`); the interned text is still `"pattern"` / `"string"`.
///
/// Every field is a raw `Value`: CPython's `def` binding never type-checks, so all
/// coercion happens in the body, in CPython's error order.
#[derive(FromArgs)]
#[from_args(name = "sub", style = def)]
struct ReSubArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    repl: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default)]
    count: Option<Value>,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.subn`; it differs from [`ReSubArgs`] only in the name used by errors.
#[derive(FromArgs)]
#[from_args(name = "subn", style = def)]
struct ReSubnArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    repl: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default)]
    count: Option<Value>,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.split(pattern, string, maxsplit=0, flags=0)`.
///
/// See `ReSubArgs` for why `pattern` / `string` use `static_string`.
#[derive(FromArgs)]
#[from_args(name = "split", style = def)]
struct ReSplitArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default)]
    maxsplit: Option<Value>,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.compile(pattern, flags=0)`.
#[derive(FromArgs)]
#[from_args(name = "compile", style = def)]
struct ReCompileArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.escape(pattern)`.
///
/// `pattern` stays a plain `Value`: CPython's `escape` is a str-only helper
/// whose non-str error (the `decoding to str: …` fallback) differs from the
/// pattern wording [`PatternArg`] produces.
#[derive(FromArgs)]
#[from_args(name = "escape", style = def)]
struct ReEscapeArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
}

/// Argument shape for `re.search(pattern, string, flags=0)`; `re.match`,
/// `re.fullmatch`, `re.findall`, and `re.finditer` share it under their own
/// names below (the function name is baked into each struct's errors).
///
/// See `ReSubArgs` for why `pattern` / `string` use `static_string`.
#[derive(FromArgs)]
#[from_args(name = "search", style = def)]
struct ReSearchArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.match(pattern, string, flags=0)` — see [`ReSearchArgs`].
#[derive(FromArgs)]
#[from_args(name = "match", style = def)]
struct ReMatchArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.fullmatch(pattern, string, flags=0)` — see [`ReSearchArgs`].
#[derive(FromArgs)]
#[from_args(name = "fullmatch", style = def)]
struct ReFullmatchArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.findall(pattern, string, flags=0)` — see [`ReSearchArgs`].
#[derive(FromArgs)]
#[from_args(name = "findall", style = def)]
struct ReFindallArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// Argument shape for `re.finditer(pattern, string, flags=0)` — see [`ReSearchArgs`].
#[derive(FromArgs)]
#[from_args(name = "finditer", style = def)]
struct ReFinditerArgs {
    #[from_args(static_string = "PatternAttr")]
    pattern: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default = Value::Int(0))]
    flags: Value,
}

/// The `pattern` argument for module-level `re` functions: an owned source,
/// or a compiled `re.Pattern` that CPython's `_compile` passes through.
///
/// Coerced in the function body (via [`resolve_pattern`]), not as a `FromArgs` field
/// type: CPython's `def` never type-checks, so failing at extraction would wrongly
/// preempt arity errors (`re.search(123)` must report the missing `string`).
pub(crate) enum PatternArg {
    /// A source pattern, copied out because compilation stores it.
    Source(ReText),
    /// An already-compiled `re.Pattern` heap value (ownership transferred in;
    /// dropped by [`resolve_pattern`]'s error path, `drop_with`, or the
    /// eventual consumer).
    Compiled(Value),
}

impl PatternArg {
    /// Coerces the raw `pattern` value, consuming it on every path (the
    /// `Compiled` variant transfers ownership in rather than dropping).
    fn extract(value: Value, vm: &mut VM<'_>) -> RunResult<Self> {
        let mut guard = DropGuard::new(value, vm);
        let (value, vm) = guard.as_parts();
        if let Some(input) = ReInput::from_value(value, vm) {
            vm.heap.tracker().check_allocation(input.len())?;
            let pattern = match input {
                ReInput::Str(s) => ReText::Str(s.to_owned()),
                ReInput::Bytes(b) => ReText::Bytes(b.to_vec()),
            };
            Ok(Self::Source(pattern))
        } else if value.py_type_heap(vm.heap) == Type::RePattern {
            Ok(Self::Compiled(guard.into_inner()))
        } else {
            Err(ExcType::type_error("first argument must be string or compiled pattern"))
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for PatternArg {
    fn drop_with(self, heap: &mut C) {
        if let Self::Compiled(value) = self {
            value.drop_with(heap);
        }
        // drop-lint: ignore drop PatternArg — TODO: triage refcount finding.
    }
}

/// The `flags` argument: a non-negative integer fitting `u16`, `bool` accepted as
/// 0/1. Coerced in the function body like [`PatternArg`] so arity errors win.
///
/// A non-int reports CPython's incidental `unsupported operand type(s) for &` — what
/// its `parse` raises when it first ANDs the flags — so the message matches exactly.
/// Out-of-range ints keep Monty's clearer wording (see `limitations/re.md`).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReFlags(u16);

impl ReFlags {
    /// Coerces the raw `flags` value, consuming it on every path.
    fn extract(value: Value, vm: &mut VM<'_>) -> RunResult<Self> {
        let result = match value {
            Value::Int(n) => u16::try_from(n)
                .map(Self)
                .map_err(|_| ExcType::type_error("flags must be a non-negative integer")),
            Value::Bool(b) => Ok(Self(u16::from(b))),
            _ => Err(ExcType::binary_type_error(
                "&",
                value.py_type_heap(vm.heap),
                value.py_type_name(vm),
                "int",
            )),
        };
        value.drop_with(vm);
        result
    }
}

impl ReFlags {
    /// The raw flags bits.
    fn get(self) -> u16 {
        self.0
    }
}

/// A pattern ready to run: shared out of the [`RePatternCache`], or a still-live
/// `re.Pattern` heap value (which callers keep alive with `defer_drop!`).
enum ResolvedPattern {
    /// Compiled from source and shared (`Rc`) with the pattern cache
    /// (or uncached when its compiled form exceeds [`CACHED_SIZE_LIMIT`]).
    Cached(Rc<RePattern>),
    /// A live `re.Pattern` heap value (always a `Value::Ref` to
    /// `HeapData::RePattern`, guaranteed by [`PatternArg::extract`]).
    Heap(Value),
}

impl ResolvedPattern {
    /// Borrows the compiled pattern (from the heap for the `Heap` variant).
    fn get<'a>(&'a self, heap: &'a Heap) -> &'a RePattern {
        match self {
            Self::Cached(pattern) => pattern,
            Self::Heap(value) => value
                .get_as::<RePattern>(heap)
                .expect("ResolvedPattern::Heap always points at a re.Pattern"),
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for ResolvedPattern {
    fn drop_with(self, heap: &mut C) {
        if let Self::Heap(value) = self {
            value.drop_with(heap);
        }
        // `Cached` holds only an `Rc<RePattern>` (no heap references); it drops here.
        // drop-lint: ignore drop ResolvedPattern — TODO: triage refcount finding.
    }
}

/// One slot of [`RePatternCache`]: the key hash plus the shared compiled pattern.
/// The key itself isn't stored — `RePattern` owns the source text and flags, so a
/// hash hit rechecks via [`RePattern::is_compiled_from`] instead of a second copy.
type ReCacheEntry = Option<(u64, Rc<RePattern>)>;

/// Number of cache slots. A power of two lets the hash modulo compile to a mask.
const CACHE_CAPACITY: usize = 256;

/// Approximate compile-size limit per delegated regex in a retained engine, not
/// a total per entry. Search, match and fullmatch engines can each have multiple delegates.
const CACHED_SIZE_LIMIT: usize = 64 * 1024;

/// Maximum cached source length. Each compiled variant retains its own pattern text.
const CACHED_PATTERN_LIMIT: usize = 4 * 1024;

/// Per-run cache of compiled patterns for module-level `re.*` calls, keyed on
/// `(pattern, flags)`. A non-empty retry after an empty match stays local to the scan.
/// The cache uses 5-slot linear probing, evicts the home slot when the probe is full,
/// and is not snapshotted.
///
/// The backing store is allocated lazily on first use: every VM builds a
/// `RePatternCache` but few touch `re`, and zeroing it eagerly measurably regressed
/// the setup-bound benchmarks (`add_two`, `func_call_*`).
#[derive(Default)]
pub(crate) struct RePatternCache(Option<(Box<[ReCacheEntry]>, RandomState)>);

impl RePatternCache {
    /// Returns the compiled pattern for `(pattern, flags)`, compiling and caching on
    /// a miss. Nothing is retained for a compile error, or for a pattern over
    /// [`CACHED_PATTERN_LIMIT`] / [`CACHED_SIZE_LIMIT`] — those compile uncached. The
    /// backing store is allocated here, on the first cacheable call.
    fn get_or_compile(&mut self, pattern: ReText, flags: u16, tracker: &ResourceTracker) -> RunResult<Rc<RePattern>> {
        let source = pattern.as_input();
        // Checked before the store is touched, so a run that only ever uses
        // oversized patterns never allocates the slots at all.
        if source.len() > CACHED_PATTERN_LIMIT {
            return Ok(Rc::new(RePattern::compile(pattern, flags, tracker)?));
        }

        let (entries, hash_builder) = self
            .0
            .get_or_insert_with(|| (vec![None; CACHE_CAPACITY].into_boxed_slice(), RandomState::default()));

        let hash = hash_builder.hash_one((source, flags));
        // `hash % CACHE_CAPACITY` is < CACHE_CAPACITY, so it always fits usize.
        let hash_index = usize::try_from(hash % CACHE_CAPACITY as u64).expect("index < CACHE_CAPACITY");

        // Probe up to 5 contiguous slots for a match, remembering the first
        // empty slot to fill on a miss.
        let mut empty_slot = None;
        for index in hash_index..hash_index + 5 {
            match entries.get(index) {
                Some(Some((entry_hash, compiled))) => {
                    if *entry_hash == hash && compiled.is_compiled_from(source, flags) {
                        return Ok(Rc::clone(compiled));
                    }
                }
                // First empty slot — a miss lands here.
                Some(None) => {
                    empty_slot = Some(index);
                    break;
                }
                // Ran past the end of the array.
                None => break,
            }
        }

        // A pattern that exceeds the delegate limit still works at the engine's defaults,
        // but it does not enter the cache.
        let compiled = match RePattern::compile_bounded(pattern.clone(), flags, CACHED_SIZE_LIMIT, tracker) {
            Ok(compiled) => compiled,
            Err(BoundedCompileError::TooBig) => {
                return Ok(Rc::new(RePattern::compile(pattern, flags, tracker)?));
            }
            Err(BoundedCompileError::Invalid(err)) => return Err(err),
        };

        // Fill the empty slot, else evict `hash_index` (LRU-on-collision) when
        // every probed slot was occupied.
        let compiled = Rc::new(compiled);
        let slot = empty_slot.unwrap_or(hash_index);
        entries[slot] = Some((hash, Rc::clone(&compiled)));
        Ok(compiled)
    }
}

/// Coerces the raw `pattern` / `flags` values under CPython's `_compile` rules:
/// string patterns compile with the given flags; compiled patterns pass through but
/// reject non-zero flags with CPython's `ValueError`.
///
/// Runs after `from_args` has bound the signature, in CPython's order: pattern type,
/// flags type, compiled-pattern flags rejection, then compilation.
fn resolve_pattern(pattern: Value, flags: Value, vm: &mut VM<'_>) -> RunResult<ResolvedPattern> {
    // Sequential hand-rolled cleanup: each coercion consumes its value, so on
    // failure only the *other*, not-yet-consumed value needs dropping.
    let pattern = match PatternArg::extract(pattern, vm) {
        Ok(pattern) => pattern,
        Err(e) => {
            flags.drop_with(vm);
            return Err(e);
        }
    };
    let flags = match ReFlags::extract(flags, vm) {
        Ok(flags) => flags,
        Err(e) => {
            pattern.drop_with(vm);
            return Err(e);
        }
    };
    match pattern {
        PatternArg::Source(pattern) => Ok(ResolvedPattern::Cached(vm.re_pattern_cache.get_or_compile(
            pattern,
            flags.get(),
            vm.heap.tracker(),
        )?)),
        PatternArg::Compiled(value) => {
            if flags.get() == 0 {
                Ok(ResolvedPattern::Heap(value))
            } else {
                value.drop_with(vm);
                Err(ExcType::value_error(
                    "cannot process flags argument with a compiled pattern",
                ))
            }
        }
    }
}

/// `re.finditer(pattern, string, flags=0)` — return all matches as a list.
///
/// Eagerly collected rather than CPython's lazy iterator: `for m in re.finditer(...)`
/// works, but `next()` on the result raises and it can be iterated twice (see
/// `limitations/re.md`).
fn call_finditer(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReFinditerArgs { pattern, string, flags } = ReFinditerArgs::from_args(args, vm)?;
    defer_drop!(string, vm);
    let resolved = resolve_pattern(pattern, flags, vm)?;
    defer_drop!(resolved, vm);
    let pattern = resolved.get(vm.heap);
    pattern.finditer(string, pattern.subject_input(string, vm)?, vm.heap)
}

/// `re.escape(pattern)` — backslash-escape regex metacharacters and whitespace,
/// matching CPython 3.7+: `\t \n \v \f \r   # $ & ( ) * + - . ? [ \ ] ^ { | } ~`
fn call_escape(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ReEscapeArgs { pattern } = ReEscapeArgs::from_args(args, vm)?;
    defer_drop!(pattern, vm);
    let input = ReInput::from_subject(pattern, vm)
        .ok_or_else(|| ExcType::type_error_decoding_need_bytes(pattern.py_type_name(vm)))?;
    let bytes = input.as_bytes();
    let escapes = bytes.iter().filter(|&&b| should_escape(b)).count();
    if escapes == 0 {
        return input.unchanged_result(pattern, vm.heap);
    }
    let mut result = BytesBuilder::with_capacity(bytes.len().saturating_add(escapes), vm.heap.tracker())?;
    for &b in bytes {
        if should_escape(b) {
            result.push_slice(b"\\")?;
        }
        result.push_slice(&[b])?;
    }
    Ok(input.output_value(result.finish(), vm.heap))
}

/// CPython's `_special_chars_map`; all escaped characters are ASCII.
fn should_escape(b: u8) -> bool {
    b"\t\n\x0b\x0c\r #$&()*+-.?[\\]^{|}~".contains(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts the occupied slots in the cache (0 while unallocated).
    fn occupied(cache: &RePatternCache) -> usize {
        cache
            .0
            .as_ref()
            .map_or(0, |(entries, _)| entries.iter().filter(|e| e.is_some()).count())
    }

    fn compile_text(cache: &mut RePatternCache, pattern: &str, flags: u16) -> RunResult<Rc<RePattern>> {
        cache.get_or_compile(ReText::Str(pattern.to_owned()), flags, &ResourceTracker::default())
    }

    #[test]
    fn hit_shares_one_entry() {
        let mut cache = RePatternCache::default();
        let first = compile_text(&mut cache, r"\s+", 0).unwrap();
        let second = compile_text(&mut cache, r"\s+", 0).unwrap();
        // A hit returns the *same* compiled pattern, not a recompile.
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(occupied(&cache), 1);
    }

    #[test]
    fn flags_key_the_entry() {
        let mut cache = RePatternCache::default();
        let plain = compile_text(&mut cache, "abc", 0).unwrap();
        let ignorecase = compile_text(&mut cache, "abc", IGNORECASE).unwrap();
        // Same pattern text but different flags are distinct entries.
        assert!(!Rc::ptr_eq(&plain, &ignorecase));
        assert_eq!(occupied(&cache), 2);
    }

    #[test]
    fn compile_error_caches_nothing() {
        let mut cache = RePatternCache::default();
        // Unbalanced parenthesis fails to compile.
        assert!(compile_text(&mut cache, "(", 0).is_err());
        assert_eq!(occupied(&cache), 0);
    }

    /// A counted repeat that expands far past [`CACHED_SIZE_LIMIT`] in the
    /// delegated regex compiler while still compiling fine at default limits.
    const OVERSIZE_PATTERN: &str = "a{5000}";

    #[test]
    fn oversize_pattern_compiles_but_is_not_retained() {
        let mut cache = RePatternCache::default();
        let first = compile_text(&mut cache, OVERSIZE_PATTERN, 0).unwrap();
        let second = compile_text(&mut cache, OVERSIZE_PATTERN, 0).unwrap();
        // Both calls succeed but nothing is retained: each call recompiles.
        assert!(!Rc::ptr_eq(&first, &second));
        assert_eq!(occupied(&cache), 0);
    }

    #[test]
    fn oversize_pattern_does_not_disturb_cached_entries() {
        let mut cache = RePatternCache::default();
        let small = compile_text(&mut cache, "abc", 0).unwrap();
        compile_text(&mut cache, OVERSIZE_PATTERN, 0).unwrap();
        let again = compile_text(&mut cache, "abc", 0).unwrap();
        // The small pattern's entry survives the uncached oversize compile.
        assert!(Rc::ptr_eq(&small, &again));
        assert_eq!(occupied(&cache), 1);
    }

    /// A pattern whose source is far past [`CACHED_PATTERN_LIMIT`] but whose
    /// compiled form is tiny: `(?x)` verbose mode discards everything from `#`
    /// to the newline, so this is just `a`.
    fn long_source_pattern() -> String {
        format!("(?x)a#{}\n", "z".repeat(CACHED_PATTERN_LIMIT))
    }

    #[test]
    fn long_source_pattern_compiles_but_is_not_retained() {
        let mut cache = RePatternCache::default();
        let pattern = long_source_pattern();
        let first = compile_text(&mut cache, &pattern, 0).unwrap();
        let second = compile_text(&mut cache, &pattern, 0).unwrap();
        // Both calls succeed but nothing is retained: each call recompiles.
        assert!(!Rc::ptr_eq(&first, &second));
        assert_eq!(occupied(&cache), 0);
    }

    #[test]
    fn long_source_pattern_does_not_disturb_cached_entries() {
        let mut cache = RePatternCache::default();
        let small = compile_text(&mut cache, "abc", 0).unwrap();
        compile_text(&mut cache, &long_source_pattern(), 0).unwrap();
        let again = compile_text(&mut cache, "abc", 0).unwrap();
        // The small pattern's entry survives the uncached long-source compile.
        assert!(Rc::ptr_eq(&small, &again));
        assert_eq!(occupied(&cache), 1);
    }

    #[test]
    fn occupancy_is_bounded_by_capacity() {
        let mut cache = RePatternCache::default();
        // Far more distinct patterns than slots: LRU-on-collision must keep
        // the occupied count hard-bounded rather than growing unboundedly.
        for i in 0..CACHE_CAPACITY * 4 {
            compile_text(&mut cache, &format!("pat{i}"), 0).unwrap();
        }
        assert!(occupied(&cache) <= CACHE_CAPACITY);
    }
}
