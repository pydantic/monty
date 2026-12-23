// napi macros generate code that triggers some clippy lints
#![expect(clippy::needless_pass_by_value, clippy::trivially_copy_pass_by_ref)]
#![doc = include_str!("../README.md")]

//! # Rust binding internals
//!
//! This crate is native-only. Browsers (where subprocesses do not exist) run
//! the sandbox in a Web Worker via the lean `monty-wasm-runtime` module and the
//! TypeScript pool in `ts/worker/`, not through napi — so there is no longer an
//! in-process napi surface or a wasm napi build.

mod convert;
mod exceptions;
mod limits;
mod os_policy;
mod pool;
mod telemetry;

pub use exceptions::{ExceptionInfo, Frame, JsMontyException};
pub use limits::JsResourceLimits;
use monty_types::{OsDelivery, OsFunctionKind};
pub use pool::{NativeCheckoutOptions, NativeMount, NativePool, NativePoolOptions, NativeSession};
pub use telemetry::{flush_telemetry, install_telemetry, set_telemetry_metrics_enabled};

/// `monty_pool::DEFAULT_MAX_CHECKOUTS_PER_WORKER`, so a test can pin the
/// TypeScript default (shared with the WASM pool, which cannot load this addon).
#[napi_derive::napi(js_name = "_defaultMaxCheckoutsPerWorker")]
#[must_use]
pub const fn default_max_checkouts_per_worker() -> u32 {
    monty_pool::DEFAULT_MAX_CHECKOUTS_PER_WORKER
}

/// The OS calls an `os` handler can receive, so a test can check
/// `OS_FUNCTION_NAMES` in `ts/osCalls.ts` against them.
#[napi_derive::napi(js_name = "_osFunctionNames")]
#[must_use]
pub fn os_function_names() -> Vec<&'static str> {
    OsFunctionKind::all()
        .filter(|kind| kind.delivery() == OsDelivery::OsHandler)
        .map(OsFunctionKind::name)
        .collect()
}

/// Returns the package version used for the OpenTelemetry instrumentation scope.
#[napi_derive::napi(js_name = "_montyVersion")]
#[must_use]
pub const fn monty_version() -> &'static str {
    monty_types::MONTY_VERSION
}
