//! `monty subprocess`: protocol worker mode.
//!
//! Runs [`monty_proto::worker::stdio`] with the Python engine: framed
//! [`pb::ClientRequest`](monty_proto::pb::ClientRequest)s in on stdin, the
//! worker's events out on stdout (see `monty-proto` for the schema and protocol rules).
//!
//! In this mode stdout carries only protocol frames; diagnostics go to stderr.

use std::process::ExitCode;

use monty_proto::worker::{PythonEngine, SessionBudget, Worker, stdio};
use monty_types::memory_limit_with_headroom;

/// Serves the protocol on stdio until EOF, `Shutdown` or a fatal error.
///
/// `prewarm_type_checker` selects [`Worker::with_prewarmed_type_checker`].
pub(crate) fn run(prewarm_type_checker: bool) -> ExitCode {
    stdio::run_worker_thread(
        move || {
            if prewarm_type_checker {
                Worker::with_prewarmed_type_checker()
            } else {
                Worker::<PythonEngine>::default()
            }
        },
        apply_budget,
    )
}

/// Sets the allocator's hard ceiling for `budget`.
///
/// It lives in the binary rather than the shared shell because each entry point
/// declares its own allocator: the wasm worker does the same in its own turn loop.
fn apply_budget(budget: SessionBudget) {
    let hard_memory_limit = memory_limit_with_headroom(budget.max_memory, budget.type_check);
    monty_alloc::set_hard_limit(hard_memory_limit).expect("monty-runtime must install LimitedAllocator globally");
}
