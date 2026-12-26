//! The evolutionary loop: pick a program, mutate it, run it, keep what is new.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use fastrand::Rng;
use futures_util::{StreamExt, future::join_all, stream};
use ruff_python_ast::Suite;

use crate::{
    instrument::instrument,
    judge::{Kind, Verdict, judge},
    mutators::{Donors, MUTATORS, mutate},
    runners::Runners,
    syntax::{parse, write},
};

/// A program of the corpus.
struct Entry {
    name: Arc<str>,
    source: Arc<str>,
    /// Set for a program that draws random numbers: the generators differ by design, so its
    /// values are not compared.
    crashes_only: bool,
    picked: u32,
}

/// A program on which the interpreters differ.
struct Finding {
    verdict: Verdict,
    source: String,
    origin: String,
    crashes_only: bool,
    /// Whether no earlier run left this finding in the output directory.
    fresh: bool,
}

/// A mutant and how the interpreters compare on it.
struct Bred {
    parent: usize,
    source: String,
    mutators: Vec<&'static str>,
    verdict: Verdict,
}

pub struct Fuzzer {
    runners: Arc<Runners>,
    rng: Rng,
    out: PathBuf,
    jobs: usize,
    corpus: Vec<Entry>,
    donors: Arc<Donors>,
    /// What the corpus has shown so far (see `judge::tokens`).
    seen: BTreeSet<String>,
    findings: BTreeMap<String, Finding>,
    kinds: BTreeMap<Kind, usize>,
    /// Per mutator: how often it was used, and how often its mutant showed something new.
    scores: HashMap<&'static str, (u32, u32)>,
}

impl Fuzzer {
    pub fn new(runners: Runners, seed: u64, out: PathBuf, jobs: usize) -> Self {
        Self {
            runners: Arc::new(runners),
            rng: Rng::with_seed(seed),
            out,
            jobs,
            corpus: vec![],
            donors: Arc::default(),
            seen: BTreeSet::new(),
            findings: BTreeMap::new(),
            kinds: BTreeMap::new(),
            scores: HashMap::new(),
        }
    }

    /// Reads the seeds, keeping those the interpreters already agree on; returns how many.
    pub async fn load(&mut self, seeds: &[PathBuf]) -> usize {
        let mut donors = Donors::default();
        let mut entries = vec![];
        for path in seeds {
            let Ok(text) = fs::read_to_string(path) else { continue };
            // A fixture header asks for a host the fuzzer does not provide.
            let Some(body) = parse(&text).filter(|_| !text.starts_with("# /// monty")) else {
                continue;
            };
            donors.add(&body, &mut self.rng, 40);
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            let crashes_only = ["random", "uuid", "secrets"].iter().any(|module| text.contains(module));
            entries.push(Entry {
                name: name.into(),
                source: write(&body).into(),
                crashes_only,
                picked: 0,
            });
        }
        self.donors = Arc::new(donors);
        let checks = entries
            .iter()
            .map(|entry| check(Arc::clone(&self.runners), Arc::clone(&entry.source), false));
        let verdicts: Vec<_> = stream::iter(checks).buffered(self.jobs).collect().await;
        for (entry, verdict) in entries.into_iter().zip(verdicts) {
            match verdict {
                Some(verdict) if verdict.kind == Kind::Same => {
                    self.seen.extend(verdict.tokens);
                    self.corpus.push(entry);
                }
                // A seed that asks which interpreter it runs on differs by design.
                Some(verdict) if verdict.kind.is_finding() && !entry.source.contains("'monty'") => {
                    self.record(verdict, entry.source.to_string(), format!("seed {}", entry.name), false);
                }
                _ => {}
            }
        }
        self.corpus.len()
    }

    /// Fuzzes until `max_mutants` have run or `max_time` has passed.
    pub async fn run(&mut self, max_mutants: usize, max_time: Duration) {
        let (started, mut done) = (Instant::now(), 0);
        while done < max_mutants && started.elapsed() < max_time {
            let weights: Vec<f64> = (MUTATORS.iter())
                .map(|(name, _)| {
                    self.scores
                        .get(name)
                        .map_or(0.5, |&(used, won)| f64::from(won + 1) / f64::from(used + 2))
                })
                .collect();
            let weights = Arc::new(weights);
            let batch: Vec<_> = (0..self.jobs * 8).map(|_| self.breed(Arc::clone(&weights))).collect();
            for bred in stream::iter(batch)
                .buffer_unordered(self.jobs)
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
            {
                done += 1;
                self.keep(bred);
            }
            let rate = f64::from(u32::try_from(done).unwrap_or(u32::MAX)) / started.elapsed().as_secs_f64();
            print!(
                "\r{done} mutants, {rate:.0}/s, corpus {}, {} findings",
                self.corpus.len(),
                self.findings.len()
            );
            io::stdout().flush().ok();
        }
        println!();
    }

