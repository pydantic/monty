//! Compares what the interpreters did with one program.

use std::{borrow::Cow, collections::BTreeSet, fmt, sync::LazyLock};

use regex::{Captures, Regex};

use crate::{
    instrument::Instrumented,
    runners::{Outcome, Runners},
};

/// How the runs of one program compare. The variants from `Crash` on are findings, most
/// serious first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Same,
    /// A limit was hit, which depends on the interpreter and not on its behaviour.
    Resource,
    /// The program differs from itself between runs: it reads a clock or an address.
    Unstable,
    /// Monty said that it does not implement something.
    Unsupported,
    /// A Monty process died or panicked.
    Crash,
    /// The worker and the CLI disagree, so the wire protocol changed a value.
    Wire,
    /// Both ran, and computed different values.
    Value,
    /// Monty ran what CPython refuses.
    Accepts,
    /// Monty raised where CPython ran.
    Rejects,
    /// Both raised, with different exception types.
    Exception,
    /// Monty lacks an attribute or a name that CPython has.
    Missing,
    /// Both raised the same exception type with different messages.
    Message,
}

impl Kind {
    #[must_use]
    pub fn is_finding(self) -> bool {
        self >= Self::Crash
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&format!("{self:?}").to_lowercase())
    }
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub kind: Kind,
    /// The first lines that differ, Monty's then the other run's.
    pub monty: String,
    pub other: String,
    /// What the Monty run showed, for judging whether a mutant found something new.
    pub tokens: BTreeSet<String>,
}

impl Verdict {
    fn new(kind: Kind, (monty, other): (String, String), tokens: BTreeSet<String>) -> Self {
        Self {
            kind,
            monty,
            other,
            tokens,
        }
    }

    /// Identifies the difference, so that the same one found twice is reported once.
    #[must_use]
    pub fn signature(&self) -> String {
        format!("{}|{}|{}", self.kind, self.blur(&self.monty), self.blur(&self.other))
    }

    fn blur(&self, line: &str) -> String {
        static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new("'[^']*'").unwrap());
        static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());
        // A missing attribute is identified by its name; elsewhere a name is detail.
        let line = if self.kind == Kind::Missing {
            Cow::Borrowed(line)
        } else {
            QUOTED.replace_all(line, "_")
        };
        DIGITS.replace_all(&line, "#").chars().take(100).collect()
    }
}

/// Runs a program everywhere and compares the outcomes. With `crashes_only` only a crash is a
/// finding and CPython is left out: the program draws random numbers, so its values say nothing.
pub async fn judge(runners: &Runners, program: &Instrumented, crashes_only: bool) -> Verdict {
    let (worker, cli, cpython) = tokio::join!(
        runners.worker(&program.monty),
        async {
            if runners.use_cli {
                Some(runners.cli(&program.monty).await)
            } else {
                None
            }
        },
        async {
            if crashes_only {
                None
            } else {
                Some(runners.cpython(&program.cpython).await)
            }
        },
    );
    let tokens = tokens(&worker);
    let ours = normalise(&worker, false);
    for monty in [Some(&worker), cli.as_ref()].into_iter().flatten() {
        if monty.crashed() {
            return Verdict::new(Kind::Crash, (format!("END {}", monty.end), String::new()), tokens);
        }
    }
    // A program that draws random numbers prints other values in every process.
    if let Some(cli) = cli.filter(|_| !crashes_only) {
        let inside = normalise(&cli, false);
        if inside != ours && !inconclusive(&ours) && !inconclusive(&inside) {
            let again = normalise(&runners.worker(&program.monty).await, false);
            let kind = if again == ours { Kind::Wire } else { Kind::Unstable };
            return Verdict::new(kind, first_difference(&ours, &inside), tokens);
        }
    }
    let Some(cpython) = cpython else {
        return Verdict::new(Kind::Same, Default::default(), tokens);
    };
    let theirs = normalise(&cpython, true);
    let kind = if inconclusive(&ours) || inconclusive(&theirs) {
        Kind::Resource
    } else if ours == theirs {
        Kind::Same
    } else if ours.iter().any(|line| is_unsupported(line) && !theirs.contains(line))
        || raised(&format!("END {}", cpython.end)) == Some("SyntaxError")
    {
        // Monty does not implement it, or it is not a program to CPython (a top-level `await`).
        Kind::Unsupported
    } else if normalise(&runners.cpython(&program.cpython).await, true) != theirs {
        Kind::Unstable
    } else {
        let (mine, other) = first_difference(&ours, &theirs);
        return Verdict::new(classify(&mine, &other), (mine, other), tokens);
    };
    Verdict::new(kind, Default::default(), tokens)
}

