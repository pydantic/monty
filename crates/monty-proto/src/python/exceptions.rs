//! Conversion between Monty's `MontyException`/`ExcType` and native Python
//! exceptions, in both directions.
//!
//! `exc_monty_to_py` rebuilds the closest native exception for a sandbox error
//! surfacing to the host; `exc_py_to_monty`/`exc_to_monty_node` classify a
//! host exception flowing into the sandbox (external-function errors, resumed
//! snapshots). The Python-facing `MontyError` class hierarchy stays in
//! `pydantic-monty` — this module only maps values.

use monty_types::{
    ExcData, ExcType, JsonErrorData, MontyException, SystemExitCode, UnicodeErrorObject, unstable::MontyNode,
};
use pyo3::{
    PyTypeCheck, PyTypeInfo,
    exceptions::{self},
    prelude::*,
    sync::PyOnceLock,
    types::{PyBool, PyBytes, PyInt, PyString, PyTuple},
};

/// Converts Monty's `MontyException` to the matching Python exception value.
/// Traceback info is folded into the message, since PyO3 doesn't expose direct
/// traceback manipulation.
#[must_use]
pub fn exc_monty_to_py(py: Python<'_>, mut exc: MontyException) -> PyErr {
    let exc_type = exc.exc_type();
    let exc_data = exc.take_data();
    let message = exc.into_message();
    let has_message = message.is_some();
    let msg = message.unwrap_or_default();

    match exc_type {
        ExcType::Exception => exceptions::PyException::new_err(msg),
        ExcType::BaseException => exceptions::PyBaseException::new_err(msg),
        ExcType::SystemExit => match exc_data {
            ExcData::SystemExit(SystemExitCode::None) => exceptions::PySystemExit::new_err((py.None(),)),
            ExcData::SystemExit(SystemExitCode::Bool(value)) => exceptions::PySystemExit::new_err(value),
            ExcData::SystemExit(SystemExitCode::Int(value)) => exceptions::PySystemExit::new_err(value),
            _ if has_message => exceptions::PySystemExit::new_err(msg),
            _ => exceptions::PySystemExit::new_err(()),
        },
        ExcType::KeyboardInterrupt => exceptions::PyKeyboardInterrupt::new_err(msg),
        ExcType::ArithmeticError => exceptions::PyArithmeticError::new_err(msg),
        ExcType::OverflowError => exceptions::PyOverflowError::new_err(msg),
        ExcType::ZeroDivisionError => exceptions::PyZeroDivisionError::new_err(msg),
        ExcType::LookupError => exceptions::PyLookupError::new_err(msg),
        ExcType::IndexError => exceptions::PyIndexError::new_err(msg),
        ExcType::KeyError => exceptions::PyKeyError::new_err(msg),
        ExcType::RuntimeError => exceptions::PyRuntimeError::new_err(msg),
        ExcType::CancelledError => {
            if let Ok(cls) = asyncio_exception(py, "CancelledError")
                && let Ok(instance) = if has_message { cls.call1((&msg,)) } else { cls.call0() }
            {
                PyErr::from_value(instance)
            } else {
                exceptions::PyBaseException::new_err(msg)
            }
        }
        ExcType::InvalidStateError => {
            if let Ok(exc_cls) = asyncio_exception(py, "InvalidStateError")
                && let Ok(exc_instance) = exc_cls.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                exceptions::PyException::new_err(msg)
            }
        }
        ExcType::NotImplementedError => exceptions::PyNotImplementedError::new_err(msg),
        ExcType::RecursionError => exceptions::PyRecursionError::new_err(msg),
        ExcType::AssertionError => exceptions::PyAssertionError::new_err(msg),
        ExcType::AttributeError => exceptions::PyAttributeError::new_err(msg),
        ExcType::FrozenInstanceError => {
            if let Ok(exc_cls) = get_frozen_instance_error(py)
                && let Ok(exc_instance) = exc_cls.call1((PyString::new(py, &msg),))
            {
                return PyErr::from_value(exc_instance);
            }
            // if creating the right exception fails, fallback to AttributeError which it's a subclass of
            exceptions::PyAttributeError::new_err(msg)
        }
        ExcType::MemoryError => exceptions::PyMemoryError::new_err(msg),
        ExcType::NameError => exceptions::PyNameError::new_err(msg),
        ExcType::UnboundLocalError => exceptions::PyUnboundLocalError::new_err(msg),
        ExcType::StopIteration => exceptions::PyStopIteration::new_err(msg),
        ExcType::SyntaxError => exceptions::PySyntaxError::new_err(msg),
        ExcType::TimeoutError => exceptions::PyTimeoutError::new_err(msg),
        ExcType::BlockingIOError => exceptions::PyBlockingIOError::new_err(msg),
        ExcType::TypeError => exceptions::PyTypeError::new_err(msg),
        ExcType::ValueError => exceptions::PyValueError::new_err(msg),
        ExcType::UnicodeDecodeError | ExcType::UnicodeEncodeError => unicode_error_to_py(py, exc_type, exc_data, msg),
        ExcType::JsonDecodeError => json_decode_error_to_py(py, exc_data, msg),
        ExcType::TomlDecodeError => toml_decode_error_to_py(py, exc_data, msg),
        ExcType::ImportError => exceptions::PyImportError::new_err(msg),
        ExcType::ModuleNotFoundError => exceptions::PyModuleNotFoundError::new_err(msg),
        ExcType::OSError => exceptions::PyOSError::new_err(msg),
        ExcType::FileNotFoundError => exceptions::PyFileNotFoundError::new_err(msg),
        ExcType::FileExistsError => exceptions::PyFileExistsError::new_err(msg),
        ExcType::IsADirectoryError => exceptions::PyIsADirectoryError::new_err(msg),
        ExcType::NotADirectoryError => exceptions::PyNotADirectoryError::new_err(msg),
        ExcType::PermissionError => exceptions::PyPermissionError::new_err(msg),
        ExcType::UnsupportedOperation => {
            if let Ok(exc_cls) = get_unsupported_operation(py)
                && let Ok(exc_instance) = exc_cls.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                // Fall back to OSError, its first base.
                exceptions::PyOSError::new_err(msg)
            }
        }
        ExcType::RePatternError => {
            if let Ok(re_pattern_error) = get_re_pattern_error(py)
                && let Ok(exc_instance) = re_pattern_error.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                exceptions::PyRuntimeError::new_err(msg)
            }
        }
        ExcType::BinasciiError => {
            if let Ok(binascii_error) = get_binascii_error(py)
                && let Ok(exc_instance) = binascii_error.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                // Fall back to ValueError, its base.
                exceptions::PyValueError::new_err(msg)
            }
        }
        ExcType::StatisticsError => {
            if let Ok(statistics_error) = get_statistics_error(py)
                && let Ok(exc_instance) = statistics_error.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                // Fall back to ValueError, the parent we model in `is_subclass_of`.
                exceptions::PyValueError::new_err(msg)
            }
        }
        ExcType::BinasciiIncomplete => {
            if let Ok(incomplete) = get_binascii_incomplete(py)
                && let Ok(exc_instance) = incomplete.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                // Falls back to its own parent, `Exception`, not `ValueError`.
                exceptions::PyException::new_err(msg)
            }
        }
        ExcType::CsvError => {
            if let Ok(csv_error) = get_csv_error(py)
                && let Ok(exc_instance) = csv_error.call1((PyString::new(py, &msg),))
            {
                PyErr::from_value(exc_instance)
            } else {
                // Falls back to its parent, `Exception`.
                exceptions::PyException::new_err(msg)
            }
        }
        ExcType::DecimalException
        | ExcType::DecimalClamped
        | ExcType::DecimalInvalidOperation
        | ExcType::DecimalConversionSyntax
        | ExcType::DecimalDivisionByZero
        | ExcType::DecimalDivisionImpossible
        | ExcType::DecimalDivisionUndefined
        | ExcType::DecimalInexact
        | ExcType::DecimalInvalidContext
        | ExcType::DecimalRounded
        | ExcType::DecimalSubnormal
        | ExcType::DecimalOverflow
        | ExcType::DecimalUnderflow
        | ExcType::DecimalFloatOperation => decimal_error_to_py(py, exc_type, msg),
    }
}

