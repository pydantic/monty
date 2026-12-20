//! Logfire instrumentation of the pool's protocol conversations.
//!
//! The pool builds every `ClientRequest` and decodes every `WorkerEvent`
//! anyway, so the sandbox needs no instrumenting. The trace mirrors the
//! protocol: `Configure` opens a session span `Reset` closes, `Feed` opens a
//! span held across suspensions, and each suspension is a child span the
//! answering `Resume*` closes — its duration is the host round-trip.
//!
//! The adapter installs the pipeline used by the Logfire macros. Spans are
//! parented explicitly rather than entered: a checkout's turns can run on
//! different threads, so an entered-span stack would be wrong and make
//! [`crate::Checkout`] `!Send`.

use std::{
    collections::BTreeMap,
    fmt::{self, Write},
    mem,
    path::Path,
};

use logfire::{Logfire, set_local_logfire};
use monty_proto::{Traceparent, WireArena, WireFunctionCall, pb, pb::os_call::Call};
use monty_types::{
    DEFAULT_MAX_SUSPENSIONS, Language, MontyUuid, SourceRange, bytes_repr,
    unstable::{MontyNode, NodeId},
};
use opentelemetry::{
    Context, Value as OtelValue,
    trace::{Status, TraceContextExt},
};
use tracing::{Span, field::Empty};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::telemetry::{
    TelemetryContext, context_from_traceparent, traceparent_of,
    tracing_json::{
        nonfinite_str, serialize_capped, serialize_dict_capped, serialize_named_iter_capped, serialize_seq_capped,
        serialize_value_capped,
    },
};

/// Starts the OTel span eagerly without entering it or fixing its end time.
fn start_span(span: Span) -> Span {
    let _ = span.context();
    span
}

/// A snapshot API operation that can parent records from its wire turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SnapshotOperation {
    Dump,
    Restore,
}

/// Owns the API span until completion or cancellation without keeping it on the worker.
pub(crate) struct SnapshotSpan {
    span: Span,
    operation: SnapshotOperation,
    outcome: &'static str,
}

impl SnapshotSpan {
    /// Returns its span when the protocol record belongs to this API operation.
    pub(crate) fn parent_for(&self, operation: SnapshotOperation) -> Option<&Span> {
        (self.operation == operation && !self.span.is_none()).then_some(&self.span)
    }

    /// Set a terminal result before the guard records its outcome once.
    pub(crate) fn finish(mut self, error: Option<&impl fmt::Display>) {
        self.outcome = if let Some(error) = error {
            let (message, cut) = capped_text(|writer| write!(writer, "{error}"));
            self.span.set_status(Status::error(message));
            if cut {
                self.span.set_attribute("monty.error.truncated", true);
            }
            "error"
        } else {
            "ok"
        };
    }
}

impl Drop for SnapshotSpan {
    fn drop(&mut self) {
        self.span.record("monty.outcome", self.outcome);
    }
}

/// Records one worker's protocol turns to the pool's logfire.
///
/// Lives on the [`crate::worker::Worker`], which sees every request and event.
/// A recorder exists only while a worker serves an adapter checkout. Spans
/// close by being dropped, so a worker that dies mid-turn still closes its own.
pub(crate) struct Recorder {
    /// OS pid of the worker, recorded on its session spans (`None` for a
    /// remote worker).
    worker_pid: Option<u32>,
    /// The span of a housekeeping turn (`Load`, `Reset`, ...), closed by the turn-ending event.
    turn: Option<Span>,
    /// The span of the suspension the feed is blocked on, closed when the
    /// answering `Resume*` is sent so its duration is the host round-trip.
    pending: Option<OpenSpan>,
    /// One span per streamed call, by call id: open from the call until the
    /// `ResumeFutures` carrying its result, so the host call runs under it.
    streamed_calls: BTreeMap<u32, OpenSpan>,
    /// Rendered argument bytes `streamed_calls` hold, capped at [`STREAMED_ARGS_ATTR_LIMIT`].
    streamed_arg_bytes: usize,
    /// Most entries `streamed_calls` holds: the session's `max_suspensions`, since
    /// the checkout drops calls past it, whose spans would never be settled.
    max_streamed_calls: usize,
    /// The `Configure`'s `max_suspensions`, which a worker-reported limit may only lower.
    configured_streamed_calls: usize,
    /// The in-flight feed's span, held across suspension round-trips so the
    /// whole feed is one span. Closed by the turn-ending event.
    feed: Option<OpenSpan>,
    /// The session span every turn nests inside; `Configure` opens it and
    /// `Reset` closes it.
    session: Option<Span>,
    /// Whether the current turn is a `Dump`: an `Error` reply to one leaves
    /// the feed suspended and resumable.
    dump_turn: bool,
    /// One-shot host context consumed when `Configure` starts the root span.
    adapter_context: Option<TelemetryContext>,
    /// Maps this recorder's spans to the ones a peer can name; see [`Self::exported`].
    exporter: Option<TelemetryContext>,
    /// Scoped dispatcher installed only while this recorder emits telemetry.
    logfire: Option<Logfire>,
    /// The language feeds run, from the session's script name as the worker reads it.
    language: Language,
}

impl Recorder {
    /// Creates a recorder for one worker's adapter checkout.
    pub(crate) const fn new(worker_pid: Option<u32>) -> Self {
        Self {
            worker_pid,
            turn: None,
            pending: None,
            streamed_calls: BTreeMap::new(),
            streamed_arg_bytes: 0,
            max_streamed_calls: DEFAULT_MAX_SUSPENSIONS,
            configured_streamed_calls: DEFAULT_MAX_SUSPENSIONS,
            feed: None,
            session: None,
            dump_turn: false,
            adapter_context: None,
            exporter: None,
            logfire: None,
            language: Language::Python,
        }
    }

    /// Assigns the one-shot host context before checkout sends `Configure`.
    pub(crate) fn set_adapter_context(&mut self, context: TelemetryContext) {
        self.logfire = Some(context.logfire());
        self.exporter = Some(context.clone());
        self.adapter_context = Some(context);
    }

    /// Marks the open session span as one resumed on this worker after its
    /// relay shut down, so a trace shows where the session moved.
    pub(crate) fn mark_resumed(&mut self) {
        if let Some(session) = &self.session {
            session.set_attribute("resumed", true);
        }
    }

    /// Starts a snapshot API span before the checkout sends any frames.
    pub(crate) fn snapshot_span(&self, operation: SnapshotOperation, traceparent: Option<Traceparent>) -> SnapshotSpan {
        let _logfire = self.logfire.clone().map(set_local_logfire);
        let context = Context::current();
        let context = if let Some(traceparent) = traceparent {
            context_from_traceparent(traceparent, false)
        } else if context.span().span_context().is_valid() {
            context
        } else {
            let parent = self.context_span();
            if parent.is_none() {
                self.adapter_context
                    .clone()
                    .and_then(TelemetryContext::into_parent)
                    .unwrap_or(context)
            } else {
                parent.context()
            }
        };
        // The future can drop under a different subscriber. Keep the parent in OTel only.
        let span = match operation {
            SnapshotOperation::Dump => tracing::info_span!(parent: None, "dump", monty.outcome = Empty),
            SnapshotOperation::Restore => tracing::info_span!(parent: None, "restore", monty.outcome = Empty),
        };
        let _ = span.set_parent(context);
        SnapshotSpan {
            span: start_span(span),
            operation,
            outcome: "cancelled",
        }
    }

    /// Starts the session span for the `Configure` opening a session, sent
    /// alone or carried by its first request.
    pub(crate) fn begin_session(&mut self, c: &pb::Configure) {
        let _logfire = self.logfire.clone().map(set_local_logfire);
        self.language = language_of(&c.script_name);
        let adapter_parent = self.adapter_context.take().and_then(TelemetryContext::into_parent);
        // a stale session (impossible via the checkout state machine, but
        // cheap to be safe against) is closed by the overwrite
        self.pending = None;
        self.clear_streamed_calls();
        self.feed = None;
        let limits = c.limits.as_ref();
        self.configured_streamed_calls = streamed_call_cap(limits.and_then(|l| l.max_suspensions));
        self.max_streamed_calls = self.configured_streamed_calls;
        let (script_name, script_name_cut) = truncate_str(&c.script_name);
        let (monty_version, monty_version_cut) = truncate_str(&c.monty_version);
        let (type_check_stubs, type_check_stubs_cut) = unzip(c.type_check_stubs.as_deref().map(truncate_str));
        let span = logfire::span!(
            "session {script_name}",
            script_name = script_name,
            monty_version = monty_version,
            type_check = c.type_check,
            type_check_stubs = type_check_stubs,
            length_limit_exceeded = (script_name_cut | monty_version_cut | type_check_stubs_cut).then_some(true),
            assert_message_annotations = c.assert_message_annotations,
            max_feed_duration_micros = limits.and_then(|l| l.max_feed_duration_micros),
            max_turn_duration_micros = limits.and_then(|l| l.max_turn_duration_micros),
            max_memory_bytes = limits.and_then(|l| l.max_memory_bytes),
            gc_interval = limits.and_then(|l| l.gc_interval),
            max_recursion_depth = limits.and_then(|l| l.max_recursion_depth),
            max_suspensions = limits.and_then(|l| l.max_suspensions),
            // i64: `tracing` has no typed u32 value, so a u32 would be
            // recorded as its debug string
            worker_pid = self.worker_pid.map(i64::from),
        );
        let span = {
            if let Some(parent) = adapter_parent {
                let _ = span.set_parent(parent);
            }
            start_span(span)
        };
        self.session = Some(span);
    }

    /// Starts recording one turn; called once the frame is on the wire, so a
    /// rejected oversize frame records nothing.
    pub(crate) fn begin_turn(&mut self, request: &pb::ClientRequest) {
        self.begin_turn_with_parent(request, None);
    }

