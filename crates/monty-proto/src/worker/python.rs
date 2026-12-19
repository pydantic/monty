//! The Python interpreter as a protocol [`Engine`].
//!
//! Besides running snippets, Python type checks them with `ty` before they run:
//! a feed may first ask the host for module stubs and imported files, parking
//! until each answer arrives.

use std::{
    collections::{BTreeMap, BTreeSet},
    iter, mem,
};

use monty::{
    CheckedSource, Dump, MontyRepl, ReplProgress, ReplStartError, Session, dump, type_check_nesting_exception,
};
use monty_type_checking::{
    ImportFiles, ImportSearch, MAX_IMPORT_MODULES, MAX_IMPORT_SOURCE_BYTES, SourceFile, TypeCheckContext, TypeChecker,
    scan_imports,
};
use monty_types::{
    AssertMessageAnnotations, CHECKER_MODULE_NAMES, CompileOptions, ExcType, ExtFunctionResult, IMPORT_STUBS_CALL_ID,
    Language, ModuleFile, ModuleStub, MontyException, MontyObject, NameLookupResult, OsFunctionCall, PrintWriter,
    ResourceTracker, SANDBOX_MODULE_NAMES, SOURCE_SCAN_THRESHOLD, SourceRange, TypeCheckState, TypeCheckingConfig,
    measure_into_baseline, release_from_baseline,
};

use super::{
    Engine, Failed, FeedInput, FeedStep, Loaded, LoadedSession, Outcome, PendingStep, SessionRef, SessionSettings,
    Step, Suspension, Worker, error_event_from, event, protocol_violation,
};
use crate::{convert::import_stub_offers, ext_result_from_proto, os_call_to_proto, pb};

/// The Python interpreter, with the session's type-check state.
#[derive(Default)]
pub struct PythonEngine {
    /// The session's checker: taken from `warm_checker` or built by the first
    /// type-checked feed, and always dropped on reset.
    type_checker: Option<TypeChecker>,
    /// Built by [`Engine::warm_up`] between sessions. No session writes to it until
    /// it is moved into `type_checker`, so it can outlive sessions that never type-check.
    warm_checker: Option<TypeChecker>,
    /// Bytes [`Engine::warm_up`] added to the baseline for the checker now in `warm_checker`,
    /// or in `type_checker` once a session takes it; [`Engine::reset`] releases them.
    warm_checker_cost: usize,
    /// Whether [`Engine::warm_up`] builds `warm_checker`.
    prewarm_type_checker: bool,
    /// `Some` when the session was created with `type_check: true`.
    type_check: Option<TypeCheckState>,
    /// Host module stubs received through `import_stubs` or restored by `Load`.
    module_stubs: Vec<ModuleStub>,
}

impl Worker<PythonEngine> {
    /// A worker whose [`Worker::warm_up`] prepares a type checker between sessions.
    ///
    /// Trades roughly 6 MiB of idle memory per worker for skipping most of a session's first type check.
    /// Without type-checked sessions the warm checker is never used, so the memory is wasted.
    /// An unused checker's cost stays in `BASELINE_MEMORY` after the worker drops, so keep one such worker
    /// per process: a replacement's sessions get up to ~6 MiB extra headroom until the next arming.
    #[must_use]
    pub fn with_prewarmed_type_checker() -> Self {
        Self::with_engine(PythonEngine {
            prewarm_type_checker: true,
            ..PythonEngine::default()
        })
    }
}

/// A feed held until its type-check dependencies are resolved.
pub struct PythonPending {
    feed: Box<PendingFeed>,
    request: TypeCheckRequest,
}

/// The outstanding request of a feed that has not started running.
enum TypeCheckRequest {
    Stubs(Vec<String>),
    File(ImportSearch),
}

/// A feed waiting on the host before it type checks.
struct PendingFeed {
    repl: Box<MontyRepl>,
    code: String,
    inputs: monty_types::NamedValues,
    imports: Option<ImportFiles>,
    /// A file lookup waiting for its root's host stub reply.
    next_search: Option<ImportSearch>,
    /// Whether to ask the host for files that are not already cached by the VM.
    search_files: bool,
    /// The prelude replays prior bindings and only resolves already-loaded sources.
    replaying_imports: bool,
}

