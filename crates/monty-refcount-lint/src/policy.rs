use std::{
    collections::{BTreeSet, HashMap},
    error::Error,
    fmt::{self, Write as _},
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{BodyKind, Mir};

static SOURCE_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"((?:crates|scripts)/[^\s:{}<>"']+\.rs):\d+:\d+(?:: \d+:\d+)?"#).expect("valid span regex")
});

/// An unfiltered ownership finding, identified by its original MIR coordinates.
#[derive(Debug, Deserialize, Serialize)]
pub struct Finding {
    pub line: usize,
    pub function: String,
    pub block: String,
    pub operation: String,
    pub place: String,
    pub ty: String,
    /// A derive visitor eligible for detached-origin analysis.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot: bool,
    /// Proven detached by the analysis; not a waiver for explicit discards.
    #[serde(default)]
    pub detached: bool,
}

/// The body and normalized site identify an exact finding even if source lines move.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ReportEntry {
    pub body: String,
    pub id: String,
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

/// Apply audited discard exceptions, then exact debt entries and source annotations.
/// No whole-crate ignore can waive an explicit discard. This does not discover findings.
pub fn audit_findings(
    mir: &Mir<'_>,
    findings: &[Finding],
    policy: &str,
    source_root: &Path,
) -> Result<Audit, AuditError> {
    let policy: FindingPolicy = toml::from_str(policy).map_err(|error| AuditError(error.to_string()))?;
    let mut ignores = IgnorePolicy::load(policy.finding_ignores, source_root)?;
    let mut findings = filter_discard_exceptions(findings, &policy.discard_exceptions)?;
    findings.retain(|finding| !finding.detached || explicit_discard(&finding.operation));
    let layouts: Vec<_> = findings
        .iter()
        .map(|finding| finding_body(mir, finding))
        .collect::<Result<_, _>>()?;
    let bodies = fingerprints(mir, layouts.iter().copied().collect());
    let entries = findings
        .iter()
        .zip(layouts)
        .map(|(finding, index)| {
            let body = bodies[&index].clone();
            let id = ignore_id(&finding.site(), &body);
            let ignore_reason = if explicit_discard(&finding.operation) {
                None
            } else {
                ignores.matched(&id)
            };
            ReportEntry {
                body,
                id,
                ignore_reason,
            }
        })
        .collect();
    Ok(Audit {
        entries,
        validation_error: ignores.validate().err(),
    })
}

/// Render the same three finding streams used by the command-line lint.
pub struct Reports<'a> {
    pub mir_path: &'a Path,
    pub source_root: &'a Path,
    pub function: Option<&'a Regex>,
    pub stdout: &'a mut dyn Write,
    pub ignored: Option<&'a mut dyn Write>,
    pub detached: Option<&'a mut dyn Write>,
}

/// Apply the active exact-match gates and emit their diagnostics.
pub fn report_findings(
    mir: &Mir<'_>,
    findings: &[Finding],
    policy_text: Option<&str>,
    check_discards: bool,
    mut reports: Reports<'_>,
) -> Result<bool, Box<dyn Error>> {
    let policy: FindingPolicy = toml::from_str(policy_text.unwrap_or(""))?;
    let mut ignores = reports
        .ignored
        .is_some()
        .then(|| IgnorePolicy::load(policy.finding_ignores, reports.source_root))
        .transpose()?;
    let findings = if check_discards {
        filter_discard_exceptions(findings, &policy.discard_exceptions)?
    } else {
        findings.iter().collect()
    };
    let layouts = if ignores.is_some() {
        findings
            .iter()
            .map(|finding| finding_body(mir, finding))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    let bodies = fingerprints(mir, layouts.iter().copied().collect());
    let mut found = false;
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
        let mut text = format!(
            "{}:{}: {} ({}): {qualifier}{} of {}: {}",
            reports.mir_path.display(),
            finding.line,
            finding.function,
            finding.block,
            finding.operation,
            finding.place,
            finding.ty
        );
        if let Some(ignores) = &mut ignores {
            let body = &bodies[&layouts[index]];
            let id = ignore_id(&finding.site(), body);
            if !explicit_discard(&finding.operation)
                && let Some(report) = reports.ignored.as_deref_mut()
                && let Some(reason) = ignores.matched(&id)
            {
                writeln!(report, "{text} [{reason}]")?;
                continue;
            }
            write!(text, " [body: {body}; drop-lint: {id}]")?;
        }
        if snapshot && let Some(report) = reports.detached.as_deref_mut() {
            writeln!(report, "{text}")?;
        } else {
            writeln!(reports.stdout, "{text}")?;
        }
        found = true;
    }
    if let Some(report) = reports.ignored {
        report.flush()?;
    }
    if let Some(report) = reports.detached {
        report.flush()?;
    }
    reports.stdout.flush()?;
    if let Some(ignores) = ignores {
        ignores.validate()?;
    }
    Ok(found)
}

impl Finding {
    fn site(&self) -> String {
        let Self {
            function,
            block,
            operation,
            place,
            ty,
            ..
        } = self;
        let site = format!("{function} ({block}): {operation} of {place}: {ty}");
        SOURCE_SPAN.replace_all(&site, "$1").into_owned()
    }
}

