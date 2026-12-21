use std::{
    fs,
    path::{MAIN_SEPARATOR, Path, PathBuf},
    process::{Command, ExitCode},
    sync::LazyLock,
};

use monty_refcount_lint::{AdapterProbes, Finding, Mir, ScanMode, report_findings, scan_with_probes_in};
use regex::Regex;
use tempfile::TempDir;

static IMPL_LOCATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<impl at [^>]+>").unwrap());
static PROBES: LazyLock<AdapterProbes> = LazyLock::new(|| {
    AdapterProbes::from_mir(&Mir::parse(include_str!("../fixtures/std_adapters.mir")).unwrap()).unwrap()
});

pub struct Fixture {
    pub dir: TempDir,
    pub root: PathBuf,
    pub mir: String,
}

impl Fixture {
    pub fn new(program: &str) -> Self {
        Self::with_files(&[("lib.rs", program)])
    }

    pub fn with_files(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("crates/monty/src");
        fs::create_dir_all(&root).unwrap();
        for (path, program) in files {
            fs::write(root.join(path), program).unwrap();
        }
        let mir = emit(&root.join("lib.rs"), &dir.path().join("input.mir"));
        Self { dir, root, mir }
    }

    pub fn scan(&self, text: &str, policy: &str, mode: ScanMode, unwind: bool) -> (Vec<Finding>, Vec<String>) {
        scan_with_probes_in(&Mir::parse(text).unwrap(), policy, mode, unwind, &self.root, &PROBES).unwrap()
    }

    pub fn findings(&self, policy: &str) -> String {
        self.describe(&self.mir, policy, ScanMode::WholeCrate, false)
    }

    pub fn describe(&self, text: &str, policy: &str, mode: ScanMode, unwind: bool) -> String {
        let mir = Mir::parse(text).unwrap();
        let (findings, errors) = scan_with_probes_in(&mir, policy, mode, unwind, &self.root, &PROBES).unwrap();
        let root = format!("{}{MAIN_SEPARATOR}", self.root.display());
        let mut rows = findings
            .iter()
            .map(|f| {
                let function = IMPL_LOCATION.replace_all(&f.function, "<impl>");
                let site = mir.source_span(f.line).and_then(|span| {
                    let (start, _) = span.rsplit_once(": ")?;
                    let (path_line, column) = start.rsplit_once(':')?;
                    let (path, line) = path_line.rsplit_once(':')?;
                    let path = Path::new(path).strip_prefix(&self.root).ok()?.file_name()?.to_str()?;
                    Some((path, line.parse::<usize>().ok()?, column.parse::<usize>().ok()?))
                });
                let unknown = f
                    .unknown_type
                    .as_ref()
                    .map_or_else(String::new, |ty| format!("; unknown {ty}"));
                let origin = if f.detached {
                    "; detached"
                } else if f.snapshot {
                    "; snapshot"
                } else {
                    ""
                };
                (
                    site,
                    format!("{function}: {} ({}){unknown}{origin}", f.operation, f.ty).replace(&root, "src/"),
                )
            })
            .collect::<Vec<_>>();
        rows.sort_unstable();
        rows.into_iter()
            .map(|(site, message)| match site {
                Some((file, line, column)) => format!("{file}:{line}:{column} {message}"),
                None => format!("<no source> {message}"),
            })
            .chain(errors)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn report(&self, findings: &[Finding], errors: &[String]) -> (String, ExitCode) {
        let mir = Mir::parse(&self.mir).unwrap();
        let mut output = Vec::new();
        let code = report_findings(
            &mir,
            findings,
            errors,
            Path::new("input.mir"),
            &self.root,
            &mut output,
            false,
        )
        .unwrap();
        let prefix = format!("{}{MAIN_SEPARATOR}", self.root.display());
        (String::from_utf8(output).unwrap().replace(&prefix, "src/"), code)
    }
}

fn emit(source: &Path, output: &Path) -> String {
    let nightly = include_str!("../../../../Makefile")
        .lines()
        .find_map(|line| line.strip_prefix("REFCOUNT_NIGHTLY := "))
        .unwrap();
    let result = Command::new("rustc")
        .arg(format!("+{nightly}"))
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "-Cpanic=unwind",
            "-Awarnings",
            "-Zmir-include-spans=yes",
            "--emit=mir",
            "-o",
        ])
        .arg(output)
        .arg(source)
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    fs::read_to_string(output).unwrap()
}
