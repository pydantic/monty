//! Stateful REPL execution support for Monty.
//!
//! This module implements incremental snippet execution where each new snippet
//! is compiled and executed against persistent heap/namespace state without
//! replaying previously executed snippets.
//!
//! The session's compiler tables (`NameMap`, `Interns`) are append-only and are
//! *moved* into each snippet's `Executor` and back via `commit_executor`, never
//! cloned, so the cost of a feed depends on the snippet, not on how much the
//! session has already run.

mod dump;

use std::{mem, sync::Arc};

use ahash::AHashMap;
use monty_types::{
    CallArgs, ExcType, MontyException, MontyObject, MontyUuid, NamedValues, OsFunctionCall, OsPolicy, PrintWriter,
    ResourceTracker, SOURCE_SCAN_THRESHOLD, SourceRange, StackFrame,
    unstable::{self, MontyGraph, NodeId},
};
use ruff_python_ast::{Mod, helpers::is_compound_statement, token::TokenKind};
use ruff_python_parser::{InterpolatedStringErrorType, LexicalErrorType, Mode, ParseError, ParseErrorType, Parsed};
use ruff_text_size::{TextLen, TextRange};

use crate::{
    args::{ArgValues, KwargsValues},
    bytecode::{ExecutionState, FrameExit, SuspendedExecution, VM, VMSnapshot},
    defer_drop,
    exception_private::{ExcTypeExt, RunError, RunResult},
    heap::{DropWithContext, Heap, HeapData, HeapReader},
    intern::{Interns, StringId},
    name_map::NameMap,
    object_bridge::{MontyGraphExt, MontyObjectExt},
    parse::{CodeRange, check_source_length, source_nesting_exception},
    run::{CompileOptions, DEFAULT_CWD, Executor, Program, ReplSession, SessionTables},
    run_progress::{
        ConvertedExit, ExtFunctionResult, LookupScope, NameLookupResult, check_snapshot_from_converted,
        convert_frame_exit, resume_host_lookup, resume_vm, resume_with_result,
    },
    source_map::{SourceMap, StackFrameExt},
    source_nesting::{parse_shallow, source_within_nesting_bound},
    types::tuple::allocate_tuple,
    value::Value,
    virtual_path::canonical_cwd,
};

/// Stateful REPL session that executes snippets incrementally without replay.
///
/// [`MontyRepl`] preserves heap and global variable state between snippets.
/// Each [`feed_run`](Self::feed_run) or [`feed_start`](Self::feed_start) call compiles and executes only the new snippet against the current
/// state, avoiding the cost and semantic risks of replaying prior code.
/// Deserialization requires trusted, unmodified state; see [`crate::Dump::load`].
#[derive(Debug, serde::Deserialize)]
#[serde(from = "dump::DumpedRepl")]
pub struct MontyRepl {
    /// Script name used for runtime error messages and REPL identification,
    /// and what `__file__` places under the working directory a snippet starts in.
    ///
    /// Incremental `feed()` / `start()` snippets intentionally use internal script names
    /// like `<python-input-0>` to match CPython's interactive traceback style.
    script_name: Arc<str>,
    /// Counter for generated `<python-input-N>` execution filenames.
    next_input_id: u64,
    /// Stable mapping of global variable names to namespace slot IDs.
    ///
    /// Moved into each snippet's `Executor` rather than cloned (see
    /// [`commit_executor`](Self::commit_executor)); empty while a snippet is in
    /// flight or suspended, when the executor's copy is authoritative.
    global_names: NameMap,
    /// Persistent intern table across snippets so intern/function IDs remain valid.
    ///
    /// Same ownership hand-off as `global_names`.
    interns: Interns,
    /// Source text of every snippet that has been fed, keyed by its
    /// generated script name (`<python-input-N>`).
    ///
    /// Required because a traceback raised in snippet N can include frames
    /// from functions defined in snippet M < N. Those frames carry
    /// `CodeRange` byte offsets that index into snippet M's source, so the
    /// diagnostic pass must be able to look that source up by filename —
    /// the current snippet's `Executor.code` is not sufficient.
    sources: AHashMap<String, Arc<str>>,
    /// [`CompileOptions`] applied to every snippet fed to this session, fixed
    /// at construction so all snippets compile consistently.
    options: CompileOptions,
    /// OS-call policies shared with each snippet's executor.
    /// See [`with_os_policy`](Self::with_os_policy).
    os_policy: Arc<OsPolicy>,
    /// Host capability for binary file writes; replaced by the restoring host on load.
    legacy_binary_writes: bool,
    /// Whether a feed has run `from __future__ import annotations`, which then
    /// applies to every later feed, as in CPython's interactive mode.
    future_annotations: bool,
    /// Persistent heap across snippets.
    heap: Heap,
    /// Globals and environment shared by every snippet.
    state: ExecutionState,
}

impl MontyRepl {
    /// The session heap and interns, for a dump upgrade of an idle session.
    pub(crate) fn heap_and_interns(&mut self) -> (&mut Heap, &mut Interns) {
        (&mut self.heap, &mut self.interns)
    }

    /// Creates an empty REPL session with no code parsed or executed.
    ///
    /// All code execution is driven through [`feed_run`](Self::feed_run) or [`feed_start`](Self::feed_start). This separates
    /// construction from execution, matching the pattern used by [`MontyRun::new`](crate::MontyRun::new).
    /// The [`CompileOptions`] apply to every snippet fed to the session.
    #[must_use]
    pub fn new(script_name: &str, resource_tracker: ResourceTracker, options: CompileOptions) -> Self {
        let heap = Heap::new(0, resource_tracker);

        Self {
            script_name: Arc::from(script_name),
            next_input_id: 0,
            global_names: NameMap::new(),
            interns: Interns::default(),
            sources: AHashMap::new(),
            options,
            os_policy: Arc::new(OsPolicy::default()),
            legacy_binary_writes: false,
            future_annotations: false,
            heap,
            state: ExecutionState::new(Vec::new(), Arc::from(DEFAULT_CWD)),
        }
    }

    /// The [`CompileOptions`] every snippet fed to this session compiles with.
    #[must_use]
    pub fn options(&self) -> CompileOptions {
        self.options
    }

