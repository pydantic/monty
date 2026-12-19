//! The JavaScript engine behind the protocol worker.
//!
//! A feed runs until it completes, fails or suspends on the host: a call of
//! an undeclared name (`FunctionCall`), a read of one (`NameLookup`), a host
//! clock read (`OsCall`) or promises waiting on host futures (`ResolveFutures`).
//! Idle and suspended sessions dump and load through `monty_ecma::dump`.

use monty_ecma::{JsDump, JsProgress, JsRepl, JsSessionRef, JsSuspension, JsSuspensionKind, dump};
use monty_proto::{
    pb,
    worker::{
        Engine, Failed, FeedInput, FeedStep, Loaded, LoadedSession, Outcome, PendingStep, SessionRef, SessionSettings,
        Step, Suspension,
    },
};
use monty_types::{
    ExcType, ExecutionClock, ExtFunctionResult, Language, MontyException, MontyObject, NameLookupResult, PrintWriter,
    ResourceTracker,
};

/// The engine state the worker drives: nothing beyond the session yet.
#[derive(Default)]
pub(crate) struct JsEngine;

/// JavaScript feeds never wait on the host before they run.
pub(crate) enum NoPending {}

impl Engine for JsEngine {
    type Repl = JsRepl;
    type Progress = JsSuspension;
    type Pending = NoPending;
    type Restored = ();

    const LANGUAGES: &'static [Language] = &[Language::JavaScript, Language::TypeScript];

    // TODO(ts-typecheck): accept `type_check` once a tsgo-backed checker exists.
    fn configure(&mut self, configure: &pb::Configure) -> Result<(), String> {
        if configure.type_check {
            Err("type checking is not supported for JavaScript yet".to_owned())
        } else if configure
            .execution_clock
            .is_some_and(|clock| clock != pb::ExecutionClock::Wall as i32)
        {
            Err("the JavaScript worker accepts the wall execution clock only".to_owned())
        } else {
            Ok(())
        }
    }

    fn type_checks(&self) -> bool {
        false
    }

    fn create_repl(&mut self, _: &pb::Configure, settings: &SessionSettings) -> Result<JsRepl, MontyException> {
        // the intrinsics need a few hundred heap entries, so only a memory limit
        // too small to run anything fails here; the host learns why
        debug_assert_eq!(settings.execution_clock, ExecutionClock::Wall);
        JsRepl::new(&settings.script_name, settings.limits.clone())
            .map(|repl| repl.with_os_policy(settings.os_policy.clone()))
            .map_err(|err| MontyException::new(ExcType::MemoryError, Some(err.to_string())))
    }

    fn feed(&mut self, repl: JsRepl, feed: FeedInput, _: &str, print: PrintWriter<'_>) -> FeedStep<Self> {
        FeedStep::Ran(step(repl.feed(&feed.code, &feed.inputs, print)))
    }

    fn resume_pending(
        &mut self,
        pending: Box<NoPending>,
        _: pb::ResumeCall,
        _: &str,
        _: PrintWriter<'_>,
    ) -> PendingStep<Self> {
        match *pending {}
    }

    fn abort_pending(&mut self, pending: Box<NoPending>, _: &MontyException) -> (JsRepl, pb::WorkerEvent) {
        match *pending {}
    }

