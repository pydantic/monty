//! The session API: feed JavaScript snippets one after another into a
//! persistent heap, realm and script scope.

use std::{error::Error, fmt, sync::Arc};

use monty_types::{
    CallArgs, ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult, NamedValues, OsFunctionCall,
    OsPolicy, PrintWriter, ResourceError, ResourceLimits, ResourceTracker, SourceRange, StackFrame,
};
use oxc_allocator::Allocator;
use serde::{Deserialize, Serialize};

#[cfg(feature = "ref-count-return")]
use crate::heap::JsHeapData;
use crate::{
    builtins,
    compile::{CompileTarget, CompiledFeed, compile},
    dialect::Dialect,
    error::Throw,
    heap::{Heap, HeapId, ObjectClass},
    intern::{Interns, StaticAtom},
    parse::parse,
    realm::{ErrorKind, Realm, ScriptScope},
    resolve::Analysis,
    source_nesting::{TOO_DEEP, nesting_bound_exceeded},
    value::JsValue,
    vm::{
        Session, Vm,
        feed::FeedEnd,
        host::{HostRequest, ParkedVm},
        module::ModuleRegistry,
    },
};

/// Heap entries reserved up front for the intrinsics.
const INITIAL_HEAP_CAPACITY: usize = 256;

/// A JavaScript session: feed snippets with [`feed`](Self::feed); bindings,
/// `globalThis` and the heap persist between them.
#[derive(Serialize, Deserialize)]
pub struct JsRepl {
    session: Session,
}

/// What a feed produced.
pub enum JsProgress {
    Complete {
        repl: JsRepl,
        value: MontyObject,
    },
    Failed {
        repl: JsRepl,
        error: MontyException,
    },
    /// The feed is waiting on the host; see [`JsSuspension`].
    Suspended(Box<JsSuspension>),
}

/// A feed parked on a host round-trip: the whole interpreter is kept, and
/// the matching `resume_*` method continues it with the host's answer.
#[derive(Serialize, Deserialize)]
pub struct JsSuspension {
    vm: ParkedVm,
    request: HostRequest,
}

/// What a suspended feed asks the host for.
pub enum JsSuspensionKind<'a> {
    /// A call of an undeclared name.
    FunctionCall {
        function_name: &'a str,
        args: &'a mut CallArgs,
        call_id: u32,
        position: &'a SourceRange,
    },
    /// A read of an undeclared name.
    NameLookup { name: &'a str, position: &'a SourceRange },
    /// Every queue is empty but promises wait on host futures.
    ResolveFutures {
        pending_call_ids: &'a [u32],
        position: &'a SourceRange,
    },
    /// An OS operation for the host (the clock under `DateTimeSource::CallHost`).
    OsCall {
        call: &'a mut OsFunctionCall,
        call_id: u32,
        position: &'a SourceRange,
    },
}