    /// Checks source length and parser nesting before a host type-checks or compiles a snippet.
    /// The returned [`CheckedSource`] lets [`feed_start_checked`](Self::feed_start_checked) skip the scan.
    /// Plain feeds perform these checks themselves.
    ///
    /// # Errors
    /// A located `SyntaxError` if source exceeds `u32::MAX` UTF-8 bytes or its nesting bound.
    pub fn check_source<'a>(&self, code: &'a str) -> Result<CheckedSource<'a>, MontyException> {
        source_nesting_exception(code, &self.script_name, self.options.source_scan_threshold)?;
        Ok(CheckedSource(code))
    }

    /// Replaces the default clock, sleep and random initialization policies
    /// on every path, including [`feed_start`](Self::feed_start). See
    /// [`MontyRun::with_os_policy`](crate::MontyRun::with_os_policy).
    #[must_use]
    pub fn with_os_policy(mut self, os_policy: OsPolicy) -> Self {
        self.set_os_policy(os_policy);
        self
    }

    /// Selects write/append-only file I/O for a host without positional writes.
    pub fn set_legacy_binary_writes(&mut self, legacy: bool) {
        self.legacy_binary_writes = legacy;
    }

    /// Replaces the session's OS-call policies in place, for a host restoring
    /// a dump under its own policy (see [`ReplProgress::set_os_policy`]).
    pub fn set_os_policy(&mut self, os_policy: OsPolicy) {
        self.os_policy = Arc::new(os_policy);
    }

    /// Switches the sandbox working directory (initially `/`).
    ///
    /// `cwd` is an absolute POSIX virtual path, normalized here like
    /// [`MontyRun::set_cwd`](crate::MontyRun::set_cwd): `os.getcwd()` reports
    /// it and relative paths in `open()` / `os` / `pathlib` calls resolve
    /// against it before reaching the host. The directory then persists across
    /// snippets, including a snippet's `os.chdir`, until the host switches it
    /// again.
    pub fn set_cwd(&mut self, cwd: &str) {
        self.state.cwd = canonical_cwd(cwd);
    }

    /// Returns the resource tracker that will be used for the next snippet.
    ///
    /// This is primarily intended for host integrations that need to attach
    /// per-execution state, such as cancellation markers, to an existing REPL.
    pub fn tracker(&self) -> &ResourceTracker {
        &self.heap.tracker
    }

    /// Returns mutable access to the resource tracker for the next snippet.
    ///
    /// REPL hosts use this to install ephemeral execution controls, such as
    /// async cancellation flags, before calling [`feed_start`](Self::feed_start).
    pub fn tracker_mut(&mut self) -> &mut ResourceTracker {
        &mut self.heap.tracker
    }

    /// Number of live heap entries (excluding the empty-tuple singleton) —
    /// `ref-count-return`-only introspection for GC tests.
    #[cfg(feature = "ref-count-return")]
    #[must_use]
    pub fn heap_entry_count(&self) -> usize {
        self.heap.entry_count()
    }

    /// Starts executing a new snippet and returns suspendable REPL progress.
    ///
    /// This is the REPL equivalent of [`MontyRun::start`](crate::MontyRun::start): execution may complete,
    /// suspend at external calls / OS calls / unresolved futures, or raise a Python
    /// exception. Resume with the returned state object and eventually recover the
    /// updated REPL from [`ReplProgress::into_complete`].
    ///
    /// Unlike [`MontyRepl::feed_run`], this method consumes `self` so runtime state can be
    /// safely moved into snapshot objects for serialization and cross-process resume.
    ///
    /// On a Python-level runtime exception the REPL is **not** destroyed: it is
    /// returned inside [`ReplStartError`] so the caller can continue feeding
    /// subsequent snippets against the same heap and namespace state.
    ///
    /// The snippet is scanned for nesting first; [`feed_start_checked`](Self::feed_start_checked)
    /// takes one [`check_source`](Self::check_source) already vetted.
    ///
    /// # Errors
    /// Returns a boxed [`ReplStartError`] for syntax, compile-time, or runtime
    /// failures — the REPL session is always preserved inside the error.
    pub fn feed_start(
        self,
        code: &str,
        inputs: impl Into<NamedValues>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        match self.check_source(code) {
            Ok(checked_code) => self.feed_start_checked(checked_code, inputs, print),
            Err(error) => Err(Box::new(ReplStartError { repl: self, error })),
        }
    }

    /// [`feed_start`](Self::feed_start) for a snippet [`check_source`](Self::check_source)
    /// already vetted, so the scan is not repeated.
    ///
    /// # Errors
    /// As [`feed_start`](Self::feed_start).
    pub fn feed_start_checked(
        self,
        code: CheckedSource<'_>,
        inputs: impl Into<NamedValues>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        let code = code.0;
        let mut this = self;
        if code.is_empty() {
            return Ok(ReplProgress::Complete {
                repl: this,
                value: MontyObject::none(),
            });
        }

        let (input_values, names) = unstable::into_named_values_parts(inputs.into());
        let (input_names, input_ids): (Vec<_>, Vec<_>) = names.into_iter().unzip();

        let input_script_name = this.next_input_script_name();
        // Preserve this snippet's source (see `feed_run` for rationale).
        let code: Arc<str> = Arc::from(code);
        this.sources.insert(input_script_name.clone(), Arc::clone(&code));
        let session = ReplSession {
            script_name: &this.script_name,
            cwd: &this.state.cwd,
            os_policy: &this.os_policy,
            legacy_binary_writes: this.legacy_binary_writes,
            future_annotations: this.future_annotations,
        };
        let mut executor = match Executor::new_repl_snippet(
            code,
            &input_script_name,
            &mut this.global_names,
            &mut this.interns,
            &input_names,
            this.options,
            session,
        ) {
            Ok(exec) => exec,
            Err(error) => return Err(Box::new(ReplStartError { repl: this, error })),
        };
        this.future_annotations = executor.program.module_code.future_annotations();

        this.ensure_globals_size(executor.namespace_size());

        this.heap.tracker.on_feed_start();
        match HeapReader::with(
            &mut this.heap,
            &mut (&mut executor, &mut this.state, print),
            |reader, (executor, state, print)| {
                let mut vm = VM::new(state, &mut executor.tables, &executor.program, reader, print.reborrow());

                inject_inputs_into_vm(&executor.program, input_values, &input_ids, &mut vm)?;

                let vm_result = vm.run_external();

                // Convert while VM alive, then snapshot if suspended
                let converted = convert_frame_exit(vm_result, &mut vm);
                let vm_state = check_snapshot_from_converted(&converted, vm);
                Ok((converted, vm_state))
            },
        ) {
            Ok((converted, vm_state)) => build_repl_progress(converted, vm_state, executor, this),
            Err(error) => {
                this.commit_executor(executor);
                Err(Box::new(ReplStartError { repl: this, error }))
            }
        }
    }

    /// Feeds and executes a new snippet against the current REPL state to completion.
    ///
    /// This compiles only `code` using the existing global slot map, extends the
    /// global namespace if new names are introduced, and executes the snippet once.
    /// Previously executed snippets are never replayed. If execution raises after
    /// partially mutating globals, those mutations remain visible in later feeds,
    /// matching Python REPL semantics.
    ///
    /// The snippet is scanned for nesting first.
    ///
    /// # Errors
    /// Returns [`MontyException`] for syntax/compile/runtime failures.
    pub fn feed_run(
        &mut self,
        code: &str,
        inputs: impl Into<NamedValues>,
        print: PrintWriter<'_>,
    ) -> Result<MontyObject, MontyException> {
        if code.is_empty() {
            return Ok(MontyObject::none());
        }
        source_nesting_exception(code, &self.script_name, self.options.source_scan_threshold)?;

        let (input_values, names) = unstable::into_named_values_parts(inputs.into());
        let (input_names, input_ids): (Vec<_>, Vec<_>) = names.into_iter().unzip();

        let input_script_name = self.next_input_script_name();
        // Preserve this snippet's source before anything can fail, so later
        // tracebacks with frames from this snippet can still resolve line/
        // column/preview information — `Executor.code` only survives until
        // the next feed. The one copy of the text is shared with the executor.
        let code: Arc<str> = Arc::from(code);
        self.sources.insert(input_script_name.clone(), Arc::clone(&code));
        let session = ReplSession {
            script_name: &self.script_name,
            cwd: &self.state.cwd,
            os_policy: &self.os_policy,
            legacy_binary_writes: self.legacy_binary_writes,
            future_annotations: self.future_annotations,
        };
        let mut executor = Executor::new_repl_snippet(
            code,
            &input_script_name,
            &mut self.global_names,
            &mut self.interns,
            &input_names,
            self.options,
            session,
        )?;
        self.future_annotations = executor.program.module_code.future_annotations();

        self.ensure_globals_size(executor.namespace_size());

        self.heap.tracker.on_feed_start();
        let result = HeapReader::with(
            &mut self.heap,
            &mut (&mut executor, &mut self.state, print),
            |reader, (executor, state, print)| {
                let mut vm = VM::new(state, &mut executor.tables, &executor.program, reader, print.reborrow());

                inject_inputs_into_vm(&executor.program, input_values, &input_ids, &mut vm)?;
                Ok(Program::run_to_completion(&mut vm))
            },
        );

        // Commit compiler metadata even on runtime errors.
        // Snippets can mutate globals before raising, and those values may contain
        // FunctionId/StringId values that must be interpreted with the updated tables.
        self.commit_executor(executor);

        // Resolve every traceback frame against the source of the snippet that
        // produced it — frames from earlier snippets live in `self.sources`.
        result?.map_err(|e| {
            e.into_python_exception(&self.interns, |fname| self.sources.get(fname).map(|source| &**source))
        })
    }

    /// Calls a Python function defined in the session by name.
    ///
    /// Looks up the function, then executes a synthetic `<python-input-N>`
    /// call expression so failures include a visible host call site.
    ///
    /// # Errors
    /// Returns [`MontyException`] if the function is not found, not callable,
    /// raises an exception, or encounters an external function call.
    pub fn call_function(
        &mut self,
        name: &str,
        args: impl Into<CallArgs>,
        print: PrintWriter<'_>,
    ) -> Result<MontyObject, MontyException> {
        let args: CallArgs = args.into();
        // The synthetic call site is `name(*args)`: keyword arguments have
        // no slot, so they are refused rather than silently dropped.
        if args.kwargs().len() != 0 {
            return Err(ExcType::type_error("call_function() takes positional arguments only")
                .into_python_exception(&self.interns, |fname| self.sources.get(fname).map(|source| &**source)));
        }
        let Some(name_id) = self.interns.get_string_id_by_name(name) else {
            return Err(RunError::from(ExcType::name_error(name))
                .into_python_exception(&self.interns, |fname| self.sources.get(fname).map(|source| &**source)));
        };
        let Some(slot_idx) = self.global_names.get(name_id) else {
            return Err(RunError::from(ExcType::name_error(name))
                .into_python_exception(&self.interns, |fname| self.sources.get(fname).map(|source| &**source)));
        };
        if matches!(self.state.globals.get(slot_idx.index()), None | Some(Value::Undefined)) {
            return Err(RunError::from(ExcType::name_error(name))
                .into_python_exception(&self.interns, |fname| self.sources.get(fname).map(|source| &**source)));
        }

        let input_script_name = self.next_input_script_name();
        // The name map is cloned (it is small) so a failed setup leaves the
        // session's intact; both it and the interns come back after the call.
        let mut executor = Executor::new_repl_function_call(
            name,
            name_id,
            slot_idx,
            args.args().len(),
            &input_script_name,
            self.global_names.clone(),
            &mut self.interns,
            self.options,
            ReplSession {
                script_name: &self.script_name,
                cwd: &self.state.cwd,
                os_policy: &self.os_policy,
                legacy_binary_writes: self.legacy_binary_writes,
                future_annotations: self.future_annotations,
            },
        )?;
        self.sources.insert(input_script_name, executor.program.code.clone());

        self.ensure_globals_size(executor.namespace_size());
        // A host-driven call is its own unit of work, so it opens a fresh feed.
        self.heap.tracker.on_feed_start();
        let result = HeapReader::with(
            &mut self.heap,
            &mut (&mut executor, &mut self.state, print),
            |reader, (executor, state, print)| {
                let vm = &mut VM::new(state, &mut executor.tables, &executor.program, reader, print.reborrow());

                let args_slot = executor.program.input_slots[0].index();
                let result = match convert_args(args, vm) {
                    Ok(args) => {
                        let (args, kwargs) = args.into_parts();
                        debug_assert!(kwargs.is_empty(), "host function calls only have positional arguments");
                        kwargs.drop_with(vm);
                        let args_tuple = allocate_tuple(args.collect(), vm.heap);
                        let old = mem::replace(&mut vm.globals[args_slot], args_tuple);
                        old.drop_with(vm);

                        let mut run_result = vm.run_external();
                        loop {
                            run_result = match run_result {
                                Ok(FrameExit::Return(value)) => {
                                    break vm
                                        .export_on_clock(|vm| MontyObject::export(value, vm))
                                        .map_err(|error| {
                                            error.into_python_exception(vm.interns, |fname| {
                                                self.sources.get(fname).map(|source| &**source)
                                            })
                                        });
                                }
                                // No host answers inside a host-driven call, so the
                                // lookup is `Undefined`: `hasattr()` is False,
                                // `getattr()` yields its default.
                                Ok(FrameExit::AttrLookup {
                                    effect: Some(effect), ..
                                }) => {
                                    let value = effect.apply(None, vm);
                                    vm.push(value);
                                    vm.run_external()
                                }
                                Ok(exit) => {
                                    let error = vm.unsupported_frame_exit(exit);
                                    vm.resume_with_exception(error)
                                }
                                Err(error) => {
                                    break Err(error.into_python_exception(vm.interns, |fname| {
                                        self.sources.get(fname).map(|source| &**source)
                                    }));
                                }
                            };
                        }
                    }
                    Err(error) => Err(error),
                };

                // The call may have bound new globals (`exec()` in the function),
                // so the whole namespace is kept; only the argument tuple goes.
                mem::replace(&mut vm.globals[args_slot], Value::Undefined).drop_with(vm);
                result
            },
        );
        self.global_names = executor.tables.global_names;
        self.interns = executor.tables.interns;
        result
    }

    /// Returns a list of all callable function names defined in the session.
    ///
    /// Includes functions, closures, and functions with default arguments.
    /// Does not include builtins or external functions.
    #[must_use]
    pub fn function_names(&self) -> Vec<&str> {
        self.global_names
            .iter()
            .filter_map(|(ns_id, name_id)| {
                let idx = ns_id.index();
                if idx < self.state.globals.len() && is_callable(&self.state.globals[idx], &self.heap) {
                    Some(self.interns.get_str(name_id))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns whether a function with the given name exists in the session.
    #[must_use]
    pub fn has_function(&self, name: &str) -> bool {
        let Some(name_id) = self.interns.get_string_id_by_name(name) else {
            return false;
        };
        self.global_names.get(name_id).is_some_and(|ns_id| {
            let idx = ns_id.index();
            idx < self.state.globals.len() && is_callable(&self.state.globals[idx], &self.heap)
        })
    }

    /// Takes the session's compiler tables back from a finished snippet's executor.
    ///
    /// [`Executor::new_repl_snippet`] moves `global_names` and `interns` into the
    /// executor instead of cloning them, so this must run on *every* path that
    /// is done with an executor — success, runtime error, or abandoning a
    /// suspended snippet. Skipping it would leave the session with empty
    /// tables while globals still hold `FunctionId`/`StringId` values from
    /// the snippet.
    fn commit_executor(&mut self, executor: Executor) {
        let SessionTables { global_names, interns } = executor.tables;
        self.global_names = global_names;
        self.interns = interns;
    }

    /// Grows the globals vector to at least `size` slots.
    ///
    /// Newly introduced slots are initialized to `Undefined` to keep slot alignment
    /// with the compiler's global-name map.
    fn ensure_globals_size(&mut self, size: usize) {
        if self.state.globals.len() < size {
            self.state.globals.resize_with(size, || Value::Undefined);
        }
    }

    /// The filename the next snippet will run as, which a host can name in a
    /// [`SourceRange`] it reports ahead of that snippet.
    ///
    /// CPython labels interactive inputs as `<python-input-N>`. Snippets and
    /// host function calls share this sequence so every traceback call site
    /// can be correlated with the session's execution history.
    #[must_use]
    pub fn next_script_name(&self) -> String {
        format!("<python-input-{}>", self.next_input_id)
    }

    /// Takes the next interactive execution's filename; see [`Self::next_script_name`].
    fn next_input_script_name(&mut self) -> String {
        let name = self.next_script_name();
        self.next_input_id += 1;
        name
    }
}

/// A snippet [`MontyRepl::check_source`] found within the source-length and nesting bounds,
/// which [`MontyRepl::feed_start_checked`] therefore need not scan again.
///
/// The verdict used the checking REPL's `source_scan_threshold`, so feed it
/// to that REPL (or one configured alike), as the worker does.
#[derive(Debug, Clone, Copy)]
pub struct CheckedSource<'a>(&'a str);

impl<'a> CheckedSource<'a> {
    /// The checked snippet, for the type checker and import scan that run before the feed.
    #[must_use]
    pub fn code(&self) -> &'a str {
        self.0
    }
}

impl Drop for MontyRepl {
    fn drop(&mut self) {
        self.state.clear_heap_values(&mut self.heap);
    }
}

// ---------------------------------------------------------------------------
// ReplProgress and per-variant structs
// ---------------------------------------------------------------------------

/// Result of a single suspendable REPL snippet execution.
///
/// This mirrors [`RunProgress`](crate::RunProgress) but returns the updated [`MontyRepl`] on completion
/// so callers can continue feeding additional snippets without replaying prior code.
/// Each variant (except [`Complete`](Self::Complete)) wraps a dedicated struct with only the relevant
/// resume methods. Deserialization requires trusted, unmodified state; see [`crate::Dump::load`].
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub enum ReplProgress {
    /// Execution paused at an external function call or dataclass method call.
    FunctionCall(ReplFunctionCall),
    /// Execution paused for an OS-level operation.
    OsCall(ReplOsCall),
    /// All async tasks are blocked waiting for external futures to resolve.
    ResolveFutures(ReplResolveFutures),
    /// Execution paused for an unresolved name lookup.
    NameLookup(ReplNameLookup),
    /// Snippet execution completed with the updated REPL and result value.
    Complete {
        /// Updated REPL session state to continue feeding snippets.
        repl: MontyRepl,
        /// Final result produced by the snippet.
        value: MontyObject,
    },
}

/// Error returned when a REPL snippet raises a Python exception during [`feed_start`](MontyRepl::feed_start) or a `resume()`.
///
/// Unlike syntax/compile errors which consume the REPL, runtime errors preserve
/// the full session state so the caller can inspect the error and continue feeding
/// subsequent snippets. Any global mutations that occurred before the exception
/// remain visible in the returned `repl`.
#[derive(Debug)]
pub struct ReplStartError {
    /// REPL session state after the failed snippet — ready for further use.
    pub repl: MontyRepl,
    /// The Python exception that was raised.
    pub error: MontyException,
}

impl ReplProgress {
    /// The session heap and the interns its values refer to, for a dump upgrade.
    /// While a snippet is in flight the executor holds the session's interns.
    pub(crate) fn heap_and_interns(&mut self) -> (&mut Heap, &mut Interns) {
        match self {
            Self::FunctionCall(ReplFunctionCall { snapshot, .. })
            | Self::OsCall(ReplOsCall { snapshot, .. })
            | Self::NameLookup(ReplNameLookup { snapshot, .. })
            | Self::ResolveFutures(ReplResolveFutures { snapshot, .. }) => {
                (&mut snapshot.repl.heap, &mut snapshot.executor.tables.interns)
            }
            Self::Complete { repl, .. } => repl.heap_and_interns(),
        }
    }

    /// Consumes the progress and returns the [`ReplFunctionCall`] struct.
    #[must_use]
    pub fn into_function_call(self) -> Option<ReplFunctionCall> {
        match self {
            Self::FunctionCall(call) => Some(call),
            _ => None,
        }
    }

    /// Consumes the progress and returns the [`ReplResolveFutures`] struct.
    #[must_use]
    pub fn into_resolve_futures(self) -> Option<ReplResolveFutures> {
        match self {
            Self::ResolveFutures(state) => Some(state),
            _ => None,
        }
    }

    /// Consumes the progress and returns the [`ReplNameLookup`] struct.
    #[must_use]
    pub fn into_name_lookup(self) -> Option<ReplNameLookup> {
        match self {
            Self::NameLookup(lookup) => Some(lookup),
            _ => None,
        }
    }

    /// Consumes the progress and returns the completed REPL and value.
    #[must_use]
    pub fn into_complete(self) -> Option<(MontyRepl, MontyObject)> {
        match self {
            Self::Complete { repl, value } => Some((repl, value)),
            _ => None,
        }
    }

    /// Extracts the REPL session from any progress variant, discarding
    /// the in-flight execution state.
    ///
    /// Use this to recover the REPL when you need to abandon the current
    /// snippet (e.g. because [`feed_run`](MontyRepl::feed_run) doesn't support async futures).
    /// The REPL state reflects any mutations that occurred before the
    /// snapshot was taken.
    #[must_use]
    pub fn into_repl(self) -> MontyRepl {
        match self {
            Self::FunctionCall(call) => call.into_repl(),
            Self::OsCall(call) => call.into_repl(),
            Self::ResolveFutures(state) => state.into_repl(),
            Self::NameLookup(lookup) => lookup.into_repl(),
            Self::Complete { repl, .. } => repl,
        }
    }

    /// Returns the session's resource tracker, whatever the progress state.
    ///
    /// Lets hosts read resource accounting — e.g. cumulative execution time
    /// to report as telemetry — at any suspension point without consuming the
    /// progress.
    pub fn tracker(&self) -> &ResourceTracker {
        match self {
            Self::FunctionCall(call) => call.snapshot.repl.tracker(),
            Self::OsCall(call) => call.snapshot.repl.tracker(),
            Self::ResolveFutures(state) => state.snapshot.repl.tracker(),
            Self::NameLookup(lookup) => lookup.snapshot.repl.tracker(),
            Self::Complete { repl, .. } => repl.tracker(),
        }
    }

    /// Returns the mutable tracker so hosts can tighten restored limits before resuming execution.
    pub fn tracker_mut(&mut self) -> &mut ResourceTracker {
        match self {
            Self::FunctionCall(call) => call.snapshot.repl.tracker_mut(),
            Self::OsCall(call) => call.snapshot.repl.tracker_mut(),
            Self::ResolveFutures(state) => state.snapshot.repl.tracker_mut(),
            Self::NameLookup(lookup) => lookup.snapshot.repl.tracker_mut(),
            Self::Complete { repl, .. } => repl.tracker_mut(),
        }
    }

    /// Applies the restoring host's binary-write capability to every resumed execution path.
    pub fn set_legacy_binary_writes(&mut self, legacy: bool) {
        match self {
            Self::FunctionCall(call) => call.snapshot.set_legacy_binary_writes(legacy),
            Self::OsCall(call) => call.snapshot.set_legacy_binary_writes(legacy),
            Self::ResolveFutures(state) => state.snapshot.set_legacy_binary_writes(legacy),
            Self::NameLookup(lookup) => lookup.snapshot.set_legacy_binary_writes(legacy),
            Self::Complete { repl, .. } => repl.set_legacy_binary_writes(legacy),
        }
    }

    /// Replaces the OS-call policies of the session and of a suspended snippet.
    ///
    /// A dump carries the policy it was taken under; hosts restoring it call this
    /// so the restoring side's clock, zone, sleep and entropy policy governs every
    /// later call. A call already suspended keeps the shape it was issued with.
    pub fn set_os_policy(&mut self, os_policy: OsPolicy) {
        let os_policy = Arc::new(os_policy);
        match self {
            Self::FunctionCall(call) => call.snapshot.set_os_policy(os_policy),
            Self::OsCall(call) => call.snapshot.set_os_policy(os_policy),
            Self::ResolveFutures(state) => state.snapshot.set_os_policy(os_policy),
            Self::NameLookup(lookup) => lookup.snapshot.set_os_policy(os_policy),
            Self::Complete { repl, .. } => repl.os_policy = os_policy,
        }
    }
}

// ---------------------------------------------------------------------------
// ReplFunctionCall
// ---------------------------------------------------------------------------

/// REPL execution paused at an external function call or host-class method call.
///
/// Resume with [`resume`](Self::resume) to provide the return value and continue,
/// or [`resume_pending`](Self::resume_pending) to push an `ExternalFuture` for async resolution.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ReplFunctionCall {
    /// The name of the function or method being called.
    pub function_name: String,
    /// The arguments: one arena holding every positional and keyword value.
    pub args: CallArgs,
    /// Unique identifier for this call (used for async correlation).
    pub call_id: u32,
    /// Uuid of the routed receiver — an instance, or a class type (a
    /// classmethod call, or construction spelled `__call__`); `None` for
    /// plain external function calls. The receiver is NOT included in `args`.
    pub object_id: Option<MontyUuid>,
    /// The host may await a coroutine and answer with [`Self::resume_eager`].
    pub allow_eager_await: bool,
    /// The callee is an async host function: the host may answer with
    /// [`Self::resume_pending`] without running it first.
    #[serde(default)]
    pub is_async: bool,
    /// Where the call expression is in the source.
    pub position: SourceRange,
    /// Internal REPL execution snapshot.
    snapshot: ReplSnapshot,
}

