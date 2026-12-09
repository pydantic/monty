use std::{
    collections::HashMap,
    error::Error,
    fmt::{self, Write as _},
    fs, io,
    io::Write,
    mem,
    path::{Path, PathBuf},
};

use super::Mir;

/// An unfiltered ownership finding, identified by its original MIR coordinates.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub function: String,
    pub block: String,
    pub operation: String,
    pub place: String,
    pub ty: String,
    /// A derive visitor eligible for detached-origin analysis.
    pub snapshot: bool,
    /// Proven detached by the analysis; not a waiver for explicit discards.
    pub detached: bool,
}

#[derive(Debug)]
struct AuditError(String);

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for AuditError {}

/// Print unwaived findings and a summary. Returns true if any findings block the gate.
pub fn report_findings(
    mir: &Mir<'_>,
    findings: &[Finding],
    mir_path: &Path,
    source_root: &Path,
    out: &mut impl Write,
    color: bool,
) -> Result<bool, Box<dyn Error>> {
    let mut policy = IgnorePolicy::load(source_root)?;
    let findings: Vec<_> = findings
        .iter()
        .filter(|f| !(f.snapshot && f.detached) || explicit_discard(&f.operation))
        .collect();
    let indices = policy.match_findings(mir, &findings);
    let (mut blocking, mut ignored, mut allowed) = (0, 0, 0);
    let mut sources = HashMap::new();
    for (finding, index) in findings.into_iter().zip(indices) {
        if index.is_some_and(|i| policy.ignores[i].matches == policy.ignores[i].expected) {
            if explicit_discard(&finding.operation) {
                allowed += 1;
            } else {
                ignored += 1;
            }
            continue;
        }
        blocking += 1;
        let span = mir.source_span(finding.line).and_then(SourceSpan::parse);
        let location = span.as_ref().map_or_else(
            || {
                format!(
                    "{}:{} (MIR; source location unavailable)",
                    mir_path.display(),
                    finding.line
                )
            },
            SourceSpan::location,
        );
        write_diagnostic(out, finding, &location, span, &mut sources, color)?;
    }
    writeln!(out, "{blocking} blocking; {ignored} ignored; {allowed} allowed")?;
    out.flush()?;
    policy.validate()?;
    Ok(blocking != 0)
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

struct Ignore {
    operation: String,
    ty: String,
    location: String,
    expected: usize,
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
        let mut source = text.lines().map(str::trim).enumerate().peekable();
        while let Some((index, text)) = source.next() {
            let line = index + 1;
            if text.starts_with("// drop-lint:") {
                let location = format!("{}:{line}", path.display());
                let ((expected, operation, ty), reason) = text
                    .strip_prefix("// drop-lint: ")
                    .and_then(|directive| {
                        [" -- ", " — "]
                            .into_iter()
                            .filter_map(|separator| {
                                directive
                                    .split_once(separator)
                                    .or_else(|| directive.strip_suffix(separator.trim_end()).map(|selector| (selector, "")))
                            })
                            .min_by_key(|(selector, _)| selector.len())
                    })
                    .and_then(|(selector, reason)| Some((annotation_selector(selector)?, reason)))
                    .ok_or_else(|| {
                        AuditError(format!(
                            "{location}: expected `ignore [count] <drop|call|transfer>` or `allow <explicit discard>` followed by `<type> -- <reason>`"
                        ))
                    })?;
                let mut has_reason = !reason.trim().is_empty();
                while let Some((_, continuation)) =
                    source.next_if(|(_, text)| text.starts_with("// ") && !text.starts_with("// drop-lint:"))
                {
                    has_reason |= !continuation[3..].trim().is_empty();
                }
                if !has_reason {
                    return Err(AuditError(format!("{location}: missing drop-lint ignore reason")));
                }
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
                    expected,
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

    /// Count every match before suppressing any findings.
    fn match_findings(&mut self, mir: &Mir<'_>, findings: &[&Finding]) -> Vec<Option<usize>> {
        findings
            .iter()
            .map(|finding| {
                let operation = match finding.operation.as_str() {
                    "drop" => "drop",
                    "unmodeled ownership transfer" => "transfer",
                    operation if operation.starts_with("unmodeled call ") => "call",
                    operation if explicit_discard(operation) => operation,
                    _ => return None,
                };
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

    fn validate(&self) -> Result<(), AuditError> {
        let mut invalid = self
            .ignores
            .iter()
            .filter(|entry| entry.matches != entry.expected)
            .peekable();
        if invalid.peek().is_none() {
            return Ok(());
        }
        let mut message = String::from("refcount ignore policy is out of date (ignore counts must match exactly):");
        for entry in invalid {
            let problem = if entry.expected != 1 {
                format!("ignore expected {} findings, matched {}", entry.expected, entry.matches)
            } else if entry.matches == 0 {
                "stale ignore: no finding matched".to_owned()
            } else {
                format!("ambiguous ignore: {} findings matched", entry.matches)
            };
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

/// Discards require a single exact match; ordinary ignores may specify a count.
fn annotation_selector(selector: &str) -> Option<(usize, &str, &str)> {
    if let Some(discard) = selector.strip_prefix("allow ") {
        let (operation, ty) = discard.split_once(' ')?;
        return (explicit_discard(operation) && !ty.trim().is_empty()).then_some((1, operation, ty));
    }
    let (first, rest) = selector.strip_prefix("ignore ")?.split_once(' ')?;
    let (expected, operation, ty) = if first.starts_with(|ch: char| ch.is_ascii_digit()) {
        let (operation, ty) = rest.split_once(' ')?;
        (first.parse().ok()?, operation, ty)
    } else {
        (1, first, rest)
    };
    (expected > 0 && matches!(operation, "drop" | "call" | "transfer") && !ty.trim().is_empty())
        .then_some((expected, operation, ty))
}

fn source_paths(root: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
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