/// Session metadata a Python dump carries.
pub struct PythonRestored {
    type_check: Option<TypeCheckState>,
    module_stubs: Vec<ModuleStub>,
}

impl Engine for PythonEngine {
    type Repl = Box<MontyRepl>;
    type Progress = Box<ReplProgress>;
    type Pending = PythonPending;
    type Restored = PythonRestored;

    const LANGUAGES: &'static [Language] = &[Language::Python];

    fn configure(&mut self, configure: &pb::Configure) -> Result<(), String> {
        // ty walks the stubs with every feed, unguarded.
        if let Some(stubs) = &configure.type_check_stubs
            && type_check_nesting_exception(stubs, "repl_type_stubs.pyi", SOURCE_SCAN_THRESHOLD).is_err()
        {
            Err("invalid type_check_stubs: Source is too deeply nested".to_owned())
        } else {
            Ok(())
        }
    }

    fn warm_up(&mut self) -> Result<(), String> {
        if self.prewarm_type_checker && self.warm_checker.is_none() {
            let ((checker, warmed), cost) = measure_into_baseline(|| {
                let mut type_checker = TypeChecker::default();
                let warmed = type_checker.warm_up();
                (type_checker, warmed)
            });
            self.warm_checker = Some(checker);
            self.warm_checker_cost = cost;
            warmed
        } else {
            Ok(())
        }
    }

    fn type_checks(&self) -> bool {
        self.type_check.is_some()
    }

    fn create_repl(
        &mut self,
        config: &pb::Configure,
        settings: &SessionSettings,
    ) -> Result<Self::Repl, MontyException> {
        let type_check_config = TypeCheckingConfig::from(config);
        // Destructured exhaustively on purpose: a new `Configure` field must
        // fail to compile here until the worker decides what to do with it.
        let pb::Configure {
            type_check,
            type_check_stubs,
            assert_message_annotations,
            // read above, through the accessor that validates the enum number
            type_check_format: _,
            type_check_color: _,
            // protocol settings, applied by the worker
            script_name: _,
            limits: _,
            execution_clock: _,
            protocol_version: _,
            monty_version: _,
            print_flush_interval_ms: _,
            os_policy: _,
            accepts_streamed_calls: _,
            first: _,
            // a relay's concern; the worker never stores sessions
            persistence: _,
            // a relay's concern; the worker has no profiles
            profile: _,
        } = config;
        self.type_check = type_check.then(|| TypeCheckState {
            committed_stubs: type_check_stubs.clone().unwrap_or_default(),
            pending_snippet: None,
            config: type_check_config,
            committed_imports: String::new(),
            pending_imports: String::new(),
            asked_modules: Vec::new(),
            offered_modules: BTreeSet::new(),
            pending_module_files: BTreeMap::new(),
            cached_type_files: BTreeMap::new(),
        });
        // Missing field means an older client; the feature defaults to on.
        let options = CompileOptions {
            assert_message_annotations: assert_message_annotations.map_or_else(
                AssertMessageAnnotations::default,
                AssertMessageAnnotations::from_max_bytes,
            ),
            // Not on the wire: every host gets the default.
            source_scan_threshold: SOURCE_SCAN_THRESHOLD,
        };
        let mut repl = MontyRepl::new(
            &settings.script_name,
            ResourceTracker::new(settings.limits.clone()).with_execution_clock(settings.execution_clock),
            options,
        )
        .with_os_policy(settings.os_policy.clone());
        repl.set_legacy_binary_writes(settings.legacy_binary_writes);
        Ok(Box::new(repl))
    }