impl ReplFunctionCall {
    /// Extracts the REPL session, discarding the in-flight execution state.
    ///
    /// Discards the suspended snippet, keeping its changes to the session.
    #[must_use]
    pub fn into_repl(self) -> MontyRepl {
        self.snapshot.into_repl()
    }

    /// Resumes snippet execution with an external result.
    pub fn resume(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.run(result.into(), print)
    }

    /// Resumes execution by pushing an `ExternalFuture` for async resolution.
    ///
    /// Uses `self.call_id` internally — no need to pass it again.
    pub fn resume_pending(self, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.run(ExtFunctionResult::Future(self.call_id), print)
    }

    /// [`Self::resume_pending`] without starting a new turn, for a call the sandbox
    /// starts without suspending: sandbox execution time so far keeps counting
    /// against `max_turn_duration`. Host time is never counted.
    pub fn resume_pending_in_turn(self, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot
            .run_inner(ExtFunctionResult::Future(self.call_id), None, Turn::Continue, print)
    }

    /// [`Self::resume`] without starting a new turn; see [`Self::resume_pending_in_turn`].
    pub fn resume_in_turn(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.run_inner(result.into(), None, Turn::Continue, print)
    }

    /// Resumes with a settled coroutine, preserving its awaitable value and exception timing.
    /// Only use when [`Self::allow_eager_await`] is true; synchronous returns use [`Self::resume`].
    pub fn resume_eager(
        self,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.run_inner(
            result.map_or_else(ExtFunctionResult::Error, ExtFunctionResult::Return),
            Some(self.call_id),
            Turn::New,
            print,
        )
    }

