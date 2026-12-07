//! Drains the async driver's Python-facing work before CPython finalizes.
//!
//! The awaiting asyncio task polls each Rust protocol future. Tokio can signal I/O or timer readiness
//! from a background thread, and PyO3's coroutine waker attaches to Python to call `loop.call_soon_threadsafe`.
//! Background pool callbacks also attach to Python. Preparing an async call can execute Python during
//! argument conversion, before there is a future to track. All of these paths need to finish before
//! CPython begins tearing down its thread state.
//!
//! An `Active` guard covers each preparation, poll, wake and background callback, as well as normal
//! cancellation. Admission and the active count share a mutex, so closing admission also stops the count
//! from growing. The exit hook detaches from Python while it waits for the guards to drop, allowing
//! a wake or callback that needs the GIL to finish. New async operations raise `RuntimeError`, and
//! late wakes and background callbacks are skipped.
//!
//! The registry holds operations from coroutine creation, including coroutines that were never awaited.
//! Once the guards are gone, the exit thread takes the registry and reattaches to Python. It clears the
//! waker targets to release Python references from any wrapper wakers Tokio still holds, then drops the
//! protocol futures in Tokio's context. Python tasks remain owned by asyncio.
//!
//! Importing the extension registers an `atexit` hook. If Monty is first imported from an exit callback,
//! CPython can clear the newly registered hook without calling it. The hook's destructor then drains
//! if it can still attach to Python.
//!
//! The sync and async APIs share a Tokio runtime. The first operation claims it for the current PID
//! before touching runtime state. A fork child rejects operations before acquiring the parent's runtime
//! locks, since their owning threads may no longer exist. The inherited exit hook also ignores the child.
//! Importing alone leaves ownership unclaimed, so a child can start its own runtime and register a fresh
//! exit hook even if `multiprocessing` cleared the inherited hooks.

use std::{
    collections::HashMap,
    mem, process,
    sync::{
        Arc, Condvar, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    task::{Wake, Waker},
};

use pyo3::{exceptions::PyRuntimeError, prelude::*, sync::PyOnceLock};

use super::Operation;
use crate::pool::lock;

static OWNER_PID: AtomicU32 = AtomicU32::new(0);
static HOOK_PID: AtomicU32 = AtomicU32::new(0);
static FORK_HOOK: PyOnceLock<()> = PyOnceLock::new();
pub(super) static SHUTDOWN: LazyLock<Shutdown> = LazyLock::new(Shutdown::default);

pub(crate) fn original_process() -> bool {
    OWNER_PID.load(Ordering::Relaxed) == process::id()
}

pub(super) fn closing_error() -> PyErr {
    PyRuntimeError::new_err("Monty async runtime is shutting down")
}

fn fork_error() -> PyErr {
    PyRuntimeError::new_err("Monty async runtime cannot be reused after fork")
}

pub(super) fn check_process() -> PyResult<()> {
    original_process().then_some(()).ok_or_else(fork_error)
}

/// Records ownership before a sync or async operation can touch Tokio.
pub(crate) fn claim_runtime() -> PyResult<()> {
    let pid = process::id();
    if !try_claim_process(pid) {
        return Err(fork_error());
    }
    if HOOK_PID.load(Ordering::Acquire) != pid {
        // Multiprocessing can clear the inherited atexit registry before the child starts.
        Python::try_attach(|py| FORK_HOOK.get_or_try_init(py, || register(py))).ok_or_else(closing_error)??;
    }
    Ok(())
}

fn try_claim_process(pid: u32) -> bool {
    match OWNER_PID.compare_exchange(0, pid, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => true,
        Err(owner) => owner == pid,
    }
}

pub(super) fn register(py: Python<'_>) -> PyResult<()> {
    let pid = process::id();
    py.import("atexit")?
        .call_method1("register", (Py::new(py, ShutdownHook { pid })?,))?;
    HOOK_PID.store(pid, Ordering::Release);
    Ok(())
}

#[pyclass(frozen)]
struct ShutdownHook {
    pid: u32,
}

#[pymethods]
impl ShutdownHook {
    fn __call__(&self, py: Python<'_>) {
        if self.pid == process::id() {
            drain(py);
        }
    }
}

impl Drop for ShutdownHook {
    fn drop(&mut self) {
        if self.pid == process::id() {
            // An exit callback can import Monty after CPython has started running
            // its atexit registry. CPython drops that new hook without calling it.
            Python::try_attach(drain);
        }
    }
}

fn drain(py: Python<'_>) {
    if !try_claim_process(process::id()) {
        return;
    }
    // A Tokio wake may be inside call_soon_threadsafe and need the GIL to return.
    for operation in py.detach(|| SHUTDOWN.close()).into_values() {
        operation.cancel();
    }
}

pub(super) struct Shutdown {
    owner: u32,
    state: Mutex<State>,
    idle: Condvar,
}

#[derive(Default)]
struct State {
    closing: bool,
    active: usize,
    operations: HashMap<usize, Arc<Operation>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            owner: process::id(),
            state: Mutex::default(),
            idle: Condvar::new(),
        }
    }
}

