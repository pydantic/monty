/// Tests for regex behavior that cannot be tested via the datatest runner
/// (which runs tests against both CPython and Monty) — engine divergences from
/// CPython, and cases too slow for the runner's per-file timeout.
/// In particular, `fancy_regex` enforces a backtrack limit that CPython lacks,
/// so pathological patterns raise `PatternError` in Monty instead of hanging.
///
/// CPython's regex engine uses backtracking with no step limit. Pathological
/// patterns (e.g. `((a+)\2)+b` against 50+ 'a's) cause exponential-time hangs
/// that grow unboundedly — a denial-of-service vector. Monty uses `fancy_regex`
/// which enforces a default 1M-step backtrack limit, raising `re.PatternError`
/// when exceeded. This is strictly better behavior for a sandbox.
use monty::{MontyRepl, MontyRun};
use monty_types::{CompileOptions, ExcType, MontyObject, PrintWriter, ResourceLimits, ResourceTracker};

/// Helper to run Python code and return the string result.
fn run(code: &str) -> String {
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let result = ex.run_no_limits(vec![]).unwrap();
    let s: String = result.as_ref().try_into().unwrap();
    s
}

/// Verify that `fancy_regex`'s backtrack limit prevents ReDoS.
///
/// CPython's regex engine has no backtrack limit, so pathological patterns with
/// backreferences cause exponential-time hangs (e.g. `((a+)\2)+b` against 40 'a's
/// takes ~0.17s on CPython and doubles with each additional character, making it
/// completely unusable at ~50+ characters and a denial-of-service vector).
///
/// Monty uses `fancy_regex` which enforces a default 1M-step backtrack limit.
/// Patterns that exceed this limit raise `re.PatternError` instead of hanging,
/// making the sandbox safe against ReDoS attacks via backreference-based patterns.
///
/// Note: `fancy_regex` delegates simple patterns (no backreferences or lookaround)
/// to the `regex` crate's DFA engine, which guarantees linear-time matching.
/// The backtrack limit only applies to patterns that require the backtracking engine.
#[test]
fn backtrack_limit_prevents_redos() {
    // Pattern with backreference forces the backtracking engine.
    // ((a+)\2)+b tries to match repeated groups of a's where each group
    // is followed by its own backreference, then a 'b' that never appears.
    // This creates exponential backtracking paths.
    let result = run(r"
import re
try:
    re.search(r'((a+)\2)+b', 'a' * 40 + 'c')
    result = 'no error'
except re.PatternError as e:
    result = str(e)
result
");
    assert_eq!(
        result,
        "Error executing regex: Max limit for backtracking count exceeded"
    );
}

/// Verify that the backtrack limit also applies to compiled patterns.
#[test]
fn backtrack_limit_on_compiled_pattern() {
    let result = run(r"
import re
p = re.compile(r'((a+)\2)+b')
try:
    p.search('a' * 40 + 'c')
    result = 'no error'
except re.PatternError as e:
    result = str(e)
result
");
    assert_eq!(
        result,
        "Error executing regex: Max limit for backtracking count exceeded"
    );
}

/// Verify that non-fancy patterns (no backreferences/lookaround) are delegated
/// to the DFA engine and don't hit the backtrack limit even with large inputs.
#[test]
fn dfa_engine_handles_large_inputs() {
    // (a+)+b is pathological for backtracking engines but fancy_regex delegates
    // it to the regex crate's DFA engine since it has no fancy features.
    let result = run(r"
import re
m = re.search(r'(a+)+b', 'a' * 10000 + 'c')
assert m is None, 'no match expected'
'ok'
");
    assert_eq!(result, "ok");
}

/// Patterns whose compiled form exceeds the pattern cache's per-entry
/// `delegate_size_limit` are recompiled per call instead of retained — they must
/// still match identically. Lives here rather than `test_cases/` because
/// debug-build compilation of the expanded counted repeats is too slow for the
/// datatest runner's per-file timeout.
#[test]
fn oversize_pattern_not_cached_still_matches() {
    let result = run(r"
import re
m = re.fullmatch('(?:ab){3000}', 'ab' * 3000)
assert m is not None, 'oversize counted repeat fullmatch succeeds'
assert m.span() == (0, 6000), 'oversize counted repeat span'
assert re.findall('a{5000}', 'a' * 5000) == ['a' * 5000], 'oversize pattern findall'
'ok'
");
    assert_eq!(result, "ok");
}

#[test]
fn inline_capture_does_not_need_a_copy_budget() {
    for (pattern, subject, inline) in [
        ("'.*'", r"'abcdefghijklmno\n'", true),
        ("'.*'", r"'é' * 8 + '\n'", false),
        ("b'.*'", r"b'abcdefghijklmno\n'", false),
    ] {
        let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run(
            &format!("import re\nsubject = {subject}\nm = re.match({pattern}, subject)\nexpected = subject[:-1]"),
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();

        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(14));
        let result = repl.feed_run("m.group() == expected", vec![], PrintWriter::Disabled);
        if inline {
            assert_eq!(result.unwrap(), MontyObject::bool(true), "{subject}");
        } else {
            assert_eq!(result.unwrap_err().exc_type(), ExcType::MemoryError, "{subject}");
        }
    }
}

#[test]
fn pattern_method_type_error_messages() {
    // Pattern methods have a documented subject-type error wording difference.
    let result = run(r"
import re
pattern = re.compile('(a)')
try:
    pattern.search(1)
except TypeError as exc:
    assert str(exc) == 'expected string, not int'
else:
    assert False, 'search should require a string'
try:
    re.compile('a').search([1])
except (TypeError, ValueError) as exc:
    assert str(exc) == 'expected string, not list'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').match([1])
except (TypeError, ValueError) as exc:
    assert str(exc) == 'expected string, not list'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').fullmatch([1])
except (TypeError, ValueError) as exc:
    assert str(exc) == 'expected string, not list'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').findall([1])
except (TypeError, ValueError) as exc:
    assert str(exc) == 'expected string, not list'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').finditer([1])
except (TypeError, ValueError) as exc:
    assert str(exc) == 'expected string, not list'
else:
    assert False, 'expected argument error'
assert pattern.search('a').group() == 'a'
assert re.search('(a)|(b)', 'a').groups([1]) == ('a', [1])
assert re.search('(a)', 'a').groups() == ('a',)
'ok'

");
    assert_eq!(result, "ok");
}

#[test]
fn pattern_method_arity_errors() {
    let result = run(r"
import re
try:
    re.compile('a').search()
except (TypeError, ValueError) as exc:
    assert str(exc) == 'search() missing required argument \'string\' (pos 1)'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').match()
except (TypeError, ValueError) as exc:
    assert str(exc) == 'prefixmatch() missing required argument \'string\' (pos 1)'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').fullmatch()
except (TypeError, ValueError) as exc:
    assert str(exc) == 'fullmatch() missing required argument \'string\' (pos 1)'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').findall()
except (TypeError, ValueError) as exc:
    assert str(exc) == 'findall() missing required argument \'string\' (pos 1)'
else:
    assert False, 'expected argument error'
try:
    re.compile('a').finditer()
except (TypeError, ValueError) as exc:
    assert str(exc) == 'finditer() missing required argument \'string\' (pos 1)'
else:
    assert False, 'expected argument error'
'ok'
");
    assert_eq!(result, "ok");
}

#[test]
fn match_expand_respects_memory_limit() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "import re\nm = re.match('(.*)', 'a' * 1024)\ntpl = r'\\1' * 512",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(64 * 1024));
    let err = repl
        .feed_run("m.expand(tpl)", vec![], PrintWriter::Disabled)
        .unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}