    /// Starts the wire turn with the parent of an explicit restore.
    pub(crate) fn begin_turn_with_parent(&mut self, request: &pb::ClientRequest, restore_parent: Option<&Span>) {
        let _logfire = self.logfire.clone().map(set_local_logfire);
        // A restored suspended feed uses its `Load` turn as the feed span, so
        // resumes must preserve it until the eventual turn-ending event.
        let is_resume = matches!(
            request.kind,
            Some(
                pb::client_request::Kind::ResumeCall(_)
                    | pb::client_request::Kind::ResumeNameLookup(_)
                    | pb::client_request::Kind::ResumeFutures(_)
                    | pb::client_request::Kind::AbortFeed(_)
            )
        );
        if !is_resume {
            // A turn whose ending event never arrived closes when a genuinely
            // new turn starts rather than leaking open.
            self.turn = None;
        }
        self.dump_turn = false;
        match &request.kind {
            Some(pb::client_request::Kind::Configure(c)) => self.begin_session(c),
            Some(pb::client_request::Kind::Load(l)) => {
                // Keep only the OTel parent so restore can end before a suspended load.
                let parent = match restore_parent {
                    Some(restore) => SpanParent {
                        local: Span::none(),
                        remote: Some(restore.context()),
                    },
                    None => self.parent(request.parsed_traceparent()),
                };
                self.turn = Some(parent.start(logfire::span!(
                    parent: &parent.local,
                    "load",
                    state_bytes = l.state.len(),
                    // filled in by the reply, which announces the name the
                    // restored session runs under
                    script_name = Empty,
                    length_limit_exceeded = Empty,
                )));
            }
            // ends the session: closing the spans is the whole record, since
            // the bare `Ok` it is answered with would say nothing. A reset can
            // land mid-suspension, so close innermost-first.
            Some(pb::client_request::Kind::Reset(_)) => {
                self.pending = None;
                self.clear_streamed_calls();
                self.feed = None;
                self.session = None;
            }
            Some(pb::client_request::Kind::InstallDependencies(d)) => {
                let (requirements, cut) = render_str_list(&d.requirements);
                self.turn = Some(start_span(logfire::span!(
                    parent: self.context_span(),
                    "install dependencies",
                    requirements = requirements,
                    length_limit_exceeded = cut.then_some(true),
                )));
            }
            Some(pb::client_request::Kind::Feed(f)) => {
                let (code, code_cut) = truncate_str(&f.code);
                let (inputs, inputs_cut) = render_inputs(&f.inputs, f.values.as_ref());
                // a feed while one is open is a checkout-level error the
                // worker rejects; close the stale spans so nesting stays sane
                self.pending = None;
                self.clear_streamed_calls();
                self.feed = None;
                let cut = code_cut | inputs_cut;
                let parent = self.parent(request.parsed_traceparent());
                let span = parent.start(logfire::span!(
                    parent: &parent.local,
                    "run code",
                    code = &code,
                    code.language = self.language.name(),
                    // the proposed `sandbox.*` conventions: which attribute
                    // holds the executed code, and its language
                    sandbox.execution.code.attribute = "code",
                    sandbox.execution.language = self.language.name(),
                    inputs = inputs,
                    skip_type_check = f.skip_type_check,
                    // the session span is not this span's parent when the caller named one
                    checkout_span_id = parent.remote.as_ref().and_then(|_| self.checkout_span_id()),
                    length_limit_exceeded = cut.then_some(true),
                    // declared empty here, filled in by the `Complete` event
                    // that closes this span
                    output = Empty,
                    total_execution_micros = Empty,
                    max_feed_duration_micros = Empty,
                ));
                self.feed = Some(OpenSpan::new(span, cut));
            }
            // the resume family opens no span: the host's answer is an
            // attribute of the suspension span it closes, so a round-trip
            // reads as one span rather than a span plus a child record
            Some(pb::client_request::Kind::ResumeCall(r)) => {
                let (result, cut) = render_ext_result(r.result.as_ref(), r.values.as_ref());
                self.close_pending("return_value", &result, cut);
            }
            Some(pb::client_request::Kind::ResumeNameLookup(r)) => {
                let (result, cut) = render_name_lookup(r.kind.as_ref(), r.values.as_ref());
                self.close_pending("value", &result, cut);
            }
            // An abort answers with the exception the sandbox will raise.
            // the streamed calls the aborted feed would have settled end with it
            Some(pb::client_request::Kind::AbortFeed(a)) => {
                let (result, cut) = a.exception.as_ref().map_or((MISSING.into(), false), render_raised);
                for mut call in mem::take(&mut self.streamed_calls).into_values() {
                    call.record("aborted_with", &result, cut);
                }
                self.streamed_arg_bytes = 0;
                self.close_pending("aborted_with", &result, cut);
            }
            Some(pb::client_request::Kind::ResumeFutures(r)) => {
                // a streamed call's result closes its own span
                let results: Vec<&pb::FutureResult> = r
                    .results
                    .iter()
                    .filter(|result| match self.streamed_calls.remove(&result.call_id) {
                        Some(mut call) => {
                            self.streamed_arg_bytes -= call.arg_bytes;
                            let (value, cut) = render_ext_result(result.result.as_ref(), r.values.as_ref());
                            call.record("return_value", &value, cut);
                            false
                        }
                        None => true,
                    })
                    .collect();
                if let [result] = results.as_slice()
                    && self
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.eager_call_id == Some(result.call_id))
                {
                    let (value, cut) = render_ext_result(result.result.as_ref(), r.values.as_ref());
                    self.close_pending("return_value", &value, cut);
                } else {
                    let pending = self.take_pending();
                    if !results.is_empty() {
                        let (results, cut) = render_future_results(&results, r.values.as_ref());
                        logfire::info!(
                            parent: pending,
                            "future results",
                            results = results,
                            length_limit_exceeded = cut.then_some(true),
                        );
                    }
                }
            }
            Some(pb::client_request::Kind::Dump(_)) => {
                self.dump_turn = true;
            }
            // no span of its own: the session is normally already reset, and
            // a lone "shutdown" span would start a whole trace for a worker
            // exiting; closing whatever is open is the record
            Some(pb::client_request::Kind::Shutdown(_)) => {
                self.pending = None;
                self.clear_streamed_calls();
                self.feed = None;
                self.session = None;
            }
            // liveness, not a turn (and sent by the transport, never through
            // the recorder)
            Some(pb::client_request::Kind::Pong(_)) => {}
            // `checkout::request` always sets a kind
            None => {}
        }
    }

    /// Records one event from the worker: suspension events open the pending
    /// span, turn-ending events close the feed and turn spans.
    pub(crate) fn event(&mut self, event: &pb::WorkerEvent) {
        self.event_with_parent(event, None);
    }

    /// Records the event under its dump call when the turn belongs to one.
    pub(crate) fn event_with_parent(&mut self, event: &pb::WorkerEvent, dump_parent: Option<&Span>) {
        let _logfire = self.logfire.clone().map(set_local_logfire);
        // the budget travels with the elapsed time so `Load`-restored sessions,
        // whose limits come from the dump, show what it is measured against
        let micros = event.total_execution_micros;
        let max_feed_duration = event.max_feed_duration_micros;
        // a `Load` reply carries the dump's limit, which the checkout re-adopts;
        // the worker reports it, so it may tighten the configured cap but not lift it
        if let Some(max_suspensions) = event.max_suspensions {
            self.max_streamed_calls = streamed_call_cap(Some(max_suspensions)).min(self.configured_streamed_calls);
        }
        // only a `Load` reply carries this: the session span already exists with
        // the `Configure` name, so the dump's name goes on the load span
        if let (Some(script_name), Some(load)) = (&event.restored_script_name, &self.turn) {
            self.language = language_of(script_name);
            let (script_name, cut) = truncate_str(script_name);
            load.record("script_name", script_name.as_str());
            if cut {
                load.record("length_limit_exceeded", true);
            }
        }
        match &event.kind {
            Some(pb::worker_event::Kind::Print(p)) => {
                // One record per run rather than per event: a run is the
                // largest span of output that has a single stream to name.
                for segment in &p.segments {
                    let (text, cut) = truncate_str(&segment.text);
                    logfire::info!(
                        parent: self.context_span(),
                        "print {stream}",
                        stream = print_stream(segment.stream),
                        text = text,
                        length_limit_exceeded = cut.then_some(true),
                    );
                }
            }
            // the worker kept running, so each span stays open, under the
            // feed, until the `ResumeFutures` carrying the call's result
            Some(pb::worker_event::Kind::StreamedCalls(started)) => {
                for c in &started.calls {
                    // a worker can stream past the quota; those calls never run, so get no span
                    if self.streamed_calls.len() >= self.max_streamed_calls
                        && !self.streamed_calls.contains_key(&c.call_id)
                    {
                        continue;
                    }
                    let (args, kwargs, cut) = render_call_arguments(c);
                    let bytes = args.as_ref().map_or(0, String::len) + kwargs.as_ref().map_or(0, String::len);
                    // open spans keep their attributes, so past the cap a call records none
                    let (arguments, kept) = if self.streamed_arg_bytes + bytes <= STREAMED_ARGS_ATTR_LIMIT {
                        ((args, kwargs, cut), bytes)
                    } else {
                        ((None, None, true), 0)
                    };
                    self.streamed_arg_bytes += kept;
                    let mut span = self.call_span(c, c.traceparent, arguments, micros, max_feed_duration);
                    span.arg_bytes = kept;
                    if let Some(replaced) = self.streamed_calls.insert(c.call_id, span) {
                        self.streamed_arg_bytes -= replaced.arg_bytes;
                    }
                }
            }
            Some(pb::worker_event::Kind::FunctionCall(c)) => {
                let traceparent = event.parsed_traceparent();
                let mut pending = self.call_span(c, traceparent, render_call_arguments(c), micros, max_feed_duration);
                pending.eager_call_id = c.allow_eager_await.then_some(c.call_id);
                self.pending = Some(pending);
            }
            Some(pb::worker_event::Kind::OsCall(c)) => {
                let parent = self.parent(event.parsed_traceparent());
                self.pending = Some(os_call_span(c, micros, max_feed_duration, &parent));
            }
            Some(pb::worker_event::Kind::NameLookup(n)) => {
                let (name, name_cut) = truncate_str(&n.name);
                let range = n.position.as_ref().map(SourceRange::from);
                let position = PositionAttrs::new(range.as_ref());
                let cut = name_cut | position.cut;
                let parent = self.parent(event.parsed_traceparent());
                let span = parent.start(logfire::span!(
                    parent: &parent.local,
                    "name lookup {name}",
                    name = name,
                    sandbox.code.file.path = position.file,
                    sandbox.code.offset.start = position.start,
                    sandbox.code.offset.end = position.end,
                    total_execution_micros = micros,
                    max_feed_duration_micros = max_feed_duration,
                    // filled in by the answering `ResumeNameLookup`, or an `AbortFeed`
                    value = Empty,
                    aborted_with = Empty,
                    length_limit_exceeded = cut.then_some(true),
                ));
                self.pending = Some(OpenSpan::new(span, cut));
            }
            Some(pb::worker_event::Kind::ResolveFutures(r)) => {
                let (pending_call_ids, ids_cut) = render_call_ids(&r.pending_call_ids);
                let range = r.position.as_ref().map(SourceRange::from);
                let position = PositionAttrs::new(range.as_ref());
                let cut = ids_cut | position.cut;
                let parent = self.parent(event.parsed_traceparent());
                let span = parent.start(logfire::span!(
                    parent: &parent.local,
                    "resolve futures",
                    pending_call_ids = pending_call_ids,
                    sandbox.code.file.path = position.file,
                    sandbox.code.offset.start = position.start,
                    sandbox.code.offset.end = position.end,
                    length_limit_exceeded = cut.then_some(true),
                    total_execution_micros = micros,
                    max_feed_duration_micros = max_feed_duration,
                    // filled in by an `AbortFeed`
                    aborted_with = Empty,
                ));
                self.pending = Some(OpenSpan::new(span, cut));
            }
            Some(pb::worker_event::Kind::Complete(c)) => {
                let (value, cut) = attr_value(arena_nodes(c.values.as_ref()), NodeId(c.value));
                self.record_complete(Some(value), cut, micros, max_feed_duration);
                self.end_feed();
            }
            Some(pb::worker_event::Kind::Error(e)) => {
                let parent = self.event_parent(dump_parent);
                record_error(e, micros, max_feed_duration, &parent);
                // An error reply to `Dump` leaves the feed suspended and resumable.
                if self.dump_turn {
                    self.turn = None;
                } else {
                    self.end_feed();
                }
            }
            Some(pb::worker_event::Kind::TypingError(t)) => {
                let (diagnostics, cut) = truncate_str(&t.diagnostics);
                logfire::error!(
                    parent: self.event_parent(dump_parent),
                    "typing error",
                    diagnostics = diagnostics,
                    length_limit_exceeded = cut.then_some(true),
                    total_execution_micros = micros,
                    max_feed_duration_micros = max_feed_duration,
                );
                self.end_feed();
            }
            // The public dump operation owns its span. Raw serialization remains in metrics.
            Some(pb::worker_event::Kind::DumpResult(_)) => self.turn = None,
            // only a serving relay sends this (a remote worker's server is
            // shutting down); its final state dump is absent when there was no
            // session or the dump failed. The worker is discarded right after,
            // closing its spans.
            Some(pb::worker_event::Kind::Shutdown(s)) => {
                logfire::info!(
                    parent: self.event_parent(dump_parent),
                    "shutdown",
                    state_bytes = s.dump.as_ref().map(|bytes| bytes.len()),
                    total_execution_micros = micros,
                    max_feed_duration_micros = max_feed_duration,
                );
            }
            // a bare acknowledgement ending a housekeeping turn; the turn
            // span itself is the record
            Some(pb::worker_event::Kind::Ok(_)) => self.turn = None,
            Some(pb::worker_event::Kind::FatalError(f)) => {
                let (message, cut) = truncate_str(&f.message);
                logfire::error!(
                    parent: self.event_parent(dump_parent),
                    "fatal error",
                    message = message,
                    length_limit_exceeded = cut.then_some(true),
                );
            }
            // the request a refused `Configure` carried never ran
            Some(pb::worker_event::Kind::SessionRefused(r)) => {
                let (message, cut) = truncate_str(&r.message);
                logfire::error!(
                    parent: self.event_parent(dump_parent),
                    "session refused",
                    message = message,
                    length_limit_exceeded = cut.then_some(true),
                );
                self.end_feed();
            }
            // liveness, not a turn (and answered by the transport, never seen here)
            Some(pb::worker_event::Kind::Ping(_)) => {}
            None => logfire::error!(parent: self.context_span(), "event with no kind"),
        }
    }

    /// Records a completed run's result on the feed span itself, so the run
    /// reads as one span rather than a span plus a child record.
    ///
    /// A restored suspension has no feed span (its `Load` turn stands in for
    /// one), so its completion is recorded as an event instead.
    fn record_complete(&mut self, value: Option<OtelValue>, cut: bool, micros: u64, max_feed_duration: Option<u64>) {
        // taking the span closes it here rather than in the `end_feed` the
        // caller runs next, which would close it a moment later anyway
        match self.feed.take() {
            Some(mut feed) => {
                if let Some(value) = value {
                    feed.record("output", &value, cut);
                }
                feed.span.record("total_execution_micros", int_attr(micros));
                if let Some(max_feed_duration) = max_feed_duration {
                    feed.span
                        .record("max_feed_duration_micros", int_attr(max_feed_duration));
                }
            }
            None => logfire::info!(
                parent: self.context_span(),
                "complete",
                output = value,
                length_limit_exceeded = cut.then_some(true),
                total_execution_micros = micros,
                max_feed_duration_micros = max_feed_duration,
            ),
        }
    }

    /// The innermost open span, used as the explicit parent for new spans and
    /// records; [`Span::none`] (a root record) when nothing is open.
    pub(crate) fn callback_context(&self) -> opentelemetry::Context {
        self.context_span().context()
    }

    /// The span of the streamed call `call_id`, for the host call to run
    /// under; the innermost open span when the call has none.
    pub(crate) fn streamed_call_context(&self, call_id: u32) -> opentelemetry::Context {
        self.streamed_calls
            .get(&call_id)
            .map_or_else(|| self.callback_context(), |call| call.span().context())
    }

    /// Opens the `call {function_name}` span for a suspended or streamed call.
    /// `arguments` is [`render_call_arguments`]'s output, or nothing for a call past the cap.
    fn call_span(
        &self,
        c: &WireFunctionCall,
        traceparent: Option<Traceparent>,
        arguments: (Option<String>, Option<String>, bool),
        micros: u64,
        max_feed_duration: Option<u64>,
    ) -> OpenSpan {
        let (args, kwargs, args_cut) = arguments;
        let (function_name, name_cut) = truncate_str(&c.function_name);
        let position = PositionAttrs::new(c.position.as_ref());
        let cut = args_cut | name_cut | position.cut;
        let parent = self.parent(traceparent);
        let span = parent.start(logfire::span!(
            parent: &parent.local,
            "call {function_name}",
            function_name = function_name,
            args = args,
            kwargs = kwargs,
            call_id = c.call_id,
            object_id = c.object_id.as_ref().map(MontyUuid::to_string),
            sandbox.code.file.path = position.file,
            sandbox.code.offset.start = position.start,
            sandbox.code.offset.end = position.end,
            length_limit_exceeded = cut.then_some(true),
            total_execution_micros = micros,
            max_feed_duration_micros = max_feed_duration,
            // Filled by ResumeCall, a ResumeFutures, or AbortFeed.
            return_value = Empty,
            aborted_with = Empty,
        ));
        OpenSpan::new(span, cut)
    }

    /// Uses the API span for a dump event and the recorder's span for other events.
    fn event_parent(&self, dump_parent: Option<&Span>) -> Span {
        dump_parent.cloned().unwrap_or_else(|| self.context_span())
    }

    /// The span the turn `request` started, for the peer running it to parent
    /// its own spans to: the feed's, or a `Load`'s.
    pub(crate) fn turn_traceparent(&self, request: &pb::ClientRequest) -> Option<Traceparent> {
        let span = match request.kind {
            Some(pb::client_request::Kind::Feed(_)) => self.feed.as_ref().map(OpenSpan::span),
            Some(pb::client_request::Kind::Load(_)) => self.turn.as_ref(),
            _ => None,
        }?;
        self.exported(span)
    }

    /// Names this recorder's suspension spans on `event`, so the host answering
    /// it parents its work to them. Leaves a span it cannot name as the peer set it.
    pub(crate) fn stamp(&self, event: &mut pb::WorkerEvent) {
        // a host bridging to its own SDK answers the event itself, under the recorded span
        if self.exporter.as_ref().is_none_or(TelemetryContext::has_adapter) {
            return;
        }
        match &mut event.kind {
            Some(
                pb::worker_event::Kind::FunctionCall(_)
                | pb::worker_event::Kind::OsCall(_)
                | pb::worker_event::Kind::NameLookup(_)
                | pb::worker_event::Kind::ResolveFutures(_),
            ) => {
                let pending = self.pending.as_ref().and_then(|pending| self.exported(pending.span()));
                if let Some(traceparent) = pending {
                    event.traceparent = Some(traceparent.to_string());
                }
            }
            Some(pb::worker_event::Kind::StreamedCalls(started)) => {
                for call in &mut started.calls {
                    let span = self.streamed_calls.get(&call.call_id);
                    if let Some(traceparent) = span.and_then(|call| self.exported(call.span())) {
                        call.traceparent = Some(traceparent);
                    }
                }
            }
            _ => {}
        }
    }

    /// The parent for a turn or suspension span: the span a peer named in
    /// `traceparent`, else the innermost open span.
    fn parent(&self, traceparent: Option<Traceparent>) -> SpanParent {
        match traceparent {
            Some(traceparent) => SpanParent {
                local: Span::none(),
                remote: Some(context_from_traceparent(traceparent, true)),
            },
            None => SpanParent {
                local: self.context_span(),
                remote: None,
            },
        }
    }

    /// The `traceparent` a peer can use to parent its spans to `span`; `None`
    /// when the span is not recorded or its exported identity is unknown.
    fn exported(&self, span: &Span) -> Option<Traceparent> {
        let context = span.context();
        let span = context.span();
        let span = span.span_context();
        let span = if span.is_valid() {
            self.exporter.as_ref()?.exported_span_context(span)
        } else {
            None
        }?;
        traceparent_of(&span)
    }

    /// The session span's exported ID, as hex.
    fn checkout_span_id(&self) -> Option<String> {
        let session = self.exported(self.session.as_ref()?)?;
        Some(format!("{:016x}", session.span_id()))
    }

    fn context_span(&self) -> Span {
        self.turn
            .as_ref()
            .or(self.pending.as_ref().map(OpenSpan::span))
            .or(self.feed.as_ref().map(OpenSpan::span))
            .or(self.session.as_ref())
            .cloned()
            .unwrap_or_else(Span::none)
    }

    /// Records the host's answer on the suspension span it answers, then
    /// closes that span by dropping it.
    fn close_pending(&mut self, field: &'static str, value: &OtelValue, cut: bool) {
        if let Some(mut pending) = self.pending.take() {
            pending.record(field, value, cut);
        }
    }

    /// Takes the pending suspension span so a resume answer can be recorded
    /// inside it before the caller drops it, closing it.
    fn take_pending(&mut self) -> Span {
        self.pending.take().map_or_else(Span::none, |pending| pending.span)
    }

    /// Closes every streamed call's span, releasing their argument bytes.
    fn clear_streamed_calls(&mut self) {
        self.streamed_calls.clear();
        self.streamed_arg_bytes = 0;
    }

    /// Closes the feed-scoped spans after a turn-ending
    /// `Complete`/`Error`/`TypingError` event; innermost-first, and a no-op
    /// for the housekeeping turns those events can also end.
    fn end_feed(&mut self) {
        self.turn = None;
        self.pending = None;
        self.clear_streamed_calls();
        self.feed = None;
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // The tracing registry closes each span's parent through the current subscriber.
        let _logfire = self.logfire.clone().map(set_local_logfire);
        self.end_feed();
        self.session = None;
    }
}