impl Shutdown {
    pub(super) fn check_open(&self) -> PyResult<()> {
        if lock(&self.state).closing {
            Err(closing_error())
        } else {
            Ok(())
        }
    }

    pub(super) fn begin(&self) -> Option<Active<'_>> {
        let mut state = lock(&self.state);
        if state.closing {
            return None;
        }
        state.active += 1;
        Some(Active(self))
    }

    fn close(&self) -> HashMap<usize, Arc<Operation>> {
        let mut state = lock(&self.state);
        state.closing = true;
        while state.active != 0 {
            state = self.idle.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        mem::take(&mut state.operations)
    }
}

pub(super) struct Active<'a>(&'a Shutdown);

impl Active<'_> {
    pub(super) fn register(&self, operation: &Arc<Operation>) {
        lock(&self.0.state)
            .operations
            .insert(Arc::as_ptr(operation) as usize, Arc::clone(operation));
    }

    pub(super) fn unregister(&self, operation: &Arc<Operation>) {
        lock(&self.0.state)
            .operations
            .remove(&(Arc::as_ptr(operation) as usize));
    }
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        if self.0.owner != process::id() {
            return;
        }
        let mut state = lock(&self.0.state);
        state.active -= 1;
        if state.closing && state.active == 0 {
            self.0.idle.notify_all();
        }
    }
}

/// Keeps Tokio's copies of the waker from retaining Python objects after cancellation.
#[derive(Default)]
pub(super) struct CoroutineWaker(Mutex<Option<Waker>>);

impl CoroutineWaker {
    pub(super) fn set(&self, waker: Option<Waker>) {
        let old = mem::replace(&mut *lock(&self.0), waker);
        drop(old);
    }

    fn forward(&self, shutdown: &Shutdown) {
        let Some(_active) = shutdown.begin() else {
            return;
        };
        let waker = lock(&self.0).clone();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Wake for CoroutineWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if original_process() {
            self.forward(&SHUTDOWN);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        panic::{catch_unwind, resume_unwind},
        process,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        task::Wake,
        thread,
        time::{Duration, Instant},
    };

    use super::{CoroutineWaker, Shutdown, lock};

    #[test]
    fn closing_waits_for_an_active_wake_even_during_unwind() {
        let shutdown = Shutdown::default();
        let (done, finished) = mpsc::channel();
        thread::scope(|scope| {
            let result = catch_unwind(|| {
                let _wake = shutdown.begin().unwrap();
                scope.spawn(|| {
                    assert!(shutdown.close().is_empty());
                    done.send(()).unwrap();
                });

                let deadline = Instant::now() + Duration::from_secs(5);
                while shutdown.begin().is_some() {
                    assert!(Instant::now() < deadline, "shutdown did not close admission");
                    thread::yield_now();
                }
                assert!(matches!(finished.try_recv(), Err(mpsc::TryRecvError::Empty)));
                resume_unwind(Box::new("wake panicked"));
            });
            let panic = result.unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"wake panicked"));
            finished.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        assert!(shutdown.begin().is_none());
    }

    #[test]
    fn wake_requires_an_open_runtime_and_a_registered_waker() {
        #[derive(Default)]
        struct WakeCount(AtomicUsize);

        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let shutdown = Shutdown::default();
        let coroutine_waker = CoroutineWaker::default();
        let calls = Arc::new(WakeCount::default());
        let target = Arc::clone(&calls).into();
        coroutine_waker.set(Some(target));
        coroutine_waker.forward(&shutdown);
        assert_eq!(calls.0.load(Ordering::Relaxed), 1);

        coroutine_waker.set(None);
        coroutine_waker.forward(&shutdown);
        assert_eq!(calls.0.load(Ordering::Relaxed), 1);

        coroutine_waker.set(Some(Arc::clone(&calls).into()));
        assert!(shutdown.close().is_empty());
        coroutine_waker.forward(&shutdown);
        assert_eq!(calls.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn an_inherited_guard_does_not_change_the_active_count() {
        let shutdown = Shutdown {
            owner: process::id().wrapping_add(1),
            ..Shutdown::default()
        };
        drop(shutdown.begin().unwrap());
        assert_eq!(lock(&shutdown.state).active, 1);
    }
}
