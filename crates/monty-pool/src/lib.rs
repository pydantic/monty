#![doc = include_str!("../README.md")]

mod checkout;
mod cpu;
mod cpu_clock;
mod pool;
mod remote;
mod streamed_args;
#[cfg(feature = "telemetry")]
pub mod telemetry;
/// Compatibility alias for the former public module name.
#[cfg(feature = "telemetry")]
pub use telemetry as telemetry_adapter;
mod worker;

use std::{
    borrow::Cow, error, fmt, future::Future, io, num::NonZero, path::PathBuf, pin::Pin, process::ExitStatus, sync::Arc,
    thread, time::Duration,
};

use monty_proto::DEFAULT_MAX_DECODE_BYTES;
/// Why a remote server ended a session's stream; see [`RemoteDisconnect::cause`].
pub use monty_proto::grpc::Cause as RemoteCause;
pub use monty_proto::{DEFAULT_PRINT_FLUSH_INTERVAL, Traceparent};
use monty_types::{ExecutionClock, MontyException};

#[cfg(feature = "telemetry")]
use crate::telemetry::Metrics;
pub use crate::{
    checkout::{
        Checkout, CheckoutOptions, MountSpec, MountSpecMode, OnPrint, OnRawEvent, OnStreamedCall, Persistence,
        PrintFuture, ReplConfig, ResumeValue, StreamedCall, TurnEvent, TurnOptions, on_print_sync,
    },
    pool::Pool,
};

/// How the pool reaches its workers.
#[derive(Debug, Clone)]
pub enum MontyTransport {
    /// Spawn a local `monty subprocess` worker and talk to it over framed
    /// stdio pipes. Takes path to the `monty` (or compatible worker) binary.
    Subprocess(PathBuf),
    /// Connect *out* to a remote server speaking the protocol over gRPC: one
    /// HTTP/2 connection per pool, one `MontySession.Session` stream per
    /// checkout, carrying one protocol message per gRPC message. The intended
    /// peer is a relay such as `monty-server`, which pairs each stream with a
    /// worker of its own.
    ///
    /// Takes the `http://` or `https://` URL of the server; `ws://` and
    /// `wss://` are accepted and read as those two.
    Remote(String),
}

impl MontyTransport {
    /// Whether this is the remote transport, whose workers are single-use (a
    /// stream serves one checkout and is never reused).
    pub(crate) fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
}

/// Default grace on each duration backstop: how long the client waits past a
/// sandbox time limit for the worker to raise `TimeoutError` itself, or past
/// an OS call time limit for mount work to stop, before killing the worker.
pub const DEFAULT_DURATION_LIMIT_GRACE: Duration = Duration::from_secs(1);

/// Default [`PoolConfig::keep_alive`]: the fastest cadence a gRPC server's
/// default ping policy permits (grpc-go, grpc-java and grpc-core all refuse
/// pings closer than five minutes apart and answer with `GOAWAY` after two).
pub const DEFAULT_KEEP_ALIVE: Duration = Duration::from_mins(5);

/// Default [`PoolConfig::max_checkouts_per_worker`]: bounds how many sessions
/// one worker serves while amortising its respawn over many checkouts.
pub const DEFAULT_MAX_CHECKOUTS_PER_WORKER: u32 = 1000;