/// Where a new span hangs: under a span this recorder holds, or under one a peer named.
struct SpanParent {
    /// The explicit `tracing` parent; none when `remote` is the parent.
    local: Span,
    remote: Option<opentelemetry::Context>,
}

impl SpanParent {
    /// Starts `span`, which was created with `parent: &self.local`.
    fn start(&self, span: Span) -> Span {
        if let Some(remote) = &self.remote {
            let _ = span.set_parent(remote.clone());
        }
        start_span(span)
    }
}

/// An open span plus whether it already carries `length_limit_exceeded`.
///
/// The spans that gain an attribute after they open — a suspension's answer, a
/// run's return value — may need to flag a cut the span was opened without.
/// A key recorded twice is exported twice, so the flag has to be remembered.
struct OpenSpan {
    span: Span,
    cut: bool,
    /// Matches an eager reply to this call; absent on other spans.
    eager_call_id: Option<u32>,
    /// Rendered argument bytes a streamed call's span counts against
    /// [`STREAMED_ARGS_ATTR_LIMIT`]; zero on other spans.
    arg_bytes: usize,
}

impl OpenSpan {
    /// Holds a span already flagged (or not) by the values it was opened with.
    const fn new(span: Span, cut: bool) -> Self {
        Self {
            span,
            cut,
            eager_call_id: None,
            arg_bytes: 0,
        }
    }

