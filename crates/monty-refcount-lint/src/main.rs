use std::{
    env,
    error::Error,
    fs,
    io::{self, IsTerminal},
    path::Path,
    process::ExitCode,
};

use monty_refcount_lint::{Mir, ScanMode, report_findings, scan_checked};

const USAGE: &str = "usage: monty-refcount-lint <mir>";

fn main() -> ExitCode {
    match run() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let path = args.next().filter(|_| args.next().is_none()).ok_or(USAGE)?;
    if path == "--help" || path == "-h" {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let path = Path::new(&path);
    let source = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mir = Mir::parse(&source)?;
    let policy = include_str!("../../../scripts/vm_exception_refcounts.toml");
    let (findings, policy_errors) = scan_checked(&mir, policy, ScanMode::WholeCrate, false)?;
    let mut stdout = io::stdout().lock();
    let color = stdout.is_terminal()
        && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
        && env::var_os("TERM").is_none_or(|value| value != "dumb");
    report_findings(
        &mir,
        &findings,
        &policy_errors,
        path,
        Path::new("crates/monty/src"),
        &mut stdout,
        color,
    )
}