/// Configuration for a [`Pool`].
#[expect(clippy::struct_excessive_bools, reason = "independent on/off options")]
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Floor on live workers: spawned at pool creation, and replaced in the
    /// background whenever one is recycled, crashes or is discarded. Unused by
    /// the [`MontyTransport::Remote`] transport, whose sessions are single-use;
    /// see [`Self::pre_warm`] for a floor on ready workers.
    pub min_processes: usize,
    /// Hard cap on live workers; checkouts beyond this wait. For the remote
    /// transport, a cap on concurrent streams.
    pub max_processes: usize,
    /// How workers are reached (spawned locally or connected to remotely).
    pub transport: MontyTransport,
    /// Clock for local worker sessions (default wall time). CPU mode requires Linux
    /// subprocess workers and a finite [`Self::request_timeout`].
    /// Remote pools adopt the server's clock without local CPU supervision.
    pub execution_clock: ExecutionClock,
    /// How long [`Pool::checkout`] waits for a free worker before
    /// [`PoolError::Exhausted`]. `None` waits forever.
    /// On the remote transport this deadline also bounds an automatic
    /// admission retry, including its wait and the new stream open.
    /// A retry timeout returns the original [`PoolError::Refused`].
    pub checkout_timeout: Option<Duration>,
    /// How often the remote transport sends an HTTP/2 `PING` on its
    /// connection while a stream is open, to notice a dead TCP peer on the
    /// first hop; `None` sends none. Liveness through proxies is the server's
    /// in-band `Ping`, so this is a backstop, and a server may police it: a
    /// cadence faster than its policy allows loses the connection, and every
    /// stream on it, to `GOAWAY`. Defaults to [`DEFAULT_KEEP_ALIVE`]. Ignored
    /// by the subprocess transport.
    pub keep_alive: Option<Duration>,
    /// Client-side hard deadline per protocol turn: when it expires the
    /// worker is killed and the call fails with [`PoolError::Timeout`]. This
    /// backstops the worker-side `ResourceLimits` — it also catches a worker
    /// that hangs in ways the sandbox limits cannot see. Synchronous host
    /// telemetry callbacks prevent the timer from being polled while they run.
    /// On the remote transport it also bounds opening a stream, from a cold
    /// dial through the server's admission (30 s when `None`); that expiry
    /// fails with [`PoolError::Connect`] instead, and there is no worker to kill.
    pub request_timeout: Option<Duration>,
    /// Per-frame decode allocation budget, capped at [`DEFAULT_MAX_DECODE_BYTES`].
    /// Excludes wire buffers and host-language conversion, and does not change
    /// the sandbox's memory limit. On the remote transport it also caps each
    /// message's size (between 64 KiB and the 256 MiB frame limit), refusing
    /// a larger one unbuffered.
    pub max_decode_bytes: usize,
    /// Extra feed allowance in the pool's clock. CPU mode grants it once per feed.
    /// Wall mode uses reported time; CPU mode uses OS CPU. Exhaustion kills with `Timeout` or `CpuLimit`, respectively.
    /// `None` disables this backstop. `request_timeout` remains independent.
    pub feed_duration_limit_grace: Option<Duration>,
    /// Extra allowance for `ResourceLimits::max_turn_duration`, in the pool's clock.
    /// Each feed or resume starts a new turn allowance. `None` disables this backstop.
    pub turn_duration_limit_grace: Option<Duration>,
    /// Extra time mount work gets past its OS call time limit before the pool
    /// gives up on it: the limit stops work that polls it, this kills the worker
    /// with [`PoolError::Timeout`] when a stalled filesystem does not.
    /// `None` disables this backstop, leaving a stalled call to block its feed.
    pub os_call_limit_grace: Option<Duration>,
    /// Test hook: how long mount work stalls before it starts, standing in
    /// for a filesystem call that never polls its limit.
    #[cfg(feature = "test-util")]
    pub mount_stall: Option<Duration>,
    /// Recycle (kill and respawn) a worker after this many checkouts, bounding
    /// how long a slow leak or a compromised worker survives. Defaults to
    /// [`DEFAULT_MAX_CHECKOUTS_PER_WORKER`]; `None` never recycles. With the
    /// subprocess transport, `Some(1)` (or `Some(0)`) gives every session a fresh process — the
    /// setting for mutually untrusted callers — usually spawned before it asked
    /// when `min_processes > 0`.
    pub max_checkouts_per_worker: Option<u32>,
    /// Resume a session transparently when a relay that stores sessions answers
    /// a request with `Shutdown`: the checkout redials, reloads the state the
    /// shutdown named and re-sends the request the relay reported it did not run. The session's suspension
    /// and sleep totals carry over. Remote transport only; on by default.
    pub auto_resume: bool,
    /// Let calls to async host functions that the sandbox does not await at once
    /// stream to the host without suspending the worker (`Configure.accepts_streamed_calls`).
    /// Saves a round trip per call, which matters most over the network, but moves
    /// call-time errors to the `await`. On by default for [`Self::remote`], off for [`Self::subprocess`].
    pub stream_async_calls: bool,
    /// Have each worker build a type checker that has already resolved the builtins
    /// between checkouts, so a session's first type-checked feed skips that work
    /// (a checkout arriving mid-build waits for it). Costs about 6 MiB per worker,
    /// outside every session's `max_memory`, wasted if sessions do not type-check.
    /// Subprocess transport only; off by default.
    pub prewarm_type_checker: bool,
    /// Floor on ready (idle) workers, 0 by default, sharing `max_processes` with
    /// those checked out: each one a checkout takes is replaced in the background,
    /// and a checkout waits for one already starting rather than starting another.
    /// A remote checkout takes only a session dialed with its own metadata.
    pub pre_warm: usize,
    /// [`Pool::new`] starts the [`Self::pre_warm`] workers itself (the larger of
    /// that and a subprocess pool's `min_processes`), failing if one cannot start,
    /// rather than in the background, where a failed start is retried with a
    /// backoff. On by default.
    pub pre_warm_wait: bool,
    /// Remote transport only: called for the request metadata of each
    /// [`Self::pre_warm`] session the pool dials; `None` sends none. A checkout whose
    /// [`CheckoutOptions::metadata`] differs closes those sessions and dials for itself
    /// (at `max_processes`, after waiting for the server to end one of them), so
    /// leave `pre_warm` at 0 when checkouts send different metadata.
    pub pre_warm_metadata: Option<MetadataFn>,
    /// Where pool and turn metrics are recorded, from
    /// [`TelemetryAdapterHandle::metrics`](telemetry::TelemetryAdapterHandle::metrics).
    /// `None` records nothing at all. Independent of tracing: metrics cover
    /// every checkout, traced or not. Worker up/down counters total over all
    /// pools that record into the same host meter.
    #[cfg(feature = "telemetry")]
    pub metrics: Option<Metrics>,
}