    /// Aborts the snippet with an uncatchable exception; see [`ReplOsCall::abort`].
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.abort(exc, print)
    }
}

// ---------------------------------------------------------------------------
// ReplOsCall
// ---------------------------------------------------------------------------

/// REPL execution paused for an OS-level operation.
///
/// Resume with `resume(result, print)` to provide the OS call result and continue.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ReplOsCall {
    /// Typed OS-call dispatch value (variant + args).
    pub function_call: OsFunctionCall,
    /// Unique identifier for this call (used for async correlation).
    pub call_id: u32,
    /// The host may await its wait and answer with [`Self::resume_eager`];
    /// see [`OsCall::allow_eager_await`](crate::OsCall::allow_eager_await).
    pub allow_eager_await: bool,
    /// Where the call expression is in the source.
    pub position: SourceRange,
    /// Internal REPL execution snapshot.
    snapshot: ReplSnapshot,
}

impl ReplOsCall {
    /// Extracts the REPL session, discarding the in-flight execution state.
    ///
    /// Discards the suspended snippet, keeping its changes to the session.
    #[must_use]
    pub fn into_repl(self) -> MontyRepl {
        self.snapshot.into_repl()
    }

    /// Resumes snippet execution with the OS call result.
    pub fn resume(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.run(result.into(), print)
    }