    const fn span(&self) -> &Span {
        &self.span
    }

    /// Records `value` on the span, flagging a cut it does not already carry.
    /// The field must have been declared when the span was opened (as
    /// [`Empty`] at the latest) or `tracing` drops it silently.
    fn record(&mut self, field: &'static str, value: &OtelValue, cut: bool) {
        record_attr(&self.span, field, value);
        if cut && !self.cut {
            self.span.record("length_limit_exceeded", true);
            self.cut = true;
        }
    }
}

/// Placeholder for a field the protocol requires but the frame omitted. The
/// worker rejects such frames; telemetry still has to render something.
const MISSING: &str = "<missing>";

/// The nodes of a message's arena, empty when the frame carried none (every
/// root then renders as [`MISSING`]).
fn arena_nodes(values: Option<&WireArena>) -> &[MontyNode] {
    values.map_or(&[], |arena| arena.0.as_slice())
}

/// Renders a feed's named inputs as one JSON object; the bool reports a cut at
/// [`ATTR_SIZE_LIMIT`]. Values are rendered straight from the arena, never
/// copied — inputs can be a large graph of which only the cap survives.
fn render_inputs(inputs: &[pb::NamedRef], values: Option<&WireArena>) -> (Option<String>, bool) {
    if inputs.is_empty() {
        return (None, false);
    }
    // The cloneable iterator avoids allocating in proportion to all inputs.
    let pairs = inputs.iter().map(|input| (input.name.as_str(), NodeId(input.value)));
    let (json, cut) = serialize_named_iter_capped(arena_nodes(values), pairs, inputs.len(), ATTR_SIZE_LIMIT);
    (Some(json), cut)
}

/// Renders a call's positional arguments as a JSON list and its keyword
/// arguments as a JSON object, either absent when empty; rendered from the
/// arena for the reason given in [`render_inputs`].
fn render_call_arguments(call: &WireFunctionCall) -> (Option<String>, Option<String>, bool) {
    let mut any_cut = false;
    let nodes = call.values.0.as_slice();
    let args = (!call.args.is_empty()).then(|| {
        let (json, cut) = serialize_seq_capped(nodes, &call.args, ATTR_SIZE_LIMIT);
        any_cut |= cut;
        json
    });
    let kwargs = (!call.kwargs.is_empty()).then(|| {
        let (json, cut) = serialize_dict_capped(nodes, &call.kwargs, ATTR_SIZE_LIMIT);
        any_cut |= cut;
        json
    });
    (args, kwargs, any_cut)
}

/// Renders the pool's answer to a `FunctionCall` / `OsCall` suspension: a
/// returned value in its typed [`attr_value`] form, every other outcome
/// descriptively. The bool reports a cut at [`ATTR_SIZE_LIMIT`].
fn render_ext_result(result: Option<&pb::ExtFunctionResult>, values: Option<&WireArena>) -> (OtelValue, bool) {
    match result.and_then(|r| r.kind.as_ref()) {
        Some(pb::ext_function_result::Kind::ReturnValue(v)) => attr_value(arena_nodes(values), NodeId(*v)),
        Some(pb::ext_function_result::Kind::Error(e)) => render_raised(e),
        Some(pb::ext_function_result::Kind::Future(id)) => (format!("future {id}").into(), false),
        Some(pb::ext_function_result::Kind::NotFound(name)) => {
            let (text, cut) = capped_text(|writer| write!(writer, "not found: {name}"));
            (text.into(), cut)
        }
        Some(pb::ext_function_result::Kind::NotHandled(_)) => ("not handled".into(), false),
        // The path only: the source is the module's whole text.
        Some(pb::ext_function_result::Kind::ModuleFile(file)) => {
            let (text, cut) = capped_text(|writer| write!(writer, "module file: {}", file.path));
            (text.into(), cut)
        }
        None => (MISSING.into(), false),
    }
}

/// Renders the pool's answer to a `NameLookup` suspension; the bool reports
/// a cut at [`ATTR_SIZE_LIMIT`].
fn render_name_lookup(kind: Option<&pb::resume_name_lookup::Kind>, values: Option<&WireArena>) -> (OtelValue, bool) {
    match kind {
        Some(pb::resume_name_lookup::Kind::Value(v)) => attr_value(arena_nodes(values), NodeId(*v)),
        Some(pb::resume_name_lookup::Kind::Undefined(_)) => ("undefined".into(), false),
        Some(pb::resume_name_lookup::Kind::Error(e)) => render_raised(e),
        None => (MISSING.into(), false),
    }
}

/// Renders a host-raised exception as `raise Type: message`; the bool
/// reports a cut at [`ATTR_SIZE_LIMIT`].
fn render_raised(e: &pb::RaisedException) -> (OtelValue, bool) {
    let (text, cut) = capped_text(|writer| {
        write!(writer, "raise {}", e.exc_type)?;
        if let Some(message) = &e.message {
            write!(writer, ": {message}")?;
        }
        Ok(())
    });
    (text.into(), cut)
}

/// Renders resolved futures as `call_id: result, ...`; the bool reports a cut
/// of any result — or of the joined output — at [`ATTR_SIZE_LIMIT`].
fn render_future_results(results: &[&pb::FutureResult], values: Option<&WireArena>) -> (Option<String>, bool) {
    if results.is_empty() {
        return (None, false);
    }
    let mut result_cut = false;
    let (text, text_cut) = capped_text(|writer| {
        for (index, result) in results.iter().enumerate() {
            if index != 0 {
                writer.write_str(", ")?;
            }
            let (value, cut) = render_ext_result(result.result.as_ref(), values);
            result_cut |= cut;
            write!(writer, "{}: {value}", result.call_id)?;
        }
        Ok(())
    });
    (Some(text), result_cut | text_cut)
}

/// Renders the ids a `ResolveFutures` suspension is blocked on as a JSON list.
fn render_call_ids(ids: &[u32]) -> (Option<String>, bool) {
    if ids.is_empty() {
        (None, false)
    } else {
        let (json, cut) = serialize_value_capped(&ids, ATTR_SIZE_LIMIT);
        (Some(json), cut)
    }
}

/// The `sandbox.code.*` attributes locating a suspension in the sandboxed
/// source; OpenTelemetry's `code.*` keys describe the host code instead.
///
/// Every value is absent when the worker sent no position. Offsets are UTF-8
/// byte offsets into the source, `i64` because the span visitor renders
/// unsigned values as strings.
struct PositionAttrs {
    /// The worker-supplied filename, capped like every other attribute.
    file: Option<String>,
    cut: bool,
    start: Option<i64>,
    end: Option<i64>,
}

impl PositionAttrs {
    /// The attributes of a suspension's position, or none when it sent none.
    fn new(position: Option<&SourceRange>) -> Self {
        let (file, cut) = capped_filename(position.map(|p| p.filename.as_str()));
        Self {
            file,
            cut,
            start: position.map(|p| i64::from(p.start)),
            end: position.map(|p| i64::from(p.end)),
        }
    }
}

/// Caps a position's filename like any other attribute; absent stays absent.
fn capped_filename(filename: Option<&str>) -> (Option<String>, bool) {
    filename.map_or((None, false), |name| {
        let (name, cut) = truncate_str(name);
        (Some(name), cut)
    })
}