    fn pending_dump_error(pending: &NoPending) -> &'static str {
        match *pending {}
    }

    fn feed_completed(&mut self, _: &JsRepl) {}

    fn feed_failed(&mut self) {}

    fn resume_call(&mut self, progress: JsSuspension, result: ExtFunctionResult, print: PrintWriter<'_>) -> Step<Self> {
        step(progress.resume_call(result, print))
    }

    fn resume_eager(
        &mut self,
        progress: JsSuspension,
        result: Result<MontyObject, MontyException>,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        // JavaScript never allows an eager await; treat the settled coroutine as a plain answer
        let result = match result {
            Ok(value) => ExtFunctionResult::Return(value),
            Err(exc) => ExtFunctionResult::Error(exc),
        };
        step(progress.resume_call(result, print))
    }

    fn resume_started(
        &mut self,
        mut progress: JsSuspension,
        sent: Result<(), MontyException>,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        let result = match sent {
            Ok(()) => {
                let JsSuspensionKind::FunctionCall { call_id, .. } = progress.kind() else {
                    unreachable!("only function calls start without waiting")
                };
                ExtFunctionResult::Future(call_id)
            }
            Err(exc) => ExtFunctionResult::Error(exc),
        };
        step(progress.resume_call(result, print))
    }

    fn resume_name_lookup(
        &mut self,
        progress: JsSuspension,
        result: NameLookupResult,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        step(progress.resume_name_lookup(result, print))
    }

    fn resume_futures(
        &mut self,
        progress: JsSuspension,
        results: Vec<(u32, ExtFunctionResult)>,
        print: PrintWriter<'_>,
    ) -> Step<Self> {
        step(progress.resume_futures(results, print))
    }

    fn abort(&mut self, progress: JsSuspension, exc: MontyException, print: PrintWriter<'_>) -> Step<Self> {
        step(progress.abort(&exc, print))
    }

    fn suspension(progress: &mut JsSuspension) -> Suspension<'_> {
        match progress.kind() {
            JsSuspensionKind::FunctionCall {
                function_name,
                args,
                call_id,
                position,
            } => Suspension::FunctionCall {
                function_name,
                args,
                call_id,
                object_id: None,
                allow_eager_await: false,
                is_async: false,
                position,
            },
            JsSuspensionKind::NameLookup { name, position } => Suspension::NameLookup {
                name,
                object_id: None,
                position,
            },
            JsSuspensionKind::ResolveFutures {
                pending_call_ids,
                position,
            } => Suspension::ResolveFutures {
                pending_call_ids,
                position,
            },
            JsSuspensionKind::OsCall {
                call,
                call_id,
                position,
            } => Suspension::OsCall {
                call,
                call_id,
                allow_eager_await: false,
                position,
            },
        }
    }

    fn into_repl(progress: JsSuspension) -> JsRepl {
        progress.into_repl()
    }

    fn repl_tracker(repl: &JsRepl) -> &ResourceTracker {
        repl.tracker()
    }

    fn progress_tracker(progress: &JsSuspension) -> &ResourceTracker {
        progress.tracker()
    }

    fn pending_tracker(pending: &NoPending) -> &ResourceTracker {
        match *pending {}
    }

    fn dump(&self, _: &str, session: SessionRef<'_, Self>) -> Result<Vec<u8>, String> {
        // the script name travels inside the session
        dump(match session {
            SessionRef::Idle(repl) => JsSessionRef::Idle(repl),
            SessionRef::Suspended(progress) => JsSessionRef::Suspended(progress),
        })
    }

    fn load(&self, state: &[u8]) -> Result<Loaded<Self>, String> {
        let loaded = JsDump::load(state).map_err(|err| format!("failed to load session: {err}"))?;
        let (script_name, session) = match loaded {
            JsDump::Idle(repl) => (repl.script_name().to_owned(), LoadedSession::Idle(*repl)),
            JsDump::Suspended(suspension) => (
                suspension.script_name().to_owned(),
                LoadedSession::Suspended(*suspension),
            ),
        };
        Ok(Loaded {
            script_name,
            session,
            restored: (),
        })
    }

    fn restore_settings(session: &mut LoadedSession<Self>, settings: &SessionSettings) {
        // keep the snapshot's clocks and the stricter of its and this worker's limits
        match session {
            LoadedSession::Idle(repl) | LoadedSession::Complete { repl, .. } => {
                repl.tracker_mut().tighten_limits(&settings.limits);
                repl.set_os_policy(settings.os_policy.clone());
            }
            LoadedSession::Suspended(progress) => {
                progress.tracker_mut().tighten_limits(&settings.limits);
                progress.set_os_policy(settings.os_policy.clone());
            }
        }
    }

    fn adopt(&mut self, (): ()) {}

    fn reset(&mut self) {}
}

/// Maps the engine's progress onto the worker's step.
fn step(progress: JsProgress) -> Step<JsEngine> {
    match progress {
        JsProgress::Complete { repl, value } => Ok(Outcome::Complete { repl, value }),
        JsProgress::Failed { repl, error } => Err(Box::new(Failed { repl, error })),
        JsProgress::Suspended(suspension) => Ok(Outcome::Suspended(*suspension)),
    }
}
