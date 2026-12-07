//! Drives Rust protocol futures through PyO3's asyncio coroutine implementation.
//!
//! Python owns execution, callback context and cancellation. Tokio supplies I/O
//! readiness, timers and a cooperative budget for each protocol poll.

mod shutdown;

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use pyo3::{IntoPyObjectExt, exceptions::PyRuntimeError, prelude::*};
use pyo3_async_runtimes::tokio::get_runtime;
use tokio::{runtime::Handle, task::block_in_place};

use self::shutdown::{Active, CoroutineWaker, SHUTDOWN, check_process, closing_error};
pub(crate) use self::shutdown::{claim_runtime, original_process};
use crate::pool::lock;

pub(crate) fn register_shutdown(py: Python<'_>) -> PyResult<()> {
    shutdown::register(py)
}

/// Holds shutdown admission while a pool callback attaches to Python and releases its locals.
pub(crate) fn try_pool_callback<T>(callback: impl FnOnce(Python<'_>) -> T) -> Option<T> {
    if !original_process() {
        return None;
    }
    let _active = SHUTDOWN.begin()?;
    Python::try_attach(callback)
}

/// Keeps async call preparation active until registration or error cleanup.
pub(crate) struct AsyncAdmission(Active<'static>);

impl AsyncAdmission {
    pub(crate) fn begin() -> PyResult<Self> {
        claim_runtime()?;
        SHUTDOWN.begin().map(Self).ok_or_else(closing_error)
    }

    /// Returns a coroutine that drives the operation in its awaiting task.
    pub(crate) fn register<'py, T>(
        &self,
        py: Python<'py>,
        future: impl Future<Output = PyResult<T>> + Send + 'static,
    ) -> PyResult<Bound<'py, PyAny>>
    where
        T: for<'a> IntoPyObject<'a> + Send + 'static,
    {
        check_process()?;
        SHUTDOWN.check_open()?;
        let operation = Arc::new(Operation {
            future: Mutex::new(Some(Box::pin(async move {
                let result = future.await?;
                Python::attach(|py| result.into_py_any(py))
            }))),
            waker: Arc::default(),
        });
        self.0.register(&operation);
        let future = RuntimeFuture(operation);
        let coroutine = Py::new(py, PythonFuture(Mutex::new(Some(future))))?
            .into_bound(py)
            .call_method0("run")?;
        SHUTDOWN.check_open()?;
        Ok(coroutine)
    }
}

/// An owned protocol operation whose coroutine is created by a PyO3 async method.
#[pyclass(module = "pydantic_monty._monty", frozen)]
struct PythonFuture(Mutex<Option<RuntimeFuture>>);

#[pymethods]
impl PythonFuture {
    /// Transfers the operation into its coroutine so cancellation drops it synchronously.
    async fn run(&self) -> PyResult<Py<PyAny>> {
        check_process()?;
        let future = self
            .0
            .try_lock()
            .map_err(|_| PyRuntimeError::new_err("cannot await a running Monty operation"))?
            .take()
            .ok_or_else(|| PyRuntimeError::new_err("Monty operation has already been awaited"))?;
        future.await
    }
}

/// An owned future whose result has already been converted for Python.
type ProtocolFuture = Pin<Box<dyn Future<Output = PyResult<Py<PyAny>>> + Send>>;

struct Operation {
    future: Mutex<Option<ProtocolFuture>>,
    waker: Arc<CoroutineWaker>,
}

impl Operation {
    fn cancel(&self) {
        self.waker.set(None);
        let future = lock(&self.future).take();
        let _runtime = get_runtime().enter();
        drop(future);
    }
}

/// Detaches during protocol polling and retains Tokio context during cancellation cleanup.
struct RuntimeFuture(Arc<Operation>);

impl Future for RuntimeFuture {
    type Output = PyResult<Py<PyAny>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        check_process()?;
        let Some(_active) = SHUTDOWN.begin() else {
            return Poll::Ready(Err(closing_error()));
        };
        let operation = &self.0;
        operation.waker.set(Some(cx.waker().clone()));
        let mut future = lock(&operation.future);
        let future = future.as_mut().expect("an admitted operation has its future");
        let waker = Arc::clone(&operation.waker).into();
        Python::attach(|py| {
            py.detach(|| {
                let runtime = get_runtime();
                // One poll without parking, with a fresh Tokio cooperative budget.
                let poll =
                    move || runtime.block_on(async move { future.as_mut().poll(&mut Context::from_waker(&waker)) });
                match Handle::try_current() {
                    Err(_) => poll(),
                    // A synchronous Monty print callback can start its own asyncio loop.
                    Ok(handle) if handle.id() == runtime.handle().id() => block_in_place(poll),
                    Ok(_) => Poll::Ready(Err(PyRuntimeError::new_err(
                        "cannot run async Monty inside another Tokio runtime",
                    ))),
                }
            })
        })
    }
}

impl Drop for RuntimeFuture {
    fn drop(&mut self) {
        if original_process()
            && let Some(active) = SHUTDOWN.begin()
        {
            active.unregister(&self.0);
            self.0.cancel();
        }
    }
}
