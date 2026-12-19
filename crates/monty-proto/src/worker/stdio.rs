//! The framed-stdio shell native worker binaries run: requests in on stdin,
//! events out on stdout, until EOF, `Shutdown` or a fatal error.
//!
//! Crash isolation is the point of this mode: the client treats a worker that
//! exits (or EOFs) *without* a `FatalError` event as crashed — stack overflows
//! and allocator aborts produce no final frame. Stdout carries only protocol
//! frames; diagnostics go to stderr.

use std::{io, panic, process::ExitCode, thread};

use super::{Engine, EventSink, HandleOutcome, SessionBudget, Worker, fatal_error_event, protocol_violation};
use crate::{FrameError, FrameReader, pb, write_frame};

/// BSD `sysexits.h` "remote error in protocol" — the frame stream desynchronized, or
/// an event too large to frame left the response unsendable.
const EX_PROTOCOL: u8 = 76;

/// Native stack for the worker thread. The interpreters' container `repr`,
/// `==` and value exporters recurse once per nesting level, up to the
/// 1000-frame recursion limit: that fits the 8 MiB main thread of Linux and
/// macOS but not Windows' 1 MiB. A fixed size gives every OS the same budget;
/// the memory is reserved, not committed.
const WORKER_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Runs [`serve_stdio`] on a thread with a fixed 16 MiB stack and
/// returns its exit code. A panic there has already written its `FatalError`
/// frame in the panic hook, so it exits with 101 like an unwound main thread.
///
/// `arm` applies a session's budget to the binary's allocator, which only a binary can declare.
///
/// # Panics
/// If the worker thread cannot be spawned.
pub fn run_worker_thread<E: Engine + 'static>(
    make_worker: impl FnOnce() -> Worker<E> + Send + 'static,
    arm: fn(SessionBudget),
) -> ExitCode {
    thread::Builder::new()
        .name("monty-worker".to_owned())
        .stack_size(WORKER_STACK_SIZE)
        .spawn(move || serve_stdio(make_worker(), arm))
        .expect("failed to spawn the worker thread")
        .join()
        .unwrap_or(ExitCode::from(101))
}

/// The worker loop: one request in, its events out, until EOF, `Shutdown` or a fatal error.
///
/// Installs the panic hook that turns an ordinary panic into a last-gasp `FatalError` frame.
pub fn serve_stdio<E: Engine>(mut worker: Worker<E>, arm: fn(SessionBudget)) -> ExitCode {
    install_panic_hook();
    let mut reader = FrameReader::new(io::stdin().lock());
    let mut sink = StdoutSink { arm };
    // set the memory baseline on the pristine worker: a session's first request
    // is decoded before its ceiling is armed, and must not count as overhead
    arm(worker.session_budget());
    let mut warm_up_failed = false;
    warm_up(&mut worker, &mut warm_up_failed);

    loop {
        match reader.read::<pb::ClientRequest>() {
            Ok(Some(request)) => {
                let outcome = worker.handle(request, &mut sink);
                // Reading the worker's state rather than the request keeps the limit
                // honest: a rejected `Configure` changes nothing, a `Load` brings the
                // dump's limits capped by the destination policy, and `Reset` ends the session.
                arm(worker.session_budget());
                match outcome {
                    // after the re-arm, so a `Reset` that dropped warm state has
                    // lowered the baseline before the new one is added to it
                    Ok(HandleOutcome::Continue) => warm_up(&mut worker, &mut warm_up_failed),
                    Ok(HandleOutcome::Shutdown) => return ExitCode::SUCCESS,
                    // the worker emitted a FatalError (e.g. version skew) and cannot
                    // keep serving — exit non-zero so the client sees a clean cause
                    Ok(HandleOutcome::Fatal) => return ExitCode::from(4),
                    // an oversize event was rejected before any bytes hit the
                    // wire, so the stream is still in sync and the client can
                    // receive a parseable last gasp
                    Err(FrameError::FrameTooLarge { len, max }) => {
                        fatal(
                            &worker,
                            &mut sink,
                            &format!("response frame of {len} bytes exceeds maximum of {max} bytes"),
                        );
                        return ExitCode::from(EX_PROTOCOL);
                    }
                    // writing to stdout failed: the client is gone, nothing left to do
                    Err(_) => return ExitCode::from(3),
                }
            }
            // clean EOF at a frame boundary: the client closed stdin
            Ok(None) => return ExitCode::SUCCESS,
            // the frame arrived intact but its payload didn't decode — this
            // includes values failing semantic validation (bad dates, unknown
            // enum names), which happens during decode. The stream is still
            // in sync, so answer with a turn-ending error and keep serving.
            Err(FrameError::Decode(err)) => {
                if sink
                    .send(&protocol_violation(&format!("malformed request: {err}")))
                    .is_err()
                {
                    return ExitCode::from(3);
                }
            }
            Err(err) => {
                // the stream is desynchronized — unrecoverable by design
                fatal(&worker, &mut sink, &format!("malformed request frame: {err}"));
                return ExitCode::from(EX_PROTOCOL);
            }
        }
    }
}

/// Runs [`Worker::warm_up`], warning on stderr the first time it fails.
///
/// Warm-up work is constant, so a failure repeats on every rebuild; `failed` keeps it to one line per worker.
/// The worker keeps serving, only colder. Debug builds panic so tests catch the drift.
fn warm_up<E: Engine>(worker: &mut Worker<E>, failed: &mut bool) {
    if let Err(err) = worker.warm_up() {
        debug_assert!(false, "worker warm-up failed: {err}");
        if !*failed {
            *failed = true;
            eprintln!("warning: worker warm-up failed, sessions will start cold: {err}");
        }
    }
}

/// Writes framed worker events to stdout.
///
/// Framing is stateless and `Stdout` handles share one global buffer, so a
/// fresh handle per write is safe.
struct StdoutSink {
    arm: fn(SessionBudget),
}

impl EventSink for StdoutSink {
    fn send(&mut self, event: &pb::WorkerEvent) -> Result<(), FrameError> {
        write_frame(&mut io::stdout(), event)
    }

    /// A session opened by its first request runs under its ceiling, not the unconfigured one.
    fn session_opened(&mut self, budget: SessionBudget) {
        (self.arm)(budget);
    }
}

/// Emits a best-effort `FatalError` event, duplicated to stderr. Used only for
/// unrecoverable conditions detected by the shell — the worker exits right
/// after.
fn fatal<E: Engine>(worker: &Worker<E>, sink: &mut impl EventSink, message: &str) {
    eprintln!("monty subprocess fatal error: {message}");
    let _ = sink.send(&worker.fatal_event(message));
}

/// Installs a panic hook that emits a best-effort `FatalError` frame before
/// the default unwind, giving the client a parseable last gasp for ordinary
/// panics. Hard crashes (stack overflow, allocator abort) bypass this — the
/// client's contract is "exit without FatalError == crash".
fn install_panic_hook() {
    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        // stdout's lock is reentrant on the same thread, and if the panic
        // interrupted a write its buffer may hold a partial frame we cannot
        // complete — a corrupt tail is fine, the client already treats it as
        // a crash. The hook has no `Worker` in scope, so the event is unstamped.
        let _ = write_frame(
            &mut io::stdout(),
            &fatal_error_event(&format!("worker panicked: {info}")),
        );
        default_hook(info);
    }));
}