/// Builds the `decimal` module's own exception class for a decimal signal, so
/// `except decimal.InvalidOperation:` catches it on the host. Falls back to the
/// signal's builtin base: `ZeroDivisionError`, `TypeError` or `ArithmeticError`.
fn decimal_error_to_py(py: Python<'_>, exc_type: ExcType, msg: String) -> PyErr {
    let full: &'static str = exc_type.into();
    let name = full.strip_prefix("decimal.").unwrap_or(full);
    if let Ok(decimal) = get_decimal_module(py)
        && let Ok(exc_cls) = decimal.getattr(name)
        && let Ok(exc_instance) = exc_cls.call1((PyString::new(py, &msg),))
    {
        PyErr::from_value(exc_instance)
    } else {
        match exc_type {
            ExcType::DecimalDivisionByZero | ExcType::DecimalDivisionUndefined => {
                exceptions::PyZeroDivisionError::new_err(msg)
            }
            ExcType::DecimalFloatOperation => exceptions::PyTypeError::new_err(msg),
            _ => exceptions::PyArithmeticError::new_err(msg),
        }
    }
}

/// Returns the cached host `decimal` module.
fn get_decimal_module(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static DECIMAL: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    DECIMAL
        .get_or_try_init(py, || py.import("decimal").map(|m| m.into_any().unbind()))
        .map(|m| m.bind(py))
}

