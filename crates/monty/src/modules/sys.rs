//! Implementation of the `sys` module.
//!
//! `sys` is attribute-only in production builds: every name below is a
//! constant fixed at module creation, since the sandbox has no interpreter
//! state a program is allowed to reach. What Monty exposes is limited to
//! values that are true *of Monty* — the Python version it targets, the
//! properties of the `f64` it stores floats in, the Unicode range, and the
//! fact that it has no install tree, no `__pycache__` and no command line.
//! Structseqs describing CPython's C implementation (`int_info`,
//! `thread_info`) are deliberately absent rather than fabricated; see
//! `limitations/sys.md`.
//!
//! Under the `test-hooks` feature one callable is also exposed:
//! - `setrecursionlimit(n)`: tighten the active recursion ceiling so fixtures
//!   can simulate Monty's lower default depth on CPython too. Only allows
//!   *lowering* the host-configured ceiling — see [`SysFunctions`].

use smallvec::SmallVec;

#[cfg(feature = "test-hooks")]
use crate::{
    args::ArgValues,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    modules::ModuleFunctions,
};
use crate::{
    bytecode::VM,
    intern::StaticStrings,
    modules::StandardLib,
    types::{List, Module, NamedTuple, allocate_tuple, long_int::INT_MAX_STR_DIGITS},
    value::{EitherStr, Marker, Value},
};

/// `sys.hexversion` for the version Monty reports: `3.14.0` final, encoded as
/// CPython encodes it — `major << 24 | minor << 16 | micro << 8 | level << 4 | serial`.
const MONTY_HEXVERSION: i64 = 0x030E_00F0;

/// `sys.api_version` — the CPython 3.14 C API version.
///
/// Monty has no C API; the number is reported so version-gated code reads the
/// value it expects from the Python version Monty targets.
const CPYTHON_API_VERSION: i64 = 1013;

/// `sys.maxsize`, pinned to the 64-bit value rather than the host's `isize::MAX`.
///
/// Monty behaves identically on every target, including 32-bit wasm where the
/// real container ceiling is lower — and resource limits bind long before either.
const MAXSIZE: i64 = i64::MAX;

/// `sys.maxunicode` — the largest code point, `U+10FFFF`.
const MAXUNICODE: i64 = 0x0010_FFFF;

/// Functions exposed by the `sys` module under the `test-hooks` feature.
///
/// Production builds keep `sys` attribute-only; this enum exists so fixtures
/// (and only fixtures) can call back into Monty internals that production
/// sandbox code must never reach.
#[cfg(feature = "test-hooks")]
#[monty_macros::explicit_discriminants(checksum = 0x93cf_5b81_e7e9_9376)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
#[strum(serialize_all = "lowercase")]
pub(crate) enum SysFunctions {
    /// `sys.setrecursionlimit(n)` — tightens the live recursion ceiling to
    /// `n`. Only allows lowering; attempting to raise raises `ValueError`.
    Setrecursionlimit = 0,
}