/// Opens the span for one os call suspension: the function name plus each
/// argument as an `args.*` attribute named after its proto field. Every path
/// is a virtual sandbox path.
///
/// Each call shape gets its own macro invocation because the attribute set is
/// baked into the span's `logfire.json_schema` at compile time — a union-shaped
/// call would surface every unused argument as `null` in the UI.
fn os_call_span(os_call: &pb::OsCall, micros: u64, max_feed_duration: Option<u64>, parent: &SpanParent) -> OpenSpan {
    let call_id = os_call.call_id;
    let range = os_call.position.as_ref().map(SourceRange::from);
    let position = PositionAttrs::new(range.as_ref());
    // set by the arms whose arguments can be cut; recorded once below, so that
    // the answering `ResumeCall` can tell whether the flag is already there
    let mut args_cut = position.cut;
    /// One span with only the given `args.*` attributes plus the shared tail.
    macro_rules! os_call {
        ($function:expr $(, $($key:ident).+ = $value:expr)* $(,)?) => {
            logfire::span!(
                parent: &parent.local,
                "os call {function}",
                function = $function,
                $($($key).+ = $value,)*
                call_id = call_id,
                sandbox.code.file.path = position.file,
                sandbox.code.offset.start = position.start,
                sandbox.code.offset.end = position.end,
                total_execution_micros = micros,
                max_feed_duration_micros = max_feed_duration,
                // filled in by the answering `ResumeCall`, or an `AbortFeed`
                return_value = Empty,
                aborted_with = Empty,
                length_limit_exceeded = Empty,
            )
        };
    }
    macro_rules! string_arg {
        ($value:expr) => {{
            let (value, cut) = truncate_str($value);
            args_cut |= cut;
            value
        }};
    }
    let span = parent.start(match os_call.call.as_ref() {
        Some(Call::Exists(p)) => os_call!("exists", args.path = string_arg!(p)),
        Some(Call::IsFile(p)) => os_call!("is_file", args.path = string_arg!(p)),
        Some(Call::IsDir(p)) => os_call!("is_dir", args.path = string_arg!(p)),
        Some(Call::IsSymlink(p)) => os_call!("is_symlink", args.path = string_arg!(p)),
        Some(Call::ReadText(p)) => os_call!("read_text", args.path = string_arg!(p)),
        Some(Call::ReadBytes(p)) => os_call!("read_bytes", args.path = string_arg!(p)),
        Some(Call::Stat(p)) => os_call!("stat", args.path = string_arg!(p)),
        Some(Call::Iterdir(p)) => os_call!("iterdir", args.path = string_arg!(p)),
        Some(Call::Resolve(p)) => os_call!("resolve", args.path = string_arg!(p)),
        Some(Call::Absolute(p)) => os_call!("absolute", args.path = string_arg!(p)),
        Some(Call::Unlink(p)) => os_call!("unlink", args.path = string_arg!(p)),
        Some(Call::Rmdir(p)) => os_call!("rmdir", args.path = string_arg!(p)),
        Some(Call::WriteText(w)) => os_call!(
            "write_text",
            args.path = string_arg!(&w.path),
            args.data = string_arg!(&w.data),
        ),
        Some(Call::AppendText(w)) => os_call!(
            "append_text",
            args.path = string_arg!(&w.path),
            args.data = string_arg!(&w.data),
        ),
        Some(Call::WriteBytes(w)) => {
            let (data, cut) = bytes_attr(&w.data);
            args_cut |= cut;
            os_call!("write_bytes", args.path = string_arg!(&w.path), args.data = data)
        }
        Some(Call::AppendBytes(w)) => {
            let (data, cut) = bytes_attr(&w.data);
            args_cut |= cut;
            os_call!("append_bytes", args.path = string_arg!(&w.path), args.data = data)
        }
        Some(Call::Open(o)) => os_call!(
            "open",
            args.path = string_arg!(&o.path),
            args.mode = string_arg!(&o.mode),
        ),
        Some(Call::WriteBytesAt(w)) => {
            let (data, cut) = bytes_attr(&w.data);
            args_cut |= cut;
            os_call!(
                "write_bytes_at",
                args.path = string_arg!(&w.path),
                args.offset = w.offset,
                args.data = data
            )
        }
        Some(Call::CreateExclusive(c)) => os_call!(
            "create_exclusive",
            args.path = string_arg!(&c.path),
            args.mode = string_arg!(&c.mode),
            args.permissions = i64::from(c.permissions),
        ),
        Some(Call::Mkdir(m)) => os_call!(
            "mkdir",
            args.path = string_arg!(&m.path),
            args.parents = m.parents,
            args.exist_ok = m.exist_ok
        ),
        Some(Call::Rename(r)) => os_call!("rename", args.src = string_arg!(&r.src), args.dst = string_arg!(&r.dst),),
        // no default is recorded as `args.default = null`, matching Python's
        // `os.getenv`; a span attribute cannot carry a dynamically typed
        // value, so the default is stringified
        Some(Call::Getenv(g)) => {
            let (default, cut) = attr_value(arena_nodes(os_call.values.as_ref()), NodeId(g.default));
            let default = default.as_str().into_owned();
            args_cut |= cut;
            os_call!("getenv", args.key = string_arg!(&g.key), args.default = default)
        }
        Some(Call::GetEnviron(_)) => os_call!("get_environ"),
        Some(Call::DateToday(_)) => os_call!("date_today"),
        // a null tz name marks a fixed-offset timezone; a naive call has no args
        Some(Call::DateTimeNow(n)) => {
            if let Some(tz) = &n.tz {
                os_call!(
                    "date_time_now",
                    args.tz_offset_seconds = tz.offset_seconds,
                    args.tz_name = tz.name.as_deref().map(|name| string_arg!(name))
                )
            } else {
                os_call!("date_time_now")
            }
        }
        Some(Call::Urandom(u)) => os_call!("urandom", args.size = u.size),
        Some(Call::Time(_)) => os_call!("time"),
        Some(Call::Sleep(s)) => os_call!("sleep", args.seconds = s.seconds),
        Some(Call::AsyncSleep(s)) => os_call!("async_sleep", args.delay = s.delay),
        Some(Call::SystemSleep(s)) => os_call!("system_sleep", args.seconds = s.seconds),
        Some(Call::AsyncSystemSleep(s)) => os_call!("async_system_sleep", args.delay = s.delay),
        Some(Call::Import(i)) => os_call!("import", args.module = string_arg!(&i.module)),
        Some(Call::ImportStubs(i)) => {
            let (modules, cut) = render_str_list(&i.modules);
            args_cut |= cut;
            os_call!("import_stubs", args.modules = modules)
        }
        // a class target is recorded by its `ClassType` id, as `object_id` is for method calls;
        // the bytes are untrusted and not yet validated, so a malformed id is never formatted
        Some(Call::GetTypeHints(h)) => match &h.target {
            Some(pb::os_call::get_type_hints::Target::Function(name)) => {
                os_call!("get_type_hints", args.function = string_arg!(name))
            }
            Some(pb::os_call::get_type_hints::Target::ClassId(id)) => {
                let class_id = MontyUuid::try_from_slice(&id.data)
                    .map_or_else(|| "<invalid uuid>".to_owned(), |id| id.to_string());
                os_call!("get_type_hints", args.class_id = class_id)
            }
            None => os_call!("get_type_hints"),
        },
        // the pattern is recorded joined, as the user wrote it, built only up to the cap
        Some(Call::Scan(s)) => os_call!(
            "scan",
            args.path = string_arg!(&s.path),
            args.max_depth = s.max_depth,
            args.follow_symlinks = s.follow_symlinks,
            args.pattern = (!s.pattern.is_empty()).then(|| {
                let (joined, cut) = capped_text(|text| {
                    for (index, part) in s.pattern.iter().enumerate() {
                        if index > 0 {
                            text.write_str("/")?;
                        }
                        text.write_str(part)?;
                    }
                    Ok(())
                });
                args_cut |= cut;
                joined
            })
        ),
        None => os_call!(MISSING),
    });
    if args_cut {
        span.record("length_limit_exceeded", true);
    }
    OpenSpan::new(span, args_cut)
}

/// Renders a traceback as one newline-separated string of `file:line in
/// frame` entries, outermost first; the bool reports a cut at
/// [`ATTR_SIZE_LIMIT`].
fn render_traceback(frames: &[pb::StackFrame]) -> (Option<String>, bool) {
    if frames.is_empty() {
        return (None, false);
    }
    let (traceback, cut) = capped_text(|writer| {
        for (index, frame) in frames.iter().enumerate() {
            if index != 0 {
                writer.write_char('\n')?;
            }
            let line = frame.start.as_ref().map_or(0, |location| location.line);
            let name = frame.frame_name.as_deref().unwrap_or("<module>");
            write!(writer, "{}:{line} in {name}", frame.filename)?;
        }
        Ok(())
    });
    (Some(traceback), cut)
}

/// Records an `Error` event: exception type, message, traceback, and each
/// field of a structured payload as an `exc_data.*` attribute — including the
/// offending input, the value being debugged. One macro invocation per payload
/// shape, for the reason given in [`os_call_span`].
fn record_error(error: &pb::Error, micros: u64, max_feed_duration: Option<u64>, parent: &Span) {
    let exc = error.exception.as_ref();
    let (exc_type, exc_type_cut) = exc.map_or_else(
        || (MISSING.to_owned(), false),
        |exception| truncate_str(&exception.exc_type),
    );
    let (message, message_cut) = unzip(exc.and_then(|e| e.message.as_deref()).map(truncate_str));
    let (traceback, traceback_cut) = render_traceback(exc.map_or(&[], |e| &e.traceback));
    let base_cut = exc_type_cut | message_cut | traceback_cut;
    /// One error record with the given cut flag and `exc_data.*` attributes
    /// plus the shared fields.
    macro_rules! error_event {
        ($cut:expr $(, $($key:ident).+ = $value:expr)* $(,)?) => {
            logfire::error!(
                // reborrowed because the macro takes the parent by reference
                parent: *parent,
                "error {exc_type}",
                exc_type = &exc_type,
                exc_message = message,
                traceback = traceback,
                $($($key).+ = $value,)*
                length_limit_exceeded = ($cut).then_some(true),
                total_execution_micros = micros,
                max_feed_duration_micros = max_feed_duration,
            )
        };
    }
    match exc.and_then(|e| e.data.as_ref()).and_then(|d| d.kind.as_ref()) {
        Some(pb::exc_data::Kind::Unicode(u)) => {
            let (object, object_cut) = match &u.object {
                Some(pb::unicode_error_data::Object::ObjectBytes(b)) => bytes_attr(b),
                Some(pb::unicode_error_data::Object::ObjectStr(s)) => truncate_str(s),
                None => (MISSING.to_owned(), false),
            };
            // the codec name is whatever the sandbox passed to `decode`, so it
            // needs the cap as much as the object does
            let (encoding, encoding_cut) = truncate_str(&u.encoding);
            let (reason, reason_cut) = truncate_str(&u.reason);
            error_event!(
                base_cut | object_cut | encoding_cut | reason_cut,
                exc_data.encoding = encoding,
                exc_data.object = object,
                exc_data.start = u.start,
                exc_data.end = u.end,
                exc_data.reason = reason,
            );
        }
        Some(pb::exc_data::Kind::Json(j)) => {
            let (doc, doc_cut) = unzip(j.doc.as_deref().map(truncate_str));
            let (msg, msg_cut) = truncate_str(&j.msg);
            error_event!(
                base_cut | doc_cut | msg_cut,
                exc_data.msg = msg,
                exc_data.doc = doc,
                exc_data.pos = j.pos,
                exc_data.lineno = j.lineno,
                exc_data.colno = j.colno,
            );
        }
        None => error_event!(base_cut),
    }
}

/// Byte cap for one value attribute; bigger values are cut off, and the
/// record gets a `length_limit_exceeded` attribute saying so.
const ATTR_SIZE_LIMIT: usize = 64 * 1024;

/// Byte cap for the `args` and `kwargs` the open streamed-call spans hold
/// together: they stay open until each call settles, so 1000 calls could
/// otherwise keep 128 MiB of telemetry alive.
const STREAMED_ARGS_ATTR_LIMIT: usize = 1024 * 1024;

/// The open streamed-call span cap for a session's `max_suspensions`
/// (absent means the default, as in `ResourceLimits`).
fn streamed_call_cap(max_suspensions: Option<u64>) -> usize {
    max_suspensions.map_or(DEFAULT_MAX_SUSPENSIONS, |limit| {
        usize::try_from(limit).unwrap_or(usize::MAX)
    })
}

/// Renders the value rooted at `id` in `nodes` as a typed OTel attribute:
/// scalars keep their native attribute type, everything else becomes
/// logfire-style JSON text. The bool is true when [`ATTR_SIZE_LIMIT`] cut the
/// output short. A root the arena does not hold renders as [`MISSING`].
fn attr_value(nodes: &[MontyNode], id: NodeId) -> (OtelValue, bool) {
    match nodes.get(id.index()) {
        Some(MontyNode::Bool(b)) => ((*b).into(), false),
        Some(MontyNode::Int(i)) => ((*i).into(), false),
        Some(MontyNode::Float(f)) if f.is_finite() => ((*f).into(), false),
        // Python `str()` of the non-finite floats JSON cannot carry
        Some(MontyNode::Float(f)) => (nonfinite_str(*f).into(), false),
        Some(MontyNode::String(s)) => {
            let (text, cut) = truncate_str(s);
            (text.into(), cut)
        }
        Some(MontyNode::Bytes(b)) => {
            let (text, cut) = bytes_attr(b);
            (text.into(), cut)
        }
        Some(_) => {
            let (json, cut) = serialize_capped(nodes, id, ATTR_SIZE_LIMIT);
            (json.into(), cut)
        }
        None => (MISSING.into(), false),
    }
}

/// Records `value` on an already-open span, keeping its native attribute type:
/// [`Span::record`] takes statically typed `tracing` values, so the dynamic
/// [`OtelValue`] has to be matched out.
fn record_attr(span: &Span, field: &'static str, value: &OtelValue) {
    match value {
        OtelValue::Bool(b) => span.record(field, *b),
        OtelValue::I64(i) => span.record(field, *i),
        OtelValue::F64(f) => span.record(field, *f),
        // `attr_value` never yields an array; `as_str` renders one anyway
        other => span.record(field, other.as_str().as_ref()),
    };
}