/// Looks up an exception class on CPython's asyncio.exceptions module.
fn asyncio_exception<'py>(py: Python<'py>, name: &str) -> PyResult<Bound<'py, PyAny>> {
    static MODULE: PyOnceLock<Py<PyModule>> = PyOnceLock::new();
    MODULE
        .get_or_try_init(py, || py.import("asyncio.exceptions").map(Bound::unbind))?
        .bind(py)
        .getattr(name)
}

/// The `ExcType` of a host `decimal` exception: its nearest class in the MRO that
/// is one of the `decimal` module's signal classes (by identity, not by name), so a
/// subclass maps to the signal it extends.
/// `None` for anything that is not a `decimal.DecimalException`.
fn decimal_exc_type(exc: &Bound<'_, exceptions::PyBaseException>) -> Option<ExcType> {
    let decimal = get_decimal_module(exc.py()).ok()?;
    let base = decimal.getattr("DecimalException").ok()?;
    if !exc.is_instance(&base).unwrap_or(false) {
        return None;
    }
    let mro = exc.get_type().getattr("__mro__").ok()?.cast_into::<PyTuple>().ok()?;
    mro.iter().find_map(|cls| {
        let name: String = cls.getattr("__name__").ok()?.extract().ok()?;
        let exc_type = format!("decimal.{name}").parse::<ExcType>().ok()?;
        decimal.getattr(name.as_str()).ok()?.is(&cls).then_some(exc_type)
    })
}

/// The host class for an exception type: the class its instances decode to,
/// except the four whose instances need a payload, which resolve directly
/// so the class never degrades to the payload-less `ValueError` fallback.
pub(super) fn exc_class_to_py(py: Python<'_>, exc_type: ExcType) -> PyResult<Py<PyAny>> {
    match exc_type {
        ExcType::JsonDecodeError => get_json_decode_error(py).map(|b| b.clone().unbind()),
        // If importing the class fails, match the instance fallback.
        ExcType::TomlDecodeError => Ok(get_toml_decode_error(py).map_or_else(
            |_| py.get_type::<exceptions::PyValueError>().into_any().unbind(),
            |cls| cls.clone().unbind(),
        )),
        ExcType::UnicodeDecodeError => Ok(py.get_type::<exceptions::PyUnicodeDecodeError>().into_any().unbind()),
        ExcType::UnicodeEncodeError => Ok(py.get_type::<exceptions::PyUnicodeEncodeError>().into_any().unbind()),
        _ => Ok(exc_monty_to_py(py, MontyException::new(exc_type, None))
            .get_type(py)
            .into_any()
            .unbind()),
    }
}