    /// Checks source nesting and requests missing host stubs before starting a feed.
    fn feed(
        &mut self,
        mut repl: Self::Repl,
        feed: FeedInput,
        script_name: &str,
        print: PrintWriter<'_>,
    ) -> FeedStep<Self> {
        let FeedInput {
            code,
            inputs,
            cwd,
            skip_type_check,
            resolve_type_check_imports,
        } = feed;
        // Check nesting before the import scan, ty or the compiler parses the snippet.
        let checked = match repl.check_source(&code) {
            Ok(checked) => checked,
            Err(error) => return FeedStep::Rejected(repl, error_event_from(&error)),
        };
        // The working directory persists in the REPL (including `os.chdir`); the client
        // sends one only to switch it, and the switch holds whatever the feed's outcome.
        if !cwd.is_empty() {
            repl.set_cwd(&cwd);
        }
        // snippets fed with skip_type_check never become type-check context:
        // the caller explicitly excluded them from checking, so later snippets
        // must not be checked against their (unchecked) bindings either
        let type_checked = !skip_type_check && self.type_check.is_some();
        // The import scan and ty both parse the snippet and recurse through its AST unguarded.
        // `check_source` already ran the lexer scan, so only the AST walk is left.
        if type_checked && let Err(error) = type_check_nesting_exception(&code, script_name, usize::MAX) {
            return FeedStep::Rejected(repl, error_event_from(&error));
        }
        if type_checked && let Some(state) = &mut self.type_check {
            let snippet_imports = scan_imports(&code);
            state.pending_snippet = Some(code.clone());
            state.pending_imports = snippet_imports.prelude;
            let search_files = resolve_type_check_imports;
            let imports = (search_files || repl.has_cached_file_modules() || !state.cached_type_files.is_empty())
                .then(ImportFiles::default);
            // Each host stub answer is final for the session. File misses are not.
            let mut unasked = snippet_imports.modules.into_iter().filter(|module| {
                let name = module.name.as_str();
                !SANDBOX_MODULE_NAMES.contains(&name)
                    && !CHECKER_MODULE_NAMES.contains(&name)
                    && !state.asked_modules.iter().any(|asked| asked == name)
                    && !repl.is_file_module_cached(name)
            });
            let ask_stubs = unasked.next().map(|first| {
                let position = SourceRange::new(
                    &repl.next_script_name(),
                    first.range.start().to_u32(),
                    first.range.end().to_u32(),
                );
                let asked = iter::once(first.name)
                    .chain(unasked.map(|module| module.name))
                    .collect();
                (asked, position)
            });
            if imports.is_none() && ask_stubs.is_none() {
                return self.start_feed(repl, checked, inputs, true, script_name, print);
            }
            let mut pending = Box::new(PendingFeed {
                repl,
                code,
                inputs,
                imports,
                next_search: None,
                search_files,
                replaying_imports: false,
            });
            if let Some(imports) = &mut pending.imports
                && let Err(message) = imports.scan(&pending.code, None)
            {
                return self.fail_pending_feed(pending, &type_check_import_error(message));
            }
            if let Some((asked, position)) = ask_stubs {
                request_type_check_stubs(pending, asked, &position)
            } else {
                self.resolve_type_check_files(pending, script_name, print)
            }
        } else {
            self.start_feed(repl, checked, inputs, false, script_name, print)
        }
    }