/// An unsigned count as the i64 `tracing` records integers as; saturating,
/// since `tracing` has no u64 (one would land as a debug string instead).
fn int_attr(count: impl TryInto<i64>) -> i64 {
    count.try_into().unwrap_or(i64::MAX)
}

/// Splits an optional `(value, cut)` pair into the optional value and the cut
/// flag, so an absent attribute contributes no `length_limit_exceeded`.
fn unzip<T>(pair: Option<(T, bool)>) -> (Option<T>, bool) {
    pair.map_or((None, false), |(value, cut)| (Some(value), cut))
}

/// A bytes value as logfire renders bytes: the repr's escaped content without
/// the b'' wrapper, capped at [`ATTR_SIZE_LIMIT`]. Only that many input bytes
/// are escaped — each escapes to at least one character, so the rest would
/// inflate a whole `write_bytes` payload just to throw it away.
fn bytes_attr(b: &[u8]) -> (String, bool) {
    let head = &b[..b.len().min(ATTR_SIZE_LIMIT)];
    let repr = bytes_repr(head);
    let (text, cut) = truncate_str(&repr[2..repr.len() - 1]);
    (text, cut | (head.len() < b.len()))
}

/// Renders strings as a capped JSON list, absent when empty.
fn render_str_list(items: &[String]) -> (Option<String>, bool) {
    if items.is_empty() {
        (None, false)
    } else {
        let (json, cut) = serialize_value_capped(&items, ATTR_SIZE_LIMIT);
        (Some(json), cut)
    }
}

/// A formatting sink that retains at most [`ATTR_SIZE_LIMIT`] bytes.
struct CappedText {
    value: String,
    cut: bool,
}

impl Write for CappedText {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let remaining = ATTR_SIZE_LIMIT - self.value.len();
        if text.len() <= remaining {
            self.value.push_str(text);
            Ok(())
        } else {
            let mut end = remaining;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.value.push_str(&text[..end]);
            self.cut = true;
            Err(fmt::Error)
        }
    }
}

/// Builds formatted telemetry text without materializing content past the cap.
fn capped_text(write: impl FnOnce(&mut CappedText) -> fmt::Result) -> (String, bool) {
    let mut writer = CappedText {
        value: String::new(),
        cut: false,
    };
    let cut = write(&mut writer).is_err() | writer.cut;
    (writer.value, cut)
}

/// Truncates a raw string attribute to [`ATTR_SIZE_LIMIT`] bytes on a char
/// boundary; the bool reports whether anything was cut off.
fn truncate_str(s: &str) -> (String, bool) {
    if s.len() <= ATTR_SIZE_LIMIT {
        (s.to_owned(), false)
    } else {
        let mut end = ATTR_SIZE_LIMIT;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        (s[..end].to_owned(), true)
    }
}

/// The human name of a `PrintStream` enum value, for the print event's message.
fn print_stream(stream: i32) -> &'static str {
    match pb::PrintStream::try_from(stream) {
        Ok(pb::PrintStream::Stdout) => "stdout",
        Ok(pb::PrintStream::Stderr) => "stderr",
        _ => "unspecified",
    }
}

