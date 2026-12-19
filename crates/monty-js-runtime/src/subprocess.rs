//! `monty-js subprocess`: protocol worker mode over the JavaScript engine.
//!
//! The framed-stdio loop is [`monty_proto::worker::stdio`]; this module runs
//! it for [`JsEngine`] and applies the session's hard memory limit to the
//! allocator this binary declares.

use std::process::ExitCode;

use monty_proto::worker::{SessionBudget, Worker, stdio};
use monty_types::memory_limit_with_headroom;

use crate::engine::JsEngine;

/// Serves the protocol on a worker thread until the client is done.
pub(crate) fn run() -> ExitCode {
    stdio::run_worker_thread(Worker::<JsEngine>::default, apply_budget)
}

/// Sets the allocator's hard ceiling for `budget`.
fn apply_budget(budget: SessionBudget) {
    let hard_memory_limit = memory_limit_with_headroom(budget.max_memory, budget.type_check);
    monty_alloc::set_hard_limit(hard_memory_limit).expect("monty-js-runtime must install LimitedAllocator globally");
}
