//! Implementation of the `open()` builtin.
//!
//! `open()` itself allocates no heap object. It validates its arguments and
//! yields an [`OsFunction::Open`] OS call; the host performs the open-time
//! effect (truncate / create / existence-check) and returns a
//! [`MontyNode::FileHandle`](monty_types::MontyNode::FileHandle), which the
//! resume path converts into the heap [`OpenFile`](crate::types::OpenFile)
//! wrapper and attaches the original filename, `errors` and `newline` settings. `read()`/`write()` use the host's
//! returned path for full-file OS calls, so filesystem access remains behind `OsFunction`.

use std::str;

use monty_types::{MontyPath, OpenCallArgs, OsFunctionCall};

use crate::{
    args::{ArgValues, FromArgs, StrArg},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    os_dispatch::{PostConversionEffect, value_as_path_str},
    py_value::PyValue,
    types::{
        PyTrait, Type,
        file::{FileMode, FileName, extract_str_payload},
    },
    value::Value,
};

/// Opens a file for reading, writing, or appending.
///
/// The host performs open-time validation and creation, then returns a file handle.
/// The resume effect preserves the supplied filename for `.name` and `repr()`;
/// subsequent I/O uses the handle's path, independent of later directory changes.
pub(crate) fn builtin_open(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let OpenArgs {
        file,
        mode,
        buffering,
        encoding,
        errors,
        newline,
        closefd,
        opener,
    } = OpenArgs::from_args(args, vm)?;

    // `file` and the unsupported kwargs are raw `Value`s; `mode` holds a
    // borrowed str — all need cleanup on every path.
    defer_drop!(file, vm);
    defer_drop!(mode, vm);
    defer_drop!(buffering, vm);
    defer_drop!(encoding, vm);
    defer_drop!(errors, vm);
    defer_drop!(newline, vm);
    defer_drop!(closefd, vm);
    defer_drop!(opener, vm);

    // Match Argument Clinic's left-to-right C-string conversion (including NUL rejection)
    // and reject non-default values for kwargs Monty does not model (`buffering`, `closefd`, `opener`).
    let mode_str = mode.as_ref().map_or("r", |m| m.as_str(vm));
    if mode_str.contains('\0') {
        return Err(ExcType::value_error("embedded null character"));
    }
    validate_ignored_open_kwarg("buffering", buffering)?;
    let encoding = str_or_none_argument("encoding", encoding, vm)?;
    let errors = str_or_none_argument("errors", errors, vm)?;
    let newline = str_or_none_argument("newline", newline, vm)?;
    validate_ignored_open_kwarg("closefd", closefd)?;
    validate_ignored_open_kwarg("opener", opener)?;

    let path = extract_path_string(file, vm)?;
    // Parse here purely to reject malformed modes before the OS round-trip;
    // the file wrapper itself is built from the host's returned FileHandle.
    let file_mode = mode_str
        .parse::<FileMode>()
        .map_err(|e| RunError::from(SimpleException::new_msg(ExcType::ValueError, e)))?;
    // Match CPython's check order (`encoding`, `errors`, `newline`) before opening,
    // then restrict text `encoding` to the UTF-8 spellings Monty honours.
    if file_mode.is_binary() {
        if encoding.is_some() {
            return Err(ExcType::value_error("binary mode doesn't take an encoding argument"));
        }
        if errors.is_some() {
            return Err(ExcType::value_error("binary mode doesn't take an errors argument"));
        }
        if newline.is_some() {
            return Err(ExcType::value_error("binary mode doesn't take a newline argument"));
        }
    } else if let Some(enc) = encoding.as_deref()
        && !is_supported_text_encoding(enc)
    {
        return Err(ExcType::type_error("'encoding' argument is not yet supported"));
    }
    if vm.env.legacy_binary_writes && matches!(file_mode, FileMode::WriteUpdate(true)) {
        return Err(ExcType::not_implemented("binary update mode requires positional filesystem writes").into());
    }

    let name = if file.py_type(vm) == Type::Bytes {
        FileName::Bytes(path.as_bytes().to_vec())
    } else {
        FileName::Str(path.clone())
    };
    Ok(CallResult::OsCallWithEffect {
        call: OsFunctionCall::Open(OpenCallArgs {
            path: MontyPath::new(path),
            mode: file_mode,
        }),
        effect: PostConversionEffect::OpenName { name, errors, newline }.into(),
    })
}

/// Argument shape for `open(file, mode='r', buffering=-1, encoding=None,
/// errors=None, newline=None, closefd=True, opener=None)`.
///
/// `mode` is a zero-copy [`StrArg`] (absent → `"r"`) so wrong-type errors
/// flow through the macro's `bad_arg_named` path and match CPython's
/// `open() argument 'mode' must be str, not …` wording verbatim, without
/// copying the mode string. The other kwargs stay as raw `Value`
/// because they have monty-specific validation (`validate_ignored_open_kwarg`)
/// that the macro doesn't model — Monty rejects any *non-default* value to
/// avoid silently dropping semantics it doesn't honour (e.g. `buffering=0`,
/// `opener=my_opener`); `errors` and `newline` are honoured and extracted by
/// `str_or_none_argument`. `file` is also raw because `open()`'s file-path
/// error wording (`expected str, bytes or os.PathLike object, not …`) doesn't
/// follow the `_PyArg_BadArgument` shape that `bad_arg_named` emits.
#[derive(FromArgs)]
#[from_args(name = "open", bad_arg_named)]
struct OpenArgs {
    file: Value,
    #[from_args(default)]
    mode: Option<StrArg>,
    #[from_args(default = Value::Int(-1))]
    buffering: Value,
    #[from_args(default = Value::None)]
    encoding: Value,
    #[from_args(default = Value::None)]
    errors: Value,
    #[from_args(default = Value::None)]
    newline: Value,
    #[from_args(default = Value::Bool(true))]
    closefd: Value,
    #[from_args(default = Value::None)]
    opener: Value,
}