fn finding_body(mir: &Mir<'_>, finding: &Finding) -> Result<usize, AuditError> {
    let index = mir.bodies.partition_point(|body| body.lines.start < finding.line);
    if let Some(index) = index.checked_sub(1)
        && let Some(body) = mir.bodies.get(index)
        && body.lines.contains(&finding.line)
        && matches!(body.kind, BodyKind::Function { .. })
    {
        Ok(index)
    } else {
        Err(AuditError(format!(
            "line {}: finding is outside a MIR function body",
            finding.line
        )))
    }
}

fn fingerprints(mir: &Mir<'_>, wanted: BTreeSet<usize>) -> HashMap<usize, String> {
    let mut lines = mir
        .source
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line))
        .peekable();
    let mut previous = "";
    let mut result = HashMap::with_capacity(wanted.len());
    for index in wanted {
        let body = &mir.bodies[index];
        while let Some((_, text)) = lines.next_if(|(line, _)| *line < body.lines.start) {
            previous = text;
        }
        let mut hash = Sha256::new();
        if previous.trim() == "// MIR FOR CTFE" {
            hash.update(b"// MIR FOR CTFE\n");
        }
        while let Some((line, text)) = lines.next_if(|(line, _)| body.lines.contains(line)) {
            previous = text;
            let trimmed = text.trim_start();
            if line + 1 == body.lines.end || trimmed.starts_with("debug ") || trimmed.starts_with("scope ") {
                continue;
            }
            hash.update(SOURCE_SPAN.replace_all(text, "$1").as_bytes());
            hash.update(b"\n");
        }
        result.insert(index, hex(&hash.finalize()));
    }
    result
}

fn ignore_id(site: &str, body: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(site.as_bytes());
    hash.update(b"\n");
    hash.update(body.as_bytes());
    hex(&hash.finalize()[..8])
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").expect("writing a string is infallible");
    }
    text
}

#[derive(Deserialize)]
struct FindingPolicy {
    #[serde(default)]
    finding_ignores: Vec<PolicyIgnore>,
    #[serde(default)]
    discard_exceptions: Vec<PolicyDiscard>,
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

#[derive(Deserialize)]
struct PolicyIgnore {
    site: String,
    body: String,
    reason: String,
}

struct Ignore {
    id: String,
    location: String,
    reason: String,
    matches: usize,
}

#[derive(Default)]
struct IgnorePolicy {
    ignores: Vec<Ignore>,
    index: HashMap<String, usize>,
}

impl IgnorePolicy {
    fn load(entries: Vec<PolicyIgnore>, root: &Path) -> Result<Self, AuditError> {
        let mut result = Self::default();
        for entry in entries {
            let reason = entry.reason.trim();
            if entry.site.is_empty() || !lower_hex(&entry.body, 64) || reason.is_empty() {
                return Err(AuditError(format!("invalid finding ignore: {}", entry.site)));
            }
            result.add(ignore_id(&entry.site, &entry.body), entry.site, reason)?;
        }
        let mut paths = Vec::new();
        source_paths(root, &mut paths).map_err(|error| AuditError(format!("{}: {error}", root.display())))?;
        paths.sort_unstable();
        for path in paths {
            result.load_source(&path)?;
        }
        Ok(result)
    }

    fn load_source(&mut self, path: &Path) -> Result<(), AuditError> {
        let text = fs::read_to_string(path).map_err(|error| AuditError(format!("{}: {error}", path.display())))?;
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if !trimmed.starts_with("// drop-lint:") {
                continue;
            }
            let location = format!("{}:{}", path.display(), index + 1);
            let (ids, reason) = trimmed
                .strip_prefix("// drop-lint: ignore ")
                .and_then(|text| text.split_once(" — "))
                .filter(|(ids, reason)| {
                    reason.starts_with(|char: char| !char.is_whitespace()) && ids.split(',').all(|id| lower_hex(id, 16))
                })
                .ok_or_else(|| AuditError(format!("{location}: invalid drop-lint annotation")))?;
            for id in ids.split(',') {
                self.add(id.to_owned(), location.clone(), reason)?;
            }
        }
        Ok(())
    }

    fn add(&mut self, id: String, location: String, reason: &str) -> Result<(), AuditError> {
        if let Some(previous) = self.index.get(&id) {
            return Err(AuditError(format!(
                "duplicate finding ignore {id}: {location}; first at {}",
                self.ignores[*previous].location
            )));
        }
        self.index.insert(id.clone(), self.ignores.len());
        self.ignores.push(Ignore {
            id,
            location,
            reason: reason.to_owned(),
            matches: 0,
        });
        Ok(())
    }

    fn matched(&mut self, id: &str) -> Option<String> {
        let entry = &mut self.ignores[*self.index.get(id)?];
        entry.matches += 1;
        Some(entry.reason.clone())
    }

    fn validate(&self) -> Result<(), AuditError> {
        let mut invalid = self.ignores.iter().filter(|entry| entry.matches != 1).peekable();
        if invalid.peek().is_none() {
            return Ok(());
        }
        let mut message = String::from("finding ignores must match exactly once:");
        for entry in invalid {
            write!(
                message,
                "\n  {} matches: {} ({})",
                entry.matches, entry.location, entry.id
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

fn lower_hex(text: &str, length: usize) -> bool {
    text.len() == length
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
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
