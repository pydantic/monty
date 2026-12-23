#![doc = include_str!("../README.md")]

//! # Rust binding internals
//!
//! Execution always happens in `monty` worker subprocesses (via the
//! `monty-pool` crate): a monty process can never be made fully crash-proof
//! against memory errors triggered by adversarial input, so crash isolation
//! is not optional. [`PyMonty`] (`Monty`) drives workers synchronously;
//! [`PyAsyncMonty`] (`AsyncMonty`) drives them from an asyncio event loop and
//! supports coroutine external functions.

mod async_dispatch;
mod async_driver;
mod build;
mod callback_context;
pub mod exceptions;
mod external;
mod import_files;
mod limits;
mod mount;
mod os_policy;
mod pool;
mod print_target;
mod snapshot;
mod telemetry;
mod type_hints;
mod version;

// The Python API cannot construct a Rust disconnect without transport evidence.
// Private access tests that conversion without inventing peer details.
#[cfg(test)]
#[path = "../tests/rust/disconnect.rs"]
mod disconnect_tests;

// `monty-cpython` decodes in an interpreter without this package; check the class does not need it.
#[cfg(test)]
#[path = "../tests/rust/named_tuple.rs"]
mod named_tuple_tests;

use std::sync::OnceLock;

pub use exceptions::{
    MontyConfigurationError, MontyConnectError, MontyConversionError, MontyCrashedError, MontyDisconnectError,
    MontyError, MontyRefusedError, MontyRuntimeError, MontyShutdown, MontySyntaxError, MontyTypingError, PyFrame,
    PySourceRange,
};
use monty_types::{OsDelivery, OsFunctionKind};
pub use mount::PyMountDir;
pub use pool::{PyAsyncMonty, PyAsyncMontyRemote, PyAsyncMontySession, PyMonty, PyMontySession};
pub use print_target::{PyCollectStreams, PyCollectString};
use pyo3::{prelude::*, sync::PyOnceLock, types::PyAny};
pub use snapshot::{
    MontyComplete, PyAsyncFunctionSnapshot, PyAsyncFutureSnapshot, PyAsyncNameLookupSnapshot, PyFunctionSnapshot,
    PyFutureSnapshot, PyNameLookupSnapshot,
};
use version::cargo_version_to_pep440;

/// The PEP 440 version exposed as `pydantic_monty.__version__`.
///
/// Copied from `get_pydantic_core_version` in pydantic.
fn get_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();

    VERSION.get_or_init(|| cargo_version_to_pep440(monty_types::MONTY_VERSION))
}

/// Private Python object type used for the public `NOT_HANDLED` singleton.
///
/// Python OS callbacks return the singleton instance rather than creating fresh
/// values. The Rust bridge uses object identity to detect this sentinel and
/// apply the call's no-handler behavior.
#[pyclass(name = "_NotHandledSentinel", module = "pydantic_monty", frozen)]
struct NotHandledSentinel;

#[pymethods]
impl NotHandledSentinel {
    fn __repr__(&self) -> &'static str {
        let _ = self;
        "NOT_HANDLED"
    }
}

/// Returns the process-wide Python `NOT_HANDLED` singleton.
///
/// The singleton lives in Rust so callback dispatch can compare by identity
/// without importing Python helper modules. It is exported publicly from the
/// compiled `_monty` module and re-exported by the pure-Python package surface.
pub(crate) fn get_not_handled(py: Python<'_>) -> PyResult<&Py<PyAny>> {
    static NOT_HANDLED: PyOnceLock<Py<PyAny>> = PyOnceLock::new();

    NOT_HANDLED.get_or_try_init(py, || Py::new(py, NotHandledSentinel).map(Py::into_any))
}

/// The names `OsFunction` must list, so a test can check that handwritten type.
/// Includes the system sleeps, which `feed_start` snapshots surface.
#[pyfunction]
#[pyo3(name = "_os_function_names")]
fn os_function_names() -> Vec<&'static str> {
    OsFunctionKind::all()
        .filter(|kind| kind.delivery() != OsDelivery::Binding)
        .map(OsFunctionKind::name)
        .collect()
}