    /// REPL mirror of [`crate::OsCall::resume_with`] — dispatches the call
    /// to `handler` (which receives the [`OsFunctionCall`] by value, so
    /// write payloads move without cloning) and resumes with its result.
    pub fn resume_with(
        self,
        print: PrintWriter<'_>,
        handler: impl FnOnce(OsFunctionCall) -> ExtFunctionResult,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        let result = handler(self.function_call);
        self.snapshot.run(result, print)
    }

    /// Raises `exc` uncatchably at the suspended call.
    ///
    /// Resumes with the wait already performed; see
    /// [`OsCall::resume_eager`](crate::OsCall::resume_eager). Only use when
    /// [`Self::allow_eager_await`] is true.
    pub fn resume_eager(
        self,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.run_inner(
            result.map_or_else(ExtFunctionResult::Error, ExtFunctionResult::Return),
            Some(self.call_id),
            Turn::New,
            print,
        )
    }

    /// Always returns `Err` with a reusable session; see [`crate::OsCall::abort`].
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.abort(exc, print)
    }
}

// ---------------------------------------------------------------------------
// ReplNameLookup
// ---------------------------------------------------------------------------

/// REPL execution paused for an unresolved name lookup, or — when
/// [`object_id`](Self::object_id) is set — a lazy attribute lookup on a
/// host-backed object (a class instance or class type).
///
/// The host should check if the name corresponds to a known external function,
/// value, or instance attribute. Call [`resume`](Self::resume) with the
/// appropriate [`NameLookupResult`]. The namespace slot and scope are managed
/// internally.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct ReplNameLookup {
    /// The name being looked up.
    pub name: String,
    /// Where the name (or attribute access) is in the source.
    pub position: SourceRange,
    /// Where the resolved value lands (namespace slot or host attribute).
    scope: LookupScope,
    /// Internal REPL execution snapshot.
    snapshot: ReplSnapshot,
}