impl JsSuspension {
    /// What the feed is waiting for.
    pub fn kind(&mut self) -> JsSuspensionKind<'_> {
        match &mut self.request {
            HostRequest::FunctionCall {
                name,
                args,
                call_id,
                position,
            } => JsSuspensionKind::FunctionCall {
                function_name: name,
                args,
                call_id: *call_id,
                position,
            },
            HostRequest::NameLookup { name, position, .. } => JsSuspensionKind::NameLookup { name, position },
            HostRequest::ResolveFutures {
                pending_call_ids,
                position,
            } => JsSuspensionKind::ResolveFutures {
                pending_call_ids,
                position,
            },
            HostRequest::OsCall {
                call,
                call_id,
                position,
                ..
            } => JsSuspensionKind::OsCall {
                call,
                call_id: *call_id,
                position,
            },
        }
    }

    pub fn tracker(&self) -> &ResourceTracker {
        self.vm.tracker()
    }

    pub fn tracker_mut(&mut self) -> &mut ResourceTracker {
        self.vm.tracker_mut()
    }

    /// Replaces the clock, sleep and random policies, as a restoring host does.
    pub fn set_os_policy(&mut self, os_policy: OsPolicy) {
        self.vm.set_os_policy(os_policy);
    }

    /// The name of the suspended feed.
    #[must_use]
    pub fn script_name(&self) -> &str {
        self.vm.script_name()
    }

    /// Rebuilds the indexes a dump leaves out; called by [`JsDump::load`](crate::JsDump::load).
    pub(crate) fn restore(&mut self) {
        self.vm.restore();
    }

    /// Answers a `FunctionCall` or an `OsCall`.
    pub fn resume_call(self, result: ExtFunctionResult, print: PrintWriter<'_>) -> JsProgress {
        let os_answer = match &self.request {
            HostRequest::OsCall { answer, .. } => Some(answer.clone()),
            HostRequest::FunctionCall { .. } => None,
            _ => return self.abort(&protocol_misuse("a call result for another suspension"), print),
        };
        self.resume(print, |vm| match os_answer {
            Some(answer) => vm.apply_os_result(result, answer),
            None => vm.apply_call_result(result),
        })
    }

    /// Answers a `NameLookup`.
    pub fn resume_name_lookup(self, result: NameLookupResult, print: PrintWriter<'_>) -> JsProgress {
        let (atom, tolerant) = match &self.request {
            HostRequest::NameLookup { atom, tolerant, .. } => (*atom, *tolerant),
            _ => return self.abort(&protocol_misuse("a name lookup answer for another suspension"), print),
        };
        self.resume(print, |vm| vm.apply_name_lookup(atom, tolerant, result))
    }

    /// Delivers settled host futures to a `ResolveFutures` suspension.
    pub fn resume_futures(self, results: Vec<(u32, ExtFunctionResult)>, print: PrintWriter<'_>) -> JsProgress {
        let HostRequest::ResolveFutures { pending_call_ids, .. } = &self.request else {
            return self.abort(&protocol_misuse("future results for another suspension"), print);
        };
        if let Some((call_id, _)) = results.iter().find(|(id, _)| !pending_call_ids.contains(id)) {
            let message = format!("unknown call_id {call_id}, expected one of: {pending_call_ids:?}");
            let exc = MontyException::new(ExcType::RuntimeError, Some(message));
            return self.abort(&exc, print);
        }
        self.resume(print, |vm| vm.apply_futures(results))
    }

    /// Ends the feed with `exc`: no `catch` or `finally` runs.
    pub fn abort(self, exc: &MontyException, print: PrintWriter<'_>) -> JsProgress {
        self.resume(print, |vm| vm.abort_feed(exc))
    }

    /// Drops the feed, keeping the session for the next one.
    #[must_use]
    pub fn into_repl(self) -> JsRepl {
        JsRepl {
            session: self.vm.into_session(),
        }
    }

    fn resume(self, print: PrintWriter<'_>, apply: impl FnOnce(&mut Vm<'_>) -> Result<(), Throw>) -> JsProgress {
        let mut vm = self.vm.wake(print);
        vm.tracker().on_turn_start();
        vm.tracker().on_execution_start();
        // an answer may lead straight to another request (the next file a module import tries)
        let outcome = match apply(&mut vm) {
            Err(Throw::Suspend(request)) => Ok(FeedEnd::Suspended(*request)),
            applied => applied.and_then(|()| vm.continue_feed()),
        };
        settle(vm, outcome)
    }
}

/// The exception for an answer that does not match the suspension.
fn protocol_misuse(what: &str) -> MontyException {
    MontyException::new(ExcType::RuntimeError, Some(format!("protocol misuse: {what}")))
}

#[derive(Debug)]
pub enum JsStartError {
    /// The intrinsics could not be built within the memory limit.
    Memory(String),
}

impl fmt::Display for JsStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(message) => write!(f, "cannot create session: {message}"),
        }
    }
}

impl Error for JsStartError {}

