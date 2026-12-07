//! Runs vendored suites with native discovery but without shipping `unittest` in Monty.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, PoisonError},
    time::Duration,
};

use monty::type_check_nesting_exception;
use monty_fs::{MountMode, MountTable};
use monty_type_checking::{SourceFile, TypeCheckContext, TypeChecker, resolve_import_files};
use monty_types::{ModuleStub, SOURCE_SCAN_THRESHOLD, TypeCheckingConfig, find_module_type_file};
use pyo3::prelude::*;
use serde::Deserialize;

use crate::{
    CPYTHON_TEST_LOCK, CpythonWatchdog, Expectation, TEST_TIMEOUT, TestConfig, ensure_python_modules_imported,
    format_cpython_exception, import_script, run_monty_case, try_run_mounted_test,
};

pub(crate) const STDLIB_TESTS_DIR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/cpython/work/generated/Lib/test");

/// Virtual import root for the prepared CPython `Lib` tree.
const SUITE_MOUNT: &str = "/mnt";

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

/// Run per-method fixtures and drain the cleanup stack even if setup or cleanup fails.
const MONTY_RUNNER: &str = r"

def _monty_run_unittest(cls, method):
    case = cls(method)
    try:
        case.setUp()
        try:
            getattr(case, method)()
        finally:
            case.tearDown()
    finally:
        cleanup_error = None
        while case._cleanups:
            function, args, kwargs = case._cleanups.pop()
            try:
                function(*args, **kwargs)
            except BaseException as exc:
                if cleanup_error is None:
                    cleanup_error = exc
        if cleanup_error is not None:
            raise cleanup_error

";

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Manifest {
    suites: BTreeMap<String, SuitePolicy>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SuitePolicy {
    /// Use this instead of method exclusions if Monty cannot load the suite.
    skip: Option<String>,
    exclude: BTreeMap<String, String>,
}

static MANIFEST: LazyLock<Result<Manifest, String>> = LazyLock::new(|| {
    let manifest: Manifest =
        toml::from_str(include_str!("../vendor/cpython/skips.toml")).map_err(|err| format!("skips.toml: {err}"))?;
    for (file, policy) in &manifest.suites {
        if !SUITES.contains(file) {
            return Err(format!("skips.toml: suite {file} is not enabled in vendor.toml"));
        }
        if policy.skip.is_some() && !policy.exclude.is_empty() {
            return Err(format!("skips.toml: {file} cannot combine 'skip' with 'exclude'"));
        }
        if policy
            .skip
            .iter()
            .chain(policy.exclude.values())
            .any(|reason| reason.trim().is_empty())
        {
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
    if let Some(reason) = policy.and_then(|policy| policy.skip.as_ref()) {
        eprintln!("Monty excluded suite {}: {reason}", suite.module);
        return Ok(());
    }

    let cases: Vec<(String, String, String)> = suite.with_cpython(|runner, path, module| {
        runner
            .call_method1("discover", (STDLIB_TESTS_DIR, path, module))?
            .extract()
    })?;
    let calls = monty_test_calls(&suite.module, &cases, policy)?;
    let code = format!("import {} as _monty_suite\n{MONTY_RUNNER}{calls}", suite.module);
    let mut mounts = suite_mounts()?;
    let timeout = if suite.file == "test_json/test_unicode.py" {
        // test_unicode_decode performs 55,295 JSON decodes and can exceed 15 seconds in debug builds.
        TEST_TIMEOUT.max(Duration::from_secs(30))
    } else {
        TEST_TIMEOUT
    };
    run_monty_case(&suite.path, false, timeout, move |path| {
        try_run_mounted_test(
            path,
            &code,
            &Expectation::NoException,
            &TestConfig::default(),
            &mut mounts,
        )
    })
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

/// Mounts the same prepared `Lib` tree for execution and type checking.
fn suite_mounts() -> Result<MountTable, Box<dyn Error>> {
    let lib = Path::new(STDLIB_TESTS_DIR)
        .parent()
        .expect("test directory is under Lib");
    let mut mounts = MountTable::new();
    mounts.mount(SUITE_MOUNT, lib, MountMode::ReadOnly, None)?;
    Ok(mounts)
}

/// Render calls for the selected tests and reject stale exclusions or an empty selection.
fn monty_test_calls(
    module: &str,
    cases: &[(String, String, String)],
    policy: Option<&SuitePolicy>,
) -> Result<String, Box<dyn Error>> {
    let mut discovered = BTreeSet::new();
    let mut calls = String::new();
    for (id, class, method) in cases {
        if !discovered.insert(id) {
            return Err(format!("{module}: unittest discovered {id} twice").into());
        }
        if let Some(reason) = policy.and_then(|policy| policy.exclude.get(id)) {
            eprintln!("Monty excluded test {id}: {reason}");
        } else {
            writeln!(calls, "_monty_run_unittest(_monty_suite.{class}, '{method}')")?;
        }
    }
    if let Some(policy) = policy {
        for id in policy.exclude.keys() {
            if !discovered.contains(id) {
                return Err(format!("skips.toml: {module} did not discover {id}").into());
            }
        }
    }
    if calls.is_empty() {
        Err(format!("{module}: no tests selected on Monty").into())
    } else {
        Ok(calls)
    }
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