impl ReplNameLookup {
    /// Extracts the REPL session, discarding the in-flight execution state.
    ///
    /// Discards the suspended snippet, keeping its changes to the session.
    #[must_use]
    pub fn into_repl(self) -> MontyRepl {
        self.snapshot.into_repl()
    }

    /// Identity of the receiver for a lazy attribute lookup; `None` for a
    /// plain global/local name lookup.
    #[must_use]
    pub fn object_id(&self) -> Option<MontyUuid> {
        self.scope.object_id()
    }

    /// Aborts the snippet with an uncatchable exception; see [`ReplOsCall::abort`].
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.abort(exc, print)
    }

    /// Resumes execution after name resolution.
    ///
    /// For a plain lookup, caches the resolved value in the namespace slot and
    /// `Undefined` raises `NameError`; for a host attribute lookup (instance
    /// or class type) the value is pushed uncached and `Undefined` raises
    /// `AttributeError`. `Error` raises the host's exception in the sandbox,
    /// bypassing any `hasattr()` / `getattr()` default.
    pub fn resume(self, result: NameLookupResult, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        let Self {
            name, scope, snapshot, ..
        } = self;

        snapshot.resume_turn(Turn::New, print, |vm| resume_host_lookup(vm, result, &scope, &name))
    }
}

// ---------------------------------------------------------------------------
// ReplResolveFutures
// ---------------------------------------------------------------------------

/// REPL execution state blocked on unresolved external futures.
///
/// This is the REPL-aware counterpart to [`ResolveFutures`](crate::ResolveFutures).
#[derive(Debug, serde::Deserialize)]
#[serde(from = "dump::DumpedReplFutures<MontyRepl, Executor, SuspendedExecution, Vec<u32>, SourceRange>")]
pub struct ReplResolveFutures {
    snapshot: ReplSnapshot,
    /// Pending call IDs expected by this snapshot.
    pending_call_ids: Vec<u32>,
    /// Where the main task's blocked `await` is in the source.
    position: SourceRange,
}

impl ReplResolveFutures {
    /// Discards the suspended snippet, keeping its changes to the session.
    #[must_use]
    pub fn into_repl(self) -> MontyRepl {
        self.snapshot.into_repl()
    }

    /// Returns unresolved call IDs for this suspended state.
    #[must_use]
    pub fn pending_call_ids(&self) -> &[u32] {
        &self.pending_call_ids
    }

    /// Returns where the main task's blocked `await` is in the source.
    #[must_use]
    pub fn position(&self) -> &SourceRange {
        &self.position
    }

    /// Aborts with an uncatchable exception and abandons pending futures.
    pub fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.snapshot.abort(exc, print)
    }

    /// Resumes snippet execution with zero or more resolved futures.
    ///
    /// Supports incremental resolution: callers can provide only a subset of
    /// pending call IDs and continue resolving over multiple resumes.
    ///
    /// All errors — including API misuse (unknown `call_id`) and Python-level
    /// runtime failures — are returned as a boxed [`ReplStartError`] so the REPL
    /// session is always preserved.
    pub fn resume(
        self,
        results: Vec<(u32, ExtFunctionResult)>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        if let Some((call_id, _)) = results
            .iter()
            .find(|(call_id, _)| !self.pending_call_ids.contains(call_id))
        {
            self.snapshot.repl.heap.tracker.on_turn_start();
            let pending_call_ids = &self.pending_call_ids;
            let error = MontyException::runtime_error(format!(
                "unknown call_id {call_id}, expected one of: {pending_call_ids:?}"
            ));
            return Err(Box::new(ReplStartError {
                repl: self.into_repl(),
                error,
            }));
        }

        self.snapshot
            .resume_turn(Turn::New, print, |vm| vm.resume_with_resolved_futures(results))
    }
}

// ---------------------------------------------------------------------------
// ReplContinuationMode — public utility for interactive input collection
// ---------------------------------------------------------------------------

/// Parse-derived continuation state for interactive REPL input collection.
///
/// `monty-runtime` uses this to decide whether to execute the buffered snippet
/// immediately, keep collecting continuation lines, or require a terminating
/// blank line for block statements (`if:`, `def:`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplContinuationMode {
    /// The current snippet is syntactically complete and can run now.
    Complete,
    /// The snippet is incomplete and needs more continuation lines.
    IncompleteImplicit,
    /// The snippet opened an indented block and should wait for a trailing blank
    /// line before execution, matching CPython interactive behavior.
    IncompleteBlock,
}

const MISSING_EXCEPT: &str = "Expected `except` or `finally` after `try` block";
const MISSING_DECORATED_DEF: &str = "Expected class, function definition or async function definition after decorator";

impl ReplContinuationMode {
    /// Classifies the source accumulated by a line-oriented REPL. Keep reading on
    /// `IncompleteImplicit`. Submit an `IncompleteBlock` on an empty physical line. At EOF,
    /// set `end_of_input` to diagnose a missing suite and submit any remaining source.
    /// An error contains the diagnostic to display before reading the next statement.
    pub fn interactive(source: &str, end_of_input: bool) -> Result<Self, String> {
        let Some(parsed) = parse_repl_input(source) else {
            return Ok(Self::Complete);
        };
        let Mod::Module(module) = parsed.syntax() else {
            unreachable!("REPL input is parsed in module mode")
        };
        if let Some(error) = parsed.errors().first()
            && let ParseErrorType::OtherError(msg) = &error.error
        {
            // A recovery AST can contain two statements when the first is missing its suite.
            let has_token = !source[error.location].trim().is_empty();
            let before_newline = source.strip_suffix("\r\n").or_else(|| source.strip_suffix('\n'));
            let finish = end_of_input || before_newline.is_some_and(|s| s.ends_with('\n'));
            let frame = || {
                let position = if has_token {
                    error.location
                } else {
                    TextRange::empty(before_newline.unwrap_or(source).text_len())
                };
                interactive_error_frame(source, position)
            };
            if let Some(header) = msg.strip_prefix("Expected an indented block after ")
                && (has_token || finish)
            {
                return Err(format!(
                    "{}IndentationError: expected an indented block after {}",
                    frame(),
                    header.replace('`', "'")
                ));
            }
            if msg == MISSING_DECORATED_DEF && finish && error.location.start() == source.text_len() {
                // The lexer emits a final dedent if the dangling decorator was inside a suite.
                let diagnostic = if parsed.tokens().last().is_some_and(|t| t.kind() == TokenKind::Dedent) {
                    "IndentationError: unexpected unindent"
                } else {
                    "SyntaxError: invalid syntax"
                };
                return Err(format!("{}{diagnostic}", frame()));
            }
            if msg == MISSING_EXCEPT && (has_token || finish) {
                return Err(format!("{}SyntaxError: expected 'except' or 'finally' block", frame()));
            }
        }
        let compound = module.body.first().is_some_and(is_compound_statement);
        // Ruff parses a module. Interactive Python ends a compound statement before accepting another.
        if compound && module.body.len() > 1 {
            return Err("SyntaxError: multiple statements found while compiling a single statement".to_owned());
        }
        match parsed.errors().first() {
            Some(error) => Ok(continuation_after_error(source, error)),
            None if compound => Ok(Self::IncompleteBlock),
            None => Ok(Self::Complete),
        }
    }
}