impl JsRepl {
    /// Heap entries no root reaches, as `kind (id n)`: references the engine
    /// dropped without releasing. Garbage cycles are collected first; the roots
    /// are the realm's intrinsics and the script scope's bindings (everything
    /// else hangs off `globalThis`), so an idle session has none. The
    /// differential harness asserts that per case.
    #[cfg(feature = "ref-count-return")]
    pub fn leaked_entries(&mut self) -> Vec<String> {
        let session = &mut self.session;
        session.heap.collect_cycles();
        let bindings = session.script.values.iter().filter_map(JsValue::heap_id);
        let modules = session.modules.values().copied();
        let roots: Vec<HeapId> = session.realm.ids().chain(bindings).chain(modules).collect();
        let unreachable = session.heap.with(|heap| heap.unreachable_ids(roots));
        unreachable
            .into_iter()
            .map(|id| {
                let kind = match session.heap.get(id) {
                    JsHeapData::String(_) => "string",
                    JsHeapData::Object(_) => "object",
                    JsHeapData::Cell(_) => "cell",
                };
                format!("{kind} (id {})", id.index())
            })
            .collect()
    }

    /// Creates a session with its intrinsics; `script_name` labels tracebacks.
    pub fn new(script_name: &str, limits: ResourceLimits) -> Result<Self, JsStartError> {
        let tracker = ResourceTracker::new(limits);
        let heap = Heap::new(INITIAL_HEAP_CAPACITY, tracker);
        let session = Session {
            heap,
            interns: Interns::new(),
            realm: Realm::placeholder(),
            script: ScriptScope::default(),
            script_name: script_name.to_owned(),
            dialect: Dialect::from_script_name(script_name),
            feed_count: 0,
            random_state: 0,
            next_call_id: 1,
            os_policy: OsPolicy::default(),
            modules: ModuleRegistry::new(),
        };
        let mut vm = Vm::new(session, PrintWriter::Disabled);
        builtins::create_realm(&mut vm);
        let session = vm.into_session();
        session
            .heap
            .tracker
            .check_allocation(0)
            .map_err(|err| JsStartError::Memory(err.to_string()))?;
        Ok(Self { session })
    }

    /// Parses every feed as TypeScript (or not), whatever the script name's
    /// extension says; `.tsx` keeps its JSX either way.
    #[must_use]
    pub fn with_typescript(mut self, typescript: bool) -> Self {
        self.session.dialect.typescript = typescript;
        self
    }

    /// Whether feeds are parsed as TypeScript.
    #[must_use]
    pub fn typescript(&self) -> bool {
        self.session.dialect.typescript
    }

    /// Replaces the clock, sleep and random policies.
    // TODO(os-policy): `Date`, `Math.random` and timers read these once they exist.
    #[must_use]
    pub fn with_os_policy(mut self, os_policy: OsPolicy) -> Self {
        self.session.os_policy = os_policy;
        self
    }

    /// Replaces the clock, sleep and random policies, as a restoring host does.
    pub fn set_os_policy(&mut self, os_policy: OsPolicy) {
        self.session.os_policy = os_policy;
    }

    /// The session's resource tracker.
    pub fn tracker(&self) -> &ResourceTracker {
        &self.session.heap.tracker
    }

    /// Mutable access to the tracker, for tightening limits on restore.
    pub fn tracker_mut(&mut self) -> &mut ResourceTracker {
        &mut self.session.heap.tracker
    }

    /// The name the running or last feed is reported under.
    #[must_use]
    pub fn script_name(&self) -> &str {
        &self.session.script_name
    }

    /// Rebuilds the indexes a dump leaves out; called by [`JsDump::load`](crate::JsDump::load).
    pub(crate) fn restore(&mut self) {
        self.session.restore();
    }

    /// The filename the next feed's frames carry.
    #[must_use]
    pub fn next_script_name(&self) -> String {
        if self.session.feed_count == 0 {
            self.session.script_name.clone()
        } else {
            format!("<javascript-input-{}>", self.session.feed_count)
        }
    }

    /// Rejects a snippet before parsing: nothing to check yet beyond size.
    /// Rejects a snippet before anything parses it: one too large for the
    /// parser's offsets, or nested too deeply for the parser's stack.
    pub fn check_source(&self, code: &str) -> Result<(), MontyException> {
        if code.len() > u32::MAX as usize / 2 {
            return Err(MontyException::new(
                ExcType::SyntaxError,
                Some("source is too large".to_owned()),
            ));
        }
        if nesting_bound_exceeded(code).is_some() {
            return Err(MontyException::new(ExcType::SyntaxError, Some(TOO_DEEP.to_owned())));
        }
        Ok(())
    }