    /// Applies a preflight reply. Malformed replies leave the request pending.
    fn resume_pending(
        &mut self,
        pending: Box<PythonPending>,
        resume: pb::ResumeCall,
        script_name: &str,
        print: PrintWriter<'_>,
    ) -> PendingStep<Self> {
        let PythonPending { mut feed, mut request } = *pending;
        let invalid = |feed, request, message: &str| {
            PendingStep::Invalid(Box::new(PythonPending { feed, request }), protocol_violation(message))
        };
        if resume.call_id != IMPORT_STUBS_CALL_ID {
            let message = format!(
                "ResumeCall call_id {} does not match {IMPORT_STUBS_CALL_ID}",
                resume.call_id
            );
            return invalid(feed, request, &message);
        }
        let Some(wire_result) = resume.result else {
            return invalid(feed, request, "ResumeCall has no result");
        };
        let result = if matches!(wire_result.kind, Some(pb::ext_function_result::Kind::NotHandled(_))) {
            ExtFunctionResult::NotFound(String::new())
        } else {
            match ext_result_from_proto(wire_result, resume.values) {
                Ok(result) => result,
                Err(err) => return invalid(feed, request, &format!("invalid result: {err}")),
            }
        };
        let failure = match (&mut request, result) {
            (
                TypeCheckRequest::Stubs(asked),
                result @ (ExtFunctionResult::Return(_) | ExtFunctionResult::NotFound(_)),
            ) => {
                let state = self.type_check.as_mut().expect("stub request in a type-checked feed");
                if let ExtFunctionResult::Return(answer) = result {
                    let stubs = match import_stub_offers(&answer, asked, &mut state.offered_modules) {
                        Ok(stubs) => stubs,
                        Err(message) => return invalid(feed, request, &message),
                    };
                    for stub in stubs {
                        if !self.module_stubs.iter().any(|known| known.module() == stub.module()) {
                            self.module_stubs.push(stub);
                        }
                    }
                }
                state.asked_modules.append(asked);
                None
            }
            (TypeCheckRequest::Stubs(_), ExtFunctionResult::Future(_)) => {
                return invalid(feed, request, "import_stubs cannot be answered with a future");
            }
            (TypeCheckRequest::Stubs(_), ExtFunctionResult::ModuleFile(_)) => {
                return invalid(feed, request, "import_stubs cannot be answered with a module file");
            }
            (TypeCheckRequest::File(search), ExtFunctionResult::ModuleFile(file)) => {
                if !search.args.candidates_with_stubs(true).any(|path| path == file.path) {
                    return invalid(
                        feed,
                        request,
                        "type-check import answered with a path outside its candidates",
                    );
                }
                let imports = feed.imports.as_mut().expect("file discovery in progress");
                add_type_check_file(imports, mem::take(&mut search.args.module), file).err()
            }
            (TypeCheckRequest::File(_), ExtFunctionResult::Future(_)) => {
                return invalid(feed, request, "type-check import cannot be answered with a future");
            }
            (TypeCheckRequest::File(search), ExtFunctionResult::Error(exc)) => feed
                .imports
                .as_mut()
                .expect("file discovery in progress")
                .record_read_error(search, exc)
                .err(),
            (TypeCheckRequest::Stubs(_), ExtFunctionResult::Error(exc)) => Some(exc),
            (TypeCheckRequest::File(_), ExtFunctionResult::NotFound(_)) => None,
            (TypeCheckRequest::File(_), ExtFunctionResult::Return(_)) => {
                return invalid(
                    feed,
                    request,
                    "type-check import must be answered with a module file or not-found",
                );
            }
        };
        PendingStep::Fed(if let Some(exc) = failure {
            self.fail_pending_feed(feed, &exc)
        } else {
            self.resolve_type_check_files(feed, script_name, print)
        })
    }

    fn abort_pending(&mut self, pending: Box<PythonPending>, exc: &MontyException) -> (Self::Repl, pb::WorkerEvent) {
        self.discard_pending_snippet();
        (pending.feed.repl, error_event_from(exc))
    }

