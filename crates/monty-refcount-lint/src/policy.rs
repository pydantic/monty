use std::{
    collections::HashMap,
    error::Error,
    fmt::{self, Write as _},
    fs, io,
    io::Write,
    mem,
    path::{Path, PathBuf},
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::Mir;

/// An unfiltered ownership finding, identified by its original MIR coordinates.
#[derive(Debug, Deserialize, Serialize)]
pub struct Finding {
    pub line: usize,
    pub function: String,
    pub block: String,
    pub operation: String,
    pub place: String,
    pub ty: String,
    /// Also flagged by the dedicated VM ownership rules.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vm_exception: bool,
    /// A derive visitor eligible for detached-origin analysis.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot: bool,
    /// Proven detached by the analysis; not a waiver for explicit discards.
    #[serde(default)]
    pub detached: bool,
}

/// The source ignore applied to a finding, if any.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ReportEntry {
    pub ignore_reason: Option<String>,
}

/// The ordered results and the exact-match policy error, if any.
#[derive(Debug)]
pub struct Audit {
    pub entries: Vec<ReportEntry>,
    pub validation_error: Option<AuditError>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct AuditError(String);

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for AuditError {}

/// Apply audited discard exceptions and source annotations.
/// No whole-crate ignore can waive an explicit discard. This does not discover findings.
pub fn audit_findings(
    mir: &Mir<'_>,
    findings: &[Finding],
    policy: &str,
    source_root: &Path,
) -> Result<Audit, AuditError> {
    let policy = FindingPolicy::parse(policy)?;
    let mut ignores = IgnorePolicy::load(source_root)?;
    let mut findings = filter_discard_exceptions(findings, &policy.discard_exceptions)?;
    findings.retain(|finding| !finding.detached || explicit_discard(&finding.operation));
    let indices = ignores.match_findings(mir, &findings);
    let entries = indices
        .into_iter()
        .map(|index| ReportEntry {
            ignore_reason: ignores.reason(index).map(str::to_owned),
        })
        .collect();
    Ok(Audit {
        entries,
        validation_error: ignores.validate(false).err(),
    })
}

/// Render the same three finding streams used by the command-line lint.
pub struct Reports<'a> {
    pub mir_path: &'a Path,
    pub color: bool,
    pub color_policy_errors: bool,
    pub source_root: &'a Path,
    pub function: Option<&'a Regex>,
    pub stdout: &'a mut dyn Write,
    pub ignored: Option<&'a mut dyn Write>,
    pub detached: Option<&'a mut dyn Write>,
    pub details: Option<&'a mut dyn Write>,
}

/// Apply the active exact-match gates and emit their diagnostics.
pub fn report_findings(
    mir: &Mir<'_>,
    findings: &[Finding],
    policy_text: Option<&str>,
    check_discards: bool,
    mut reports: Reports<'_>,
) -> Result<bool, Box<dyn Error>> {
    let policy = FindingPolicy::parse(policy_text.unwrap_or(""))?;
    let mut ignores = reports
        .ignored
        .is_some()
        .then(|| IgnorePolicy::load(reports.source_root))
        .transpose()?;
    let findings = if check_discards {
        filter_discard_exceptions(findings, &policy.discard_exceptions)?
    } else {
        findings.iter().collect()
    };
    let indices = ignores.as_mut().map(|ignores| ignores.match_findings(mir, &findings));
    let mut found = false;
    let mut sources = HashMap::new();
    for (index, finding) in findings.into_iter().enumerate() {
        if reports
            .function
            .is_some_and(|function| !function.is_match(&finding.function))
        {
            continue;
        }
        let snapshot = finding.snapshot && !explicit_discard(&finding.operation);
        if snapshot && finding.detached {
            continue;
        }
        let qualifier = if finding.operation.starts_with("unmodeled") {
            ""
        } else {
            "possible context-free "
        };
        let span = mir.source_span(finding.line).and_then(SourceSpan::parse);
        let location = span.as_ref().map_or_else(
            || {
                format!(
                    "{}:{} (MIR; source location unavailable)",
                    reports.mir_path.display(),
                    finding.line
                )
            },
            SourceSpan::location,
        );
        let check = if finding.vm_exception { " [VM exception]" } else { "" };
        let text = format!(
            "{location}: {} ({}; MIR line {}): {qualifier}{} of {}: {}{check}",
            finding.function, finding.block, finding.line, finding.operation, finding.place, finding.ty
        );
        if let Some(ignores) = &ignores
            && let Some(indices) = &indices
            && let Some(report) = reports.ignored.as_deref_mut()
            && let Some(reason) = ignores.reason(indices[index])
        {
            writeln!(report, "{text} [{reason}]")?;
            continue;
        }
        if snapshot && let Some(report) = reports.detached.as_deref_mut() {
            writeln!(report, "{text}")?;
        } else if let Some(details) = reports.details.as_deref_mut() {
            writeln!(details, "{text}")?;
        }
        write_diagnostic(reports.stdout, finding, &location, span, &mut sources, reports.color)?;
        found = true;
    }
    if let Some(report) = reports.ignored {
        report.flush()?;
    }
    if let Some(report) = reports.detached {
        report.flush()?;
    }
    if let Some(report) = reports.details {
        report.flush()?;
    }
    reports.stdout.flush()?;
    if let Some(ignores) = ignores {
        ignores.validate(reports.color_policy_errors)?;
    }
    Ok(found)
}