    /// Compiles and runs `code`, with `inputs` bound first as script-scope `let`s.
    pub fn feed(mut self, code: &str, inputs: &NamedValues, print: PrintWriter<'_>) -> JsProgress {
        let script_name = self.next_script_name();
        self.session.feed_count += 1;
        let Ok(feed) = u32::try_from(self.session.interns.add_source(code, &script_name)) else {
            let error = MontyException::new(ExcType::SyntaxError, Some("too many sources".to_owned()));
            return JsProgress::Failed { repl: self, error };
        };
        // parsing and compiling count against the feed's limits like running does
        self.session.heap.tracker.on_feed_start();
        self.session.heap.tracker.on_execution_start();
        let compiled = match self.compile_feed(code, feed, &script_name, inputs) {
            Ok(compiled) => compiled,
            Err(error) => {
                self.session.heap.tracker.on_execution_stop();
                return JsProgress::Failed { repl: self, error };
            }
        };
        for function in compiled.functions {
            self.session.interns.add_function(function);
        }
        let module_id = self.session.interns.add_function(compiled.module);
        let module = Arc::clone(self.session.interns.function(module_id));
        self.session.script_name = script_name;
        let mut vm = Vm::new(self.session, print);
        let outcome = vm.import_inputs(inputs).and_then(|()| vm.start_feed(module));
        settle(vm, outcome)
    }

    /// Parses and compiles one feed, checking the limits after each pass. A
    /// rejected feed leaves the script scope as it was.
    fn compile_feed(
        &mut self,
        code: &str,
        feed: u32,
        script_name: &str,
        inputs: &NamedValues,
    ) -> Result<CompiledFeed, MontyException> {
        let tracker = &self.session.heap.tracker;
        let allocator = Allocator::default();
        let (program, scoping) = parse(&allocator, code, self.session.dialect, script_name)
            .map_err(|err| err.into_exception(script_name, code))?;
        tracker
            .check_memory_time()
            .map_err(|err| resource_exception(&err, Vec::new()))?;
        let analysis = Analysis::new(&program, scoping);
        let checkpoint = self.session.script.checkpoint();
        // declared before compiling so the feed's references resolve to them
        for (name, _) in inputs.iter() {
            let atom = self.session.interns.intern_str(name);
            self.session.script.declare(atom, false);
        }
        let compiled = compile(
            &program,
            &analysis,
            feed,
            CompileTarget::Feed,
            &mut self.session.interns,
            &mut self.session.script,
        )
        .map_err(|err| err.into_exception(script_name, code))
        .and_then(|compiled| {
            let tracker = &self.session.heap.tracker;
            tracker
                .check_memory_time()
                .map_err(|err| resource_exception(&err, Vec::new()))?;
            Ok(compiled)
        });
        if compiled.is_err() {
            self.session.script.rollback(checkpoint);
        }
        compiled
    }
}

/// Turns how a feed left the interpreter into the progress the host sees.
fn settle(mut vm: Vm<'_>, outcome: Result<FeedEnd, Throw>) -> JsProgress {
    let result = match outcome {
        Ok(FeedEnd::Suspended(request)) => {
            vm.tracker().on_execution_stop();
            return JsProgress::Suspended(Box::new(JsSuspension { vm: vm.park(), request }));
        }
        Ok(FeedEnd::Complete(value)) => {
            let exported = vm.export(&value);
            value.drop_with(&mut vm.session.heap);
            match exported {
                Ok(exported) => Ok(exported),
                Err(throw) => Err(throw_to_exception(&mut vm, throw)),
            }
        }
        Err(throw) => Err(throw_to_exception(&mut vm, throw)),
    };
    vm.tracker().on_execution_stop();
    let repl = JsRepl {
        session: vm.into_session(),
    };
    match result {
        Ok(value) => JsProgress::Complete { repl, value },
        Err(error) => JsProgress::Failed { repl, error },
    }
}

/// A resource limit as the exception the host sees.
fn resource_exception(err: &ResourceError, traceback: Vec<StackFrame>) -> MontyException {
    let exc_type = match err {
        ResourceError::Time { .. } => ExcType::TimeoutError,
        ResourceError::Memory { .. } => ExcType::MemoryError,
        ResourceError::Recursion { .. } => ExcType::RecursionError,
    };
    MontyException::with_traceback(exc_type, Some(err.to_string()), traceback)
}