impl PoolConfig {
    /// Creates a subprocess-transport config with defaults: `min_processes = 1`,
    /// `max_processes =` available parallelism, no timeouts, a 1s grace on
    /// each of the two duration backstops and the OS call one, recycling after
    /// [`DEFAULT_MAX_CHECKOUTS_PER_WORKER`] checkouts.
    pub fn subprocess(binary_path: impl Into<PathBuf>) -> Self {
        Self::with_transport(MontyTransport::Subprocess(binary_path.into()))
    }

    /// Creates a remote-transport config for the gRPC server at `url`, with a
    /// stream opened per checkout unless `pre_warm` keeps some ready.
    /// `stream_async_calls` is on.
    pub fn remote(url: impl Into<String>) -> Self {
        let mut config = Self::with_transport(MontyTransport::Remote(url.into()));
        config.min_processes = 0;
        config.stream_async_calls = true;
        config
    }

    /// Shared constructor for both transports.
    fn with_transport(transport: MontyTransport) -> Self {
        Self {
            min_processes: 1,
            max_processes: thread::available_parallelism().map_or(4, NonZero::get),
            transport,
            execution_clock: ExecutionClock::Wall,
            checkout_timeout: None,
            keep_alive: Some(DEFAULT_KEEP_ALIVE),
            request_timeout: None,
            feed_duration_limit_grace: Some(DEFAULT_DURATION_LIMIT_GRACE),
            turn_duration_limit_grace: Some(DEFAULT_DURATION_LIMIT_GRACE),
            os_call_limit_grace: Some(DEFAULT_DURATION_LIMIT_GRACE),
            #[cfg(feature = "test-util")]
            mount_stall: None,
            max_checkouts_per_worker: Some(DEFAULT_MAX_CHECKOUTS_PER_WORKER),
            auto_resume: true,
            stream_async_calls: false,
            pre_warm: 0,
            pre_warm_wait: true,
            pre_warm_metadata: None,
            max_decode_bytes: DEFAULT_MAX_DECODE_BYTES,
            prewarm_type_checker: false,
            #[cfg(feature = "telemetry")]
            metrics: None,
        }
    }
}

/// Produces the request metadata for one pre-warmed remote session; see
/// [`PoolConfig::pre_warm_metadata`]. An `Err` fails that session's dial.
#[derive(Clone)]
pub struct MetadataFn(Arc<dyn Fn() -> MetadataFuture + Send + Sync>);

/// Request metadata, or why it could not be produced.
type MetadataResult = Result<Vec<(String, String)>, String>;
type MetadataFuture = Pin<Box<dyn Future<Output = MetadataResult> + Send>>;

impl MetadataFn {
    /// Wraps `f`, which the pool calls from its runtime's threads, so it must
    /// return promptly; the future it returns is awaited for at most the time
    /// the pool allows a dial.
    pub fn new<Fut>(f: impl Fn() -> Fut + Send + Sync + 'static) -> Self
    where
        Fut: Future<Output = MetadataResult> + Send + 'static,
    {
        Self(Arc::new(move || Box::pin(f())))
    }

    /// Calls the function, reporting its failure as [`PoolError::Configuration`].
    pub(crate) async fn call(&self) -> Result<Vec<(String, String)>, PoolError> {
        (self.0)().await.map_err(PoolError::Configuration)
    }
}

impl fmt::Debug for MetadataFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MetadataFn(..)")
    }
}