struct SourceSpan<'a> {
    path: &'a str,
    line: usize,
    column: usize,
    end_column: Option<usize>,
}

impl<'a> SourceSpan<'a> {
    fn parse(span: &'a str) -> Option<Self> {
        let (start, end) = span.rsplit_once(": ")?;
        let (start, column) = start.rsplit_once(':')?;
        let (path, line) = start.rsplit_once(':')?;
        let (end_line, end_column) = end.split_once(':')?;
        let line = line.parse().ok()?;
        Some(Self {
            path,
            line,
            column: column.parse().ok()?,
            end_column: (end_line.parse() == Ok(line))
                .then(|| end_column.parse().ok())
                .flatten(),
        })
    }

    fn location(&self) -> String {
        format!("{}:{}:{}", self.path, self.line, self.column)
    }

    fn write_excerpt(&self, out: &mut dyn Write, source: &str, color: bool) -> io::Result<()> {
        let Some(line) = self.line.checked_sub(1).and_then(|index| source.lines().nth(index)) else {
            return Ok(());
        };
        let Some(start) = self.column.checked_sub(1) else {
            return Ok(());
        };
        let len = line.chars().count();
        if start > len {
            return Ok(());
        }
        let end = self.end_column.map_or(len, |end| end.saturating_sub(1).min(len));
        let marker = style(&"^".repeat(end.saturating_sub(start).max(1)), "1;31", color);
        let padding: String = line
            .chars()
            .take(start)
            .map(|ch| if ch == '\t' { '\t' } else { ' ' })
            .collect();
        let width = self.line.to_string().len();
        writeln!(
            out,
            "{:width$} |\n{} | {line}\n{:width$} | {padding}{marker}",
            "", self.line, ""
        )
    }
}

fn style(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

/// Render a source-first finding without inferring what construct produced a MIR drop.
fn write_diagnostic<'a>(
    out: &mut dyn Write,
    finding: &Finding,
    location: &str,
    span: Option<SourceSpan<'a>>,
    sources: &mut HashMap<&'a str, Option<String>>,
    color: bool,
) -> io::Result<()> {
    let ty = finding
        .ty
        .replace("std::option::Option", "Option")
        .replace("value::Value", "Value");
    let operation = finding.operation.as_str();
    let message = if operation == "drop" {
        format!("`{ty}` may be dropped without `drop_with`")
    } else if operation.starts_with("unmodeled call ") {
        format!("cannot verify that this call handles ownership of `{ty}`")
    } else if operation.starts_with("unmodeled") {
        format!("cannot verify ownership transfer of `{ty}`")
    } else {
        format!("`{operation}` may discard `{ty}` without `drop_with`")
    };
    let label = style("error[refcount]", "1;31", color);
    let arrow = style("-->", "1;34", color);
    writeln!(out, "{label}: {message}\n  {arrow} {location}")?;
    if let Some(span) = span
        && let Some(source) = sources
            .entry(span.path)
            .or_insert_with(|| fs::read_to_string(span.path).ok())
    {
        span.write_excerpt(out, source, color)?;
    }
    writeln!(out)
}

