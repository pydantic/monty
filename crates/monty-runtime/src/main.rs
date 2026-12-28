#![doc = include_str!("../README.md")]

use std::process::ExitCode;
#[cfg(feature = "standalone")]
use std::time::Duration;

use clap::{Parser, Subcommand};
use monty_types::TypeCheckingFormat;

#[cfg(feature = "standalone")]
mod run;
mod subprocess;

/// Bounds worker memory and classifies allocation failure as an exit code
/// rather than an abort, so the pool can report `MemoryError`. Declared here
/// because only a binary may; see the `monty-alloc` crate. Applies to every
/// mode, `subprocess` and CLI alike.
#[global_allocator]
static ALLOC: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

/// Monty — a secure Python sandbox written in Rust.
///
/// Run `monty` to start an empty interactive REPL. Run a python file with `monty <file>`.
/// Execute a command with `monty -c <cmd>`.
#[derive(Parser)]
#[command(version)]
pub(crate) struct Cli {
    /// Start interactive REPL mode, this is the default if no file or command is provided.
    #[arg(short = 'i', long = "interactive")]
    interactive: bool,

    /// Run the type checker before executing.
    #[arg(short = 't', long = "type-check")]
    type_check: bool,

    /// Rendering of the type checker's diagnostics: full (default), concise,
    /// azure, json, jsonlines, rdjson, pylint, gitlab or github.
    #[arg(long = "type-check-format", value_parser = TypeCheckingFormat::from_name, requires = "type_check")]
    type_check_format: Option<TypeCheckingFormat>,

    /// Execute a Python program passed as a string (like `python -c`).
    #[arg(short = 'c')]
    command: Option<String>,

    /// Python file to execute.
    file: Option<String>,

    /// Mount a host directory into the sandbox.
    ///
    /// Format: `/host/path::/virtual/path[::mode[::write_limit_bytes]]`
    ///
    /// Uses `::` as separator to avoid ambiguity with Windows drive letters.
    /// Modes: `ro` (read-only, default), `rw` (read-write), `overlay` (in-memory overlay).
    /// `write_limit_bytes` is optional and applies to all write modes.
    /// Host directories must be disjoint and virtual paths distinct: mounting
    /// a directory and a subdirectory of it, the same directory twice, or two
    /// directories at one virtual path is rejected.
    ///
    /// WARNING: with `rw`, files written by sandboxed code persist on the
    /// host, where your own tools may later execute them. Prefer `overlay`.
    #[arg(short = 'm', long = "mount")]
    mounts: Vec<String>,

    /// Sandbox working directory: an absolute virtual path.
    ///
    /// `os.getcwd()` reports it and relative paths resolve against it.
    /// Defaults to the first `--mount` virtual path, or `/` without mounts.
    #[arg(long)]
    cwd: Option<String>,

    /// Maximum execution time for a single feed, in seconds (e.g. `0.5` for
    /// 500ms).
    ///
    /// Only the REPL feeds more than once — `monty` with no file, or
    /// `--interactive`; elsewhere this bounds the one run.
    #[arg(long)]
    max_feed_duration: Option<f64>,

    /// Maximum execution time between host round trips, in seconds.
    ///
    /// Bounds the stretch of code before each external call, so a snippet may
    /// still run longer than this in total.
    #[arg(long)]
    max_turn_duration: Option<f64>,

    /// Maximum heap memory (e.g. `1024`, `512KB`, `10MB`, `1GB`).
    #[arg(long, value_parser = parse_memory_size)]
    max_memory: Option<usize>,

    /// Run garbage collection every N allocations.
    #[arg(long)]
    gc_interval: Option<usize>,

    /// Maximum call-stack depth (defaults to 1000).
    #[arg(long)]
    max_recursion_depth: Option<usize>,

    /// Maximum suspensions serviced in one CLI session (defaults to 1000).
    #[arg(long)]
    max_suspensions: Option<usize>,

    /// Maximum cumulative sleep duration in seconds, charged before each wait.
    /// Sleeps exceeding it are refused. Omit or use `inf` for no limit.
    #[arg(long)]
    max_total_sleep: Option<f64>,