/// Why a pool operation failed.
#[derive(Debug)]
pub enum PoolError {
    /// The worker is gone: it died (segfault, abort, external kill, or EOF on
    /// its pipes), or it announced a `FatalError` and exited — which a serving
    /// relay also uses to report that it could not start a worker at all. The
    /// worker has been discarded; the pool stays usable.
    Crashed {
        /// Exit status, when the process could be reaped.
        status: Option<ExitStatus>,
        /// How the pool learned of the death, and what it can say about it.
        cause: CrashCause,
    },
    /// The worker exceeded `request_timeout` or a wall-mode feed/turn backstop.
    Timeout {
        /// The configured timeout that expired.
        timeout: Duration,
    },
    /// The supervisor killed the worker after its OS-observed CPU allowance expired.
    CpuLimit {
        /// The remaining CPU allowance for this turn, including any configured CPU grace.
        limit: Duration,
        /// CPU consumed since the supervisor's fresh per-turn OS baseline.
        consumed: Duration,
    },
    /// The worker violated the wire protocol, or the caller violated the
    /// checkout state machine. Worker-originated protocol failures discard the
    /// worker; caller misuse leaves it intact — except a turn cancelled
    /// mid-flight, where the abandoned worker is discarded too.
    Protocol(Cow<'static, str>),
    /// The sandboxed code raised a Python exception. The worker and its
    /// session remain alive and usable — except for the one `MemoryError` a
    /// worker exceeding its memory limit produces, where the worker is already
    /// dead and the checkout finished (its distinct message distinguishes it
    /// from the interpreter's own `MemoryError`).
    Runtime(MontyException),
    /// Type checking rejected the fed snippet (sessions created with
    /// `type_check`). The worker and session remain alive; the snippet did
    /// not run.
    Typing(String),
    /// No worker became available within `checkout_timeout`.
    Exhausted,
    /// A worker process could not be spawned.
    Spawn(String),
    /// A remote connection or session stream could not be opened.
    Connect {
        /// The server's URL, as configured.
        url: String,
        /// The status or transport failure that prevented the connection.
        details: Box<RemoteDisconnect>,
    },
    /// The pool or request configuration is invalid, or incompatible with the
    /// server. A worker or server refusing a session's `Configure` raises it
    /// (`session refused: …`) from the request that carried it, which did not
    /// run, or from [`Checkout::open`] when it was sent alone.
    Configuration(String),
    /// The remote server refused to open the session stream (remote transport
    /// only) with an admission code: `RESOURCE_EXHAUSTED`, `UNAVAILABLE`,
    /// `UNAUTHENTICATED`, `PERMISSION_DENIED` or `FAILED_PRECONDITION`; any
    /// other status is [`Self::Connect`]. `refusal` carries the status, so a
    /// caller can act on its code and cause rather than on the message. No
    /// session existed, so nothing ran.
    Refused {
        /// The server's URL, as configured.
        url: String,
        /// The status the refusal named: its code, message and cause.
        refusal: Box<RemoteDisconnect>,
    },
    /// The checkout was already finished or its worker already discarded.
    Finished,
    /// The remote worker's stream ended without a turn-ending event (remote
    /// transport only — the local analogue is [`Self::Crashed`]). The sandbox
    /// may have died, the connection may have dropped, or the server may have
    /// ended the session by policy — in which case `remote` carries the
    /// status it ended with and, when the server named one, the cause.
    /// Neither says whether the request ran: a disconnect is not a verdict on
    /// it, so it is not replayed.
    Disconnected {
        /// What the pool was doing when the disconnect was observed.
        context: String,
        /// Transport evidence, absent when the reader task supplied no details.
        remote: Option<Box<RemoteDisconnect>>,
    },
    /// The remote server is shutting down and did **not** run the request —
    /// re-running it on a fresh session is safe. `dump` restores the session
    /// via [`Checkout::restore`] on a fresh checkout: the session's ID from a
    /// relay that stores sessions, returned only when
    /// [`PoolConfig::auto_resume`] could not resume it.
    Shutdown {
        /// What restores the session; absent when there is nothing to load —
        /// no session yet, an ephemeral one, a relay without storage, or a
        /// park that failed.
        dump: Option<Vec<u8>>,
    },
}

/// How the pool learned a worker had died — the two are mutually exclusive,
/// which is why they are one field rather than two `Option`s: a worker that
/// states its own reason makes the pool's note of what it was doing
/// redundant, and the message uses one or the other, never both.
///
/// Orthogonal to [`PoolError::Crashed`]'s `status`, which is present or not
/// in either case (a worker can announce a reason *and* be reaped for its
/// exit code — the usual shape of a version-skew death).
#[derive(Debug)]
pub enum CrashCause {
    /// It vanished — segfault, abort, external kill, EOF on its pipes — so
    /// all the pool can say is what it was doing at the time.
    Vanished {
        /// What the pool was doing when the death was observed.
        context: String,
    },
    /// It announced a `FatalError` and exited, so its own account replaces
    /// the pool's. A serving relay also uses this to report that it could not
    /// start a worker at all. A worker that exceeded its memory limit is not
    /// here at all: that exit code classifies into
    /// [`PoolError::Runtime`] carrying a `MemoryError`.
    Announced {
        /// What the worker said before dying.
        reason: String,
    },
}

/// The first recorded stream failure, without a claim about whether guest code ran.
///
/// Exactly one of two shapes: a status the server ended the stream with
/// (`status_code`, `status_message`, and `cause` when it sent one), or a
/// transport failure (`transport_error`) for which there was no status.
#[derive(Debug, Clone)]
pub struct RemoteDisconnect {
    /// The gRPC status code the server ended the stream with, by its
    /// canonical name (`DEADLINE_EXCEEDED`, `RESOURCE_EXHAUSTED`, ...);
    /// `OK` when it simply finished the stream.
    pub status_code: Option<&'static str>,
    /// The message on that status.
    pub status_message: Option<String>,
    /// The policy reason the server attached to that status, when it is one
    /// this build knows.
    pub cause: Option<RemoteCause>,
    /// The transport or protocol error for this failure; absent when the
    /// server sent a status.
    pub transport_error: Option<String>,
    /// The server's delay when a refusal has a single valid `Retry-After`.
    /// Always `None` for a connection failure or disconnect.
    pub retry_after: Option<Duration>,
}

impl RemoteDisconnect {
    /// Whether a refusal can succeed later without changing the request.
    /// This does not make replaying a disconnected session safe.
    #[must_use]
    pub fn retryable(&self) -> bool {
        matches!(self.status_code, Some("RESOURCE_EXHAUSTED" | "UNAVAILABLE"))
    }
}

impl fmt::Display for RemoteDisconnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(code) = self.status_code {
            f.write_str(code)?;
            if let Some(cause) = self.cause {
                write!(f, " ({})", cause.as_str())?;
            }
            if let Some(message) = &self.status_message
                && !message.is_empty()
            {
                write!(f, ": {message}")?;
            }
            Ok(())
        } else {
            f.write_str(self.transport_error.as_deref().unwrap_or("unknown reason"))
        }
    }
}