#[derive(Deserialize)]
struct FindingPolicy {
    finding_ignores: Option<toml::Value>,
    #[serde(default)]
    discard_exceptions: Vec<PolicyDiscard>,
}

impl FindingPolicy {
    fn parse(text: &str) -> Result<Self, AuditError> {
        let policy: Self = toml::from_str(text).map_err(|error| AuditError(error.to_string()))?;
        if policy.finding_ignores.is_some() {
            Err(AuditError(
                "TOML finding_ignores are no longer supported; audit findings in Rust source".to_owned(),
            ))
        } else {
            Ok(policy)
        }
    }
}

#[derive(Deserialize)]
struct PolicyDiscard {
    function: String,
    operation: String,
    #[serde(rename = "type")]
    ty: String,
    reason: String,
}

fn filter_discard_exceptions<'a>(
    findings: &'a [Finding],
    exceptions: &[PolicyDiscard],
) -> Result<Vec<&'a Finding>, AuditError> {
    let compile = |pattern| Regex::new(&format!(r"\A(?:{pattern})\z")).map_err(|error| AuditError(error.to_string()));
    let matchers: Vec<_> = exceptions
        .iter()
        .map(|entry| {
            if !explicit_discard(&entry.operation) || entry.reason.trim().is_empty() {
                return Err(AuditError(format!("invalid discard exception for {}", entry.function)));
            }
            Ok((entry.operation.as_str(), compile(&entry.function)?, compile(&entry.ty)?))
        })
        .collect::<Result<_, _>>()?;
    let mut matched = vec![false; exceptions.len()];
    let mut remaining = Vec::with_capacity(findings.len());
    for finding in findings {
        let mut matches = matchers.iter().enumerate().filter(|(_, (operation, function, ty))| {
            *operation == finding.operation && function.is_match(&finding.function) && ty.is_match(&finding.ty)
        });
        if let Some((index, _)) = matches.next() {
            if matched[index] || matches.next().is_some() {
                return Err(AuditError(format!(
                    "ambiguous discard exception for {}:{}",
                    finding.function, finding.line
                )));
            }
            matched[index] = true;
        } else {
            remaining.push(finding);
        }
    }
    if let Some((exception, _)) = exceptions.iter().zip(matched).find(|(_, matched)| !matched) {
        return Err(AuditError(format!(
            "unused discard exception for {}: {}",
            exception.function, exception.reason
        )));
    }
    Ok(remaining)
}

struct Ignore {
    operation: String,
    ty: String,
    location: String,
    reason: String,
    matches: usize,
}

#[derive(Default)]
struct IgnorePolicy {
    ignores: Vec<Ignore>,
    index: HashMap<PathBuf, HashMap<usize, Vec<usize>>>,
}

impl IgnorePolicy {
    fn load(root: &Path) -> Result<Self, AuditError> {
        let mut result = Self::default();
        let mut paths = Vec::new();
        source_paths(root, &mut paths).map_err(|error| AuditError(format!("{}: {error}", root.display())))?;
        paths.sort_unstable();
        for path in paths {
            result.load_source(&path)?;
        }
        Ok(result)
    }