    fn pending_dump_error(pending: &PythonPending) -> &'static str {
        // the feed is not yet part of the session, so the dump could not carry it
        match pending.request {
            TypeCheckRequest::Stubs(_) => "cannot dump while a feed awaits its module stubs",
            TypeCheckRequest::File(_) => "cannot dump while a feed awaits a module source for type checking",
        }
    }

    fn feed_completed(&mut self, repl: &Self::Repl) {
        if let Some(state) = &mut self.type_check
            && let Some(snippet) = state.pending_snippet.take()
        {
            // The stubs' star import does not re-export imports. Keep them separately,
            // deduplicated and ordered so the latest binding wins.
            let imports = mem::take(&mut state.pending_imports);
            let mut committed: Vec<&str> = state.committed_imports.lines().collect();
            for import in imports.lines() {
                committed.retain(|line| *line != import);
                committed.push(import);
            }
            let mut joined = committed.join("\n");
            if !joined.is_empty() {
                joined.push('\n');
            }
            state.committed_imports = joined;
            state.committed_stubs.push('\n');
            state.committed_stubs.push_str(&snippet);
            state.pending_module_files.clear();
            state
                .cached_type_files
                .retain(|name, file| file.is_stub() || repl.cached_module_source(name).is_none());
        }
    }

    fn feed_failed(&mut self) {
        self.discard_pending_snippet();
    }

    fn resume_call(
        &mut self,
        progress: Self::Progress,
        result: ExtFunctionResult,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        step(match *progress {
            ReplProgress::FunctionCall(call) => call.resume(result, print),
            ReplProgress::OsCall(call) => {
                if let OsFunctionCall::Import(import) = &call.function_call
                    && let Some(state) = &mut self.type_check
                    && let Some(expected) = state
                        .pending_module_files
                        .get(&import.module)
                        .filter(|file| !file.is_stub())
                    && !matches!(result, ExtFunctionResult::Error(_) | ExtFunctionResult::NotFound(_))
                    && !matches!(&result, ExtFunctionResult::ModuleFile(file) if file == expected)
                {
                    state.cached_type_files.remove(&import.module);
                    let exc =
                        type_check_import_error(format!("module '{}' changed after type checking", import.module));
                    call.abort(exc, print)
                } else {
                    call.resume(result, print)
                }
            }
            _ => unreachable!("the worker checked the suspension is a call"),
        })
    }

    fn resume_eager(
        &mut self,
        progress: Self::Progress,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        step(match *progress {
            ReplProgress::FunctionCall(call) => call.resume_eager(result, print),
            ReplProgress::OsCall(call) => call.resume_eager(result, print),
            _ => unreachable!("the worker checked the suspension allows an eager await"),
        })
    }

    fn resume_started(
        &mut self,
        progress: Self::Progress,
        sent: Result<(), MontyException>,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        let ReplProgress::FunctionCall(call) = *progress else {
            unreachable!("the worker only starts function calls")
        };
        step(match sent {
            // the sandbox never suspended, so the same turn's execution clock keeps running
            Ok(()) => call.resume_pending_in_turn(print),
            Err(exc) => call.resume_in_turn(ExtFunctionResult::Error(exc), print),
        })
    }

    fn resume_name_lookup(
        &mut self,
        progress: Self::Progress,
        result: NameLookupResult,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        let ReplProgress::NameLookup(lookup) = *progress else {
            unreachable!("the worker checked the suspension is a name lookup")
        };
        step(lookup.resume(result, print))
    }

    fn resume_futures(
        &mut self,
        progress: Self::Progress,
        results: Vec<(u32, ExtFunctionResult)>,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        let ReplProgress::ResolveFutures(state) = *progress else {
            unreachable!("the worker checked the suspension resolves futures")
        };
        step(state.resume(results, print))
    }

    fn abort(&mut self, progress: Self::Progress, exc: MontyException, print: PrintWriter<'_>) -> Step<Self> {
        step(match *progress {
            ReplProgress::FunctionCall(call) => call.abort(exc, print),
            ReplProgress::OsCall(call) => call.abort(exc, print),
            ReplProgress::NameLookup(lookup) => lookup.abort(exc, print),
            ReplProgress::ResolveFutures(state) => state.abort(exc, print),
            ReplProgress::Complete { .. } => unreachable!("a stored suspension is never complete"),
        })
    }

    fn suspension(progress: &mut Self::Progress) -> Suspension<'_> {
        match progress.as_mut() {
            ReplProgress::FunctionCall(call) => Suspension::FunctionCall {
                function_name: &call.function_name,
                args: &mut call.args,
                call_id: call.call_id,
                object_id: call.object_id,
                allow_eager_await: call.allow_eager_await,
                is_async: call.is_async,
                position: &call.position,
            },
            ReplProgress::OsCall(call) => Suspension::OsCall {
                call: &mut call.function_call,
                call_id: call.call_id,
                allow_eager_await: call.allow_eager_await,
                position: &call.position,
            },
            ReplProgress::NameLookup(lookup) => Suspension::NameLookup {
                object_id: lookup.object_id(),
                name: &lookup.name,
                position: &lookup.position,
            },
            ReplProgress::ResolveFutures(state) => Suspension::ResolveFutures {
                pending_call_ids: state.pending_call_ids(),
                position: state.position(),
            },
            ReplProgress::Complete { .. } => unreachable!("a stored suspension is never complete"),
        }
    }

    fn into_repl(progress: Self::Progress) -> Self::Repl {
        Box::new(progress.into_repl())
    }

    fn repl_tracker(repl: &Self::Repl) -> &ResourceTracker {
        repl.tracker()
    }

    fn progress_tracker(progress: &Self::Progress) -> &ResourceTracker {
        progress.tracker()
    }

    fn pending_tracker(pending: &PythonPending) -> &ResourceTracker {
        pending.feed.repl.tracker()
    }

    fn dump(&self, script_name: &str, session: SessionRef<'_, Self>) -> Result<Vec<u8>, String> {
        let session = match session {
            SessionRef::Idle(repl) => monty::SessionRef::Idle(repl),
            SessionRef::Suspended(progress) => monty::SessionRef::Suspended(progress),
        };
        dump(script_name, self.type_check.as_ref(), &self.module_stubs, session).map_err(|err| err.to_string())
    }

    fn load(&self, state: &[u8]) -> Result<Loaded<Self>, String> {
        let Dump {
            script_name,
            type_check,
            module_stubs,
            state,
        } = Dump::load(state).map_err(|err| format!("failed to load session: {err}"))?;
        let session = match state {
            Session::Idle(repl) => LoadedSession::Idle(repl),
            // the protocol only ever serves repl sessions; a `MontyRun`
            // execution has no way to accept further feeds
            Session::Running(_) => return Err("dump holds a one-shot run, not a repl session".to_owned()),
            Session::Suspended(progress) => match *progress {
                // The public Rust dump API can serialize Complete, even though
                // this worker only dumps idle or suspended sessions.
                ReplProgress::Complete { repl, value } => LoadedSession::Complete {
                    repl: Box::new(repl),
                    value,
                },
                progress => LoadedSession::Suspended(Box::new(progress)),
            },
        };
        Ok(Loaded {
            script_name,
            session,
            restored: PythonRestored {
                type_check,
                module_stubs,
            },
        })
    }

    fn restore_settings(session: &mut LoadedSession<Self>, settings: &SessionSettings) {
        match session {
            LoadedSession::Idle(repl) | LoadedSession::Complete { repl, .. } => {
                repl.tracker_mut().tighten_limits(&settings.limits);
                repl.set_os_policy(settings.os_policy.clone());
                repl.set_legacy_binary_writes(settings.legacy_binary_writes);
            }
            LoadedSession::Suspended(progress) => {
                progress.tracker_mut().tighten_limits(&settings.limits);
                progress.set_os_policy(settings.os_policy.clone());
                progress.set_legacy_binary_writes(settings.legacy_binary_writes);
            }
        }
    }

    fn adopt(&mut self, restored: PythonRestored) {
        // The dump's stubs, not this worker's `Configure`: the session was checked against them.
        self.module_stubs = restored.module_stubs;
        self.type_check = restored.type_check.map(|mut state| {
            // Before offers were recorded, only the modules with stubs were recoverable.
            state.offered_modules.extend(
                self.module_stubs
                    .iter()
                    .filter_map(|stub| stub.module().split('.').next().map(str::to_owned)),
            );
            state
        });
    }

    fn reset(&mut self) {
        // Invalidating source files leaves Salsa caches and interned data allocated.
        self.type_checker = None;
        // A warm checker the session took was just dropped with it; release its cost
        // before the host re-arms, so the baseline returns to the floor, not floor plus residue.
        if self.warm_checker.is_none() {
            release_from_baseline(mem::take(&mut self.warm_checker_cost));
        }
        self.type_check = None;
        self.module_stubs = Vec::new();
    }
}