impl fmt::Display for PoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Crashed { status, cause } => {
                match cause {
                    CrashCause::Announced { reason } => write!(f, "monty worker crashed: {reason}")?,
                    CrashCause::Vanished { context } => write!(f, "monty worker crashed while {context}")?,
                }
                match status {
                    Some(status) => write!(f, " ({status})"),
                    None => Ok(()),
                }
            }
            Self::Timeout { timeout } => {
                write!(f, "monty worker killed after exceeding request timeout of {timeout:?}")
            }
            Self::Protocol(msg) => write!(f, "monty worker protocol error: {msg}"),
            Self::Runtime(exc) => write!(f, "{exc}"),
            Self::Typing(diagnostics) => write!(f, "type checking failed:\n{diagnostics}"),
            Self::Exhausted => f.write_str("no monty worker became available within the checkout timeout"),
            Self::Spawn(msg) => write!(f, "failed to spawn monty worker: {msg}"),
            Self::Connect { url, details } => write!(f, "{url}: {details}"),
            Self::Configuration(message) => f.write_str(message),
            Self::Refused { url, refusal } => write!(f, "{url} refused the session: {refusal}"),
            Self::Finished => f.write_str("this checkout has already been finished"),
            Self::Disconnected { context, remote } => {
                write!(f, "monty worker connection closed while {context}")?;
                if let Some(reason) = remote {
                    write!(f, ": {reason}")?;
                }
                Ok(())
            }
            Self::Shutdown { dump } => match dump {
                Some(_) => {
                    f.write_str("monty server is shutting down; the request did not run (restorable state attached)")
                }
                None => f.write_str("monty server is shutting down; the request did not run"),
            },
            Self::CpuLimit { limit, consumed } => {
                write!(
                    f,
                    "monty worker exceeded CPU allowance {limit:?} (observed {consumed:?})"
                )
            }
        }
    }
}

impl error::Error for PoolError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Runtime(exc) => Some(exc),
            _ => None,
        }
    }
}

impl From<io::Error> for PoolError {
    fn from(err: io::Error) -> Self {
        Self::Crashed {
            status: None,
            cause: CrashCause::Vanished {
                context: format!("performing I/O: {err}"),
            },
        }
    }
}