/// The kind of finding that a pair of differing lines is.
fn classify(mine: &str, other: &str) -> Kind {
    match (raised(mine), raised(other)) {
        (Some(raised), Some(expected)) if raised == expected => Kind::Message,
        (Some(_), Some(_)) => Kind::Exception,
        (Some("AttributeError" | "NameError"), None) => Kind::Missing,
        (Some(_), None) => Kind::Rejects,
        (None, Some(_)) => Kind::Accepts,
        (None, None) => Kind::Value,
    }
}

/// The exception type a line reports, if it reports one.
fn raised(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("END ").unwrap_or(line).strip_prefix("EXC ")?;
    Some(
        rest.split(|c: char| !c.is_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default(),
    )
}

fn is_unsupported(line: &str) -> bool {
    matches!(
        raised(line),
        Some("NotImplementedError" | "SyntaxError" | "ModuleNotFoundError" | "ImportError")
    )
}

/// Whether a run hit a limit or ended in a way that says nothing about the interpreter.
fn inconclusive(lines: &[String]) -> bool {
    const WORDS: [&str; 7] = [
        "RecursionError",
        "MemoryError",
        "TimeoutError",
        "END TIMEOUT",
        "END SUSPENDED",
        "END ERROR",
        "END CRASH",
    ];
    lines.iter().any(|line| WORDS.iter().any(|word| line.contains(word)))
}

fn first_difference(ours: &[String], theirs: &[String]) -> (String, String) {
    let at = ours
        .iter()
        .zip(theirs)
        .position(|(mine, other)| mine != other)
        .unwrap_or(ours.len().min(theirs.len()));
    let line = |lines: &[String]| lines.get(at).cloned().unwrap_or_else(|| "<nothing>".to_owned());
    (line(ours), line(theirs))
}

/// The lines of a run without what legitimately differs: addresses, the last digits of a float
/// and, on CPython, the names it gives to what Monty implements natively.
fn normalise(outcome: &Outcome, cpython: bool) -> Vec<String> {
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new("0x[0-9a-fA-F]+").unwrap());
    static FLOAT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-?\d+\.\d+(?:e[-+]?\d+)?").unwrap());
    static CPYTHON: LazyLock<[(Regex, &str); 9]> = LazyLock::new(|| {
        [
            (r"np\.(?:int64|float64|bool|str_)\(([^()]*)\)", "$1"),
            (r"np\.(True|False)_", "$1"),
            (r"numpy\._ArrayFunctionDispatcher", "builtin_function_or_method"),
            (r"numpy\.random\.(?:mtrand|_generator)\.", "numpy.random."),
            (r"'numpy\.(int|float|bool)(?:64)?'", "'$1'"),
            (r"\bAxisError\b", "ValueError"),
            (r"\bUFuncTypeError\b", "TypeError"),
            (r"(<module '[\w.]+') from '[^']*'>", "$1>"),
            (r"\b__main__\.", ""),
        ]
        .map(|(pattern, name)| (Regex::new(pattern).unwrap(), name))
    });

    let normalise = |line: String| {
        let mut line = ADDRESS.replace_all(&line, "0x_").into_owned();
        for (pattern, name) in CPYTHON.iter().filter(|_| cpython) {
            line = pattern.replace_all(&line, *name).into_owned();
        }
        let rounded = |float: &Captures| {
            float[0]
                .parse::<f64>()
                .map_or(float[0].to_owned(), |value| format!("{value:.10e}"))
        };
        FLOAT.replace_all(&line, rounded).into_owned()
    };
    outcome.all().map(normalise).collect()
}

/// What a run showed, coarsely: the types it printed, its errors and how they follow each other.
fn tokens(outcome: &Outcome) -> BTreeSet<String> {
    static DETAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+|'[^']*'").unwrap());
    let mut tokens = BTreeSet::new();
    let mut previous = String::new();
    for line in outcome.all() {
        let (head, rest) = line.split_once(' ').unwrap_or((&line, ""));
        let token = if matches!(head, "EXC" | "END") {
            format!(
                "{head} {}",
                DETAIL.replace_all(rest, "_").chars().take(60).collect::<String>()
            )
        } else {
            head.to_owned()
        };
        tokens.insert(format!("{previous}>{token}"));
        tokens.insert(token.clone());
        previous = token;
    }
    tokens
}