/// Detects whether REPL source is complete or needs more input.
///
/// This mirrors CPython's broad interactive behavior:
/// - Incomplete bracketed / parenthesized / triple-quoted constructs continue.
/// - Decorators continue until their class or function definition arrives.
/// - Clause headers (`if:`, `def:`, etc.) require an indented body and then a
///   terminating blank line before execution.
/// - All other parse outcomes are treated as complete (either valid code or a
///   syntax error that should be shown immediately).
#[must_use]
pub fn detect_repl_continuation_mode(source: &str) -> ReplContinuationMode {
    let Some(parsed) = parse_repl_input(source) else {
        return ReplContinuationMode::Complete;
    };
    parsed.errors().first().map_or(ReplContinuationMode::Complete, |error| {
        continuation_after_error(source, error)
    })
}

fn parse_repl_input(source: &str) -> Option<Parsed<Mod>> {
    // Feeding invalid source reports the error through the regular compiler.
    if check_source_length(source.len(), StringId::default()).is_err()
        || !source_within_nesting_bound(source, SOURCE_SCAN_THRESHOLD)
    {
        return None;
    }
    parse_shallow(source, Mode::Module).ok()
}

fn interactive_error_frame(source: &str, range: TextRange) -> StackFrame {
    let position = CodeRange {
        start_byte: range.start().into(),
        end_byte: range.end().into(),
        ..CodeRange::default()
    };
    let mut frame = StackFrame::from_position_syntax_error(position, "<stdin>", &mut SourceMap::new(source));
    // A terminating blank line has a line number but no source text to underline.
    if frame.preview_line.as_deref().is_some_and(|line| line.trim().is_empty()) {
        frame.preview_line = None;
    }
    frame
}

fn continuation_after_error(source: &str, error: &ParseError) -> ReplContinuationMode {
    let error_is_at_end = error.location.is_empty() && error.location.start().to_usize() == source.len();
    let error_source = source
        .get(error.location.start().to_usize()..error.location.end().to_usize())
        .unwrap_or_default();

    match &error.error {
        ParseErrorType::OtherError(msg) => {
            if msg.starts_with("Expected an indented block after ") || msg == MISSING_EXCEPT {
                ReplContinuationMode::IncompleteBlock
            } else if msg == MISSING_DECORATED_DEF && error_is_at_end {
                ReplContinuationMode::IncompleteImplicit
            } else {
                ReplContinuationMode::Complete
            }
        }
        ParseErrorType::Lexical(
            LexicalErrorType::Eof
            | LexicalErrorType::FStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString)
            | LexicalErrorType::TStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString),
        )
        | ParseErrorType::ExpectedToken {
            found: TokenKind::EndOfFile,
            ..
        }
        | ParseErrorType::FStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString)
        | ParseErrorType::TStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString) => {
            ReplContinuationMode::IncompleteImplicit
        }
        // A single-quoted literal may cross a physical newline with an unpaired backslash.
        ParseErrorType::Lexical(LexicalErrorType::UnclosedStringError)
            if starts_with_triple_quote(error_source) || escaped_final_newline(error_source) =>
        {
            ReplContinuationMode::IncompleteImplicit
        }
        // Inside a replacement field Ruff reaches EOF. In literal text it stops before the newline.
        ParseErrorType::Lexical(
            LexicalErrorType::FStringError(InterpolatedStringErrorType::UnterminatedString)
            | LexicalErrorType::TStringError(InterpolatedStringErrorType::UnterminatedString),
        ) if (error_is_at_end && source.ends_with('\n')) || escaped_final_newline(error_source) => {
            ReplContinuationMode::IncompleteImplicit
        }
        _ => ReplContinuationMode::Complete,
    }
}

fn escaped_final_newline(literal: &str) -> bool {
    let Some(line) = literal.strip_suffix('\n') else {
        return false;
    };
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn starts_with_triple_quote(source: &str) -> bool {
    // Ruff uses `UnclosedStringError` for both single- and triple-quoted plain
    // strings. Its error range starts at the optional prefix, so the first
    // quote distinguishes the forms without treating `"unfinished` as input
    // that should continue.
    let bytes = source.as_bytes();
    bytes
        .iter()
        .position(|byte| matches!(byte, b'\'' | b'"'))
        .is_some_and(|quote_start| matches!(bytes.get(quote_start..quote_start + 3), Some(b"'''" | b"\"\"\"")))
}

// ---------------------------------------------------------------------------
// ReplSnapshot — internal execution state for suspend/resume
// ---------------------------------------------------------------------------

/// Whether a resume starts a new turn, resetting the `max_turn_duration` clock of sandbox execution time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// The sandbox suspended and the host answered.
    New,
    /// The sandbox started a call without suspending, so the turn goes on.
    Continue,
}

/// REPL execution state that can resume after suspension.
///
/// This is the internal REPL-aware counterpart to `Snapshot`.
#[derive(Debug, serde::Deserialize)]
#[serde(from = "dump::DumpedReplSnapshot<MontyRepl, Executor, SuspendedExecution>")]
pub(crate) struct ReplSnapshot {
    /// Persistent REPL session state while this snippet is suspended.
    repl: MontyRepl,
    /// Compiled snippet and intern/function tables for this execution.
    executor: Executor,
    /// VM stack/frame state at suspension.
    vm_state: VMSnapshot,
}

impl ReplSnapshot {
    /// Updates both the session and its suspended snippet.
    fn set_legacy_binary_writes(&mut self, legacy: bool) {
        self.repl.legacy_binary_writes = legacy;
        self.executor.program.legacy_binary_writes = legacy;
    }

    /// Points both the session and the suspended snippet's program at `os_policy`,
    /// which a resumed VM reads from the program.
    fn set_os_policy(&mut self, os_policy: Arc<OsPolicy>) {
        self.executor.program.os_policy = Arc::clone(&os_policy);
        self.repl.os_policy = os_policy;
    }

    /// Raises `exc` uncatchably at the suspension point.
    fn abort(self, exc: MontyException, print: PrintWriter<'_>) -> Result<ReplProgress, Box<ReplStartError>> {
        self.resume_turn(Turn::New, print, |vm| vm.abort(exc))
    }

    /// Discards the suspended snippet, keeping its changes to the session.
    fn into_repl(self) -> MontyRepl {
        let Self {
            mut repl,
            executor,
            vm_state,
        } = self;
        vm_state.abandon(&mut repl.state, &mut repl.heap);
        repl.commit_executor(executor);
        repl
    }