// tests live here rather than in `tests/` because `Recorder` is crate-private:
// recording is a side effect of the worker, not part of the pool's public API
/// The language a script name's extension selects, Python when it names none;
/// the JavaScript worker picks its dialect the same way.
fn language_of(script_name: &str) -> Language {
    Path::new(script_name)
        .extension()
        .and_then(|extension| extension.to_str())
        .and_then(Language::from_extension)
        .unwrap_or(Language::Python)
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, PoisonError};

    use logfire::{Logfire, config::AdvancedOptions, set_local_logfire};
    use monty_proto::{Traceparent, WireFunctionCall, future_results_to_proto, pb, pb::os_call::Call};
    use monty_types::{CallArgs, ExtFunctionResult, MontyObject, NameLookupResult, SourceRange};
    use opentelemetry::{
        logs::AnyValue,
        trace::{SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState},
    };
    use opentelemetry_sdk::{
        logs::{InMemoryLogExporter, SimpleLogProcessor},
        trace::{InMemorySpanExporter, SimpleSpanProcessor, SpanData},
    };
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    use super::{ATTR_SIZE_LIMIT, PositionAttrs, Recorder, STREAMED_ARGS_ATTR_LIMIT, bytes_attr, render_ext_result};
    use crate::telemetry::TelemetryContext;

    /// The suspension position every hand-built event carries.
    fn position() -> SourceRange {
        SourceRange {
            filename: "main.py".to_owned(),
            start: 0,
            end: 7,
        }
    }
    /// Every subscriber these tests install, held for the life of the process.
    ///
    /// `set_local_logfire` registers the subscriber with tracing-core, which
    /// upgrades that weak registration inside its dispatcher read lock whenever
    /// callsite interest is rebuilt and drops the temporary handle there. If that
    /// were the last reference, the OpenTelemetry meter provider's destructor
    /// would log through a callsite that takes the same lock again, and with
    /// another test's `set_local_logfire` queued for the write lock the whole
    /// test binary deadlocks. One extra reference keeps the drop out of that loop.
    static INSTALLED: Mutex<Vec<Logfire>> = Mutex::new(Vec::new());

    /// A local logfire capturing spans and logs in memory instead of exporting.
    fn test_logfire() -> (Logfire, InMemorySpanExporter, InMemoryLogExporter) {
        let spans = InMemorySpanExporter::default();
        let logs = InMemoryLogExporter::default();
        let logfire = logfire::configure()
            .local()
            .send_to_logfire(false)
            .with_additional_span_processor(SimpleSpanProcessor::new(spans.clone()))
            .with_advanced_options(AdvancedOptions::default().with_log_processor(SimpleLogProcessor::new(logs.clone())))
            .finish()
            .unwrap();
        INSTALLED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(logfire.clone());
        (logfire, spans, logs)
    }

    /// Explicit parents remain checkout-local on a reused recorder.
    #[test]
    fn explicit_logfire_parents_are_isolated_between_sessions() {
        let (logfire, spans, _logs) = test_logfire();
        let mut recorder = Recorder::new(Some(42));
        for id in [1_u64, 2] {
            let parent = SpanContext::new(
                TraceId::from(u128::from(id)),
                SpanId::from(id),
                TraceFlags::SAMPLED,
                true,
                TraceState::default(),
            );
            recorder.set_adapter_context(TelemetryContext::for_logfire(logfire.clone()).with_parent(parent));
            recorder.begin_turn(&request(pb::client_request::Kind::Configure(pb::Configure::default())));
            recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));
        }
        let spans = spans.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);
        for (span, id) in spans.iter().zip([1_u64, 2]) {
            assert_eq!(span.name, "session {script_name}");
            assert_eq!(span.span_context.trace_id(), TraceId::from(u128::from(id)));
            assert_eq!(span.parent_span_id, SpanId::from(id));
        }
    }

    /// An absent or invalid explicit parent keeps the caller's ambient span.
    #[test]
    fn invalid_explicit_logfire_parent_retains_ambient_parenting() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire.clone());
        let ambient = logfire::span!("ambient");
        let ambient_context = ambient.context();
        let _entered = ambient.enter();
        let mut recorder = Recorder::new(Some(42));
        recorder.set_adapter_context(TelemetryContext::for_logfire(logfire).with_parent(SpanContext::empty_context()));
        recorder.begin_turn(&request(pb::client_request::Kind::Configure(pb::Configure::default())));
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));
        let spans = spans.get_finished_spans().unwrap();
        let session = spans.iter().find(|s| s.name == "session {script_name}").unwrap();
        assert_eq!(session.parent_span_id, ambient_context.span().span_context().span_id());
    }

    #[test]
    fn explicit_root_starts_a_new_trace_under_an_ambient_span() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire.clone());
        let ambient = logfire::span!("ambient");
        let ambient_trace_id = ambient.context().span().span_context().trace_id();
        let _entered = ambient.enter();

        let mut recorder = Recorder::new(Some(42));
        recorder.set_adapter_context(TelemetryContext::for_logfire(logfire).with_root());
        recorder.begin_turn(&request(pb::client_request::Kind::Configure(pb::Configure::default())));
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));

        let spans = spans.get_finished_spans().unwrap();
        let session = spans.iter().find(|s| s.name == "session {script_name}").unwrap();
        assert_eq!(session.parent_span_id, SpanId::INVALID);
        assert_ne!(session.span_context.trace_id(), ambient_trace_id);
    }

    fn request(kind: pb::client_request::Kind) -> pb::ClientRequest {
        pb::ClientRequest {
            kind: Some(kind),
            traceparent: None,
        }
    }

    fn event(kind: pb::worker_event::Kind) -> pb::WorkerEvent {
        pb::WorkerEvent {
            traceparent: None,
            kind: Some(kind),
            total_execution_micros: 42,
            max_suspensions: None,
            restored_script_name: None,
            session_id: None,
            execution_clock: None,
            feed_suspended: None,
            feed_execution_micros: 0,
            max_feed_duration_micros: None,
            max_turn_duration_micros: None,
            max_total_sleep_micros: None,
        }
    }

    /// Drives a whole session and checks the exported spans nest and the log
    /// records land in the right ones — this is what proves the explicit-parent
    /// plumbing (see the module docs) holds up.
    #[test]
    fn one_feed_produces_a_nested_span_tree() {
        let (logfire, spans, logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(Some(4321));

        recorder.begin_turn(&request(pb::client_request::Kind::Configure(pb::Configure {
            script_name: "main.py".to_owned(),
            limits: None,
            type_check: false,
            type_check_stubs: None,
            monty_version: "0.0.1".to_owned(),
            assert_message_annotations: None,
            ..Default::default()
        })));
        recorder.begin_turn(&request(pb::client_request::Kind::Feed(pb::Feed {
            code: "double(2)".to_owned(),
            inputs: vec![].into(),
            values: None,
            skip_type_check: false,
            cwd: "/".to_owned(),
            async_functions: Vec::new().into(),
            stream_async_calls: false,
            resolve_type_check_imports: false,
        })));
        recorder.event(&event(pb::worker_event::Kind::FunctionCall(WireFunctionCall::new(
            "double".to_owned(),
            CallArgs::from(vec![MontyObject::int(2)]),
            1,
            None,
            false,
            position(),
        ))));
        recorder.begin_turn(&request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id: 1,
            ..pb::ResumeCall::from(MontyObject::int(4))
        })));
        recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
            MontyObject::int(4),
        ))));
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));

        // spans are exported innermost-first as they close
        let spans = spans.get_finished_spans().unwrap();
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(names, ["call {function_name}", "run code", "session {script_name}"]);
        let by_name = |name: &str| -> &SpanData { spans.iter().find(|s| s.name == name).unwrap() };
        let session = by_name("session {script_name}");
        let feed = by_name("run code");
        let call = by_name("call {function_name}");
        assert_eq!(session.parent_span_id, SpanId::INVALID);
        assert_eq!(feed.parent_span_id, session.span_context.span_id());
        assert_eq!(call.parent_span_id, feed.span_context.span_id());
        let attr = |span: &SpanData, key: &str| {
            span.attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.clone())
        };
        assert_eq!(attr(session, "worker_pid"), Some(4321.into()));
        // the run's result and the host's answer to the suspension are
        // attributes of their own spans, typed as the values were, rather
        // than child records — which leaves this session with no records at all
        assert_eq!(attr(feed, "output"), Some(4.into()));
        assert_eq!(attr(feed, "total_execution_micros"), Some(42.into()));
        assert_eq!(attr(feed, "sandbox.execution.code.attribute"), Some("code".into()));
        assert_eq!(attr(feed, "sandbox.execution.language"), Some("python".into()));
        assert_eq!(attr(call, "return_value"), Some(4.into()));
        // where in the sandboxed source the call sits, from the event's position
        assert_eq!(attr(call, "sandbox.code.file.path"), Some("main.py".into()));
        assert_eq!(attr(call, "sandbox.code.offset.start"), Some(0.into()));
        assert_eq!(attr(call, "sandbox.code.offset.end"), Some(7.into()));
        assert!(logs.get_emitted_logs().unwrap().is_empty());
    }

    /// A feed's language comes from the session's script name, as the worker reads it.
    #[test]
    fn a_feed_is_labelled_with_its_session_language() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);
        for script_name in ["main.ts", "job-123"] {
            recorder.begin_turn(&request(pb::client_request::Kind::Configure(pb::Configure {
                script_name: script_name.to_owned(),
                ..Default::default()
            })));
            recorder.begin_turn(&feed(None));
            recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
                MontyObject::int(1),
            ))));
            recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));
        }
        let spans = spans.get_finished_spans().unwrap();
        let languages: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "run code")
            .filter_map(|span| {
                span.attributes
                    .iter()
                    .find(|kv| kv.key.as_str() == "sandbox.execution.language")
                    .map(|kv| kv.value.to_string())
            })
            .collect();
        assert_eq!(languages, ["typescript", "python"]);
    }

    fn feed(traceparent: Option<&str>) -> pb::ClientRequest {
        pb::ClientRequest {
            traceparent: traceparent.map(str::to_owned),
            ..request(pb::client_request::Kind::Feed(pb::Feed {
                code: "fetch()".to_owned(),
                cwd: "/".to_owned(),
                ..Default::default()
            }))
        }
    }

    fn call(call_id: u32) -> WireFunctionCall {
        WireFunctionCall::new(
            "fetch".to_owned(),
            CallArgs::default(),
            call_id,
            None,
            false,
            position(),
        )
    }

    /// The span `traceparent` names, as the exported parent of its children.
    fn named(traceparent: &str) -> (TraceId, SpanId) {
        let traceparent = Traceparent::parse(traceparent).unwrap();
        (traceparent.trace_id().into(), traceparent.span_id().into())
    }

    fn parent_of(span: &SpanData) -> (TraceId, SpanId) {
        (span.span_context.trace_id(), span.parent_span_id)
    }

    const FIRST_CALLER: &str = "00-000000000000000000000000000000a1-00000000000000b1-01";
    const SECOND_CALLER: &str = "00-000000000000000000000000000000a2-00000000000000b2-01";
    const SERVER_CALL: &str = "00-000000000000000000000000000000a1-00000000000000c1-01";
    const SERVER_STREAMED: &str = "00-000000000000000000000000000000a1-00000000000000c2-01";

    /// Each feed is a child of the span its request names, never of the session,
    /// and the request it sends names its own span in turn. A feed whose request
    /// names none keeps the session as its parent.
    #[test]
    fn a_feed_nests_under_the_span_its_request_names() {
        let (logfire, spans, _logs) = test_logfire();
        let mut recorder = Recorder::new(None);
        recorder.set_adapter_context(TelemetryContext::for_logfire(logfire));
        recorder.begin_session(&pb::Configure::default());
        let mut sent = Vec::new();
        for caller in [Some(FIRST_CALLER), Some(SECOND_CALLER), None] {
            let request = feed(caller);
            recorder.begin_turn(&request);
            sent.push(recorder.turn_traceparent(&request).unwrap());
            recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
                MontyObject::none(),
            ))));
        }
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));

        let spans = spans.get_finished_spans().unwrap();
        let session = spans.iter().find(|s| s.name == "session {script_name}").unwrap();
        let session_id = session.span_context.span_id();
        let feeds: Vec<&SpanData> = spans.iter().filter(|s| s.name == "run code").collect();
        assert_eq!(
            feeds.iter().map(|feed| parent_of(feed)).collect::<Vec<_>>(),
            [
                named(FIRST_CALLER),
                named(SECOND_CALLER),
                (session.span_context.trace_id(), session_id)
            ]
        );
        // only a feed whose parent is not the session names it
        let session_named = [
            Some(session_id.to_string().into()),
            Some(session_id.to_string().into()),
            None,
        ];
        for ((feed, sent), session_named) in feeds.iter().zip(sent).zip(session_named) {
            assert_eq!(SpanId::from(sent.span_id()), feed.span_context.span_id());
            assert_eq!(TraceId::from(sent.trace_id()), feed.span_context.trace_id());
            let checkout_span_id = feed.attributes.iter().find(|kv| kv.key.as_str() == "checkout_span_id");
            assert_eq!(checkout_span_id.map(|kv| kv.value.clone()), session_named);
        }
    }

    /// A suspension span is a child of the span its event names, a streamed
    /// call's of the span the call names; `stamp` then names the recorder's own
    /// spans on the event. Without a name the feed span is the parent.
    #[test]
    fn a_suspension_nests_under_the_span_its_event_names() {
        let (logfire, spans, _logs) = test_logfire();
        let mut recorder = Recorder::new(None);
        recorder.set_adapter_context(TelemetryContext::for_logfire(logfire));
        recorder.begin_session(&pb::Configure::default());
        recorder.begin_turn(&feed(Some(FIRST_CALLER)));

        let mut streamed = event(pb::worker_event::Kind::StreamedCalls(pb::StreamedCalls {
            calls: vec![
                WireFunctionCall {
                    traceparent: Traceparent::parse(SERVER_STREAMED),
                    ..call(1)
                },
                call(2),
            ]
            .into(),
        }));
        recorder.event(&streamed);
        recorder.stamp(&mut streamed);
        let mut suspension = pb::WorkerEvent {
            traceparent: Some(SERVER_CALL.to_owned()),
            ..event(pb::worker_event::Kind::FunctionCall(call(3)))
        };
        recorder.event(&suspension);
        recorder.stamp(&mut suspension);
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));

        let spans = spans.get_finished_spans().unwrap();
        let feed = spans.iter().find(|s| s.name == "run code").unwrap();
        let call_span = |call_id: u32| {
            let span = spans.iter().find(|s| {
                s.attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == "call_id" && kv.value.to_string() == call_id.to_string())
            });
            span.unwrap()
        };
        assert_eq!(parent_of(call_span(1)), named(SERVER_STREAMED));
        assert_eq!(
            parent_of(call_span(2)),
            (named(FIRST_CALLER).0, feed.span_context.span_id())
        );
        assert_eq!(parent_of(call_span(3)), named(SERVER_CALL));

        let stamped = |traceparent: Option<Traceparent>| SpanId::from(traceparent.unwrap().span_id());
        let Some(pb::worker_event::Kind::StreamedCalls(started)) = &streamed.kind else {
            panic!("expected streamed calls");
        };
        assert_eq!(
            stamped(started.calls[0].traceparent),
            call_span(1).span_context.span_id()
        );
        assert_eq!(
            stamped(started.calls[1].traceparent),
            call_span(2).span_context.span_id()
        );
        assert_eq!(
            stamped(suspension.parsed_traceparent()),
            call_span(3).span_context.span_id()
        );
    }

    /// Open streamed-call spans share one argument budget: past it a call's span
    /// records no `args` and is flagged, and settling a call frees its share.
    #[test]
    fn streamed_call_arguments_share_one_budget() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);
        let big = |call_id| {
            WireFunctionCall::new(
                "f".to_owned(),
                // half the per-attribute cap, so each call's `args` is kept whole
                CallArgs::from(vec![MontyObject::string("x".repeat(ATTR_SIZE_LIMIT / 2))]),
                call_id,
                None,
                false,
                position(),
            )
        };
        let fitting = STREAMED_ARGS_ATTR_LIMIT / (ATTR_SIZE_LIMIT / 2);
        let calls: Vec<_> = (0..u32::try_from(fitting).unwrap() + 2).map(big).collect();
        recorder.event(&event(pb::worker_event::Kind::StreamedCalls(pb::StreamedCalls {
            calls: calls.into(),
        })));
        assert!(recorder.streamed_arg_bytes <= STREAMED_ARGS_ATTR_LIMIT);
        let capped = recorder
            .streamed_calls
            .values()
            .filter(|call| call.arg_bytes == 0)
            .count();
        assert!(capped >= 2, "only {capped} calls were capped");

        // settling every call frees the budget
        let results = recorder
            .streamed_calls
            .keys()
            .map(|&call_id| (call_id, ExtFunctionResult::Return(MontyObject::none())))
            .collect();
        recorder.begin_turn(&request(pb::client_request::Kind::ResumeFutures(
            future_results_to_proto(results),
        )));
        assert_eq!(recorder.streamed_arg_bytes, 0);
        let spans = spans.get_finished_spans().unwrap();
        let unrecorded = spans
            .iter()
            .filter(|span| !span.attributes.iter().any(|kv| kv.key.as_str() == "args"))
            .count();
        assert_eq!(unrecorded, capped);
    }

    /// Calls past the session's `max_suspensions` open no span: the checkout
    /// drops them, so nothing would ever settle one.
    #[test]
    fn streamed_call_spans_stop_at_the_suspension_limit() {
        let (logfire, _spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);
        recorder.begin_session(&pb::Configure {
            limits: Some(pb::ResourceLimits {
                max_suspensions: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        });
        let call = |call_id| WireFunctionCall::new("f".to_owned(), CallArgs::new(), call_id, None, false, position());
        // a worker reporting a larger limit cannot lift the configured one
        recorder.event(&pb::WorkerEvent {
            kind: Some(pb::worker_event::Kind::Ok(pb::Ok {})),
            max_suspensions: Some(10),
            ..Default::default()
        });
        recorder.event(&event(pb::worker_event::Kind::StreamedCalls(pb::StreamedCalls {
            calls: (0..5).map(call).collect::<Vec<_>>().into(),
        })));
        assert_eq!(recorder.streamed_calls.keys().copied().collect::<Vec<_>>(), [0, 1]);
    }

    /// A `Configure` carrying the first feed opens the session span before the
    /// feed's own, which nests under it.
    #[test]
    fn a_feed_opening_its_session_nests_under_it() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(Some(1));
        recorder.begin_session(&pb::Configure::default());
        recorder.begin_turn(&request(pb::client_request::Kind::Feed(pb::Feed {
            code: "1".to_owned(),
            inputs: vec![].into(),
            values: None,
            skip_type_check: false,
            cwd: "/".to_owned(),
            async_functions: Vec::new().into(),
            stream_async_calls: false,
            resolve_type_check_imports: false,
        })));
        recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
            MontyObject::int(1),
        ))));
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));

        let spans = spans.get_finished_spans().unwrap();
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(names, ["run code", "session {script_name}"]);
        assert_eq!(spans[0].parent_span_id, spans[1].span_context.span_id());
    }

    /// A suspension's answer is an attribute of the span it closes, and a cut
    /// answer flags `length_limit_exceeded` only once — the os call below is
    /// opened with the flag already set by its own oversize argument, and a
    /// key recorded twice would be exported twice.
    #[test]
    fn suspension_answers_land_on_their_span() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);
        let long = "x".repeat(ATTR_SIZE_LIMIT * 2);

        recorder.event(&event(pb::worker_event::Kind::NameLookup(pb::NameLookup {
            name: "fetch".to_owned(),
            object_id: None,
            position: Some((&position()).into()),
        })));
        recorder.begin_turn(&request(pb::client_request::Kind::ResumeNameLookup(
            NameLookupResult::from(MontyObject::string("<function>".to_owned())).into(),
        )));
        recorder.event(&event(pb::worker_event::Kind::OsCall(pb::OsCall {
            call_id: 1,
            values: None,
            allow_eager_await: false,
            position: Some((&position()).into()),
            call: Some(Call::WriteText(pb::os_call::TextWrite {
                path: "/mnt/data/f.txt".to_owned(),
                data: long.clone(),
            })),
        })));
        recorder.begin_turn(&request(pb::client_request::Kind::ResumeCall(pb::ResumeCall {
            call_id: 1,
            ..pb::ResumeCall::from(MontyObject::string(long))
        })));

        let spans = spans.get_finished_spans().unwrap();
        let by_name = |name: &str| -> &SpanData { spans.iter().find(|s| s.name == name).unwrap() };
        let lookup = by_name("name lookup {name}");
        let value = lookup.attributes.iter().find(|kv| kv.key.as_str() == "value");
        assert_eq!(value.unwrap().value, "<function>".into());

        let os_call = by_name("os call {function}");
        let flags: Vec<_> = os_call
            .attributes
            .iter()
            .filter(|kv| kv.key.as_str() == "length_limit_exceeded")
            .collect();
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].value, true.into());
    }

    /// Load results belong to their turn span. Raw dumps emit no serialization span.
    #[test]
    fn housekeeping_turns_report_on_their_span() {
        let (logfire, spans, logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);

        recorder.begin_turn(&request(pb::client_request::Kind::Load(pb::Load {
            state: vec![0; 8].into(),
        })));
        recorder.event(&pb::WorkerEvent {
            traceparent: None,
            kind: Some(pb::worker_event::Kind::Ok(pb::Ok {})),
            total_execution_micros: 42,
            max_suspensions: None,
            restored_script_name: Some("dumped.py".to_owned()),
            session_id: None,
            execution_clock: None,
            feed_suspended: None,
            feed_execution_micros: 0,
            max_feed_duration_micros: None,
            max_turn_duration_micros: None,
            max_total_sleep_micros: None,
        });
        recorder.begin_turn(&request(pb::client_request::Kind::Dump(pb::Dump {})));
        recorder.event(&event(pb::worker_event::Kind::DumpResult(pb::DumpResult {
            state: vec![0; 16].into(),
        })));

        let spans = spans.get_finished_spans().unwrap();
        let attr = |name: &str, key: &str| {
            spans
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.clone())
        };
        assert_eq!(attr("load", "script_name"), Some("dumped.py".into()));
        assert_eq!(spans.iter().filter(|span| span.name == "dump").count(), 0);
        assert!(logs.get_emitted_logs().unwrap().is_empty());
    }

    /// An idle restore keeps the configured session span after its `Load`
    /// housekeeping span closes, so later feeds remain grouped in the session.
    #[test]
    fn idle_restore_keeps_its_session_parent() {
        let (logfire, spans, _logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);

        recorder.begin_turn(&request(pb::client_request::Kind::Configure(pb::Configure {
            script_name: "new.py".to_owned(),
            limits: None,
            type_check: false,
            type_check_stubs: None,
            monty_version: "0.0.1".to_owned(),
            assert_message_annotations: None,
            ..Default::default()
        })));
        recorder.event(&event(pb::worker_event::Kind::Ok(pb::Ok {})));
        recorder.begin_turn(&request(pb::client_request::Kind::Load(pb::Load {
            state: vec![].into(),
        })));
        recorder.event(&pb::WorkerEvent {
            traceparent: None,
            kind: Some(pb::worker_event::Kind::Ok(pb::Ok {})),
            total_execution_micros: 42,
            max_suspensions: None,
            restored_script_name: Some("restored.py".to_owned()),
            session_id: None,
            execution_clock: None,
            feed_suspended: None,
            feed_execution_micros: 0,
            max_feed_duration_micros: None,
            max_turn_duration_micros: None,
            max_total_sleep_micros: None,
        });
        recorder.begin_turn(&request(pb::client_request::Kind::Feed(pb::Feed {
            code: "1".to_owned(),
            inputs: vec![].into(),
            values: None,
            skip_type_check: false,
            cwd: "/".to_owned(),
            async_functions: Vec::new().into(),
            stream_async_calls: false,
            resolve_type_check_imports: false,
        })));
        recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
            MontyObject::int(1),
        ))));
        recorder.begin_turn(&request(pb::client_request::Kind::Reset(pb::Reset {})));

        let spans = spans.get_finished_spans().unwrap();
        let session = spans.iter().find(|span| span.name == "session {script_name}").unwrap();
        let feed = spans.iter().find(|span| span.name == "run code").unwrap();
        assert_eq!(feed.parent_span_id, session.span_context.span_id());
    }

    /// A `Load` span stands in for a restored suspended feed and remains the
    /// parent across its resume until the restored feed completes.
    #[test]
    fn restored_feed_keeps_its_load_span_across_resume() {
        let (logfire, spans, logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);

        recorder.begin_turn(&request(pb::client_request::Kind::Load(pb::Load {
            state: vec![].into(),
        })));
        recorder.event(&event(pb::worker_event::Kind::NameLookup(pb::NameLookup {
            name: "value".to_owned(),
            object_id: None,
            position: Some((&position()).into()),
        })));
        recorder.begin_turn(&request(pb::client_request::Kind::ResumeNameLookup(
            NameLookupResult::from(MontyObject::int(1)).into(),
        )));
        recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
            MontyObject::int(1),
        ))));

        let spans = spans.get_finished_spans().unwrap();
        let load = spans.iter().find(|span| span.name == "load").unwrap();
        let lookup = spans.iter().find(|span| span.name == "name lookup {name}").unwrap();
        assert_eq!(lookup.parent_span_id, load.span_context.span_id());
        let records = logs.get_emitted_logs().unwrap();
        let complete = records
            .iter()
            .find(|record| record.record.event_name() == Some("complete"))
            .unwrap();
        assert_eq!(
            complete.record.trace_context().unwrap().span_id,
            load.span_context.span_id()
        );
    }

    /// A feed restored mid-suspension has no feed span of its own, so its
    /// completion keeps the record it would otherwise be an attribute of.
    #[test]
    fn completion_without_a_feed_span_is_recorded() {
        let (logfire, _spans, logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);
        recorder.event(&event(pb::worker_event::Kind::Complete(pb::Complete::from(
            MontyObject::int(7),
        ))));

        let logs = logs.get_emitted_logs().unwrap();
        let record = &logs.first().unwrap().record;
        assert_eq!(record.event_name(), Some("complete"));
        let value = record
            .attributes_iter()
            .find(|(k, _)| k.as_str() == "output")
            .map(|(_, v)| v.clone());
        assert_eq!(value, Some(AnyValue::Int(7)));
    }

    /// Every attribute a host or the sandbox can make arbitrarily long is
    /// capped and flagged, including those inside an `ExtFunctionResult`.
    #[test]
    fn oversize_attributes_are_capped_and_flagged() {
        let long = "x".repeat(ATTR_SIZE_LIMIT * 2);
        let result = pb::ExtFunctionResult {
            kind: Some(pb::ext_function_result::Kind::Error(pb::RaisedException {
                exc_type: "ValueError".to_owned(),
                message: Some(long.clone()),
                traceback: vec![].into(),
                data: None,
            })),
        };
        let (value, cut) = render_ext_result(Some(&result), None);
        assert!(cut);
        assert_eq!(value.as_str().len(), ATTR_SIZE_LIMIT);

        let (name, cut) = render_ext_result(
            Some(&pb::ExtFunctionResult {
                kind: Some(pb::ext_function_result::Kind::NotFound(long)),
            }),
            None,
        );
        assert!(cut);
        assert_eq!(name.as_str().len(), ATTR_SIZE_LIMIT);

        // a payload one byte past the cap: the escaped head fills it exactly,
        // so only the dropped input marks it as cut
        let (text, cut) = bytes_attr(&vec![b'a'; ATTR_SIZE_LIMIT + 1]);
        assert!(cut);
        assert_eq!(text.len(), ATTR_SIZE_LIMIT);
        assert_eq!(bytes_attr(b"hi\xff"), ("hi\\xff".to_owned(), false));

        // a suspension's filename is worker-supplied, so it is capped like the rest
        let position = PositionAttrs::new(Some(&SourceRange {
            filename: "f".repeat(ATTR_SIZE_LIMIT * 2),
            ..SourceRange::unknown()
        }));
        assert!(position.cut);
        assert_eq!(position.file.as_deref().map(str::len), Some(ATTR_SIZE_LIMIT));
    }

    /// The `Error` event's structured `exc_data.*` payload fields are capped
    /// and flagged too.
    #[test]
    fn oversize_error_payload_is_capped() {
        let (logfire, _spans, logs) = test_logfire();
        let _guard = set_local_logfire(logfire);
        let mut recorder = Recorder::new(None);
        recorder.event(&event(pb::worker_event::Kind::Error(pb::Error {
            exception: Some(pb::RaisedException {
                exc_type: "UnicodeDecodeError".to_owned(),
                message: None,
                traceback: vec![].into(),
                data: Some(pb::ExcData {
                    kind: Some(pb::exc_data::Kind::Unicode(pb::UnicodeErrorData {
                        encoding: "u".repeat(ATTR_SIZE_LIMIT * 2),
                        object: None,
                        start: 0,
                        end: 1,
                        reason: "bad".to_owned(),
                    })),
                }),
            }),
        })));

        let logs = logs.get_emitted_logs().unwrap();
        let record = &logs.first().unwrap().record;
        let attr = |key: &str| {
            record
                .attributes_iter()
                .find(|(k, _)| k.as_str() == key)
                .map(|(_, v)| v.clone())
        };
        let Some(AnyValue::String(encoding)) = attr("exc_data.encoding") else {
            panic!("expected a string encoding attribute");
        };
        assert_eq!(encoding.as_str().len(), ATTR_SIZE_LIMIT);
        assert_eq!(attr("length_limit_exceeded"), Some(AnyValue::Boolean(true)));
    }
}