/// Creates the `sys` module.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Sys, vm.interns);

    // Interpreter identity. `platform` is "monty" rather than the host OS, which
    // the sandbox never reveals.
    module.set_attr(
        StaticStrings::Platform,
        Value::InternString(vm.interns.intern_static(StaticStrings::Monty)),
        vm,
    );
    module.set_attr(
        StaticStrings::Version,
        Value::InternString(vm.interns.intern_static(StaticStrings::MontyVersionString)),
        vm,
    );
    module.set_attr(StaticStrings::VersionInfo, version_info(vm), vm);
    module.set_attr(StaticStrings::Hexversion, Value::Int(MONTY_HEXVERSION), vm);
    module.set_attr(StaticStrings::ApiVersion, Value::Int(CPYTHON_API_VERSION), vm);
    module.set_attr(
        StaticStrings::Copyright,
        Value::InternString(vm.interns.intern_static(StaticStrings::MontyCopyright)),
        vm,
    );
    module.set_attr(StaticStrings::BuiltinModuleNames, builtin_module_names(vm), vm);
    module.set_attr(StaticStrings::Argv, argv(vm), vm);

    // Numeric and text limits of the value representations Monty actually uses.
    module.set_attr(StaticStrings::Maxsize, Value::Int(MAXSIZE), vm);
    module.set_attr(StaticStrings::Maxunicode, Value::Int(MAXUNICODE), vm);
    module.set_attr(
        StaticStrings::Byteorder,
        Value::InternString(vm.interns.intern_static(StaticStrings::Little)),
        vm,
    );
    module.set_attr(StaticStrings::FloatInfo, float_info(vm), vm);
    module.set_attr(StaticStrings::HashInfo, hash_info(vm), vm);
    module.set_attr(
        StaticStrings::FloatReprStyle,
        Value::InternString(vm.interns.intern_static(StaticStrings::Short)),
        vm,
    );

    // The sandbox has no install tree, no bytecode cache and no ABI. CPython
    // documents the empty string for a path it cannot determine, so these report
    // "unknown" instead of raising; `prefix == base_prefix` also answers the
    // usual "am I in a virtualenv?" test correctly.
    module.set_attr(
        StaticStrings::Executable,
        Value::InternString(vm.interns.intern_static(StaticStrings::EmptyString)),
        vm,
    );
    module.set_attr(
        StaticStrings::Prefix,
        Value::InternString(vm.interns.intern_static(StaticStrings::EmptyString)),
        vm,
    );
    module.set_attr(
        StaticStrings::ExecPrefix,
        Value::InternString(vm.interns.intern_static(StaticStrings::EmptyString)),
        vm,
    );
    module.set_attr(
        StaticStrings::BasePrefix,
        Value::InternString(vm.interns.intern_static(StaticStrings::EmptyString)),
        vm,
    );
    module.set_attr(
        StaticStrings::BaseExecPrefix,
        Value::InternString(vm.interns.intern_static(StaticStrings::EmptyString)),
        vm,
    );
    module.set_attr(
        StaticStrings::Platlibdir,
        Value::InternString(vm.interns.intern_static(StaticStrings::Lib)),
        vm,
    );
    module.set_attr(
        StaticStrings::Abiflags,
        Value::InternString(vm.interns.intern_static(StaticStrings::EmptyString)),
        vm,
    );
    module.set_attr(StaticStrings::DontWriteBytecode, Value::Bool(true), vm);
    module.set_attr(StaticStrings::PycachePrefix, Value::None, vm);
    module.set_attr(StaticStrings::Flags, flags(vm), vm);

    module.set_attr(StaticStrings::Stdin, Value::None, vm);
    module.set_attr(StaticStrings::DunderStdin, Value::None, vm);

    // sys.stdout / sys.stderr - markers for standard output/error
    module.set_attr(StaticStrings::Stdout, Value::Marker(Marker(StaticStrings::Stdout)), vm);
    module.set_attr(StaticStrings::Stderr, Value::Marker(Marker(StaticStrings::Stderr)), vm);

    // Test-only callables — see the module-level docs and the
    // [`test-hooks`] feature gate.
    #[cfg(feature = "test-hooks")]
    module.set_attr(
        StaticStrings::Setrecursionlimit,
        Value::ModuleFunction(ModuleFunctions::Sys(SysFunctions::Setrecursionlimit)),
        vm,
    );

    module
}

/// Builds `sys.version_info`: `(major=3, minor=14, micro=0, releaselevel='final', serial=0)`.
fn version_info(vm: &VM<'_>) -> Value {
    let named_tuple = NamedTuple::new(
        EitherStr::Interned(vm.interns.intern_static(StaticStrings::SysVersionInfo)),
        vec![
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Major)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Minor)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Micro)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Releaselevel)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Serial)),
        ],
        vec![
            Value::Int(3),
            Value::Int(14),
            Value::Int(0),
            Value::InternString(vm.interns.intern_static(StaticStrings::Final)),
            Value::Int(0),
        ],
    );
    Value::allocate(named_tuple, vm.heap)
}