impl PythonEngine {
    /// Optionally type-checks, then injects inputs and runs the snippet.
    fn start_feed(
        &mut self,
        repl: Box<MontyRepl>,
        checked: CheckedSource<'_>,
        inputs: monty_types::NamedValues,
        type_checked: bool,
        script_name: &str,
        print: PrintWriter<'_>,
    ) -> FeedStep<Self> {
        if type_checked && let Some(event) = self.type_check_feed(checked.code(), script_name) {
            self.discard_pending_snippet();
            return FeedStep::Rejected(repl, event);
        }
        if let Some(state) = &mut self.type_check {
            state
                .pending_module_files
                .retain(|module, file| file.is_stub() || !repl.is_file_module_cached(module));
            if let Err(exc) = retain_type_files(state) {
                self.discard_pending_snippet();
                return FeedStep::Rejected(repl, error_event_from(&exc));
            }
        }
        FeedStep::Ran(step(repl.feed_start_checked(checked, inputs, print)))
    }

    /// Reuses loaded sources and retained type files before asking the host.
    fn resolve_type_check_files(
        &mut self,
        mut pending: Box<PendingFeed>,
        script_name: &str,
        print: PrintWriter<'_>,
    ) -> FeedStep<Self> {
        if let Some(imports) = &mut pending.imports {
            let state = self.type_check.as_ref().expect("file discovery in a type-checked feed");
            loop {
                let search = pending
                    .next_search
                    .take()
                    .or_else(|| imports.next_search(pending.repl.cwd()));
                let Some(search) = search else {
                    if pending.replaying_imports {
                        break;
                    }
                    pending.replaying_imports = true;
                    if let Err(message) = imports.scan(&state.committed_imports, None) {
                        return self.fail_pending_feed(pending, &type_check_import_error(message));
                    }
                    continue;
                };
                let loaded = pending.repl.cached_module_source(&search.args.module);
                let retained = state.cached_type_files.get(&search.args.module).filter(|file| {
                    if let Some((path, _)) = loaded {
                        // The runtime cache takes precedence except for the loaded file's own stub.
                        file.is_stub() && file.path.strip_suffix('i') == Some(path)
                    } else {
                        search.args.candidates_with_stubs(true).any(|path| path == file.path)
                    }
                });
                let file = retained.cloned().or_else(|| {
                    loaded.map(|(path, source)| ModuleFile {
                        path: path.to_owned(),
                        source: source.to_owned(),
                    })
                });
                if let Some(file) = file {
                    if let Err(exc) = add_type_check_file(imports, search.args.module, file) {
                        return self.fail_pending_feed(pending, &exc);
                    }
                } else if pending.search_files
                    && !pending.replaying_imports
                    && !pending.repl.is_file_module_cached(&search.args.module)
                {
                    let root = search.args.module.split('.').next().expect("module has a root");
                    if state.offered_modules.contains(root) {
                        continue;
                    }
                    let position = SourceRange::new(&pending.repl.next_script_name(), 0, 0);
                    if !state.asked_modules.iter().any(|name| name == root) {
                        let asked = vec![root.to_owned()];
                        pending.next_search = Some(search);
                        return request_type_check_stubs(pending, asked, &position);
                    }
                    let ask = OsFunctionCall::ImportTypeFile(search.args.clone());
                    let ask = event(pb::worker_event::Kind::OsCall(os_call_to_proto(
                        IMPORT_STUBS_CALL_ID,
                        ask,
                        false,
                        &position,
                    )));
                    let pending = PythonPending {
                        feed: pending,
                        request: TypeCheckRequest::File(search),
                    };
                    return FeedStep::Parked(Box::new(pending), ask);
                }
            }
        }
        let files = match pending.imports.take().map(ImportFiles::into_files).transpose() {
            Ok(files) => files.unwrap_or_default(),
            Err(exc) => return self.fail_pending_feed(pending, &exc),
        };
        let PendingFeed { repl, code, inputs, .. } = *pending;
        if let Some(state) = &mut self.type_check {
            state.pending_module_files = files;
        }
        // already found within the bound on arrival, so this cannot fail
        let checked = match repl.check_source(&code) {
            Ok(checked) => checked,
            Err(error) => {
                self.discard_pending_snippet();
                return FeedStep::Rejected(repl, error_event_from(&error));
            }
        };
        self.start_feed(repl, checked, inputs, true, script_name, print)
    }