/// Builds a real `UnicodeDecodeError` / `UnicodeEncodeError` from the
/// structured fields Monty attaches to codec errors, calling CPython's
/// five-argument constructor (`encoding, object, start, end, reason`).
///
/// Falls back to a plain `ValueError` carrying the formatted message when the
/// payload is absent — an exception raised manually inside the sandbox
/// (`raise UnicodeDecodeError('msg')`), or a codec error on an object larger
/// than `UnicodeErrorData::MAX_OBJECT_LEN` — or when construction fails
/// (e.g. a decode payload carrying a `str` object). `except ValueError:`
/// catches both forms; only `isinstance` and the attributes differ.
fn unicode_error_to_py(py: Python<'_>, exc_type: ExcType, exc_data: ExcData, msg: String) -> PyErr {
    if let ExcData::Unicode(data) = exc_data {
        let exc_cls = if exc_type == ExcType::UnicodeDecodeError {
            py.get_type::<exceptions::PyUnicodeDecodeError>()
        } else {
            py.get_type::<exceptions::PyUnicodeEncodeError>()
        };
        let object = match &data.object {
            UnicodeErrorObject::Bytes(bytes) => PyBytes::new(py, bytes).into_any(),
            UnicodeErrorObject::Str(s) => PyString::new(py, s).into_any(),
        };
        if let Ok(exc_instance) = exc_cls.call1((data.encoding, object, data.start, data.end, data.reason)) {
            return PyErr::from_value(exc_instance);
        }
    }
    exceptions::PyValueError::new_err(msg)
}

/// Builds a real `json.JSONDecodeError` from the structured [`JsonErrorData`]
/// Monty attaches to decode errors.
///
/// The constructor requires `(msg, doc, pos)` and recomputes `lineno`/`colno`
/// and the formatted message from `doc` — correct when the payload carries
/// the document, but wrong when `doc` was dropped (documents over
/// `JsonErrorData::MAX_DOC_LEN`). The location attributes and `args` are
/// therefore overwritten with the payload/message values, which are right in
/// both cases. Falls back to a plain `ValueError` when the payload is absent
/// (an exception raised manually inside the sandbox) or construction fails.
fn json_decode_error_to_py(py: Python<'_>, exc_data: ExcData, msg: String) -> PyErr {
    if let ExcData::Json(data) = exc_data
        && let Ok(exc_cls) = get_json_decode_error(py)
        && let Ok(exc_instance) = exc_cls.call1((&data.msg, data.doc.as_deref().unwrap_or(""), data.pos))
        && exc_instance.setattr("lineno", data.lineno).is_ok()
        && exc_instance.setattr("colno", data.colno).is_ok()
        && exc_instance.setattr("args", (PyString::new(py, &msg),)).is_ok()
    {
        PyErr::from_value(exc_instance)
    } else {
        exceptions::PyValueError::new_err(msg)
    }
}

/// Builds a real `tomllib.TOMLDecodeError` from the `msg` / `doc` / `pos`
/// payload, which it shares with `json.JSONDecodeError`. Every attribute is
/// set explicitly: before Python 3.14 the constructor stores only `args`, and
/// on 3.14 it derives `lineno` / `colno` from `doc`, which is wrong for a
/// dropped (oversized) document, as is the message it formats.
fn toml_decode_error_to_py(py: Python<'_>, exc_data: ExcData, msg: String) -> PyErr {
    if let ExcData::Json(data) = exc_data
        && let Ok(exc_cls) = get_toml_decode_error(py)
        && let Ok(exc_instance) = exc_cls.call1((&data.msg, data.doc.as_deref().unwrap_or(""), data.pos))
        && exc_instance.setattr("msg", &data.msg).is_ok()
        && exc_instance.setattr("doc", data.doc.as_deref().unwrap_or("")).is_ok()
        && exc_instance.setattr("pos", data.pos).is_ok()
        && exc_instance.setattr("lineno", data.lineno).is_ok()
        && exc_instance.setattr("colno", data.colno).is_ok()
        && exc_instance.setattr("args", (PyString::new(py, &msg),)).is_ok()
    {
        PyErr::from_value(exc_instance)
    } else {
        exceptions::PyValueError::new_err(msg)
    }
}