    /// Continues snippet execution with an external result.
    fn run(
        self,
        result: impl Into<ExtFunctionResult>,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.run_inner(result.into(), None, Turn::New, print)
    }

    /// Shared body of [`Self::run`], the eager resumes and the in-turn resumes;
    /// `eager_call_id` is set only for an eager resume.
    fn run_inner(
        self,
        ext_result: ExtFunctionResult,
        eager_call_id: Option<u32>,
        turn: Turn,
        print: PrintWriter<'_>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        self.resume_turn(turn, print, |vm| resume_with_result(vm, ext_result, eager_call_id))
    }

    /// Resumes a suspended snippet, starting a fresh turn unless the current one is still in progress.
    fn resume_turn(
        self,
        turn: Turn,
        print: PrintWriter<'_>,
        execute: impl FnOnce(&mut VM<'_>) -> RunResult<FrameExit>,
    ) -> Result<ReplProgress, Box<ReplStartError>> {
        let Self {
            mut repl,
            mut executor,
            vm_state,
        } = self;

        if turn == Turn::New {
            repl.heap.tracker.on_turn_start();
        }
        let (converted, vm_state) = resume_vm(vm_state, &mut executor, &mut repl.state, &mut repl.heap, print, execute);
        build_repl_progress(converted, vm_state, executor, repl)
    }
}

// ---------------------------------------------------------------------------
// Private helper functions
// ---------------------------------------------------------------------------

/// Injects input values into the VM's global namespace slots.
///
/// Imports the inputs' shared arena while the VM is alive, then stores each
/// input at the namespace slot that `Executor::new_repl_snippet` pre-resolved
/// for its name (`input_ids` are in that order). Each store is O(1) — the
/// per-input name → slot lookup happens once at snippet construction, not
/// here on the call path.
fn inject_inputs_into_vm(
    program: &Program,
    input_values: MontyGraph,
    input_ids: &[NodeId],
    vm: &mut VM<'_>,
) -> Result<(), MontyException> {
    let values = input_values
        .to_values(vm)
        .map_err(|e| MontyException::runtime_error(format!("invalid input type: {e}")))?;
    defer_drop!(values, vm);
    for (&slot, id) in program.input_slots.iter().zip(input_ids) {
        let value = values[id.index()].clone_with_heap(vm.heap);
        let old = mem::replace(&mut vm.globals[slot.index()], value);
        old.drop_with(vm);
    }
    Ok(())
}

/// Assembles a `ReplProgress` from already-converted data.
///
/// This is the REPL equivalent of `build_run_progress`. On completion/error,
/// compiler metadata is committed to the REPL so subsequent snippets see
/// updated intern tables and name maps.
fn build_repl_progress(
    converted: ConvertedExit,
    vm_state: Option<VMSnapshot>,
    executor: Executor,
    mut repl: MontyRepl,
) -> Result<ReplProgress, Box<ReplStartError>> {
    macro_rules! new_repl_snapshot {
        () => {
            ReplSnapshot {
                repl,
                executor,
                vm_state: vm_state.expect("snapshot should exist"),
            }
        };
    }

    match converted {
        ConvertedExit::Complete(obj) => {
            repl.commit_executor(executor);
            Ok(ReplProgress::Complete { repl, value: obj })
        }
        ConvertedExit::FunctionCall {
            function_name,
            args,
            call_id,
            object_id,
            allow_eager_await,
            is_async,
            position,
        } => Ok(ReplProgress::FunctionCall(ReplFunctionCall {
            function_name,
            args,
            call_id,
            object_id,
            allow_eager_await,
            is_async,
            position,
            snapshot: new_repl_snapshot!(),
        })),
        ConvertedExit::OsCall {
            function_call,
            call_id,
            allow_eager_await,
            position,
        } => Ok(ReplProgress::OsCall(ReplOsCall {
            function_call,
            call_id,
            allow_eager_await,
            position,
            snapshot: new_repl_snapshot!(),
        })),
        ConvertedExit::ResolveFutures {
            pending_call_ids,
            position,
        } => Ok(ReplProgress::ResolveFutures(ReplResolveFutures {
            snapshot: new_repl_snapshot!(),
            pending_call_ids,
            position,
        })),
        ConvertedExit::NameLookup { name, scope, position } => Ok(ReplProgress::NameLookup(ReplNameLookup {
            name,
            position,
            scope,
            snapshot: new_repl_snapshot!(),
        })),
        ConvertedExit::Error(err) => {
            // Resolve traceback frames against every snippet the REPL has
            // seen, not just the currently-executing one. `executor.interns`
            // is still required because it holds the StringIds referenced by
            // the in-flight frames; `repl.sources` holds every snippet's
            // source text and is what owns any older snippets' sources.
            let error = err.into_python_exception(&executor.tables.interns, |fname| {
                repl.sources.get(fname).map(|source| &**source)
            });
            // Commit compiler metadata even on runtime errors, matching feed() behavior.
            // Snippets can create new variables or functions before raising, and those
            // values may reference FunctionId/StringId values from the new tables.
            repl.commit_executor(executor);
            Err(Box::new(ReplStartError { repl, error }))
        }
    }
}

/// Converts host call arguments to internal `ArgValues` for function calls;
/// `call_function` has already refused keyword arguments.
fn convert_args(args: CallArgs, vm: &mut VM<'_>) -> Result<ArgValues, MontyException> {
    let (graph, arg_ids, _) = unstable::into_call_args_parts(args);
    let values = graph
        .to_values(vm)
        .map_err(|e| MontyException::runtime_error(format!("invalid argument type: {e}")))?;
    defer_drop!(values, vm);
    let mut positional: Vec<Value> = arg_ids
        .iter()
        .map(|id| values[id.index()].clone_with_heap(vm.heap))
        .collect();
    Ok(match positional.len() {
        0 => ArgValues::Empty,
        1 => ArgValues::One(positional.pop().expect("checked len")),
        2 => {
            let b = positional.pop().expect("checked len");
            let a = positional.pop().expect("checked len");
            ArgValues::Two(a, b)
        }
        _ => ArgValues::ArgsKargs {
            args: positional,
            kwargs: KwargsValues::Empty,
        },
    })
}

/// Whether a session global should be surfaced as a "function" by
/// [`function_names`](MontyRepl::function_names) / [`has_function`](MontyRepl::has_function).
///
/// Deliberately narrower than [`Value::is_callable`]: it keeps only plain
/// function-like values and omits `Class`, `NamedTupleClass`, and `BoundMethod`,
/// which are callable but not what a host means by "a function it can invoke".
fn is_callable(value: &Value, heap: &Heap) -> bool {
    match value {
        Value::Builtin(_) | Value::ModuleFunction(_) | Value::DefFunction(_) => true,
        // A `Class`, `NamedTupleClass`, or `BoundMethod` is also callable but is
        // not a function, so keep only the function-like heap variants.
        Value::Ref(id) => matches!(
            heap.get(*id),
            HeapData::Closure(_) | HeapData::FunctionDefaults(_) | HeapData::ExtFunction(_)
        ),
        _ => false,
    }
}
