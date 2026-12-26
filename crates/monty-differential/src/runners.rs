//! The interpreters a program is run on: a Monty pool worker, the `monty` CLI and CPython.

use std::{
    io,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use monty_pool::{Pool, PoolConfig, PoolError, ReplConfig, TurnEvent, on_print_sync};
use monty_types::{NameLookupResult, PrintStream, ResourceLimits};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

/// How long a program may run, and how much memory Monty gives it.
const TIMEOUT: Duration = Duration::from_secs(5);
const MEMORY: usize = 256 * 1024 * 1024;

/// The CPython side: a server that forks once per program (see the script's docstring).
const CPYTHON_SERVER: &str = include_str!("cpython_server.py");

/// What one interpreter did with a program: the lines it printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub lines: Vec<String>,
    /// `OK`, `EXC <type>: <message>`, `CRASH ...`, or another word for a run that proves nothing.
    pub end: String,
}

impl Outcome {
    fn new(printed: &str, end: impl Into<String>) -> Self {
        Self {
            lines: printed.lines().map(str::to_owned).collect(),
            end: end.into(),
        }
    }

    /// The printed lines followed by the ending, as one list to compare.
    pub fn all(&self) -> impl Iterator<Item = String> {
        self.lines.iter().cloned().chain([format!("END {}", self.end)])
    }

    #[must_use]
    pub fn crashed(&self) -> bool {
        self.end.starts_with("CRASH")
    }
}

pub struct Runners {
    pool: Pool,
    monty_bin: PathBuf,
    python: String,
    /// CPython servers that are not running a program.
    idle: Mutex<Vec<Server>>,
    pub use_cli: bool,
}

impl Runners {
    pub async fn new(monty_bin: PathBuf, python: String, jobs: usize, use_cli: bool) -> Result<Self, PoolError> {
        let mut config = PoolConfig::subprocess(&monty_bin);
        config.max_processes = jobs;
        config.request_timeout = Some(TIMEOUT * 3);
        let pool = Pool::new(config).await?;
        Ok(Self {
            pool,
            monty_bin,
            python,
            idle: Mutex::default(),
            use_cli,
        })
    }

    /// Runs a program on a pool worker, over the wire protocol.
    pub async fn worker(&self, source: &str) -> Outcome {
        let limits = ResourceLimits::default().max_memory(MEMORY).max_feed_duration(TIMEOUT);
        let config = ReplConfig {
            limits: Some(limits),
            import_prelude: false,
            ..ReplConfig::default()
        };
        let mut session = match self.pool.checkout(&config).await {
            Ok(session) => session,
            Err(error) => return Outcome::new("", format!("ERROR {error}")),
        };
        let printed = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&printed);
        let mut on_print = on_print_sync(move |stream, text| {
            if stream == PrintStream::Stdout {
                sink.lock().unwrap_or_else(PoisonError::into_inner).push_str(text);
            }
        });
        let mut event = session.feed(source, vec![], vec![], false, &mut on_print).await;
        // The host has no names to offer, so an unknown name is a `NameError`, as on CPython.
        while let Ok(TurnEvent::NameLookup { .. }) = event {
            event = session
                .resume_name_lookup(NameLookupResult::Undefined, &mut on_print)
                .await;
        }
        let end = match event {
            Ok(TurnEvent::Complete(_)) => "OK".to_owned(),
            // A call out to the host, which the fuzzer does not answer.
            Ok(_) => "SUSPENDED".to_owned(),
            Err(PoolError::Runtime(exception)) => format!("EXC {}", exception.summary()),
            Err(PoolError::Timeout { .. }) => "TIMEOUT".to_owned(),
            Err(error @ PoolError::Crashed { .. }) => format!("CRASH {error}"),
            Err(error) => format!("ERROR {error}"),
        };
        if end == "OK" || end.starts_with("EXC") {
            // An error here is of the pool, not of the program: the next checkout reports it.
            let _ = session.finish().await;
        }
        let printed = printed.lock().unwrap_or_else(PoisonError::into_inner).clone();
        Outcome::new(&printed, end)
    }

    /// Runs a program on the `monty` CLI, which hosts the interpreter with no protocol in between.
    pub async fn cli(&self, source: &str) -> Outcome {
        let mut command = Command::new(&self.monty_bin);
        command
            .args([
                "--max-memory",
                &MEMORY.to_string(),
                "--max-feed-duration",
                &TIMEOUT.as_secs().to_string(),
            ])
            .args(["-c", source])
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = match timeout(TIMEOUT * 2, command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Outcome::new("", format!("ERROR {error}")),
            Err(_) => return Outcome::new("", "TIMEOUT"),
        };
        let (printed, errors) = (
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        let last = errors.lines().last().unwrap_or_default();
        let end = match output.status.code() {
            Some(0) => "OK".to_owned(),
            Some(_) if !errors.contains("panicked at") => format!("EXC {last}"),
            _ => format!(
                "CRASH {}: {}",
                output.status,
                errors.lines().rev().take(3).collect::<Vec<_>>().join(" | ")
            ),
        };
        Outcome::new(&printed, end)
    }

    /// Runs a program on CPython.
    pub async fn cpython(&self, source: &str) -> Outcome {
        let idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let server = match idle {
            Some(server) => Ok(server),
            None => Server::start(&self.python),
        };
        let reply = match server {
            Ok(mut server) => timeout(TIMEOUT * 3, server.run(source))
                .await
                .map(|reply| (reply, server)),
            Err(error) => return Outcome::new("", format!("ERROR cannot start {}: {error}", self.python)),
        };
        match reply {
            Ok((Ok(output), server)) => {
                self.idle.lock().unwrap_or_else(PoisonError::into_inner).push(server);
                let (printed, end) = output
                    .trim_end()
                    .rsplit_once("END ")
                    .unwrap_or((&output, "ERROR no ending"));
                Outcome::new(printed, end)
            }
            // The server is dropped, and so killed: the next program starts another.
            Ok((Err(error), _)) => Outcome::new("", format!("ERROR {error}")),
            Err(_) => Outcome::new("", "TIMEOUT"),
        }
    }
}

/// A running `cpython_server.py`.
struct Server {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Server {
    fn start(python: &str) -> io::Result<Self> {
        let mut child = Command::new(python)
            // No user site and no current directory on the path: only the interpreter's own modules.
            .args([
                "-P",
                "-s",
                "-X",
                "utf8",
                "-c",
                CPYTHON_SERVER,
                &TIMEOUT.as_secs().to_string(),
            ])
            .env("PYTHONHASHSEED", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let missing = || io::Error::other("the server has no pipes");
        Ok(Self {
            stdin: stdin.ok_or_else(missing)?,
            stdout: stdout.ok_or_else(missing)?,
            _child: child,
        })
    }

    /// Sends one program and reads what it printed.
    async fn run(&mut self, source: &str) -> io::Result<String> {
        let length = u32::try_from(source.len()).map_err(io::Error::other)?;
        self.stdin.write_all(&length.to_le_bytes()).await?;
        self.stdin.write_all(source.as_bytes()).await?;
        self.stdin.flush().await?;
        let length = self.stdout.read_u32_le().await?;
        let mut output = vec![0; length as usize];
        self.stdout.read_exact(&mut output).await?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }
}
