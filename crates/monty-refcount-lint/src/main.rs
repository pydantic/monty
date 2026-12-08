mod lint_cli;

use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    process::ExitCode,
};

use monty_refcount_lint::{BodyKind, Finding, Mir, ScanMode, audit_findings, scalar_reachability, scan};

const USAGE: &str = "usage: monty-refcount-lint <mir> [--layout | --flow | --flow-layout | --audit <policy> <source-dir> <findings.json> | --scan-{drops,vm,discards,whole,combined} <policy> [--include-unwind]]";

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
    let args: Vec<_> = env::args_os().skip(1).collect();
    let diagnostic = args.get(1).and_then(|flag| flag.to_str()).is_some_and(|flag| {
        matches!(
            flag,
            "--layout"
                | "--flow"
                | "--flow-layout"
                | "--audit"
                | "--scan-drops"
                | "--scan-vm"
                | "--scan-discards"
                | "--scan-whole"
                | "--scan-combined"
        )
    });
    if !diagnostic {
        return lint_cli::run(args);
    }
    let mut args = args.into_iter();
    let path = args.next().ok_or(USAGE)?;
    let mode = args.next();
    let source = fs::read_to_string(path)?;
    let mir = Mir::parse(&source)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if mode.as_deref().is_some_and(|flag| flag == "--audit") {
        let policy = args.next().ok_or(USAGE)?;
        let source_root = args.next().ok_or(USAGE)?;
        let findings = args.next().ok_or(USAGE)?;
        if args.next().is_some() {
            return Err(USAGE.into());
        }
        let findings: Vec<Finding> = serde_json::from_slice(&fs::read(findings)?)?;
        let result = audit_findings(&mir, &findings, &fs::read_to_string(policy)?, source_root.as_ref())?;
        serde_json::to_writer(&mut out, &result.entries)?;
        writeln!(out)?;
        out.flush()?;
        if let Some(error) = result.validation_error {
            return Err(error.into());
        }
        return Ok(if result.entries.iter().any(|entry| entry.ignore_reason.is_none()) {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    let mode = mode
        .as_ref()
        .and_then(|flag| flag.to_str())
        .or_else(|| mode.is_none().then_some(""));
    if let Some(scan_mode) = match mode {
        Some("--scan-drops") => Some(ScanMode::Drops),
        Some("--scan-vm") => Some(ScanMode::VmTransfers),
        Some("--scan-discards") => Some(ScanMode::ExplicitDiscards),
        Some("--scan-whole") => Some(ScanMode::WholeCrate),
        Some("--scan-combined") => Some(ScanMode::Combined),
        _ => None,
    } {
        let policy = fs::read_to_string(args.next().ok_or(USAGE)?)?;
        let unwind = match args.next() {
            None => false,
            Some(flag) if flag == "--include-unwind" && args.next().is_none() => true,
            _ => return Err(USAGE.into()),
        };
        let findings = scan(&mir, &policy, scan_mode, unwind)?;
        serde_json::to_writer(&mut out, &findings)?;
        writeln!(out)?;
        out.flush()?;
        return Ok(if findings.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    match mode {
        Some("") => writeln!(
            out,
            "indexed {} bodies, {} blocks, {} locals, {} statements, {} edges, {} calls, {} operands",
            mir.bodies.len(),
            mir.blocks.len(),
            mir.locals.len(),
            mir.statements.len(),
            mir.edges.len(),
            mir.calls.len(),
            mir.operands.len()
        )?,
        Some("--layout") => write_layout(&mir, &mut out)?,
        Some("--flow") => write_flow(&mir, &mut out, false)?,
        Some("--flow-layout") => write_flow(&mir, &mut out, true)?,
        _ => return Err(USAGE.into()),
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

fn write_flow(mir: &Mir<'_>, out: &mut impl Write, layout: bool) -> io::Result<()> {
    let mut unsupported = 0;
    let mut reachable = 0;
    for body in &mir.bodies {
        let result = scalar_reachability(mir, body);
        if let Some(blocks) = &result {
            reachable += blocks.len();
        } else {
            unsupported += 1;
        }
        if layout {
            write!(out, "{}", body.lines.start)?;
            if let Some(blocks) = result {
                for block in blocks {
                    write!(out, "\t{block}")?;
                }
                writeln!(out)?;
            } else {
                writeln!(out, "\t-")?;
            }
        }
    }
    if !layout {
        writeln!(
            out,
            "scalar flow: {reachable} reachable blocks in {} bodies, {unsupported} unsupported bodies",
            mir.bodies.len() - unsupported,
        )?;
    }
    Ok(())
}

fn write_layout(mir: &Mir<'_>, out: &mut impl Write) -> io::Result<()> {
    for body in &mir.bodies {
        let kind = match body.kind {
            BodyKind::Function { ctfe: false, .. } => "fn",
            BodyKind::Function { ctfe: true, .. } => "ctfe",
            BodyKind::Constant => "const",
            BodyKind::Static => "static",
        };
        writeln!(out, "{kind}\t{}\t{}\t{}", body.lines.start, body.lines.end, body.header)?;
        for block in &mir.blocks[body.blocks.clone()] {
            writeln!(
                out,
                "bb\t{}\t{}\t{}\t{}\t{}",
                block.number,
                block.cleanup,
                block.lines.start,
                block.lines.end,
                block.statements.len()
            )?;
        }
    }
    Ok(())
}
