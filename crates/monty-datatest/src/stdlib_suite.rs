//! Runs vendored suites with native discovery but without shipping `unittest` in Monty.

use std::{
    collections::BTreeMap,
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, PoisonError},
};

use monty::type_check_nesting_exception;
use monty_fs::{MountMode, MountTable};
use monty_pool::{
    Checkout, MountSpec, MountSpecMode, Pool, PoolConfig, PoolError, ReplConfig, ResumeValue, TurnEvent, on_print_sync,
};
use monty_type_checking::{SourceFile, TypeCheckContext, TypeChecker, resolve_import_files};
use monty_types::{
    ExtFunctionResult, IMPORT_CALL, ImportArgs, ModuleFile, ModuleRead, ModuleStub, MontyObject, PrintStream,
    SOURCE_SCAN_THRESHOLD, TypeCheckingConfig, find_module_type_file,
};
use pyo3::prelude::*;
use serde::Deserialize;
use tokio::{
    runtime::Builder,
    time::{sleep, timeout},
};

use crate::{
    CPYTHON_TEST_LOCK, CpythonWatchdog, TEST_TIMEOUT, default_test_limits, dispatch_os_call,
    ensure_python_modules_imported, format_cpython_exception, import_script, reset_mutable_vfs,
};

pub(crate) const STDLIB_TESTS_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/cpython/work/generated/Lib/test");

/// Virtual import root for the prepared CPython `Lib` tree.
const SUITE_MOUNT: &str = "/mnt";
const WORKER_MEMORY_LIMIT: usize = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct VendorManifest {
    tests: TestSources,
}

#[derive(Deserialize)]
struct TestSources {
    suites: Vec<String>,
}

static SUITES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let manifest: VendorManifest =
        toml::from_str(include_str!("../../monty/stdlib/vendor.toml")).expect("invalid vendor.toml");
    manifest.tests.suites
});

/// Only run the enabled suites even though the complete upstream test tree is present.
pub(crate) fn suite_pattern() -> String {
    assert!(!SUITES.is_empty(), "vendor.toml: no CPython suites enabled");
    let mut patterns = Vec::with_capacity(SUITES.len());
    for file in SUITES.iter() {
        let path = Path::new(STDLIB_TESTS_DIR).join(file);
        assert!(
            path.is_file(),
            "missing CPython suite {}: run `make prepare-cpython-tests`",
            path.display()
        );
        patterns.push(
            file.split('/')
                .map(regex_syntax::escape)
                .collect::<Vec<_>>()
                .join(r"[/\\]"),
        );
    }
    format!("^(?:{})$", patterns.join("|"))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Manifest {
    suites: BTreeMap<String, SuitePolicy>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SuitePolicy {
    isolated: bool,
    exclude: BTreeMap<String, String>,
}

static MANIFEST: LazyLock<Result<Manifest, String>> = LazyLock::new(|| {
    let manifest: Manifest =
        toml::from_str(include_str!("../vendor/cpython/skips.toml")).map_err(|err| format!("skips.toml: {err}"))?;
    for (file, policy) in &manifest.suites {
        if !SUITES.contains(file) {
            return Err(format!("skips.toml: suite {file} is not enabled in vendor.toml"));
        }
        if policy.exclude.values().any(|reason| reason.trim().is_empty()) {
            return Err(format!("skips.toml: {file} has an exclusion without a reason"));
        }
    }
    Ok(manifest)
});

/// One file in the vendored CPython `test` package.
struct Suite {
    path: PathBuf,
    file: String,
    module: String,
}

impl Suite {
    fn new(path: &Path) -> Result<Self, Box<dyn Error>> {
        let root = Path::new(STDLIB_TESTS_DIR).canonicalize()?;
        let path = path.canonicalize()?;
        let file = path
            .strip_prefix(root)?
            .to_str()
            .ok_or("non-UTF-8 suite filename")?
            .replace('\\', "/");
        if !SUITES.contains(&file) {
            return Err(format!("suite {file} is not enabled in vendor.toml").into());
        }
        let name = file
            .strip_suffix("/__init__.py")
            .or_else(|| file.strip_suffix(".py"))
            .ok_or("expected a Python suite")?;
        let module = format!("test.{}", name.replace('/', "."));
        Ok(Self { path, file, module })
    }

    /// Discovery executes suite code too, so it shares the CPython runner's lock and timeout.
    fn with_cpython<T>(
        &self,
        run: impl for<'py> FnOnce(Bound<'py, PyModule>, &str, &str) -> PyResult<T>,
    ) -> Result<T, Box<dyn Error>> {
        let path = self.path.to_str().ok_or("non-UTF-8 suite path")?;
        ensure_python_modules_imported();
        let _lock = CPYTHON_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let watchdog = CpythonWatchdog::arm(&self.module);
        let result = Python::attach(|py| {
            run(import_script(py, "run_stdlib_suite"), path, &self.module)
                .map_err(|err| format_cpython_exception(py, &err))
        });
        watchdog.check(&self.module).map_err(|err| err.to_string())?;
        Ok(result?)
    }
}

pub(crate) fn run_test_cases_monty_stdlib(path: &Path) -> Result<(), Box<dyn Error>> {
    let suite = Suite::new(path)?;
    let manifest = MANIFEST.as_ref().map_err(String::as_str)?;
    let policy = manifest.suites.get(&suite.file);
    let snippets: Vec<(Option<String>, String)> = suite.with_cpython(|runner, path, module| {
        let exclude = policy.map(|policy| &policy.exclude);
        let isolated = policy.is_some_and(|policy| policy.isolated);
        runner
            .call_method1("monty_sources", (STDLIB_TESTS_DIR, path, module, exclude, isolated))?
            .extract()
    })?;
    let runtime = Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        timeout(TEST_TIMEOUT, run_capped_suite(&suite, snippets))
            .await
            .map_err(|_| format!("{} exceeded the {TEST_TIMEOUT:?} suite timeout", suite.module))?
    })
}

