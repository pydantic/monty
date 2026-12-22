use std::{
    collections::HashMap,
    error::Error,
    fmt, fs, io,
    io::Write,
    mem,
    path::{Path, PathBuf},
    process::ExitCode,
};

use super::{Body, Mir, syntax::fields, types::signature};

/// An unfiltered ownership finding, identified by its original MIR coordinates.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Finding {
    pub line: usize,
    pub function: String,
    pub block: String,
    pub operation: String,
    pub place: String,
    pub ty: String,
    /// The payload for which the operation lacks a plain-type proof, if known.
    pub unknown_type: Option<String>,
    /// A derive visitor eligible for detached-origin analysis.
    pub snapshot: bool,
    /// Proven detached by the analysis; not a waiver for explicit discards.
    pub detached: bool,
}

impl Finding {
    /// Specializations can explain a site differently without adding another occurrence.
    pub(super) fn site_key(&self) -> (usize, &str, &str, &str, bool, bool) {
        (
            self.line,
            &self.operation,
            &self.place,
            &self.ty,
            self.snapshot,
            self.detached,
        )
    }
}

#[derive(Debug)]
struct AuditError(String);

impl fmt::Display for AuditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for AuditError {}

/// Print diagnostics and the summary. Invalid annotations take exit code 2 over ordinary findings (1).
pub fn report_findings(
    mir: &Mir<'_>,
    findings: &[Finding],
    policy_errors: &[String],
    mir_path: &Path,
    source_root: &Path,
    out: &mut impl Write,
    color: bool,
) -> Result<ExitCode, Box<dyn Error>> {
    let mut policy = IgnorePolicy::load(source_root)?;
    let findings: Vec<_> = findings
        .iter()
        .filter(|f| !(f.snapshot && f.detached) || explicit_discard(&f.operation))
        .collect();
    let locations: Vec<_> = findings
        .iter()
        .map(|finding| {
            let span = finding_span(mir, finding);
            let site = span.as_ref().and_then(|span| AnnotationSite::new(span, finding));
            (span, site)
        })
        .collect();
    let mut counts = HashMap::new();
    for site in locations.iter().filter_map(|(_, site)| site.as_ref()) {
        *counts.entry(site).or_insert(0) += 1;
    }
    let (mut blocking, mut ignored, mut allowed) = (0, 0, 0);
    let mut sources = HashMap::new();
    for (finding, (span, site)) in findings.into_iter().zip(&locations) {
        if site.as_ref().is_some_and(|site| policy.suppresses(site, counts[site])) {
            if explicit_discard(&finding.operation) {
                allowed += 1;
            } else {
                ignored += 1;
            }
            continue;
        }
        blocking += 1;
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
        write_diagnostic(
            out,
            &finding_message(mir, finding),
            &location,
            span.as_ref(),
            &mut sources,
            color,
        )?;
        if let Some(unknown) = &finding.unknown_type {
            writeln!(out, "note: ownership of `{unknown}` is unknown")?;
        }
        if let Some(site) = site {
            site.write_hint(out, counts[site])?;
        }
        writeln!(out)?;
    }
    let invalid = policy.into_errors();
    for (span, message) in &invalid {
        write_diagnostic(out, message, &span.location(), Some(span), &mut sources, color)?;
        writeln!(out)?;
    }
    for error in policy_errors {
        writeln!(out, "{}: {error}\n", style("error[refcount]", "1;31", color))?;
    }
    let errors = blocking + invalid.len() + policy_errors.len();
    if errors == 0 {
        writeln!(out, "{}", style("Lint OK", "1;32", color))?;
    }
    let noun = if errors == 1 { "error" } else { "errors" };
    writeln!(out, "{errors} {noun}; {ignored} ignored; {allowed} allowed")?;
    out.flush()?;
    Ok(if !invalid.is_empty() || !policy_errors.is_empty() {
        ExitCode::from(2)
    } else if blocking != 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

pub(super) struct SourceSpan {
    pub(super) path: String,
    pub(super) line: usize,
    pub(super) column: usize,
    end_column: Option<usize>,
}

impl SourceSpan {
    pub(super) fn parse(span: &str) -> Option<Self> {
        let (start, end) = span.rsplit_once(": ")?;
        let (start, column) = start.rsplit_once(':')?;
        let (path, line) = start.rsplit_once(':')?;
        let (end_line, end_column) = end.split_once(':')?;
        let line = line.parse().ok()?;
        Some(Self {
            path: path.to_owned(),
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

/// rustc can give an implicit argument drop the span of the closure body's tail macro.
/// Use the closure parameter span from the MIR signature for that drop, not for
/// operations or temporaries inside the expansion.
fn finding_span(mir: &Mir<'_>, finding: &Finding) -> Option<SourceSpan> {
    let span = SourceSpan::parse(mir.source_span(finding.line)?)?;
    if finding.operation == "drop"
        && span.path.starts_with("/rustc/")
        && let Some(local) = body_at(mir, finding.line).and_then(|body| closure_parameter_span(body, &finding.place))
    {
        Some(local)
    } else {
        Some(span)
    }
}

/// The closure environment type records the source span of its parameter list.
fn closure_parameter_span(body: &Body<'_>, place: &str) -> Option<SourceSpan> {
    let (parameters, _) = signature(body)?;
    let mut parameters = fields(parameters, ",");
    let env = parameters.next()?.strip_prefix("_1: ")?;
    let env = env
        .strip_prefix("&mut ")
        .or_else(|| env.strip_prefix('&'))
        .unwrap_or(env);
    let span = env.strip_prefix("{closure@")?.strip_suffix('}')?;
    parameters
        .filter_map(|parameter| parameter.split_once(": "))
        .find(|(parameter, _)| *parameter == place)?;
    SourceSpan::parse(span).filter(|span| !span.path.starts_with("/rustc/"))
}

fn body_at<'m, 'a>(mir: &'m Mir<'a>, line: usize) -> Option<&'m Body<'a>> {
    let index = mir.bodies.partition_point(|body| body.lines.end <= line);
    mir.bodies.get(index).filter(|body| body.lines.contains(&line))
}

fn finding_message(mir: &Mir<'_>, finding: &Finding) -> String {
    let ty = finding
        .ty
        .replace("std::option::Option", "Option")
        .replace("value::Value", "Value");
    let operation = finding.operation.as_str();
    if matches!(operation, "drop" | "abandon") {
        let mut names = body_at(mir, finding.line)
            .into_iter()
            .flat_map(|b| &b.debug_names)
            .filter_map(|&(place, name)| (place == finding.place).then_some(name));
        let name = names
            .next()
            .filter(|first| names.all(|other| other == *first))
            .unwrap_or(&finding.place);
        if operation == "abandon" {
            format!("`{name}` (`{ty}`) may still own a cleanup obligation here")
        } else {
            format!("`{name}` (`{ty}`) may be dropped without `drop_with`")
        }
    } else if operation == "unmodeled obligation control flow" {
        format!("cannot track `{ty}` through unsupported normal control flow")
    } else if operation.starts_with("unmodeled call ") {
        format!("cannot verify that this call handles ownership of `{ty}`")
    } else if operation.starts_with("unmodeled") {
        format!("cannot verify ownership transfer of `{ty}`")
    } else {
        format!("`{operation}` may discard `{ty}` without `drop_with`")
    }
}

fn write_diagnostic(
    out: &mut dyn Write,
    message: &str,
    location: &str,
    span: Option<&SourceSpan>,
    sources: &mut HashMap<String, Option<String>>,
    color: bool,
) -> io::Result<()> {
    let label = style("error[refcount]", "1;31", color);
    let arrow = style("-->", "1;34", color);
    writeln!(out, "{label}: {message}\n  {arrow} {location}")?;
    if let Some(span) = span
        && let Some(source) = sources
            .entry(span.path.clone())
            .or_insert_with(|| fs::read_to_string(&span.path).ok())
    {
        span.write_excerpt(out, source, color)?;
    }
    Ok(())
}

/// The parts of a finding that a source annotation can select.
#[derive(Hash, PartialEq, Eq)]
struct AnnotationSite<'a> {
    path: PathBuf,
    line: usize,
    operation: &'a str,
    ty: &'a str,
}

impl<'a> AnnotationSite<'a> {
    fn new(span: &SourceSpan, finding: &'a Finding) -> Option<Self> {
        let operation = match finding.operation.as_str() {
            "drop" | "abandon" => "drop",
            "unmodeled ownership transfer" => "transfer",
            operation if operation.starts_with("unmodeled call ") => "call",
            operation if explicit_discard(operation) => operation,
            _ => return None,
        };
        Some(Self {
            path: Path::new(&span.path).canonicalize().ok()?,
            line: span.line,
            operation,
            ty: &finding.ty,
        })
    }

    fn write_hint(&self, out: &mut impl Write, count: usize) -> io::Result<()> {
        let directive = if explicit_discard(self.operation) {
            if count != 1 {
                return writeln!(
                    out,
                    "note: an allow must select one explicit discard; this selector matches {count}"
                );
            }
            "allow".to_owned()
        } else if count == 1 {
            "ignore".to_owned()
        } else {
            format!("ignore {count}")
        };
        writeln!(
            out,
            "if audited, add above the source line and supply a reason:\n// drop-lint: {directive} {} {} --",
            self.operation, self.ty
        )
    }
}

struct Ignore {
    operation: String,
    ty: String,
    span: SourceSpan,
    expected: usize,
    matches: usize,
    duplicate: bool,
}

#[derive(Default)]
struct IgnorePolicy {
    ignores: Vec<Ignore>,
    errors: Vec<(SourceSpan, String)>,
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
        let mut source = text.lines().enumerate().peekable();
        while let Some((index, raw)) = source.next() {
            let line = index + 1;
            let text = raw.trim();
            if text.starts_with("// drop-lint:") {
                let span = SourceSpan {
                    path: path.display().to_string(),
                    line,
                    column: raw.chars().take_while(|c| c.is_whitespace()).count() + 1,
                    end_column: Some(raw.trim_end().chars().count() + 1),
                };
                let selector = text
                    .strip_prefix("// drop-lint: ")
                    .and_then(|directive| {
                        [" -- ", " — "]
                            .into_iter()
                            .filter_map(|separator| {
                                directive.split_once(separator).or_else(|| {
                                    directive
                                        .strip_suffix(separator.trim_end())
                                        .map(|selector| (selector, ""))
                                })
                            })
                            .min_by_key(|(selector, _)| selector.len())
                    })
                    .and_then(|(selector, reason)| Some((annotation_selector(selector.trim_end())?, reason)));
                let mut has_reason = selector.is_some_and(|(_, reason)| !reason.trim().is_empty());
                while let Some((_, continuation)) = source.next_if(|(_, text)| {
                    let text = text.trim();
                    text.starts_with("// ") && !text.starts_with("// drop-lint:")
                }) {
                    has_reason |= !continuation.trim()[3..].trim().is_empty();
                }
                let Some(((expected, operation, ty), _)) = selector else {
                    self.errors.push((span, "expected `ignore [count] <drop|call|transfer>` or `allow <explicit discard>` followed by `<type> -- <reason>`".into()));
                    continue;
                };
                if !has_reason {
                    self.errors.push((span, "missing drop-lint ignore reason".into()));
                    continue;
                }
                if let Some(index) = pending.iter().copied().find(|&index: &usize| {
                    let prior = &self.ignores[index];
                    prior.operation == operation && prior.ty == ty
                }) {
                    self.ignores[index].duplicate = true;
                    self.errors
                        .push((span, format!("duplicate drop-lint annotation for {operation} {ty}")));
                    continue;
                }
                pending.push(self.ignores.len());
                self.ignores.push(Ignore {
                    operation: operation.to_owned(),
                    ty: ty.to_owned(),
                    span,
                    expected,
                    matches: 0,
                    duplicate: false,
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

    fn suppresses(&mut self, site: &AnnotationSite<'_>, count: usize) -> bool {
        let indices = self.index.get(&site.path).and_then(|lines| lines.get(&site.line));
        for &index in indices.into_iter().flatten() {
            let entry = &mut self.ignores[index];
            if entry.operation == site.operation && entry.ty == site.ty {
                entry.matches = count;
                return !entry.duplicate && count == entry.expected;
            }
        }
        false
    }

    fn into_errors(mut self) -> Vec<(SourceSpan, String)> {
        for entry in self
            .ignores
            .into_iter()
            .filter(|entry| !entry.duplicate && entry.matches != entry.expected)
        {
            let problem = if entry.expected != 1 {
                format!("ignore expected {} findings, matched {}", entry.expected, entry.matches)
            } else if entry.matches == 0 {
                "stale ignore: no finding matched".to_owned()
            } else {
                format!("ambiguous ignore: {} findings matched", entry.matches)
            };
            self.errors
                .push((entry.span, format!("{problem} ({} {})", entry.operation, entry.ty)));
        }
        self.errors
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