/// Converts a python exception to monty.
///
/// Used when resuming execution with an exception from Python.
pub fn exc_py_to_monty(py: Python<'_>, py_err: &PyErr) -> MontyException {
    let exc = py_err.value(py);
    let exc_type = py_err_to_exc_type(exc);
    let (arg, exit_code) = exception_value_parts(exc, exc_type);
    // Since Python 3.14 `tomllib.TOMLDecodeError` defines the same five
    // attributes as `json.JSONDecodeError`, so both travel as the json payload;
    // older versions have none, and the extraction yields no payload.
    let data = if matches!(exc_type, ExcType::JsonDecodeError | ExcType::TomlDecodeError) {
        json_data_from_py(exc)
    } else {
        exit_code.map_or(ExcData::None, ExcData::SystemExit)
    };

    MontyException::new(exc_type, arg).with_data(data)
}

fn exception_value_parts(
    exc: &Bound<'_, exceptions::PyBaseException>,
    exc_type: ExcType,
) -> (Option<String>, Option<SystemExitCode>) {
    if exc_type != ExcType::SystemExit {
        return (exception_arg(exc), None);
    }
    let Ok(code) = exc.getattr("code") else {
        return (Some(String::new()), None);
    };
    let scalar = if code.is_none() {
        if exc.getattr("args").and_then(|args| args.len()).ok() == Some(0) {
            return (None, None);
        }
        Some(SystemExitCode::None)
    } else if let Ok(value) = code.cast::<PyBool>() {
        Some(SystemExitCode::Bool(value.is_true()))
    } else if let Ok(value) = code.cast::<PyInt>() {
        Some(SystemExitCode::Int(value.extract().unwrap_or(-1)))
    } else {
        None
    };
    // A non-scalar code still means failure when its __str__ raises.
    let message = code
        .str()
        .map_or_else(|_| String::new(), |text| text.to_string_lossy().into_owned());
    (Some(message), scalar)
}

/// The single argument the sandbox exception is raised with.
///
/// A lone `str` argument is taken as-is so the sandbox's own `__str__` applies
/// (`KeyError('k')` must read `'k'`, not `"'k'"`); anything else falls back to
/// `str(exc)`, the only rendering Monty's single-string exceptions can carry.
fn exception_arg(exc: &Bound<'_, exceptions::PyBaseException>) -> Option<String> {
    let single_str = || -> PyResult<Option<String>> {
        let args = exc.getattr("args")?.cast_into::<PyTuple>()?;
        if args.len() == 1 {
            Ok(args.get_item(0)?.extract::<String>().ok())
        } else {
            Ok(None)
        }
    };
    single_str()
        .ok()
        .flatten()
        .or_else(|| exc.str().ok().map(|s| s.to_string_lossy().into_owned()))
}

/// Reads the structured `msg`/`doc`/`pos`/`lineno`/`colno` attributes off a
/// host-raised `json.JSONDecodeError` so they survive the trip into the
/// sandbox and back out as a real exception. Returns [`ExcData::None`] when
/// any attribute is missing or mistyped; over-long documents are dropped
/// (matching the cap Monty applies when raising) while the rest is kept.
fn json_data_from_py(exc: &Bound<'_, exceptions::PyBaseException>) -> ExcData {
    let extract = || -> PyResult<JsonErrorData> {
        let doc = exc.getattr("doc")?.cast_into::<PyString>()?;
        // The cap counts UTF-8 bytes, which are never fewer than code points, so a
        // document over the cap in code points is dropped without being copied.
        // `str.__len__` is called unbound because a `str` subclass may override `__len__`.
        // TODO: switch to `PyStringMethods::code_point_len` once on PyO3 0.30.
        let code_points: usize = PyString::type_object(exc.py())
            .call_method1("__len__", (&doc,))?
            .extract()?;
        let doc = if code_points <= JsonErrorData::MAX_DOC_LEN {
            Some(doc.extract::<String>()?).filter(|doc| doc.len() <= JsonErrorData::MAX_DOC_LEN)
        } else {
            None
        };
        Ok(JsonErrorData {
            msg: exc.getattr("msg")?.extract()?,
            doc,
            pos: exc.getattr("pos")?.extract()?,
            lineno: exc.getattr("lineno")?.extract()?,
            colno: exc.getattr("colno")?.extract()?,
        })
    };
    extract().map_or(ExcData::None, |data| ExcData::Json(Box::new(data)))
}