async fn run_capped_suite(suite: &Suite, snippets: Vec<(Option<String>, String)>) -> Result<(), Box<dyn Error>> {
    reset_mutable_vfs();
    let binary = match env::var_os("MONTY_TEST_BIN") {
        Some(path) => PathBuf::from(path),
        None => env::current_exe()?.with_file_name(format!("monty{}", env::consts::EXE_SUFFIX)),
    };
    if !binary.is_file() {
        return Err(format!(
            "worker not found at {}; run `cargo build -p monty-runtime` or set MONTY_TEST_BIN",
            binary.display()
        )
        .into());
    }
    let pool = Pool::new(PoolConfig {
        max_processes: 1,
        ..PoolConfig::subprocess(binary)
    })
    .await?;
    let mount = MountSpec::new(SUITE_MOUNT, suite_lib(), MountSpecMode::ReadOnly)?;
    let config = ReplConfig {
        script_name: suite.file.clone(),
        limits: Some(default_test_limits().max_memory(WORKER_MEMORY_LIMIT)),
        import_prelude: false,
        ..ReplConfig::default()
    };
    for (test_id, code) in snippets {
        let mut session = pool.checkout(&config).await?;
        run_snippet(&mut session, &code, mount.clone())
            .await
            .map_err(|err| format!("{}: {err}", test_id.as_deref().unwrap_or(&suite.module)))?;
        session.finish().await?;
    }
    pool.close().await;
    Ok(())
}