    /// Picks a parent, favouring programs picked less often, and starts a mutant of it.
    fn breed(&mut self, weights: Arc<Vec<f64>>) -> impl Future<Output = Option<Bred>> + use<> {
        // The best of three draws: new corpus entries get their turn without a pass over the corpus.
        let parent = (0..3)
            .map(|_| self.rng.usize(..self.corpus.len()))
            .min_by_key(|&at| self.corpus[at].picked);
        let parent = parent.expect("three draws");
        let entry = &mut self.corpus[parent];
        entry.picked += 1;
        let (source, crashes_only) = (Arc::clone(&entry.source), entry.crashes_only);
        let (runners, donors, mut rng) = (Arc::clone(&self.runners), Arc::clone(&self.donors), self.rng.fork());
        async move {
            let (source, mutators) = mutate(&source, &mut rng, &donors, &weights)?;
            let verdict = check(runners, source.as_str().into(), crashes_only).await?;
            Some(Bred {
                parent,
                source,
                mutators,
                verdict,
            })
        }
    }

    /// Files a mutant: as a finding, or in the corpus if it showed something new.
    fn keep(&mut self, bred: Bred) {
        let Bred {
            parent,
            source,
            mutators,
            verdict,
        } = bred;
        *self.kinds.entry(verdict.kind).or_default() += 1;
        let (name, crashes_only) = (Arc::clone(&self.corpus[parent].name), self.corpus[parent].crashes_only);
        let won = if verdict.kind.is_finding() {
            self.record(
                verdict,
                source,
                format!("{name} + {}", mutators.join(", ")),
                crashes_only,
            )
        } else if verdict.kind == Kind::Same && !verdict.tokens.is_subset(&self.seen) {
            // Only programs both interpreters agree on are bred from.
            self.seen.extend(verdict.tokens);
            self.corpus.push(Entry {
                name,
                source: source.into(),
                crashes_only,
                picked: 0,
            });
            true
        } else {
            false
        };
        for mutator in mutators {
            let score = self.scores.entry(mutator).or_default();
            score.0 += 1;
            score.1 += u32::from(won);
        }
    }

    /// Keeps a finding unless the same difference is already known; whether it was new.
    fn record(&mut self, verdict: Verdict, source: String, origin: String, crashes_only: bool) -> bool {
        let signature = verdict.signature();
        if self.findings.contains_key(&signature) {
            return false;
        }
        let mut finding = Finding {
            verdict,
            source,
            origin,
            crashes_only,
            fresh: false,
        };
        finding.fresh = !self.path(&finding).exists();
        if finding.fresh {
            self.save(&finding);
        }
        self.findings.insert(signature, finding);
        true
    }

    /// Where a finding is written: named by its difference, so that a later run finds it again.
    fn path(&self, finding: &Finding) -> PathBuf {
        // FNV-1a, which unlike the standard hasher gives the same names on every toolchain.
        let hash = (finding.verdict.signature().bytes()).fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        self.out
            .join(format!("{}-{:010x}.py", finding.verdict.kind, hash & 0xff_ffff_ffff))
    }

    fn save(&self, finding: &Finding) {
        let Finding {
            verdict,
            source,
            origin,
            ..
        } = finding;
        let text = format!(
            "# {origin}\n# monty: {}\n# other: {}\n{source}\n",
            verdict.monty, verdict.other
        );
        if let Err(error) = fs::write(self.path(finding), text) {
            eprintln!("cannot write a finding: {error}");
        }
    }

    /// Reduces each new finding, the most serious kinds first, to the statements that show it.
    pub async fn reduce_all(&mut self, max_time: Duration) {
        let started = Instant::now();
        let mut fresh: Vec<_> = self.findings.values().filter(|finding| finding.fresh).collect();
        fresh.sort_by_key(|finding| finding.verdict.kind);
        let (total, runners) = (fresh.len(), &self.runners);
        let reductions = fresh.into_iter().map(|finding| async move {
            let reduced = if started.elapsed() < max_time {
                reduce(runners, finding).await
            } else {
                None
            };
            (finding.verdict.signature(), reduced)
        });
        // Most of a reduction is waiting for the interpreters, so several run at once.
        let mut reductions = stream::iter(reductions).buffer_unordered(4);
        let mut reduced = vec![];
        while let Some(result) = reductions.next().await {
            reduced.push(result);
            print!("\rreduced {} of {total} findings", reduced.len());
            io::stdout().flush().ok();
        }
        drop(reductions);
        println!();
        for (signature, source) in reduced {
            if let (Some(finding), Some(source)) = (self.findings.get_mut(&signature), source) {
                finding.source = source;
            }
            self.save(&self.findings[&signature]);
        }
    }