/// Converts a Python exception to an exception value node.
#[must_use]
pub fn exc_to_monty_node(exc: &Bound<'_, exceptions::PyBaseException>) -> MontyNode {
    let exc_type = py_err_to_exc_type(exc);
    let (arg, exit_code) = exception_value_parts(exc, exc_type);
    MontyNode::Exception {
        exc_type,
        arg,
        exit_code,
    }
}

/// Maps a Python exception type to Monty's `ExcType` enum.
///
/// NOTE: order matters here as some exceptions are subclasses of others!
/// In general we group exceptions by their type hierarchy to improve performance.
fn py_err_to_exc_type(exc: &Bound<'_, exceptions::PyBaseException>) -> ExcType {
    // Exception hierarchy
    if exceptions::PyException::type_check(exc) {
        // `decimal` signals first: `FloatOperation` is also a `TypeError` and
        // `DivisionByZero` a `ZeroDivisionError`, so the builtin checks would claim them.
        if let Some(exc_type) = decimal_exc_type(exc) {
            exc_type
        // put the most commonly used exceptions first
        } else if exceptions::PyTypeError::type_check(exc) {
            ExcType::TypeError
        // ValueError hierarchy (check UnicodeDecodeError/UnicodeEncodeError first as they're subclasses)
        } else if exceptions::PyValueError::type_check(exc) {
            if is_json_decode_error(exc) {
                ExcType::JsonDecodeError
            } else if is_toml_decode_error(exc) {
                ExcType::TomlDecodeError
            } else if is_binascii_error(exc) {
                ExcType::BinasciiError
            } else if is_statistics_error(exc) {
                ExcType::StatisticsError
            } else if exceptions::PyUnicodeDecodeError::type_check(exc) {
                ExcType::UnicodeDecodeError
            } else if exceptions::PyUnicodeEncodeError::type_check(exc) {
                ExcType::UnicodeEncodeError
            } else if is_unsupported_operation(exc) {
                // `io.UnsupportedOperation` inherits from both `OSError` and `ValueError`
                ExcType::UnsupportedOperation
            } else {
                ExcType::ValueError
            }
        } else if exceptions::PyAssertionError::type_check(exc) {
            ExcType::AssertionError
        } else if exceptions::PySyntaxError::type_check(exc) {
            ExcType::SyntaxError
        // `binascii.Incomplete` derives straight from `Exception`, so unlike
        // `binascii.Error` it has no hierarchy branch to sit under
        } else if is_binascii_incomplete(exc) {
            ExcType::BinasciiIncomplete
        // LookupError hierarchy
        } else if exceptions::PyLookupError::type_check(exc) {
            if exceptions::PyKeyError::type_check(exc) {
                ExcType::KeyError
            } else if exceptions::PyIndexError::type_check(exc) {
                ExcType::IndexError
            } else {
                ExcType::LookupError
            }
        // ArithmeticError hierarchy
        } else if exceptions::PyArithmeticError::type_check(exc) {
            if exceptions::PyZeroDivisionError::type_check(exc) {
                ExcType::ZeroDivisionError
            } else if exceptions::PyOverflowError::type_check(exc) {
                ExcType::OverflowError
            } else {
                ExcType::ArithmeticError
            }
        // RuntimeError hierarchy
        } else if exceptions::PyRuntimeError::type_check(exc) {
            if exceptions::PyNotImplementedError::type_check(exc) {
                ExcType::NotImplementedError
            } else if exceptions::PyRecursionError::type_check(exc) {
                ExcType::RecursionError
            } else {
                ExcType::RuntimeError
            }
        // AttributeError hierarchy
        } else if exceptions::PyAttributeError::type_check(exc) {
            if is_frozen_instance_error(exc) {
                ExcType::FrozenInstanceError
            } else {
                ExcType::AttributeError
            }
        // NameError hierarchy (check UnboundLocalError first as it's a subclass)
        } else if exceptions::PyNameError::type_check(exc) {
            if exceptions::PyUnboundLocalError::type_check(exc) {
                ExcType::UnboundLocalError
            } else {
                ExcType::NameError
            }
        // `io.UnsupportedOperation` inherits from `OSError` but is covered above
        } else if exceptions::PyOSError::type_check(exc) {
            if exceptions::PyFileNotFoundError::type_check(exc) {
                ExcType::FileNotFoundError
            } else if exceptions::PyFileExistsError::type_check(exc) {
                ExcType::FileExistsError
            } else if exceptions::PyIsADirectoryError::type_check(exc) {
                ExcType::IsADirectoryError
            } else if exceptions::PyNotADirectoryError::type_check(exc) {
                ExcType::NotADirectoryError
            } else if exceptions::PyPermissionError::type_check(exc) {
                ExcType::PermissionError
            // TimeoutError is an OSError subclass since Python 3.3, so it must
            // be matched here — a standalone check after this branch is dead code
            } else if exceptions::PyTimeoutError::type_check(exc) {
                ExcType::TimeoutError
            } else if exceptions::PyBlockingIOError::type_check(exc) {
                ExcType::BlockingIOError
            } else {
                ExcType::OSError
            }
        // ImportError hierarchy (check ModuleNotFoundError first as it's a subclass)
        } else if exceptions::PyImportError::type_check(exc) {
            if exceptions::PyModuleNotFoundError::type_check(exc) {
                ExcType::ModuleNotFoundError
            } else {
                ExcType::ImportError
            }
        // other standalone exception types
        } else if exceptions::PyMemoryError::type_check(exc) {
            ExcType::MemoryError
        } else if exceptions::PyStopIteration::type_check(exc) {
            ExcType::StopIteration
        // last as it needs a python isinstance call against an imported class
        } else if is_re_pattern_error(exc) {
            ExcType::RePatternError
        } else if asyncio_exception(exc.py(), "InvalidStateError")
            .is_ok_and(|cls| exc.is_instance(&cls).unwrap_or(false))
        {
            ExcType::InvalidStateError
        } else if is_csv_error(exc) {
            ExcType::CsvError
        } else {
            ExcType::Exception
        }
    // BaseException direct subclasses
    } else if exceptions::PySystemExit::type_check(exc) {
        ExcType::SystemExit
    } else if exceptions::PyKeyboardInterrupt::type_check(exc) {
        ExcType::KeyboardInterrupt
    } else if asyncio_exception(exc.py(), "CancelledError").is_ok_and(|cls| exc.is_instance(&cls).unwrap_or(false)) {
        ExcType::CancelledError
    // Catch-all for BaseException
    } else {
        ExcType::BaseException
    }
}