/// Builds `sys.argv`, holding the script name and nothing else.
///
/// Monty runs no command line, so there are no arguments after `argv[0]`;
/// host-supplied ones are not wired up yet. The name is the script's final
/// path component, the same basis as `__file__`, so a host path never reaches
/// the sandbox. Like CPython's, the list is mutable — but Monty builds a fresh
/// module per `import`, so edits do not survive one (see
/// `limitations/modules.md`).
fn argv(vm: &VM<'_>) -> Value {
    let script = Value::from_str(vm.env.script_basename(), vm.heap);
    Value::allocate(List::new(vec![script]), vm.heap)
}

/// Builds `sys.float_info` from Rust's `f64` constants.
///
/// Monty stores every float as an `f64`, so each field is the IEEE 754
/// binary64 property CPython reports for its own C `double`. `rounds` is `1`,
/// the `FLT_ROUNDS` code for round-to-nearest, which is the only mode Monty
/// can be in — nothing in the sandbox can change the rounding direction.
fn float_info(vm: &VM<'_>) -> Value {
    let named_tuple = NamedTuple::new(
        EitherStr::Interned(vm.interns.intern_static(StaticStrings::SysFloatInfo)),
        vec![
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Max)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::MaxExp)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Max10Exp)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Min)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::MinExp)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Min10Exp)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Dig)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::MantDig)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Epsilon)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Radix)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Rounds)),
        ],
        vec![
            Value::Float(f64::MAX),
            Value::Int(i64::from(f64::MAX_EXP)),
            Value::Int(i64::from(f64::MAX_10_EXP)),
            Value::Float(f64::MIN_POSITIVE),
            Value::Int(i64::from(f64::MIN_EXP)),
            Value::Int(i64::from(f64::MIN_10_EXP)),
            Value::Int(i64::from(f64::DIGITS)),
            Value::Int(i64::from(f64::MANTISSA_DIGITS)),
            Value::Float(f64::EPSILON),
            Value::Int(i64::from(f64::RADIX)),
            Value::Int(1),
        ],
    );
    Value::allocate(named_tuple, vm.heap)
}

/// Builds `sys.hash_info` describing Python's 64-bit numeric hashing parameters.
///
/// Modulus is $P = 2^{61}-1$, width is 64 bits, inf is 314159, and the default algorithm
/// is siphash13. Monty's internal hash algorithms diverge for strings and containers,
/// but numeric constants are exposed for standard library compatibility.
fn hash_info(vm: &VM<'_>) -> Value {
    let named_tuple = NamedTuple::new(
        EitherStr::Interned(vm.interns.intern_static(StaticStrings::SysHashInfo)),
        vec![
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Width)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Modulus)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::MathInf)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::MathNan)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Imag)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Algorithm)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::HashBits)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::SeedBits)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Cutoff)),
        ],
        vec![
            Value::Int(64),
            Value::Int((1_i64 << 61) - 1),
            Value::Int(314_159),
            Value::Int(0),
            Value::Int(1_000_003),
            Value::InternString(vm.interns.intern_static(StaticStrings::Siphash13)),
            Value::Int(64),
            Value::Int(128),
            Value::Int(0),
        ],
    );
    Value::allocate(named_tuple, vm.heap)
}

