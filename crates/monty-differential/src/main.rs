//! Differential fuzzer: mutates the test cases and checks that Monty and CPython agree.
//!
//! Each mutant runs on CPython, on a Monty pool worker and on the `monty` CLI, which hosts the
//! interpreter with no wire protocol in between. See the crate's README for what it reports.

use std::{fs, path::PathBuf, process::ExitCode, thread, time::Duration};

use clap::Parser;
use monty_differential::{
    fuzzer::{Fuzzer, replay},
    runners::Runners,
};
use tokio::signal::ctrl_c;

#[derive(Parser)]
#[command(about = "Mutates Monty's test cases and compares Monty with CPython")]
struct Args {
    /// Directory of seed programs.
    #[arg(long, default_value = "crates/monty/test_cases")]
    seeds: PathBuf,
    /// Only use seeds whose file name contains this.
    #[arg(long, default_value = "")]
    filter: String,
    /// Where findings are written.
    #[arg(long, default_value = "target/differential-fuzz")]
    out: PathBuf,
    /// The monty binary to test.
    #[arg(long, default_value = "target/debug/monty")]
    monty_bin: PathBuf,
    /// The CPython to compare with.
    #[arg(long, default_value = ".venv/bin/python")]
    python: String,
    /// Mutants to run.
    #[arg(long, default_value_t = 10_000)]
    max_mutants: usize,
    /// Seconds to fuzz for.
    #[arg(long)]
    max_time: Option<u64>,
    /// Seconds to spend reducing the findings.
    #[arg(long, default_value_t = 600)]
    reduce_time: u64,
    /// Programs to run at once; defaults to the number of CPUs.
    #[arg(long)]
    jobs: Option<usize>,
    /// Seed of the random choices.
    #[arg(long, default_value_t = 0)]
    seed: u64,
    /// Skip the run of each program on the CLI.
    #[arg(long)]
    no_cli: bool,
    /// Run one program and print how the interpreters compare.
    #[arg(long)]
    replay: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let jobs = args
        .jobs
        .unwrap_or_else(|| thread::available_parallelism().map_or(4, usize::from));
    let runners = match Runners::new(args.monty_bin.clone(), args.python, jobs, !args.no_cli).await {
        Ok(runners) => runners,
        Err(error) => {
            eprintln!("cannot start {}: {error}", args.monty_bin.display());
            return ExitCode::from(2);
        }
    };
    if let Some(path) = args.replay {
        return match replay(&runners, &path).await {
            Ok(same) => ExitCode::from(u8::from(!same)),
            Err(error) => {
                eprintln!("{}: {error}", path.display());
                ExitCode::from(2)
            }
        };
    }

    let mut seeds: Vec<_> = match fs::read_dir(&args.seeds) {
        Ok(entries) => entries.flatten().map(|entry| entry.path()).collect(),
        Err(error) => {
            eprintln!("{}: {error}", args.seeds.display());
            return ExitCode::from(2);
        }
    };
    seeds.retain(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        name.ends_with(".py") && name.contains(&args.filter)
    });
    seeds.sort();
    if let Err(error) = fs::create_dir_all(&args.out) {
        eprintln!("{}: {error}", args.out.display());
        return ExitCode::from(2);
    }

    let mut fuzzer = Fuzzer::new(runners, args.seed, args.out, jobs);
    let corpus = fuzzer.load(&seeds).await;
    println!("{corpus} of {} seeds in the corpus", seeds.len());
    if corpus == 0 {
        return ExitCode::from(2);
    }
    let max_time = args.max_time.map_or(Duration::MAX, Duration::from_secs);
    tokio::select! {
        () = fuzzer.run(args.max_mutants, max_time) => {}
        _ = ctrl_c() => println!("\ninterrupted, reducing what was found"),
    }
    fuzzer.reduce_all(Duration::from_secs(args.reduce_time)).await;
    ExitCode::from(u8::from(fuzzer.report()))
}