/// Checks if an exception is a `dataclasses.FrozenInstanceError` (not a built-in
/// PyO3 type, so this isinstance-checks against the imported class).
fn is_frozen_instance_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(frozen_error_cls) = get_frozen_instance_error(exc.py()) {
        exc.is_instance(frozen_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Checks if an exception is a `json.JSONDecodeError` (a stdlib class, not a
/// PyO3 built-in, so looked up lazily and cached).
fn is_json_decode_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(json_decode_error_cls) = get_json_decode_error(exc.py()) {
        exc.is_instance(json_decode_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Checks if an exception is a `tomllib.TOMLDecodeError` (a stdlib class, not
/// a PyO3 built-in, so looked up lazily and cached).
fn is_toml_decode_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(toml_decode_error_cls) = get_toml_decode_error(exc.py()) {
        exc.is_instance(toml_decode_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Returns the cached `tomllib.TOMLDecodeError` class.
fn get_toml_decode_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static TOML_DECODE_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    TOML_DECODE_ERROR.import(py, "tomllib", "TOMLDecodeError")
}

/// Checks if an exception is a `binascii.Error` (a stdlib class, not a
/// PyO3 built-in, so looked up lazily and cached).
fn is_binascii_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(binascii_error_cls) = get_binascii_error(exc.py()) {
        exc.is_instance(binascii_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Returns the cached `binascii.Error` class — the `ValueError` subclass the
/// `base64` codecs raise for malformed input.
fn get_binascii_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static BINASCII_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    BINASCII_ERROR.import(py, "binascii", "Error")
}

/// Checks if an exception is a `statistics.StatisticsError` (a stdlib class,
/// looked up lazily and cached).
fn is_statistics_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(statistics_error_cls) = get_statistics_error(exc.py()) {
        exc.is_instance(statistics_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Returns the cached `statistics.StatisticsError` class, a `ValueError` subclass.
fn get_statistics_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static STATISTICS_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    STATISTICS_ERROR.import(py, "statistics", "StatisticsError")
}

/// Checks if an exception is a `binascii.Incomplete`, which hangs off
/// `Exception` rather than `ValueError` and so is tested on its own.
fn is_binascii_incomplete(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(incomplete_cls) = get_binascii_incomplete(exc.py()) {
        exc.is_instance(incomplete_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Returns the cached `binascii.Incomplete` class.
fn get_binascii_incomplete(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static BINASCII_INCOMPLETE: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    BINASCII_INCOMPLETE.import(py, "binascii", "Incomplete")
}

/// Checks if an exception is a `re.PatternError` (a stdlib class, not a
/// PyO3 built-in, so looked up lazily and cached).
fn is_re_pattern_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(re_pattern_error_cls) = get_re_pattern_error(exc.py()) {
        exc.is_instance(re_pattern_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Checks if an exception is a `csv.Error`, a direct `Exception` subclass.
fn is_csv_error(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(csv_error_cls) = get_csv_error(exc.py()) {
        exc.is_instance(csv_error_cls).unwrap_or(false)
    } else {
        false
    }
}

/// Returns the cached `csv.Error` class.
fn get_csv_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static CSV_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    CSV_ERROR.import(py, "csv", "Error")
}

/// Returns the cached `re.PatternError` class (named `re.error` before 3.13).
///
/// Runtime version check (not `cfg!(Py_3_13)`): this crate has no
/// pyo3-build-config build script, so the version cfgs don't exist.
fn get_re_pattern_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static RE_PATTERN_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

    if py.version_info() >= (3, 13) {
        RE_PATTERN_ERROR.import(py, "re", "PatternError")
    } else {
        RE_PATTERN_ERROR.import(py, "re", "error")
    }
}

/// Returns the cached `json.JSONDecodeError` class.
///
/// This avoids repeated imports while still using the stdlib-defined subclass
/// of `ValueError` rather than fabricating a plain `ValueError`.
fn get_json_decode_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static JSON_DECODE_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    JSON_DECODE_ERROR.import(py, "json", "JSONDecodeError")
}

/// Returns the cached `io.UnsupportedOperation` class.
///
/// Lives in Python's standard library (not in PyO3's built-in wrappers) and
/// is a subclass of both `OSError` and `ValueError` in CPython. Monty raises
/// the real CPython class here so user code can `isinstance(e,
/// io.UnsupportedOperation)`; both parents are modelled by
/// the interpreter's type table, so `except OSError:` and `except ValueError:`
/// catch it just like in CPython.
fn get_unsupported_operation(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static UNSUPPORTED_OPERATION: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    UNSUPPORTED_OPERATION.import(py, "io", "UnsupportedOperation")
}

/// Checks if an exception is an instance of `io.UnsupportedOperation`.
fn is_unsupported_operation(exc: &Bound<'_, exceptions::PyBaseException>) -> bool {
    if let Ok(cls) = get_unsupported_operation(exc.py()) {
        exc.is_instance(cls).unwrap_or(false)
    } else {
        false
    }
}

/// Cached import of `dataclasses.FrozenInstanceError` exception class.
fn get_frozen_instance_error(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
    static DC_FROZEN_ERROR: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

    DC_FROZEN_ERROR.import(py, "dataclasses", "FrozenInstanceError")
}