    /// Returns the exception and readies the session after a feed fails before execution.
    fn fail_pending_feed(&mut self, pending: Box<PendingFeed>, exc: &MontyException) -> FeedStep<Self> {
        self.discard_pending_snippet();
        FeedStep::Rejected(pending.repl, error_event_from(exc))
    }

    /// Excludes a failed feed from later type checks.
    fn discard_pending_snippet(&mut self) {
        if let Some(state) = &mut self.type_check {
            state.pending_snippet = None;
            state.pending_imports.clear();
            state.pending_module_files.clear();
        }
    }

    /// Checks against accumulated stubs and imports, returning an event on failure.
    fn type_check_feed(&mut self, code: &str, script_name: &str) -> Option<pb::WorkerEvent> {
        let state = self.type_check.as_ref()?;
        let stubs =
            (!state.committed_stubs.is_empty()).then(|| SourceFile::new(&state.committed_stubs, "repl_type_stubs.pyi"));
        let context = TypeCheckContext {
            stubs: stubs.as_ref(),
            module_stubs: &self.module_stubs,
            prelude: &state.committed_imports,
        };
        let type_checker = self
            .type_checker
            .get_or_insert_with(|| self.warm_checker.take().unwrap_or_default());
        match type_checker.run_with_imports(
            &SourceFile::new(code, script_name),
            &context,
            &state.pending_module_files,
            state.config,
        ) {
            Ok(None) => None,
            Ok(Some(diagnostics)) => Some(event(pb::worker_event::Kind::TypingError(pb::TypingError {
                diagnostics: diagnostics.to_string(),
            }))),
            Err(err) => Some(protocol_violation(&format!("type checker failed: {err}"))),
        }
    }
}