    /// Maximum time servicing one filesystem call from the mounts, in seconds
    /// (default 5, `inf` for no limit). Longer calls raise `TimeoutError`.
    #[arg(long)]
    max_os_call_duration: Option<f64>,

    /// Maximum cumulative time servicing filesystem calls from the mounts, in
    /// seconds (default 60, `inf` for no limit). Past it the run is aborted.
    #[arg(long)]
    max_total_os_duration: Option<f64>,

    /// Maximum duration of each `time.sleep()` or `asyncio.sleep()`, in seconds.
    /// Longer sleeps are cut short (default 10, `inf` for no limit).
    #[arg(long)]
    max_sleep: Option<f64>,

    #[command(subcommand)]
    subcommand: Option<Command>,
}

/// Subcommands that switch `monty` out of its normal file/REPL behaviour.
#[derive(Subcommand)]
enum Command {
    /// Run as a protocol worker: read framed protobuf requests on stdin and
    /// write framed events on stdout (see the monty-proto crate). Intended to
    /// be driven by a client such as monty-pool, not by hand.
    Subprocess {
        /// Build a type checker between sessions, so a session's first type
        /// check skips resolving builtins. Costs about 6 MiB per worker.
        #[arg(long)]
        prewarm_type_checker: bool,
    },
}

