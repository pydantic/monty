//! Exercises an installed, instrumented `monty` binary for PGO training.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    env,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use monty_pool::{
    Checkout, MountSpec, MountSpecMode, OnPrint, Pool, PoolConfig, PoolError, ReplConfig, ResumeValue, TurnEvent,
    on_print_sync,
};
use monty_types::{IMPORT_CALL, ImportArgs, ModuleFile, ModuleRead, MontyObject, PrintStream, ResourceLimits};
use tempfile::TempDir;

/// Cases excluded from type checking after ty hung on names rebound through
/// `functools.partial` of themselves in a loop. They still train execution.
const TYPE_CHECK_HANGS: &[&str] = &["functools__partial.py", "refcount__partial_recursion_cleanup.py"];

/// Kills a worker whose turn hangs. An instrumented worker only writes its
/// profile at exit, so a kill discards everything it gathered: this exists to
/// fail the build loudly, not to skip cases silently.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Keeps oversized corpus allocations on the interpreter's preflight path.
const MEMORY_LIMIT: usize = 256 * 1024 * 1024;

/// Runs Monty's corpus and selected upstream tests through subprocess pool sessions.
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let binary = find_monty_binary()?;
    println!("Training monty runtime at {}", binary.display());

    let stdlib = prepare_stdlib()?;
    let config = PoolConfig {
        request_timeout: Some(REQUEST_TIMEOUT),
        ..PoolConfig::subprocess(binary)
    };
    let pool = Pool::new(config).await?;
    let stdlib_suites = train_stdlib(&pool, stdlib.path()).await?;
    let test_cases = test_cases(&workspace_root().join("crates/monty/test_cases"))?;
    println!("Training on {} Monty cases", test_cases.len());

    let mut completed = 0;
    let mut typing_errors = 0;
    for test_case in &test_cases {
        let code = fs::read_to_string(test_case)?;
        let script_name = test_case
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("main.py")
            .to_owned();
        let skip_type_check = TYPE_CHECK_HANGS.contains(&script_name.as_str());
        let mut session = pool
            .checkout(&ReplConfig {
                script_name: script_name.clone(),
                limits: Some(ResourceLimits::default().max_memory(MEMORY_LIMIT)),
                type_check: true,
                ..ReplConfig::default()
            })
            .await?;
        let mut on_print = on_print_sync(|_, _| {});

        match run_code(&mut session, &code, vec![], skip_type_check, &mut on_print).await {
            Ok(()) => {
                completed += 1;
                session.finish().await?;
            }
            Err(PoolError::Typing(_)) => {
                typing_errors += 1;
                match run_code(&mut session, &code, vec![], true, &mut on_print).await {
                    Ok(()) => {
                        completed += 1;
                        session.finish().await?;
                    }
                    Err(PoolError::Runtime(_)) => session.finish().await?,
                    Err(error) => return Err(format!("{script_name}: {error}").into()),
                }
            }
            Err(PoolError::Runtime(_)) => session.finish().await?,
            Err(error) => return Err(format!("{script_name}: {error}").into()),
        }
    }

    // A clean shutdown lets instrumented workers flush their `.profraw` data.
    // Dropping the pool kills idle workers, which can discard buffered profiles.
    pool.close().await;
    println!(
        "Exercised {} Monty cases ({completed} completed, {typing_errors} retried without type checking) and {stdlib_suites} CPython suites",
        test_cases.len()
    );
    Ok(())
}

/// Stages the patched upstream sources and discovers test methods with Maturin's Python.
fn prepare_stdlib() -> Result<TempDir, Box<dyn Error>> {
    #[cfg(unix)]
    let directory = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    #[cfg(not(unix))]
    let directory = TempDir::new()?;
    let script = workspace_root().join("scripts/vendor_stdlib.py");
    let status = Command::new("python")
        .arg("-BEs")
        .arg(script)
        .arg("--prepare-pgo")
        .arg(directory.path())
        .status()?;
    if status.success() {
        Ok(directory)
    } else {
        Err(format!("preparing CPython PGO suites failed: {status}").into())
    }
}

/// Executes the selected upstream methods with the same read-only Lib mount as datatest.
async fn train_stdlib(pool: &Pool, directory: &Path) -> Result<usize, Box<dyn Error>> {
    let mount = MountSpec::new("/mnt", directory.join("cpython/Lib"), MountSpecMode::ReadOnly)?;
    let cases = test_cases(&directory.join("cases"))?;
    for case in &cases {
        let code = fs::read_to_string(case)?;
        let script_name = case
            .file_name()
            .expect("training snippet has a filename")
            .to_string_lossy();
        let mut session = pool
            .checkout(&ReplConfig {
                script_name: script_name.to_string(),
                limits: Some(ResourceLimits::default().max_memory(MEMORY_LIMIT)),
                ..ReplConfig::default()
            })
            .await?;
        println!("Training on CPython suite {script_name}");
        let mut on_print = on_print_sync(|stream, text| {
            if stream == PrintStream::Stderr {
                eprint!("{text}");
            }
        });
        run_code(&mut session, &code, vec![mount.clone()], true, &mut on_print)
            .await
            .map_err(|error| format!("CPython suite {script_name}: {error}"))?;
        session.finish().await?;
    }
    Ok(cases.len())
}