/// Monty - a secure Python sandbox written in Rust.
#[pymodule]
mod _monty {
    // `MontyFileHandle` is produced by the value-conversion layer (in
    // `monty_proto`) whenever a `MontyNode::FileHandle` crosses the
    // boundary; export it as part of the `pydantic_monty` surface.
    // `MontyClassProxy` / `MontyClassTypeProxy` are the read-only proxies the
    // conversion layer builds for class instances and classes with no original
    // host object (sandbox-defined, or returned after a session restore into a
    // fresh session); `MontyStdTypeProxy` stands in for builtin functions and
    // type objects the host never materialises from sandbox output.
    #[pymodule_export]
    use monty_proto::python::PyExternalModule as ExternalModule;
    #[pymodule_export]
    use monty_proto::python::PyMontyClassProxy as MontyClassProxy;
    #[pymodule_export]
    use monty_proto::python::PyMontyClassTypeProxy as MontyClassTypeProxy;
    #[pymodule_export]
    use monty_proto::python::PyMontyFileHandle as MontyFileHandle;
    #[pymodule_export]
    use monty_proto::python::PyMontyStdTypeProxy as MontyStdTypeProxy;
    use monty_proto::python::monty_named_tuple_type;
    use pyo3::prelude::*;

    #[pymodule_export]
    use super::MontyComplete;
    #[pymodule_export]
    use super::MontyConfigurationError;
    #[pymodule_export]
    use super::MontyConnectError;
    #[pymodule_export]
    use super::MontyConversionError;
    #[pymodule_export]
    use super::MontyCrashedError;
    #[pymodule_export]
    use super::MontyDisconnectError;
    #[pymodule_export]
    use super::MontyError;
    #[pymodule_export]
    use super::MontyRefusedError;
    #[pymodule_export]
    use super::MontyRuntimeError;
    #[pymodule_export]
    use super::MontyShutdown;
    #[pymodule_export]
    use super::MontySyntaxError;
    #[pymodule_export]
    use super::MontyTypingError;
    #[pymodule_export]
    use super::PyAsyncFunctionSnapshot as AsyncFunctionSnapshot;
    #[pymodule_export]
    use super::PyAsyncFutureSnapshot as AsyncFutureSnapshot;
    #[pymodule_export]
    use super::PyAsyncMonty as AsyncMonty;
    #[pymodule_export]
    use super::PyAsyncMontyRemote as AsyncMontyRemote;
    #[pymodule_export]
    use super::PyAsyncMontySession as AsyncMontySession;
    #[pymodule_export]
    use super::PyAsyncNameLookupSnapshot as AsyncNameLookupSnapshot;
    #[pymodule_export]
    use super::PyCollectStreams as CollectStreams;
    #[pymodule_export]
    use super::PyCollectString as CollectString;
    #[pymodule_export]
    use super::PyFrame as Frame;
    #[pymodule_export]
    use super::PyFunctionSnapshot as FunctionSnapshot;
    #[pymodule_export]
    use super::PyFutureSnapshot as FutureSnapshot;
    #[pymodule_export]
    use super::PyMonty as Monty;
    #[pymodule_export]
    use super::PyMontySession as MontySession;
    #[pymodule_export]
    use super::PyMountDir as MountDir;
    #[pymodule_export]
    use super::PyNameLookupSnapshot as NameLookupSnapshot;
    #[pymodule_export]
    use super::PySourceRange as SourceRange;
    #[pymodule_export]
    use super::os_function_names;
    #[pymodule_export]
    use super::telemetry::install_telemetry;
    use super::{get_not_handled, get_version, pool::binary_finder};

    #[pymodule_init]
    fn init(m: &Bound<'_, PyModule>) -> PyResult<()> {
        let py = m.py();
        m.add("__version__", get_version())?;
        m.add("NOT_HANDLED", get_not_handled(py)?.clone_ref(py))?;
        // built by `monty-proto`, so value decoding never imports this package
        m.add("MontyNamedTuple", monty_named_tuple_type(py)?)?;
        // the remote pool's former name, kept as a plain alias of the class
        m.add("AsyncMontyWebsocket", m.getattr("AsyncMontyRemote")?)?;
        // cache the binary resolver now so pool construction never imports
        binary_finder(py)?;
        Ok(())
    }
}
