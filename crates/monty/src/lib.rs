#![doc = include_str!("../README.md")]
// these files first because they include macros for the rest of the crate to use
mod boundary_uuid;
mod heap;
mod heap_traits;

mod annotations;
mod args;
mod asyncio;
mod builtins;
mod bytecode;
mod codecs;
mod comparison;
mod dump_format;
mod dump_upgrade;
mod exception_private;
mod expressions;
mod frozen;
mod fstring;
mod function;
mod hash;
mod heap_data;
mod identity;
mod intern;
#[cfg(feature = "jit")]
mod jit;
mod modules;
mod name_map;
mod namespace;
mod object_bridge;
mod os_dispatch;
mod parse;
mod percent_format;
mod predicate;
mod prepare;
mod py_attrs;
mod py_value;
mod repl;
mod resource_checks;
mod run;
mod run_progress;
mod sorting;
mod source_map;
mod source_nesting;
mod str_format;
mod string_builder;
mod stringize;
mod truthiness;
mod types;
mod value;
mod vec_builder;
mod virtual_path;

#[cfg(all(
    heap_reader_compile_fail_tests,
    any(
        heap_reader_compile_fail_test_mutable_heap_field,
        heap_reader_compile_fail_test_mutable_heap_deref
    )
))]
#[path = "../tests/heap_reader_compile_fail_cases/arena.rs"]
mod heap_reader_arena_compile_fail_cases;

#[cfg(feature = "jit")]
#[doc(hidden)]
pub use crate::jit::native_runs as jit_native_runs;
#[cfg(feature = "ref-count-return")]
pub use crate::run::RefCountOutput;
/// The import names of every module the sandbox provides itself; see `SANDBOX_MODULE_NAMES` in `monty_types`.
#[must_use]
pub fn builtin_module_names() -> Vec<&'static str> {
    modules::StandardLib::names().collect()
}

pub use crate::{
    dump_format::{
        DUMP_VERSION, Dump, DumpDecodeError, DumpEncodeError, DumpError, MIN_SUPPORTED_DUMP_VERSION, Session,
        SessionRef, dump,
    },
    parse::type_check_nesting_exception,
    repl::{
        CheckedSource, MontyRepl, ReplContinuationMode, ReplFunctionCall, ReplNameLookup, ReplOsCall, ReplProgress,
        ReplResolveFutures, ReplStartError, detect_repl_continuation_mode,
    },
    run::MontyRun,
    run_progress::{FunctionCall, NameLookup, OsCall, ResolveFutures, RunProgress},
    source_nesting::source_within_nesting_bound,
};