/// Parks the preflight to ask the host what modules and stubs it provides.
fn request_type_check_stubs(
    pending: Box<PendingFeed>,
    asked: Vec<String>,
    position: &SourceRange,
) -> FeedStep<PythonEngine> {
    let ask = OsFunctionCall::ImportStubs(asked.clone());
    let event = event(pb::worker_event::Kind::OsCall(os_call_to_proto(
        IMPORT_STUBS_CALL_ID,
        ask,
        false,
        position,
    )));
    let pending = PythonPending {
        feed: pending,
        request: TypeCheckRequest::Stubs(asked),
    };
    FeedStep::Parked(Box::new(pending), event)
}

/// Maps the interpreter's progress onto the worker's step.
fn step(result: Result<ReplProgress, Box<ReplStartError>>) -> Step<PythonEngine> {
    match result {
        Ok(ReplProgress::Complete { repl, value }) => Ok(Outcome::Complete {
            repl: Box::new(repl),
            value,
        }),
        Ok(progress) => Ok(Outcome::Suspended(Box::new(progress))),
        Err(err) => Err(Box::new(Failed {
            repl: Box::new(err.repl),
            error: err.error,
        })),
    }
}

/// Retains stubs and sources that may not be loaded by runtime imports.
fn retain_type_files(state: &mut TypeCheckState) -> Result<(), MontyException> {
    let pending = &state.pending_module_files;
    if pending.is_empty() {
        return Ok(());
    }
    let (count, bytes) = state
        .cached_type_files
        .iter()
        .filter(|(name, _)| !pending.contains_key(*name))
        .chain(pending)
        .fold((0, 0_usize), |(count, bytes), (_, file)| {
            (count + 1, bytes.saturating_add(file.source.len()))
        });
    if count > MAX_IMPORT_MODULES || bytes > MAX_IMPORT_SOURCE_BYTES {
        return Err(type_check_import_error(
            "mounted type file cache exceeds 128 files or 16 MiB of source",
        ));
    }
    state.cached_type_files.extend(pending.clone());
    Ok(())
}

/// Guards imported source before either the discovery visitor or ty parses it.
fn add_type_check_file(imports: &mut ImportFiles, module: String, file: ModuleFile) -> Result<(), MontyException> {
    type_check_nesting_exception(&file.source, &file.path, SOURCE_SCAN_THRESHOLD)?;
    imports.add(module, file).map_err(type_check_import_error)
}

/// Reports a file discovery or source consistency error before running the module.
fn type_check_import_error(message: impl Into<String>) -> MontyException {
    MontyException::new(ExcType::RuntimeError, Some(message.into()))
}