/// Builds `sys.flags` — the switches the interpreter was started with.
///
/// Monty is started with none, so every switch reads `0`/`False`. Two fields
/// are not merely "unset" but describe the sandbox: `dont_write_bytecode` is
/// `1` to agree with `sys.dont_write_bytecode`, and `hash_randomization` is
/// `0` because Monty seeds no hashes. `int_max_str_digits` reports the limit
/// Monty actually enforces, though it has no `sys.set_int_max_str_digits` to
/// change it.
fn flags(vm: &VM<'_>) -> Value {
    let named_tuple = NamedTuple::new(
        EitherStr::Interned(vm.interns.intern_static(StaticStrings::SysFlags)),
        vec![
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Debug)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Inspect)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Interactive)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Optimize)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::DontWriteBytecode)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::NoUserSite)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::NoSite)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::IgnoreEnvironment)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Verbose)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::BytesWarning)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Quiet)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::HashRandomization)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Isolated)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::DevMode)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::Utf8Mode)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::WarnDefaultEncoding)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::SafePath)),
            EitherStr::Interned(vm.interns.intern_static(StaticStrings::IntMaxStrDigits)),
        ],
        vec![
            Value::Int(0),      // debug
            Value::Int(0),      // inspect
            Value::Int(0),      // interactive
            Value::Int(0),      // optimize
            Value::Int(1),      // dont_write_bytecode
            Value::Int(0),      // no_user_site
            Value::Int(0),      // no_site
            Value::Int(0),      // ignore_environment
            Value::Int(0),      // verbose
            Value::Int(0),      // bytes_warning
            Value::Int(0),      // quiet
            Value::Int(0),      // hash_randomization
            Value::Int(0),      // isolated
            Value::Bool(false), // dev_mode
            Value::Int(0),      // utf8_mode
            Value::Int(0),      // warn_default_encoding
            Value::Bool(false), // safe_path
            int_max_str_digits(),
        ],
    );
    Value::allocate(named_tuple, vm.heap)
}

/// `sys.flags.int_max_str_digits`, widened from the limit the runtime enforces.
fn int_max_str_digits() -> Value {
    i64::try_from(INT_MAX_STR_DIGITS).map_or(Value::Int(i64::MAX), Value::Int)
}

/// Lists built-in imports from the same registry used by the import opcode.
fn builtin_module_names(vm: &VM<'_>) -> Value {
    let mut names: SmallVec<[&str; 32]> = StandardLib::names().collect();
    names.sort_unstable();

    let values = names.into_iter().map(|name| Value::from_str(name, vm.heap)).collect();
    allocate_tuple(values, vm.heap)
}

/// Dispatches a `sys` module function call.
///
/// Only present under the `test-hooks` feature — production builds register
/// no callables on the `sys` module, so this dispatcher would have nothing
/// to do.
#[cfg(feature = "test-hooks")]
pub(super) fn call(vm: &mut VM<'_>, function: SysFunctions, args: ArgValues) -> RunResult<Value> {
    match function {
        SysFunctions::Setrecursionlimit => setrecursionlimit(vm, args),
    }
}

/// `sys.setrecursionlimit(n)` — tightens the live recursion ceiling.
///
/// Differs from CPython in one safety-critical way: the limit may only be
/// *lowered*, never raised. Sandboxed code raising the ceiling would let it
/// escape the host-configured depth bound that protects the Rust call stack
/// from overflow inside recursive type machinery (repr, eq, hash, json
/// dump, etc.). Attempts to raise raise `ValueError` with a message
/// pointing at the current cap.
#[cfg(feature = "test-hooks")]
fn setrecursionlimit(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let arg = args.get_one_arg("sys.setrecursionlimit", vm.heap)?;
    let Value::Int(limit) = arg else {
        arg.drop_with(vm);
        return Err(ExcType::type_error("sys.setrecursionlimit() argument must be int"));
    };
    let Ok(new_limit) = usize::try_from(limit) else {
        return Err(ExcType::value_error("recursion limit must be greater or equal than 1"));
    };
    if new_limit == 0 {
        return Err(ExcType::value_error("recursion limit must be greater or equal than 1"));
    }
    match vm.heap.tracker.lower_recursion_limit(new_limit) {
        Ok(()) => Ok(Value::None),
        Err(current) => Err(ExcType::value_error(format!(
            "sys.setrecursionlimit: cannot raise above current limit {current} (sandbox only allows lowering)"
        ))),
    }
}
