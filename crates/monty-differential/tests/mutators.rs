//! The mutators and the instrumentation, which need no interpreter to test.

use fastrand::Rng;
use insta::assert_snapshot;
use monty_differential::{
    instrument::instrument,
    mutators::{Donors, MUTATORS, mutate},
    syntax::{parse, write},
};

const PROGRAM: &str = "
from __future__ import annotations
import math

def area(radius, scale=1.0):
    '''The area of a circle.'''
    return math.pi * radius ** 2 * scale

values = [area(r) for r in (1, 2, 3)]
assert values[0] < values[-1], 'areas grow'
total = 0
for value in values:
    if value > 4 and not value > 20:
        total += round(value)
    else:
        total -= 1
try:
    {'a': 1}['b']
except KeyError as exc:
    print(str(exc).upper(), len(values), sorted(set(values))[1:])
print(f'{total:>5}')
";

#[test]
fn every_mutator_changes_the_program_into_one_that_parses() {
    let body = parse(PROGRAM).unwrap();
    let mut donors = Donors::default();
    donors.add(&body, &mut Rng::with_seed(0), 40);
    let original = write(&body);
    for (at, (name, _)) in MUTATORS.iter().enumerate() {
        // All the weight on one mutator, and a seed that does not pick another at random.
        let weights: Vec<f64> = (0..MUTATORS.len())
            .map(|other| f64::from(u8::from(other == at)))
            .collect();
        let mutants: Vec<_> = (0..200)
            .filter_map(|seed| mutate(&original, &mut Rng::with_seed(seed), &donors, &weights))
            .filter(|(_, applied)| applied.contains(name))
            .collect();
        assert!(!mutants.is_empty(), "{name} never applied");
        assert!(
            mutants.iter().any(|(mutant, _)| *mutant != original),
            "{name} never changed the program"
        );
        for (mutant, _) in &mutants {
            assert!(
                parse(mutant).is_some(),
                "{name} wrote a program that does not parse:\n{mutant}"
            );
        }
    }
}

#[test]
fn mutation_is_deterministic_for_a_seed() {
    let weights = vec![1.0; MUTATORS.len()];
    let donors = Donors::default();
    let mutant = |seed| mutate(PROGRAM, &mut Rng::with_seed(seed), &donors, &weights);
    assert_eq!(mutant(7), mutant(7));
    assert_ne!(mutant(7), mutant(8));
}

#[test]
fn instrumented_program_prints_values_and_guards_statements() {
    let program = instrument(
        &parse("from __future__ import annotations\n'doc'\nx = [1]\nassert x, 'm'\nx.pop()\ndef f():\n    x[0]\n")
            .unwrap(),
    );
    assert!(program.cpython.contains("value.item()"));
    let body = program.monty.split("return False\n").nth(1).unwrap();
    assert_snapshot!(body, @"
    try:
        'doc'
    except Exception as _fz_exc:
        print('EXC', type(_fz_exc).__name__, _fz_exc)
    try:
        x = [1]
    except Exception as _fz_exc:
        print('EXC', type(_fz_exc).__name__, _fz_exc)
    try:
        _fz_obs(x)
    except Exception as _fz_exc:
        print('EXC', type(_fz_exc).__name__, _fz_exc)
    try:
        _fz_obs(x.pop())
    except Exception as _fz_exc:
        print('EXC', type(_fz_exc).__name__, _fz_exc)
    try:

        def f():
            _fz_obs(x[0])
    except Exception as _fz_exc:
        print('EXC', type(_fz_exc).__name__, _fz_exc)
    ");
}