async fn run_snippet(session: &mut Checkout, code: &str, mount: MountSpec) -> Result<(), PoolError> {
    let mut on_print = on_print_sync(|stream, text| match stream {
        PrintStream::Stdout => print!("{text}"),
        PrintStream::Stderr => eprint!("{text}"),
    });
    let mut event = session.feed(code, vec![], vec![mount], true, &mut on_print).await?;
    loop {
        event = match event {
            TurnEvent::Complete(_) => return Ok(()),
            TurnEvent::OsCall {
                function_name, args, ..
            } if function_name == IMPORT_CALL => {
                let import = ImportArgs::from_call_args(&args)
                    .ok_or_else(|| PoolError::Protocol("malformed import call".into()))?;
                let mut answer = ResumeValue::NotHandled;
                for path in import.candidates() {
                    answer = match session.read_from_mounts(&path).await? {
                        ModuleRead::Text(source) => ResumeValue::ModuleFile(ModuleFile { path, source }),
                        ModuleRead::Error(error) => ResumeValue::Error(error),
                        ModuleRead::Missing | ModuleRead::NotHandled => continue,
                    };
                    break;
                }
                session.resume(answer, &mut on_print).await?
            }
            TurnEvent::OsCall {
                system_sleep: Some(delay),
                ..
            } => {
                sleep(delay).await;
                session
                    .resume(ResumeValue::Return(MontyObject::none()), &mut on_print)
                    .await?
            }
            TurnEvent::OsCall { .. } => {
                if let Some(event) = session.resume_from_mounts(&mut on_print).await? {
                    event
                } else {
                    let call = session
                        .pending_os_call()
                        .ok_or_else(|| PoolError::Protocol("missing OS call after a mount miss".into()))?;
                    let answer = match dispatch_os_call(call) {
                        ExtFunctionResult::Return(value) => ResumeValue::Return(value),
                        ExtFunctionResult::Error(error) => ResumeValue::Error(error),
                        ExtFunctionResult::Future(_) => ResumeValue::Future,
                        ExtFunctionResult::NotFound(_) => ResumeValue::NotFound,
                        ExtFunctionResult::ModuleFile(file) => ResumeValue::ModuleFile(file),
                    };
                    session.resume(answer, &mut on_print).await?
                }
            }
            TurnEvent::NameLookup { .. } => session.resume_name_lookup(None, &mut on_print).await?,
            other => {
                return Err(PoolError::Protocol(
                    format!("unexpected upstream test suspension: {other:?}").into(),
                ));
            }
        };
    }
}

/// Check the suite source, including methods excluded from runtime execution.
pub(crate) fn run_type_check_stdlib(path: &Path) -> Result<(), Box<dyn Error>> {
    let suite = Suite::new(path)?;
    let source = fs::read_to_string(&suite.path)?;
    let path = format!("test/{}", suite.file);
    type_check_nesting_exception(&source, &path, SOURCE_SCAN_THRESHOLD)?;
    let package = if suite.file.ends_with("/__init__.py") {
        Some(suite.module.as_str())
    } else {
        suite.module.rsplit_once('.').map(|(package, _)| package)
    };
    let module_stubs = if suite.file.starts_with("test_json/") {
        vec![ModuleStub::new(
            "test.test_json",
            include_str!("../vendor/cpython/test_json.pyi"),
        )?]
    } else {
        Vec::new()
    };
    let context = TypeCheckContext {
        module_stubs: &module_stubs,
        ..Default::default()
    };
    let mut mounts = suite_mounts()?;
    let mut modules = resolve_import_files(
        &source,
        package,
        SUITE_MOUNT,
        |args| {
            if module_stubs.iter().any(|stub| stub.module() == args.module) {
                None
            } else {
                find_module_type_file(args, |path| mounts.read_module(path))
            }
        },
        |file| type_check_nesting_exception(&file.source, &file.path, SOURCE_SCAN_THRESHOLD),
    )?;
    modules.remove(&suite.module);
    let mut checker = TypeChecker::default();
    let config = TypeCheckingConfig {
        color: false,
        ..Default::default()
    };
    match checker.run_with_imports(&SourceFile::new(&source, &path), &context, &modules, config)? {
        Some(diagnostics) => {
            eprintln!("Type diagnostics for {}:\n{diagnostics}", suite.file);
            Err("upstream suite did not type-check".into())
        }
        None => Ok(()),
    }
}

fn suite_lib() -> &'static Path {
    Path::new(STDLIB_TESTS_DIR)
        .parent()
        .expect("test directory is under Lib")
}

fn suite_mounts() -> Result<MountTable, Box<dyn Error>> {
    let mut mounts = MountTable::new();
    mounts.mount(SUITE_MOUNT, suite_lib(), MountMode::ReadOnly, None)?;
    Ok(mounts)
}

pub(crate) fn run_test_cases_cpython_stdlib(path: &Path) -> Result<(), Box<dyn Error>> {
    let suite = Suite::new(path)?;
    let report: String = suite
        .with_cpython(|runner, path, module| runner.call_method1("run", (STDLIB_TESTS_DIR, path, module))?.extract())?;
    if !report.is_empty() {
        eprint!("{report}");
    }
    Ok(())
}