impl Cli {
    /// The name of the first execution flag that conflicts with the `subprocess`
    /// subcommand, if any. `subprocess` reads all its configuration from the
    /// protocol, so any normal-execution flag passed alongside it is a
    /// misconfiguration we reject rather than silently ignore.
    fn subprocess_conflict(&self) -> Option<&'static str> {
        if self.interactive {
            Some("--interactive")
        } else if self.command.is_some() {
            Some("-c")
        } else if self.file.is_some() {
            Some("a file argument")
        } else if self.type_check {
            Some("--type-check")
        } else if !self.mounts.is_empty() {
            Some("--mount")
        } else if self.cwd.is_some() {
            Some("--cwd")
        } else if self.any_resource_limit_flag() {
            Some("a resource-limit flag")
        } else if self.max_sleep.is_some() {
            Some("--max-sleep")
        } else {
            None
        }
    }

    /// Whether any resource-limit flag was *supplied* (regardless of whether its
    /// value is valid). Used for the `subprocess` conflict check: we must not go
    /// through `resource_limits()` there, because its parse errors (e.g. a
    /// `--max-feed-duration` that fails `std::time::Duration::try_from_secs_f64`) would be
    /// swallowed and let an invalid flag slip past the conflict guard.
    fn any_resource_limit_flag(&self) -> bool {
        self.max_feed_duration.is_some()
            || self.max_turn_duration.is_some()
            || self.max_memory.is_some()
            || self.gc_interval.is_some()
            || self.max_recursion_depth.is_some()
            || self.max_suspensions.is_some()
            || self.max_total_sleep.is_some()
            || self.max_os_call_duration.is_some()
            || self.max_total_os_duration.is_some()
    }

    /// Builds `ResourceLimits` from the parsed CLI arguments.
    ///
    /// When no resource flags were provided, returns the default limits
    /// (`ResourceLimits::default()`).
    /// Returns `Err` if a supplied flag cannot be converted into a valid limit.
    #[cfg(feature = "standalone")]
    fn resource_limits(&self) -> Result<monty_types::ResourceLimits, String> {
        let mut limits = monty_types::ResourceLimits::default();
        if let Some(secs) = self.max_feed_duration {
            limits = limits.max_feed_duration(duration_flag(secs, "--max-feed-duration")?);
        }
        if let Some(secs) = self.max_turn_duration {
            limits = limits.max_turn_duration(duration_flag(secs, "--max-turn-duration")?);
        }
        if let Some(bytes) = self.max_memory {
            limits = limits.max_memory(bytes);
        }
        if let Some(interval) = self.gc_interval {
            limits = limits.gc_interval(interval);
        }
        if let Some(depth) = self.max_recursion_depth {
            limits = limits.max_recursion_depth(depth);
        }
        if let Some(max) = self.max_suspensions {
            limits = limits.max_suspensions(max);
        }
        // `inf` is the same as leaving the flag off
        if let Some(secs) = self.max_total_sleep
            && !(secs.is_infinite() && secs > 0.0)
        {
            limits = limits.max_total_sleep(
                #[expect(clippy::absolute_paths)]
                std::time::Duration::try_from_secs_f64(secs)
                    .map_err(|err| format!("invalid --max-total-sleep: {err}"))?,
            );
        }
        if let Some(secs) = self.max_os_call_duration {
            limits = limits.max_os_call_duration(optional_duration_flag(secs, "--max-os-call-duration")?);
        }
        if let Some(secs) = self.max_total_os_duration {
            limits = limits.max_total_os_duration(optional_duration_flag(secs, "--max-total-os-duration")?);
        }
        Ok(limits)
    }

    /// Parses `--max-sleep` (default 10s; `inf` removes the cap), rejecting negative or NaN values.
    #[cfg(feature = "standalone")]
    #[expect(clippy::absolute_paths)]
    fn max_sleep(&self) -> Result<std::time::Duration, String> {
        const DEFAULT: f64 = 10.0;
        let seconds = self.max_sleep.unwrap_or(DEFAULT);
        if seconds.is_infinite() && seconds > 0.0 {
            Ok(std::time::Duration::MAX)
        } else {
            std::time::Duration::try_from_secs_f64(seconds).map_err(|err| format!("invalid --max-sleep: {err}"))
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Some(Command::Subprocess { prewarm_type_checker }) = cli.subcommand {
        if let Some(flag) = cli.subprocess_conflict() {
            eprintln!("error: `subprocess` cannot be combined with {flag}");
            ExitCode::FAILURE
        } else {
            subprocess::run(prewarm_type_checker)
        }
    } else {
        run_standalone(cli)
    }
}

/// Hands a non-`subprocess` invocation to the standalone CLI.
#[cfg(feature = "standalone")]
fn run_standalone(cli: Cli) -> ExitCode {
    run::run(cli)
}

/// Without `standalone` this binary is a worker and nothing else. The flags still
/// parse — the `subprocess` conflict check reads them — so the refusal has to
/// happen here rather than in clap.
#[cfg(not(feature = "standalone"))]
fn run_standalone(_cli: Cli) -> ExitCode {
    eprintln!("error: this build runs `monty subprocess` only — rebuild with the `standalone` feature for the CLI");
    ExitCode::FAILURE
}

/// Converts a duration flag's seconds into a `Duration`, naming the flag in
/// the rejection so a caller who passed several knows which one was bad.
#[cfg(feature = "standalone")]
fn duration_flag(secs: f64, flag: &str) -> Result<Duration, String> {
    Duration::try_from_secs_f64(secs).map_err(|err| format!("invalid {flag}: {err}"))
}

/// Parses a limit that `inf` switches off, as [`duration_flag`] otherwise.
#[cfg(feature = "standalone")]
fn optional_duration_flag(secs: f64, flag: &str) -> Result<Option<Duration>, String> {
    if secs.is_infinite() && secs > 0.0 {
        Ok(None)
    } else {
        duration_flag(secs, flag).map(Some)
    }
}

/// Parses a memory size string with optional unit suffix.
///
/// Accepts plain byte counts (`1024`) or values with a case-insensitive suffix:
/// `KB` (kilobytes), `MB` (megabytes), `GB` (gigabytes). The numeric part must
/// be a valid `usize`.
///
/// # Examples
///
/// - `"512"` → 512
/// - `"512KB"` → 524_288
/// - `"10MB"` → 10_485_760
/// - `"1GB"` → 1_073_741_824
fn parse_memory_size(s: &str) -> Result<usize, String> {
    let s = s.trim();
    let (num_str, multiplier) = if let Some(n) = s.strip_suffix("GB").or_else(|| s.strip_suffix("gb")) {
        (n.trim(), 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("MB").or_else(|| s.strip_suffix("mb")) {
        (n.trim(), 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("KB").or_else(|| s.strip_suffix("kb")) {
        (n.trim(), 1024)
    } else {
        (s, 1)
    };

    let value: usize = num_str.parse().map_err(|e| format!("invalid memory size '{s}': {e}"))?;

    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("memory size '{s}' overflows"))
}