    /// Prints what the run did; returns whether it found a new crash or wire difference.
    #[must_use]
    pub fn report(&self) -> bool {
        println!("outcome      programs");
        for (kind, count) in &self.kinds {
            println!("{kind:12} {count:8}");
        }
        println!("\nmutator                used   new");
        let mut scores: Vec<_> = self.scores.iter().collect();
        scores.sort_by_key(|&(name, &(_, won))| (u32::MAX - won, *name));
        for (name, (used, won)) in scores {
            println!("{name:20} {used:6} {won:5}");
        }
        let fresh = self.findings.values().filter(|finding| finding.fresh).count();
        println!(
            "\n{} distinct findings, {fresh} of them new to {}",
            self.findings.len(),
            self.out.display()
        );
        let mut counts = BTreeMap::<Kind, (usize, usize)>::new();
        for finding in self.findings.values() {
            let count = counts.entry(finding.verdict.kind).or_default();
            count.0 += 1;
            count.1 += usize::from(finding.fresh);
        }
        for (kind, (all, fresh)) in &counts {
            println!("{kind:12} {all:5} {fresh:5} new");
        }
        counts
            .iter()
            .any(|(kind, &(_, fresh))| matches!(kind, Kind::Crash | Kind::Wire) && fresh > 0)
    }
}

/// Judges a program; `None` if it does not parse.
async fn check(runners: Arc<Runners>, source: Arc<str>, crashes_only: bool) -> Option<Verdict> {
    let program = instrument(&parse(&source)?);
    Some(judge(&runners, &program, crashes_only).await)
}

/// Drops runs of top-level statements, of halving length, while the same difference remains.
/// Returns the reduced source, or `None` if nothing could go.
async fn reduce(runners: &Runners, finding: &Finding) -> Option<String> {
    let signature = finding.verdict.signature();
    let still = async |body: Suite| {
        judge(runners, &instrument(&body), finding.crashes_only)
            .await
            .signature()
            == signature
    };
    let mut body = parse(&finding.source)?;
    let (mut size, mut budget, mut reduced) = ((body.len() / 2).max(1), 200_usize, false);
    while budget > 0 && body.len() > 1 {
        let starts: Vec<_> = (0..body.len()).step_by(size).collect();
        budget = budget.saturating_sub(starts.len() + 1);
        let without = |starts: &[usize]| {
            let mut smaller = body.clone();
            for &start in starts.iter().rev() {
                smaller.drain(start..(start + size).min(smaller.len()));
            }
            smaller
        };
        let same = join_all(starts.iter().map(|&start| still(without(&[start])))).await;
        let droppable: Vec<_> = starts
            .into_iter()
            .zip(same)
            .filter_map(|(start, same)| same.then_some(start))
            .collect();
        if let Some(&last) = droppable.last() {
            // Chunks that can each go cannot always go together.
            let together = without(&droppable);
            body = if still(together.clone()).await {
                together
            } else {
                without(&[last])
            };
            reduced = true;
        } else if size == 1 {
            break;
        }
        size = (size / 2).max(1);
    }
    reduced.then(|| write(&body))
}

/// Runs one program and prints each interpreter's output; returns whether they agree.
pub async fn replay(runners: &Runners, path: &Path) -> io::Result<bool> {
    let source = fs::read_to_string(path)?;
    let body = parse(&source).ok_or_else(|| io::Error::other("not a Python program"))?;
    let program = instrument(&body);
    let verdict = judge(runners, &program, false).await;
    println!(
        "{}\n  monty: {}\n  other: {}",
        verdict.kind, verdict.monty, verdict.other
    );
    let runs = [
        ("worker", runners.worker(&program.monty).await),
        ("cli", runners.cli(&program.monty).await),
        ("cpython", runners.cpython(&program.cpython).await),
    ];
    for (name, outcome) in runs {
        println!("--- {name}");
        outcome.all().for_each(|line| println!("{line}"));
    }
    Ok(verdict.kind == Kind::Same)
}