/// Runs a snippet through completion, answering every suspension with fixture-like values.
async fn run_code(
    session: &mut Checkout,
    code: &str,
    mounts: Vec<MountSpec>,
    skip_type_check: bool,
    on_print: OnPrint<'_>,
) -> Result<(), PoolError> {
    let mut event = session
        .feed(code, vec![], mounts, skip_type_check, &mut *on_print)
        .await?;
    loop {
        event = match event {
            TurnEvent::Complete(_) => break Ok(()),
            TurnEvent::FunctionCall { .. } => {
                session
                    .resume(ResumeValue::Return(MontyObject::none()), &mut *on_print)
                    .await?
            }
            TurnEvent::OsCall {
                function_name, args, ..
            } if function_name == IMPORT_CALL => {
                let import = ImportArgs::from_call_args(&args)
                    .ok_or_else(|| PoolError::Protocol("malformed import call".into()))?;
                let answer = read_import(session, &import).await?;
                session.resume(answer, &mut *on_print).await?
            }
            TurnEvent::OsCall { .. } => match session.resume_from_mounts(&mut *on_print).await? {
                Some(event) => event,
                None => session.resume(ResumeValue::NotHandled, &mut *on_print).await?,
            },
            TurnEvent::NameLookup { name, .. } => {
                session
                    .resume_name_lookup(name_lookup_value(name), &mut *on_print)
                    .await?
            }
            TurnEvent::ResolveFutures { pending_call_ids, .. } => {
                let results = pending_call_ids
                    .into_iter()
                    .map(|call_id| (call_id, ResumeValue::Return(MontyObject::none())))
                    .collect();
                session.resume_futures(results, &mut *on_print).await?
            }
        };
    }
}

/// Resolves source imports within the feed's mounts.
async fn read_import(session: &mut Checkout, import: &ImportArgs) -> Result<ResumeValue, PoolError> {
    for path in import.candidates() {
        match session.read_from_mounts(&path).await? {
            ModuleRead::Text(source) => return Ok(ResumeValue::ModuleFile(ModuleFile { path, source })),
            ModuleRead::Error(error) => return Ok(ResumeValue::Error(error)),
            ModuleRead::Missing | ModuleRead::NotHandled => {}
        }
    }
    Ok(ResumeValue::NotHandled)
}

/// Returns representative host values for names used by the shared test corpus.
fn name_lookup_value(name: String) -> Option<MontyObject> {
    match name.as_str() {
        "add_ints" | "concat_strings" | "return_value" | "get_list" | "raise_error" | "make_point"
        | "make_mutable_point" | "make_user" | "make_empty" | "async_call" | "async_fail" => {
            Some(MontyObject::function(name, None))
        }
        "CONST_INT" => Some(MontyObject::int(42)),
        "CONST_STR" => Some(MontyObject::string("hello".to_owned())),
        #[expect(clippy::approx_constant, reason = "3.14 is the test fixture value")]
        "CONST_FLOAT" => Some(MontyObject::float(3.14)),
        "CONST_BOOL" => Some(MontyObject::bool(true)),
        "CONST_LIST" => Some(MontyObject::list([
            MontyObject::int(1),
            MontyObject::int(2),
            MontyObject::int(3),
        ])),
        "CONST_NONE" => Some(MontyObject::none()),
        "root" => Some(MontyObject::path("/mnt".to_owned())),
        _ => None,
    }
}

/// Resolves `monty` from the environment maturin prepares for PGO training.
fn find_monty_binary() -> io::Result<PathBuf> {
    let path = env::var_os("PATH").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "PATH is not set"))?;
    let executable = if cfg!(windows) { "monty.exe" } else { "monty" };
    env::split_paths(&path)
        .map(|directory| directory.join(executable))
        .find(|candidate| candidate.is_file())
        .map(|candidate| candidate.canonicalize().unwrap_or(candidate))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{executable} was not found on PATH")))
}

/// Lists the Python snippets in training order.
fn test_cases(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut cases = fs::read_dir(directory)?
        .filter_map(|entry| match entry {
            Ok(entry) if entry.path().extension().is_some_and(|extension| extension == "py") => Some(Ok(entry.path())),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<io::Result<Vec<_>>>()?;
    cases.sort();
    Ok(cases)
}

/// Locates corpus sources independently of Maturin's working directory.
fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("monty-pgo should be inside the workspace crates directory")
}