    fn load_source(&mut self, path: &Path) -> Result<(), AuditError> {
        let io_error = |error| AuditError(format!("{}: {error}", path.display()));
        let text = fs::read_to_string(path).map_err(io_error)?;
        if !text.contains("// drop-lint:") {
            return Ok(());
        }
        let lines = self.index.entry(path.canonicalize().map_err(io_error)?).or_default();
        let mut pending = Vec::new();
        for (index, text) in text.lines().enumerate() {
            let text = text.trim();
            let line = index + 1;
            if text.starts_with("// drop-lint:") {
                let location = format!("{}:{line}", path.display());
                let ((operation, ty), reason) = text
                    .strip_prefix("// drop-lint: ignore ")
                    .and_then(|directive| directive.split_once(" — "))
                    .and_then(|(selector, reason)| Some((selector.split_once(' ')?, reason)))
                    .filter(|((operation, ty), reason)| {
                        matches!(*operation, "drop" | "call" | "transfer")
                            && !ty.trim().is_empty()
                            && !reason.trim().is_empty()
                    })
                    .ok_or_else(|| {
                        AuditError(format!(
                            "{location}: expected `// drop-lint: ignore <drop|call|transfer> <type> — <reason>`"
                        ))
                    })?;
                if pending.iter().any(|&index: &usize| {
                    let prior = &self.ignores[index];
                    prior.operation == operation && prior.ty == ty
                }) {
                    return Err(AuditError(format!(
                        "{location}: duplicate drop-lint annotation for {operation} {ty}"
                    )));
                }
                pending.push(self.ignores.len());
                self.ignores.push(Ignore {
                    operation: operation.to_owned(),
                    ty: ty.to_owned(),
                    location,
                    reason: reason.to_owned(),
                    matches: 0,
                });
            } else if !pending.is_empty() {
                if text.is_empty() || text.starts_with("//") {
                    pending.clear();
                } else {
                    lines.insert(line, mem::take(&mut pending));
                }
            }
        }
        Ok(())
    }

    /// Count all candidates before granting a waiver: ambiguity suppresses nothing.
    fn match_findings(&mut self, mir: &Mir<'_>, findings: &[&Finding]) -> Vec<Option<usize>> {
        findings
            .iter()
            .map(|finding| {
                if finding.vm_exception {
                    return None;
                }
                let operation = match finding.operation.as_str() {
                    "drop" => "drop",
                    "unmodeled ownership transfer" => "transfer",
                    operation if operation.starts_with("unmodeled call ") => "call",
                    _ => return None,
                };
                if finding.snapshot && finding.detached {
                    return None;
                }
                let span = SourceSpan::parse(mir.source_span(finding.line)?)?;
                let path = Path::new(span.path).canonicalize().ok()?;
                let index = self.index.get(&path)?.get(&span.line)?.iter().copied().find(|&index| {
                    let entry = &self.ignores[index];
                    entry.operation == operation && entry.ty == finding.ty
                })?;
                self.ignores[index].matches += 1;
                Some(index)
            })
            .collect()
    }

    fn reason(&self, index: Option<usize>) -> Option<&str> {
        let entry = &self.ignores[index?];
        (entry.matches == 1).then_some(entry.reason.as_str())
    }

    fn validate(&self, color: bool) -> Result<(), AuditError> {
        let mut invalid = self.ignores.iter().filter(|entry| entry.matches != 1).peekable();
        if invalid.peek().is_none() {
            return Ok(());
        }
        let mut message =
            String::from("refcount ignore policy is out of date (each ignore must cover exactly one finding):");
        for entry in invalid {
            let problem = if entry.matches == 0 {
                "stale ignore: no finding matched".to_owned()
            } else {
                format!("ambiguous ignore: {} findings matched", entry.matches)
            };
            let problem = style(&problem, "1;33", color);
            write!(
                message,
                "\n  {problem}: {} ({} {})",
                entry.location, entry.operation, entry.ty
            )
            .expect("writing a string is infallible");
        }
        Err(AuditError(message))
    }
}

fn source_paths(root: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            source_paths(&entry.path(), paths)?;
        } else if entry.path().extension().is_some_and(|suffix| suffix == "rs") {
            paths.push(entry.path());
        }
    }
    Ok(())
}

pub(super) fn explicit_discard(operation: &str) -> bool {
    matches!(
        operation,
        "std::mem::drop"
            | "std::mem::forget"
            | "Result::ok"
            | "Result::err"
            | "Option::filter"
            | "Option::insert"
            | "Option::unwrap_or"
            | "Option::map_or"
            | "bool::then_some"
    ) || matches!(
        operation.split_once("::"),
        Some(("Vec" | "VecDeque", "clear" | "truncate" | "retain" | "retain_mut"))
    )
}
