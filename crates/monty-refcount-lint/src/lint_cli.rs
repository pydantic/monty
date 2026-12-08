use std::{
    env,
    error::Error,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufWriter, IsTerminal, Write},
    path::{self, Component, Path, PathBuf},
    process::ExitCode,
};

use monty_refcount_lint::{Mir, Reports, ScanMode, ScanOptions, report_findings, scan_with_options};
use regex::Regex;

const HELP: &str = "usage: monty-refcount-lint <mir> [--owned-type <type>] [--function <regex>]
       [--include-unwind] [--explicit-discards] [--discover-owners]
       [--transfer-policy <toml>] [--detached-report <path>] [--ignored-report <path>]
       [--details-report <path>]";

#[derive(Default)]
struct Options {
    mir: PathBuf,
    policy: Option<PathBuf>,
    detached: Option<PathBuf>,
    ignored: Option<PathBuf>,
    details: Option<PathBuf>,
    function: Option<Regex>,
    owned_types: Vec<String>,
    include_unwind: bool,
    explicit_discards: bool,
    discover_owners: bool,
}

pub(super) fn run(args: Vec<OsString>) -> Result<ExitCode, Box<dyn Error>> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        writeln!(io::stdout().lock(), "{HELP}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let options = Options::parse(args)?;
    options
        .run()
        .map_err(|error| format!("{}: {error}", options.mir.display()).into())
}

impl Options {
    fn parse(args: Vec<OsString>) -> Result<Self, Box<dyn Error>> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        let mut positional = false;
        while let Some(arg) = args.next() {
            if arg == "--" && !positional {
                positional = true;
                continue;
            }
            let flag = arg.to_str().filter(|arg| !positional && arg.starts_with('-'));
            let Some(flag) = flag else {
                if !options.mir.as_os_str().is_empty() {
                    return Err(HELP.into());
                }
                options.mir = PathBuf::from(arg);
                continue;
            };
            let (flag, attached) = flag
                .split_once('=')
                .map_or((flag, None), |(flag, value)| (flag, Some(value)));
            let mut value = || {
                attached
                    .map(OsString::from)
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("{flag} requires a value"))
            };
            match flag {
                "--owned-type" => options.owned_types.push(utf8(value()?)?),
                "--function" => options.function = Some(Regex::new(&utf8(value()?)?)?),
                "--transfer-policy" => options.policy = Some(value()?.into()),
                "--detached-report" => options.detached = Some(value()?.into()),
                "--ignored-report" => options.ignored = Some(value()?.into()),
                "--details-report" => options.details = Some(value()?.into()),
                "--include-unwind" if attached.is_none() => options.include_unwind = true,
                "--explicit-discards" if attached.is_none() => options.explicit_discards = true,
                "--discover-owners" if attached.is_none() => options.discover_owners = true,
                _ => return Err(format!("{HELP}\nunrecognized argument: {}", arg.display()).into()),
            }
        }
        if options.mir.as_os_str().is_empty() {
            return Err(HELP.into());
        }
        options.validate()?;
        Ok(options)
    }

    fn validate(&self) -> Result<(), Box<dyn Error>> {
        if self.explicit_discards && self.function.is_some() {
            return Err("--explicit-discards cannot be combined with --function".into());
        }
        if let Some(detached) = &self.detached {
            if !self.discover_owners || self.explicit_discards || self.policy.is_none() {
                return Err("--detached-report requires the whole-crate scan with its transfer policy".into());
            }
            if resolved(detached)? == resolved(&self.mir)? {
                return Err("--detached-report must not overwrite the MIR input".into());
            }
        }
        if let Some(ignored) = &self.ignored {
            if !self.discover_owners
                || self.policy.is_none()
                || self.explicit_discards
                || self.function.is_some()
                || !self.owned_types.is_empty()
                || self.include_unwind
            {
                return Err(
                    "--ignored-report requires the unfiltered whole-crate scan with its transfer policy".into(),
                );
            }
            let ignored = resolved(ignored)?;
            for input in [
                Some(self.mir.as_path()),
                self.policy.as_deref(),
                self.detached.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if ignored == resolved(input)? {
                    return Err("--ignored-report must not overwrite another input or report".into());
                }
            }
        }
        if let Some(details) = &self.details {
            let details = resolved(details)?;
            for path in [
                Some(self.mir.as_path()),
                self.policy.as_deref(),
                self.detached.as_deref(),
                self.ignored.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if details == resolved(path)? {
                    return Err("--details-report must not overwrite another input or report".into());
                }
            }
        }
        Ok(())
    }

    fn run(&self) -> Result<ExitCode, Box<dyn Error>> {
        let source = fs::read_to_string(&self.mir)?;
        let policy = self.policy.as_ref().map(fs::read_to_string).transpose()?;
        let mir = Mir::parse(&source)?;
        let mode = if self.explicit_discards {
            ScanMode::ExplicitDiscards
        } else if policy.is_some() && self.discover_owners {
            ScanMode::Combined
        } else if policy.is_some() {
            ScanMode::VmTransfers
        } else {
            ScanMode::Drops
        };
        let findings = scan_with_options(
            &mir,
            policy.as_deref(),
            mode,
            ScanOptions {
                discover_owners: self.discover_owners,
                include_unwind: self.include_unwind,
                owned_types: &self.owned_types,
            },
        )?;
        let mut ignored = self.ignored.as_ref().map(File::create).transpose()?.map(BufWriter::new);
        let mut detached = self
            .detached
            .as_ref()
            .map(File::create)
            .transpose()?
            .map(BufWriter::new);
        let mut details = self.details.as_ref().map(File::create).transpose()?.map(BufWriter::new);
        let stdout = io::stdout().lock();
        let use_color = env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
            && env::var_os("TERM").is_none_or(|value| value != "dumb");
        let color = use_color && stdout.is_terminal();
        let mut stdout = BufWriter::new(stdout);
        let reports = Reports {
            mir_path: &self.mir,
            color,
            color_policy_errors: use_color && io::stderr().is_terminal(),
            source_root: Path::new("crates/monty/src"),
            function: self.function.as_ref(),
            stdout: &mut stdout,
            ignored: ignored.as_mut().map(|file| file as &mut dyn Write),
            detached: detached.as_mut().map(|file| file as &mut dyn Write),
            details: details.as_mut().map(|file| file as &mut dyn Write),
        };
        let found = report_findings(
            &mir,
            &findings,
            policy.as_deref(),
            self.explicit_discards || self.discover_owners,
            reports,
        )?;
        Ok(if found { ExitCode::FAILURE } else { ExitCode::SUCCESS })
    }
}

fn utf8(arg: OsString) -> Result<String, Box<dyn Error>> {
    arg.into_string()
        .map_err(|arg| format!("expected UTF-8, got {}", arg.display()).into())
}

fn resolved(path: &Path) -> io::Result<PathBuf> {
    fn absolute(path: &Path) -> io::Result<PathBuf> {
        if let Ok(resolved) = path.canonicalize() {
            return Ok(resolved);
        }
        if let Some((parent, name)) = path.parent().zip(path.file_name()) {
            return Ok(absolute(parent)?.join(name));
        }
        if path.as_os_str() == OsStr::new("") {
            return fs::canonicalize(".");
        }
        let mut resolved = PathBuf::new();
        for part in path.components() {
            if part == Component::ParentDir {
                resolved.pop();
            } else {
                resolved.push(part);
            }
        }
        Ok(resolved)
    }
    absolute(&path::absolute(path)?)
}