/// Extracts a path string accepted by `open()`.
///
/// Accepts `str` (interned or heap), `bytes` (UTF-8 decoded), `PurePosixPath`
/// and `os.DirEntry`. The error message mentions `os.PathLike` to match
/// CPython, even though full PathLike support is limited to the variants
/// listed above.
fn extract_path_string(value: &Value, vm: &VM<'_>) -> RunResult<String> {
    let path = match value.py_value(vm) {
        PyValue::Str(text) => Some(text.as_str(vm).to_owned()),
        PyValue::Bytes(bytes) => decode_utf8_path(bytes.as_slice(vm))?.map(str::to_owned),
        _ => value_as_path_str(value, vm.heap, vm.interns).map(str::to_owned),
    };
    path.ok_or_else(|| path_type_error(value, vm))
}

/// Decodes a byte path as strict UTF-8, raising `UnicodeDecodeError` on
/// invalid input.
///
/// # Divergence from CPython
///
/// CPython routes `bytes` paths through `os.fsdecode`, which on most hosts
/// uses UTF-8 with PEP 383 `surrogateescape` — invalid bytes become lone
/// surrogates `U+DC80`–`U+DCFF` so they round-trip back to the original
/// byte sequence. Monty rejects non-UTF-8 paths outright instead.
///
/// The choice is deliberate, not a "not yet implemented" gap:
///
/// 1. **Rust's `String` is strictly valid UTF-8.** Lone surrogates are not
///    Unicode scalar values, so they cannot live in a `String` without
///    `unsafe` code (or a parallel `Vec<u8>` path representation, which
///    would require refactoring `Path`, mount dispatch, and the host
///    boundary — see `crates/monty/src/types/path.rs`).
/// 2. **Monty paths are virtual POSIX strings**, not host-OS filenames.
///    The mount table maps them to real host paths only at the boundary;
///    there is no meaningful "filesystem encoding" to apply inside the
///    sandbox.
/// 3. **Hard rejection is predictable.** A lossy fallback (e.g.
///    `from_utf8_lossy`'s `U+FFFD` replacement) would not round-trip and
///    could silently re-route an `open()` call to a different file than
///    the caller asked for.
///
/// See `limitations/open.md` for the user-facing description.
fn decode_utf8_path(bytes: &[u8]) -> RunResult<Option<&str>> {
    match str::from_utf8(bytes) {
        Ok(s) => Ok(Some(s)),
        Err(_) => Err(SimpleException::new_msg(ExcType::UnicodeDecodeError, "can't decode bytes path as UTF-8").into()),
    }
}

/// Extracts a `str | None` argument (`encoding`, `errors` or `newline`), matching
/// Argument Clinic's C-string converter: non-`str` raises `TypeError` and embedded NUL
/// raises `ValueError: embedded null character` before opening or truncating.
fn str_or_none_argument(name: &str, value: &Value, vm: &VM<'_>) -> RunResult<Option<String>> {
    if matches!(value, Value::None) {
        Ok(None)
    } else {
        let s = extract_str_payload(value, vm).ok_or_else(|| kwarg_type_error(name, value, vm))?;
        if s.contains('\0') {
            Err(ExcType::value_error("embedded null character"))
        } else {
            Ok(Some(s))
        }
    }
}

/// Whether `enc` names Monty's UTF-8 text encoding (`"utf-8"`, `"utf8"` or `"locale"`).
fn is_supported_text_encoding(enc: &str) -> bool {
    enc.eq_ignore_ascii_case("utf-8") || enc.eq_ignore_ascii_case("utf8") || enc == "locale"
}

/// Validates `open()` kwargs that Monty does not honor (`buffering`, `closefd`, `opener`).
/// Non-default values raise `TypeError: '<name>' argument is not yet supported`.
fn validate_ignored_open_kwarg(name: &str, value: &Value) -> Result<(), RunError> {
    let is_default = match name {
        // CPython default is -1 (sentinel for "interpreter picks the buffer size").
        "buffering" => matches!(value, Value::Int(-1)),
        // CPython default is True; False requires int-fd open semantics Monty does not model.
        "closefd" => matches!(value, Value::Bool(true)),
        // CPython default is None; a custom opener would run host-side code.
        "opener" => matches!(value, Value::None),
        _ => unreachable!("validated open keyword name"),
    };
    if is_default {
        Ok(())
    } else {
        Err(ExcType::type_error(format!("'{name}' argument is not yet supported")))
    }
}

/// Creates the path type error used by `open()`.
fn path_type_error(value: &Value, vm: &VM<'_>) -> RunError {
    ExcType::type_error_fspath(&value.py_type_name(vm))
}

/// The argument-clinic `TypeError` for a str-or-None `open()` kwarg of the wrong type.
fn kwarg_type_error(name: &str, value: &Value, vm: &VM<'_>) -> RunError {
    ExcType::type_error(format!(
        "open() argument '{name}' must be str or None, not {}",
        value.py_type(vm).cpython_arg_name(vm.heap, vm.interns)
    ))
}