fn throw_to_exception(vm: &mut Vm<'_>, throw: Throw) -> MontyException {
    let traceback = vm.take_traceback();
    match throw {
        Throw::Resource(err) => resource_exception(&err, traceback),
        Throw::Abort(exc) => {
            MontyException::with_traceback(exc.exc_type(), exc.message().map(str::to_owned), traceback)
        }
        Throw::Suspend(_) => MontyException::with_traceback(
            ExcType::RuntimeError,
            Some("internal error: a suspension escaped the feed".to_owned()),
            traceback,
        ),
        Throw::Value(value) => {
            let (exc_type, message) = match &value {
                JsValue::Ref(id) if matches!(vm.object(*id).map(|o| &o.class), Some(ObjectClass::Error)) => {
                    let exc_type = error_exc_type(vm, *id);
                    let message = error_text(vm, &value, StaticAtom::Message).unwrap_or_default();
                    // a custom `name` the host's exception type cannot carry leads the message
                    let message = match error_text(vm, &value, StaticAtom::Name) {
                        Some(name) if !name.is_empty() && name != exc_type.to_string() => format!("{name}: {message}"),
                        _ => message,
                    };
                    (exc_type, message)
                }
                other => {
                    let shown = vm.inspect(other).unwrap_or_else(|_| "<value>".to_owned());
                    (ExcType::Error, format!("Uncaught {shown}"))
                }
            };
            value.drop_with(&mut vm.session.heap);
            MontyException::with_traceback(exc_type, Some(message), traceback)
        }
    }
}

/// An error's property as text, `None` when it is not a string.
fn error_text(vm: &mut Vm<'_>, error: &JsValue, name: StaticAtom) -> Option<String> {
    let value = match vm.get_atom(error, name.id()) {
        Ok(value) => value,
        Err(Throw::Value(thrown)) => {
            thrown.drop_with(&mut vm.session.heap);
            return None;
        }
        Err(_) => return None,
    };
    let text = vm.string_of(&value).map(|s| s.to_string_lossy());
    value.drop_with(&mut vm.session.heap);
    text
}

/// The host-visible exception type of an error object: its nearest builtin
/// error prototype; a user subclass of `Error` reports as `Error`.
pub(crate) fn error_exc_type(vm: &Vm<'_>, error: HeapId) -> ExcType {
    let mut current = vm.get_prototype(error);
    while let Some(proto) = current {
        if let Some(kind) = vm.realm().error_kind_of(proto) {
            return kind_to_exc_type(kind);
        }
        current = vm.get_prototype(proto);
    }
    ExcType::Error
}

fn kind_to_exc_type(kind: ErrorKind) -> ExcType {
    match kind {
        ErrorKind::Error => ExcType::Error,
        ErrorKind::TypeError => ExcType::TypeError,
        ErrorKind::RangeError => ExcType::RangeError,
        ErrorKind::ReferenceError => ExcType::ReferenceError,
        ErrorKind::SyntaxError => ExcType::SyntaxError,
        ErrorKind::EvalError => ExcType::EvalError,
        ErrorKind::UriError => ExcType::UriError,
        ErrorKind::AggregateError => ExcType::AggregateError,
    }
}

/// The error class a host exception materializes as.
pub(crate) fn exc_type_to_kind(exc_type: ExcType) -> ErrorKind {
    match exc_type {
        ExcType::TypeError => ErrorKind::TypeError,
        ExcType::RangeError | ExcType::RecursionError | ExcType::MemoryError => ErrorKind::RangeError,
        ExcType::ReferenceError | ExcType::NameError | ExcType::UnboundLocalError => ErrorKind::ReferenceError,
        ExcType::SyntaxError => ErrorKind::SyntaxError,
        ExcType::EvalError => ErrorKind::EvalError,
        ExcType::UriError => ErrorKind::UriError,
        ExcType::AggregateError => ErrorKind::AggregateError,
        _ => ErrorKind::Error,
    }
}
