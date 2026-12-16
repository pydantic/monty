//! Dump compatibility across builds.
//!
//! The dump codec names every field and variant, so a data-layout change made
//! after a dump was written must still load it. Two tests pin that property:
//! a checked-in dump written by an earlier build of the current
//! `DUMP_VERSION`, and a synthetic old/new type pair round-tripped through the
//! codec itself.

use std::{env, fs, path::PathBuf, thread, time::Duration};

use insta::assert_snapshot;
use monty::{DUMP_VERSION, Dump, MontyRepl, MontyRun, ReplProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExecutionClock, MontyObject, MontyType, NameLookupResult, PrintWriter, ResourceTracker,
};
use serde::{Deserialize, Serialize};

/// Environment variable that rewrites the fixture instead of checking it.
const UPDATE_FIXTURE: &str = "UPDATE_DUMP_FIXTURE";

/// Builds the state the fixture holds: the common heap types, live iterators,
/// functions, classes and a cycle, ahead of a suspension on a host call whose
/// arguments carry heap values.
const FIXTURE_STATE: &str = r"
import collections
import dataclasses
import datetime
import functools
import itertools
import pathlib
import random
import re

big = 2**100
neg = -7
f = 3.5
s = 'héllo'
b = b'\x00\x01bytes'
xs = [1, 2.5, 'three', None, True]
t = (1, 'two')
d = {'a': 1, 'b': [2, 3], 3: 'int key'}
st = {1, 2, 3}
fs = frozenset({'x', 'y'})
dq = collections.deque([1, 2, 3], maxlen=5)
Point = collections.namedtuple('Point', ['x', 'y'])
p = Point(1, 2)

@dataclasses.dataclass
class Item:
    name: str
    qty: int = 0


item = Item('widget', 3)


class Counter:
    total = 0

    def __init__(self, start):
        self.value = start

    def bump(self):
        self.value += 1
        return self.value


c = Counter(10)
c.bump()


def make_adder(n):
    def add(x):
        return x + n

    return add


add5 = make_adder(5)


it = iter([1, 2])
next(it)

try:
    raise ValueError('boom')
except ValueError as exc:
    err = exc

dt = datetime.datetime(2024, 1, 2, 3, 4, 5, 678901)
dlt = datetime.timedelta(days=1, seconds=2)
pat = re.compile(r'(\d+)-(\w+)')
m = pat.match('12-ab')
part = functools.partial(add5, 1)
cycle = []
cycle.append(cycle)

day = datetime.date(2024, 5, 6)
tz = datetime.timezone(datetime.timedelta(hours=2), 'X')
tm = datetime.time(1, 2, 3)
raw = b'\x07\x08' + b'\x09'
rg = range(2, 10, 3)
sl = slice(1, 5, 2)
bound = c.bump
kv, iv, vv = d.keys(), d.items(), d.values()
rnd = random.Random(42)
rnd.random()
dq_it = iter(dq)
next(dq_it)
t_it = iter(t)
next(t_it)
b_it = iter(raw)
next(b_it)
di_it = iter(d.items())
next(di_it)
s_it = iter(st)
next(s_it)
call_it = iter(lambda: 7, 0)
rows = map(next, [iter([3]), iter([]), iter([5])])


def consume_rows():
    return [value for value in rows]


joined = '-'.join(['x', 'y'])
str_it = iter('abc')
next(str_it)
range_it = iter(range(3))
next(range_it)
dk_it = iter(d)
next(dk_it)
dv_it = iter(d.values())
next(dv_it)
counter = itertools.count(5)
next(counter)
alias = list[int]
opt = int | None
where = pathlib.Path('/data') / 'file.txt'
relative_globals = {'__package__': 'os'}
exec('def leaf(path):\n    from .path import basename\n    return basename(path)', relative_globals)


def with_default(x, y=[1]):
    return x + len(y)


def gen_values(start):
    received = yield start
    yield (start, received)
    return 'gen-done'


gen_started = gen_values(1)
next(gen_started)
gen_fresh = gen_values(5)


def gen_delegate():
    result = yield from gen_values(7)
    yield result


gen_outer = gen_delegate()
next(gen_outer)
stop_exc = StopIteration([1])


def exec_host(xs, d, b):
    g = {'host_call': host_call, 'xs': xs, 'd': d, 'b': b}
    exec('out = host_call(xs, d, b)', g)
    return g['out']


pending_log = []


class Pending:
    def __init__(self, xs, d, b):
        try:
            raise KeyError('pending')
        except KeyError:
            try:
                self.result = exec_host(xs, d, b)
            finally:
                pending_log.append('finally')
";

/// The host call the fixture is suspended on, from inside an `exec()` frame with a
/// globals dict, a `finally` block, an `except` handler and an `__init__`.
const FIXTURE_CALL: &str = "Pending(xs, d, b).result + 1";

/// Fed after restoring and resuming the fixture: every value must have survived.
const FIXTURE_CHECK: &str = r"
assert type(Counter) is Counter.__class__ is type
class RestoredSubclass(Counter): pass
assert type(RestoredSubclass) is type and isinstance(RestoredSubclass(1), Counter)
assert big == 2**100 and neg == -7 and f == 3.5 and s == 'héllo'
assert b == b'\x00\x01bytes'
assert xs == [1, 2.5, 'three', None, True] and t == (1, 'two')
assert d == {'a': 1, 'b': [2, 3], 3: 'int key'}
assert st == {1, 2, 3} and fs == frozenset({'x', 'y'})
assert list(dq) == [1, 2, 3] and dq.maxlen == 5
assert p == Point(1, 2) and p.x == 1
assert item == Item('widget', 3)
assert c.value == 11 and c.bump() == 12 and Counter.total == 0
assert add5(1) == 6 and part() == 6
assert next(it) == 2
assert str(err) == 'boom' and isinstance(err, ValueError)
assert dt.microsecond == 678901 and dlt.days == 1
assert m.groups() == ('12', 'ab') and pat.sub('X', '1-a 2-b') == 'X X'
assert cycle[0] is cycle
assert day == datetime.date(2024, 5, 6) and tm == datetime.time(1, 2, 3)
assert tz.utcoffset(None) == datetime.timedelta(hours=2) and tz.tzname(None) == 'X'
assert raw == b'\x07\x08\x09' and list(rg) == [2, 5, 8]
assert (sl.start, sl.stop, sl.step) == (1, 5, 2)
assert bound() == 13 and c.value == 13
assert list(kv) == ['a', 'b', 3] and list(vv) == [1, [2, 3], 'int key'] and ('a', 1) in iv
fresh = random.Random(42)
fresh.random()
assert rnd.random() == fresh.random()
assert list(dq_it) == [2, 3] and list(t_it) == ['two'] and list(b_it) == [8, 9]
assert list(di_it) == [('b', [2, 3]), (3, 'int key')] and len(list(s_it)) == 2
assert next(call_it) == 7
assert consume_rows() == [3] and consume_rows() == [5]
assert pending_log == ['finally']
assert joined == 'x-y' and list(str_it) == ['b', 'c'] and list(range_it) == [1, 2]
assert list(dk_it) == ['b', 3] and list(dv_it) == [[2, 3], 'int key'] and next(counter) == 6
assert alias == list[int] and opt == (int | None) and str(where) == '/data/file.txt'
assert with_default(1) == 2
assert relative_globals['leaf']('/data/file.txt') == 'file.txt'
assert gen_started.send('x') == (1, 'x') and next(gen_fresh) == 5
assert next(gen_outer) == (7, None) and next(gen_outer) == 'gen-done' and stop_exc.value == [1]
assert functools.reduce(lambda a, b: a + b, [1, 2, 3]) == 6
assert add5(2) == 7
(result, c.value)
";

/// Retained name identities, also present in this branch's permanent v16 fixture.
const OWNED_NAME_CHECK: &str = r"
assert Dynamic.__name__ is shared_name
assert Dynamic.__qualname__ is shared_name
assert Dynamic.self_ref is Dynamic
assert Named.__name__ is shared_name
assert Named.__qualname__ is shared_name
assert named._fields[0] is shared_name
assert getattr(named, shared_name) == 5
";

/// Retained heap names survive snapshots written by the current producer.
#[test]
fn owned_name_identities_survive_dump_restore() {
    let mut repl = MontyRepl::new("names.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
import collections
shared_name = ''.join(['Shared', 'LongIdentityName'])
Dynamic = type(shared_name, (), {})
Named = collections.namedtuple(shared_name, [shared_name])
named = Named(5)
Dynamic.self_ref = Dynamic
",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    let bytes = dump("names.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected an idle session");
    };
    restored
        .feed_run(OWNED_NAME_CHECK, vec![], PrintWriter::Disabled)
        .unwrap();
}

/// Checks that the current-version fixture still loads and runs.
/// If the format changed, check both compatibility directions against published releases
/// before updating the fixture with `UPDATE_DUMP_FIXTURE=1 cargo test -p monty --test dump_compat`.
/// Do not overwrite a fixture for a published dump version to make this test pass.
#[test]
fn fixture_dump_loads_and_resumes() {
    let path = fixture_path();
    if env::var_os(UPDATE_FIXTURE).is_some() {
        let mut repl = MontyRepl::new("fixture.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run(FIXTURE_STATE, vec![], PrintWriter::Stdout).unwrap();
        let mut progress = repl.feed_start(FIXTURE_CALL, vec![], PrintWriter::Stdout).unwrap();
        // `host_call` is looked up from inside `exec_host`, where it is not yet defined
        while let ReplProgress::NameLookup(lookup) = progress {
            let host = MontyObject::function(lookup.name.clone(), None);
            progress = lookup
                .resume(NameLookupResult::Value(host), PrintWriter::Stdout)
                .unwrap();
        }
        let ReplProgress::FunctionCall(call) = &progress else {
            panic!("the fixture must suspend on host_call, got {progress:?}");
        };
        assert_eq!(call.function_name, "host_call");
        let bytes = dump("fixture.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        eprintln!("updated {}", path.display());
        let call = progress.into_function_call().expect("suspended on host_call");
        call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
        return;
    }
    let bytes = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "failed to read {}: {err}; regenerate with {UPDATE_FIXTURE}=1 cargo test -p monty --test dump_compat",
            path.display()
        )
    });
    check_fixture(&bytes);
}

fn check_fixture(bytes: &[u8]) {
    let loaded = Dump::load(bytes).expect("a supported fixture loads");
    assert_eq!(loaded.script_name, "fixture.py");
    assert!(loaded.type_check.is_none());
    let Session::Suspended(progress) = loaded.state else {
        panic!("fixture was dumped suspended on a host call");
    };
    assert_eq!(progress.tracker().execution_clock(), ExecutionClock::Wall);
    let call = progress.into_function_call().expect("suspended on host_call");
    assert_eq!(call.function_name, "host_call");
    // the call arguments are a value graph of their own inside the dump
    assert_eq!(
        call.args.args().collect::<Vec<_>>(),
        vec![
            MontyObject::list([
                MontyObject::int(1),
                MontyObject::float(2.5),
                MontyObject::string("three"),
                MontyObject::none(),
                MontyObject::bool(true),
            ]),
            MontyObject::dict([
                (MontyObject::string("a"), MontyObject::int(1)),
                (
                    MontyObject::string("b"),
                    MontyObject::list([MontyObject::int(2), MontyObject::int(3)]),
                ),
                (MontyObject::int(3), MontyObject::string("int key")),
            ]),
            MontyObject::bytes(b"\x00\x01bytes".as_slice()),
        ]
    );
    let progress = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
    let (mut repl, value) = progress.into_complete().expect("host_call resumed to completion");
    assert_eq!(value, MontyObject::int(42));
    repl.feed_run("result = 42", vec![], PrintWriter::Stdout).unwrap();
    let checked = repl.feed_run(FIXTURE_CHECK, vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(
        checked,
        MontyObject::tuple(vec![MontyObject::int(42), MontyObject::int(13)])
    );
}

/// Older fixtures, including the independent upstream v16, retain usable namedtuple names.
#[test]
fn upstream_fixtures_load_after_name_ownership_bump() {
    let upstream_v16 = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dump_v16_main.bin");
    for path in (14..DUMP_VERSION).map(fixture_path_for).chain([upstream_v16]) {
        let bytes = fs::read(&path).expect("the permanent fixture exists");
        let loaded = Dump::load(&bytes).expect("older dumps remain supported");
        assert_eq!(loaded.script_name, "fixture.py");
        let Session::Suspended(progress) = loaded.state else {
            panic!("fixture was dumped suspended on a host call");
        };
        let call = progress.into_function_call().expect("suspended on host_call");
        let progress = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
        let (mut repl, value) = progress.into_complete().expect("host_call resumed to completion");
        assert_eq!(value, MontyObject::int(42));
        if path == fixture_path_for(16) {
            repl.feed_run(OWNED_NAME_CHECK, vec![], PrintWriter::Disabled).unwrap();
        }
        repl.feed_run(
            "assert p.x == 1\nassert p._fields == ('x', 'y')\nassert p._replace(x=3).x == 3\nassert Point.__name__ == 'Point'",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    }
}

/// The state in `names_v15.bin`, written by upstream commit 7b9c5061 (version 15).
/// Host inputs add `host_type` named `LegacyHostTypeName` and `host_tuple` equal to
/// `LegacyHostTupleName(legacy_host_field=7)`. Never regenerate this fixture.
#[expect(dead_code, reason = "documents what the checked-in fixture holds")]
const LEGACY_NAME_STATE: &str = r"import collections
name = ''.join(['Legacy', 'DynamicName'])
Dynamic = type(name, (), {})
Dynamic.self_ref = Dynamic
Named = collections.namedtuple(name, [name], defaults=[5])
named = Named()";

/// Old copied names in all four owner types become owned strings, including through direct serde.
#[test]
fn legacy_name_text_upgrades_to_owned_strings() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/names_v15.bin");
    let bytes = fs::read(path).unwrap();
    for direct_serde in [true, false] {
        let loaded = if direct_serde {
            minicbor_serde::from_slice::<Dump>(&bytes[8..]).expect("direct serde restores legacy names too")
        } else {
            Dump::load(&bytes).expect("the upgraded dump loads")
        };
        let Session::Idle(mut repl) = loaded.state else {
            panic!("the fixture was dumped idle");
        };
        repl.feed_run(
            r"assert Dynamic.__name__ == name
assert Dynamic.self_ref is Dynamic
assert Named.__name__ == name
assert named._fields == (name,)
assert getattr(named, name) == 5
assert named._replace(**{name: 6})[0] == 6
assert host_type.__name__ == 'LegacyHostTypeName'
assert host_tuple.legacy_host_field == 7
assert repr(host_tuple) == 'LegacyHostTupleName(legacy_host_field=7)'
saved = (Dynamic.__name__, Named.__name__, named._fields[0], host_type.__name__)
assert Dynamic.__name__ is saved[0]
assert Named.__name__ is saved[1]
assert named._fields[0] is saved[2]
assert host_type.__name__ is saved[3]",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
        let roundtripped = dump("legacy_names.py", None, &[], SessionRef::Idle(&repl)).unwrap();
        Dump::load(&roundtripped).expect("upgraded names re-encode and reload");
        repl.feed_run(
            "Dynamic.self_ref = None\nDynamic = Named = named = host_type = host_tuple = None\nassert saved == (name, name, name, 'LegacyHostTypeName')",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    }
}

/// Saving only integer IDs must not let a later feed recycle a compiled function's strings.
#[test]
fn function_strings_survive_separate_feeds_and_idle_dumps() {
    let mut repl = MontyRepl::new("constants.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "def first_literal_name():\n    return 'first_long_string_value'\ndef second_literal_name():\n    return 'second_long_string_value'",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    for code in [
        "first = id(first_literal_name())",
        "second = id(second_literal_name())",
        "name = id(first_literal_name.__name__)",
        "other = id(second_literal_name.__name__)",
        "assert len({first, second, name, other}) == 4",
    ] {
        repl.feed_run(code, vec![], PrintWriter::Disabled).unwrap();
    }
    let bytes = dump("constants.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected an idle session");
    };
    restored
        .feed_run(
            r"
assert id(second_literal_name()) == second
assert id(first_literal_name()) == first
assert id(second_literal_name.__name__) == other
assert id(first_literal_name.__name__) == name
del first_literal_name
",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    restored
        .feed_run(
            "assert id('first_long_string_value') == first",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
}

/// Literal IDs remain distinct even when no Python variable holds the strings during a host call.
#[test]
fn string_constants_survive_suspension() {
    let repl = MontyRepl::new("constants.py", ResourceTracker::default(), CompileOptions::default());
    let progress = repl
        .feed_start(
            r"
from sys import intern

def example_function_name():
    return 'example_function_name'

def short():
    return 'short'

class ExampleClassNameLong:
    @property
    def example_property_name(self):
        return 1

class_name = 'ExampleClassNameLong'
property_name = 'example_property_name'
assert ExampleClassNameLong.__name__ is class_name
assert ExampleClassNameLong.__qualname__ is class_name
assert ExampleClassNameLong.example_property_name.__name__ is property_name
assert example_function_name.__module__ is __name__
first = id('first_long_string_value')
second = id('second_long_string_value')
assert first != second
name = id(example_function_name.__name__)
assert name == id(example_function_name())
assert short.__name__ is short()
answer = host_value
assert first == id('first_long_string_value')
assert second == id('second_long_string_value')
assert name == id(example_function_name.__qualname__)
assert example_function_name.__name__ is intern(example_function_name())
answer
",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    let bytes = dump("constants.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    let Session::Suspended(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a suspended execution");
    };
    let result = restored
        .into_name_lookup()
        .unwrap()
        .resume(NameLookupResult::Value(MontyObject::int(42)), PrintWriter::Disabled)
        .unwrap();
    let (completed, value) = result.into_complete().unwrap();
    assert_eq!(value, MontyObject::int(42));

    // Completion and abandonment both release module literals but retain the function's strings.
    for mut repl in [completed, progress.into_repl()] {
        repl.feed_run(
            "fresh = ''.join(['first_long_', 'string_value'])\nassert intern(fresh) is fresh\nassert id(example_function_name()) == name",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    }
}

#[test]
fn runtime_interns_survive_dump_only_while_referenced() {
    let mut repl = MontyRepl::new("intern.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
from sys import intern
kept = intern(''.join(['canonical-', 'string-from-pieces']))
computed = 'é' * 7 + 'x'
short = intern(computed)
short_id = id(short)
boundary_heap = intern('🐍' * 4)
discarded = intern(''.join(['discarded-', 'string-from-pieces']))
discarded = None

def load_literal():
    return 'saved-long-literal'

saved = load_literal()
",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();

    let bytes = dump("intern.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let kept = b"canonical-string-from-pieces";
    let discarded = b"discarded-string-from-pieces";
    assert!(bytes.windows(kept.len()).any(|window| window == kept));
    assert!(!bytes.windows(discarded.len()).any(|window| window == discarded));

    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("dumped idle");
    };
    restored
        .feed_run(
            r"
literal = 'canonical-string-from-pieces'
assert literal is kept
assert load_literal() is saved
assert 'saved-long-literal' is saved
assert intern(literal) is kept
kept = None
assert intern(literal) is literal
assert short == computed
assert short is not computed
assert id(short) == short_id
assert id(short) != id(computed)
assert {short: 1}[computed] == 1
assert 'éééééééx' is short
assert '🐍🐍🐍🐍' is boundary_heap
assert intern('éééééééx') is short
assert intern(boundary_heap) is boundary_heap
assert intern('🐍' * 4) is boundary_heap
",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
}

/// Interns reachable only through a collected cycle leave the weak index too.
#[cfg(feature = "test-hooks")]
#[test]
fn collecting_cycles_releases_runtime_interns() {
    let mut repl = MontyRepl::new("intern.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
import gc
from sys import intern

def make_cycle():
    cycle = []
    cycle.append(cycle)
    cycle.append(intern(''.join(['cycled-', 'string-from-pieces'])))

gc.disable()
make_cycle()
assert gc.collect() > 0
",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    repl.feed_run(
        "literal = 'cycled-string-from-pieces'\nassert intern(literal) is literal",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
}

/// The class definitions in `dataclasses_v13.bin`, kept for reference: the
/// fixture was written by the 1.1.0 release, before `@dataclass` generated
/// methods. It must never be regenerated, since this build writes generated
/// methods and the test would then check nothing.
#[expect(dead_code, reason = "documents what the checked-in fixture holds")]
const LEGACY_DATACLASS_STATE: &str = r"
import dataclasses
from dataclasses import dataclass


@dataclass(frozen=True)
class Frozen:
    x: int
    y: int = 2


@dataclass
class Plain:
    xs: list
    n: int = 0


@dataclass(eq=False)
class NoEq:
    a: int


@dataclass
class OwnRepr:
    a: int

    def __repr__(self):
        return 'own'


@dataclass(frozen=True)
class FrozenHook:
    x: int

    def __setattr__(self, name, value):
        pass


def late_hook(self):
    self.n = 100


Plain.__post_init__ = late_hook
f = Frozen(1)
p = Plain([1])
";

/// Run against the upgraded classes: each behaves as its decoration said, and a
/// `__post_init__` attached after decoration still never runs.
const LEGACY_DATACLASS_CHECK: &str = r#"assert f == Frozen(1, 2)
assert hash(f) == hash((1, 2))
assert repr(f) == 'Frozen(x=1, y=2)'
try:
    f.x = 5
    assert False, 'expected FrozenInstanceError'
except dataclasses.FrozenInstanceError as e:
    assert str(e) == "cannot assign to field 'x'"
assert p == Plain([1])
assert Plain([2]).n == 0
assert p.n == 0
assert Plain.__hash__ is None
assert NoEq(1) != NoEq(1)
assert repr(OwnRepr(1)) == 'own'
assert OwnRepr(1) == OwnRepr(1)
hooked = FrozenHook(3)
assert hooked.x == 3
try:
    hooked.x = 4
    assert False, 'expected FrozenInstanceError'
except dataclasses.FrozenInstanceError as e:
    assert str(e) == "cannot assign to field 'x'"
"#;

/// Dataclasses decorated by a build that generated no methods load with their
/// methods generated (see `dataclasses::legacy`), and a re-dump of the upgraded
/// session, written at the current version, loads the same way without one.
#[test]
fn legacy_dataclasses_upgrade_on_load() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dataclasses_v13.bin");
    let mut bytes = fs::read(&path).unwrap();
    for _ in 0..2 {
        let loaded = Dump::load(&bytes).expect("the fixture and its re-dump load");
        let Session::Idle(mut repl) = loaded.state else {
            panic!("the fixture was dumped idle");
        };
        repl.feed_run(LEGACY_DATACLASS_CHECK, vec![], PrintWriter::Stdout)
            .unwrap();
        bytes = dump("dataclasses.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    }
}

/// The snippet suspended in `dataclasses_v13_suspended.bin`, kept for reference:
/// the 1.1.0 release ran it up to the `host_value` lookup and dumped it. The
/// classes are the in-flight snippet's, so their names live in the executor's
/// interns, not the session's. Never regenerate it, as with the idle fixture.
#[expect(dead_code, reason = "documents what the checked-in fixture holds")]
const LEGACY_SUSPENDED_SNIPPET: &str = r#"import dataclasses
from dataclasses import dataclass


@dataclass(frozen=True)
class Frozen:
    x: int
    y: int = 2


@dataclass
class Plain:
    xs: list
    n: int = 0


f = Frozen(1)
answer = host_value
assert answer == 42
assert f == Frozen(1, 2)
assert hash(f) == hash((1, 2))
assert repr(f) == 'Frozen(x=1, y=2)'
try:
    f.x = 5
    assert False, 'expected FrozenInstanceError'
except dataclasses.FrozenInstanceError as e:
    assert str(e) == "cannot assign to field 'x'"
assert Plain([1]) == Plain([1])
assert repr(Plain([1])) == 'Plain(xs=[1], n=0)'
assert Plain.__hash__ is None
"#;

/// A version 13 dump suspended mid-snippet upgrades its dataclasses too: the
/// resumed snippet's own asserts check them.
#[test]
fn legacy_dataclasses_upgrade_in_a_suspended_session() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dataclasses_v13_suspended.bin");
    let loaded = Dump::load(&fs::read(&path).unwrap()).expect("a version 13 suspended dump loads");
    let Session::Suspended(progress) = loaded.state else {
        panic!("the fixture was dumped suspended");
    };
    let lookup = progress.into_name_lookup().expect("suspended on `host_value`");
    let progress = lookup
        .resume(NameLookupResult::Value(MontyObject::int(42)), PrintWriter::Stdout)
        .unwrap();
    assert!(progress.into_complete().is_some(), "the snippet runs to completion");
}

/// The state in `dataclasses_v13_hook_owns_class.bin`, kept for reference: the
/// 1.1.0 release ran it and dumped it idle. `A.__delattr__` holds the only
/// reference to `B`, a later class. Never regenerate it.
#[expect(dead_code, reason = "documents what the checked-in fixture holds")]
const LEGACY_HOOK_OWNS_CLASS_STATE: &str = r"from dataclasses import dataclass


@dataclass(frozen=True, eq=False)
class A:
    x: int


def attach():
    @dataclass
    class B:
        y: int

    A.__delattr__ = B


attach()
";

/// Upgrading `A` replaces the hook holding the last reference to `B`, a class
/// still waiting for its own upgrade; the load must not touch `B` once freed.
#[test]
fn legacy_upgrade_survives_freeing_a_queued_class() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dataclasses_v13_hook_owns_class.bin");
    let loaded = Dump::load(&fs::read(&path).unwrap()).expect("a version 13 dump loads");
    let Session::Idle(mut repl) = loaded.state else {
        panic!("the fixture was dumped idle");
    };
    repl.feed_run(
        r#"import dataclasses
a = A(1)
assert repr(a) == 'A(x=1)'
try:
    A.__delattr__(a, 'x')
    assert False, 'expected FrozenInstanceError'
except dataclasses.FrozenInstanceError as e:
    assert str(e) == "cannot delete field 'x'"
attach()
assert type(A.__delattr__) is type and A.__delattr__(3).y == 3"#,
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
}

/// The snippet in `eval_offsets_v14_suspended.bin`, kept for reference: a
/// version 14 build fed it and dumped it suspended on `host_value`. That build
/// measured eval positions after stripping all leading whitespace. Never
/// regenerate it.
#[expect(dead_code, reason = "documents what the checked-in fixture holds")]
const LEGACY_EVAL_OFFSETS_SNIPPET: &str = r"x = eval('\u2000\n(host_value,\n 1/0)')";

/// A version 14 eval snippet's positions are rebased onto its full source, so
/// the `1/0` raised after resuming is located on line 3 rather than inside the
/// stripped `\u2000`.
#[test]
fn legacy_eval_offsets_upgrade() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/eval_offsets_v14_suspended.bin");
    let loaded = Dump::load(&fs::read(&path).unwrap()).expect("a version 14 suspended dump loads");
    let Session::Suspended(progress) = loaded.state else {
        panic!("the fixture was dumped suspended");
    };
    let lookup = progress.into_name_lookup().expect("suspended on `host_value`");
    let err = lookup
        .resume(NameLookupResult::Value(MontyObject::int(42)), PrintWriter::Stdout)
        .expect_err("1/0 raises");
    let frame = err.error.traceback().last().expect("the eval frame");
    assert_eq!(frame.filename, "<string>");
    assert_snapshot!(format!("{:?}..{:?}", frame.start, frame.end), @"CodeLoc { line: 3, column: 2 }..CodeLoc { line: 3, column: 5 }");
}

/// A current-version dump runs no upgrade, so a dataclass whose generated
/// methods were all rebound keeps its own hooks across a reload.
#[test]
fn rebound_dataclass_methods_survive_a_reload() {
    let mut repl = MontyRepl::new("rebound.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"from dataclasses import dataclass


@dataclass(frozen=True)
class F:
    x: int


def setter(self, name, value):
    pass


def deleter(self, name):
    pass


F.__init__ = lambda self, x: None
F.__repr__ = lambda self: 'own'
F.__eq__ = lambda self, other: True
F.__hash__ = lambda self: 1
F.__setattr__ = setter
F.__delattr__ = deleter
assert F.__setattr__ is setter
assert F.__delattr__ is deleter
",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let bytes = dump("rebound.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut repl) = Dump::load(&bytes).unwrap().state else {
        panic!("dumped idle");
    };
    repl.feed_run(
        "assert F.__setattr__ is setter
assert F.__delattr__ is deleter",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
}

/// Type objects as the pre-refactor build stored them: dict and set keys hashed
/// by type name, a generic alias, a chained exception, types held in class
/// bodies and constants, and `id(int)`. Written once by the build before the
/// native type table and never regenerated, so it checks those shims.
#[expect(
    dead_code,
    reason = "records the source of the pinned fixture, which is never regenerated"
)]
const TYPES_FIXTURE_STATE: &str = r"
import datetime
import json
from collections import Counter

by_type = {int: 'int', datetime.date: 'date', Counter: 'counter', ValueError: 'value', json.JSONDecodeError: 'json'}
type_set = {int, datetime.date, Counter, ValueError, json.JSONDecodeError}
alias = list[int]

try:
    try:
        raise KeyError('inner')
    except KeyError as inner:
        raise ValueError('outer') from inner
except ValueError as exc:
    chained = exc


class Holder:
    kind = int
    err = ValueError


Dynamic = type('Dynamic', (), {'x': 1})
int_id = id(int)
type_tuple = (int, str, ValueError, KeyError)


def suspended(n):
    got = host_call(n)
    t = type(got)
    if t is int:
        raise ValueError(f'got {got}')
    return t
";

/// The call the types fixture is suspended on.
#[expect(
    dead_code,
    reason = "records the source of the pinned fixture, which is never regenerated"
)]
const TYPES_FIXTURE_CALL: &str = "suspended(1)";

/// Fed after restoring the types fixture and resuming it into its `ValueError`.
const TYPES_FIXTURE_CHECK: &str = r"
assert by_type[int] == 'int' and by_type[datetime.date] == 'date' and by_type[Counter] == 'counter'
assert by_type[ValueError] == 'value' and by_type[json.JSONDecodeError] == 'json'
assert int in type_set and ValueError in type_set and json.JSONDecodeError in type_set
assert datetime.date in type_set and Counter in type_set and str not in type_set
assert alias == list[int] and repr(alias) == 'list[int]'
assert isinstance(chained, ValueError) and isinstance(chained, Exception)
assert repr(chained) == 'ValueError(\'outer\')'
assert isinstance(chained.__cause__, KeyError) and isinstance(chained.__cause__, LookupError)
assert Holder.kind is int and Holder.err is ValueError and Holder.kind(3) == 3
assert repr(Holder.err) == '<class \'ValueError\'>' and repr(Holder.kind) == '<class \'int\'>'
assert Dynamic.x == 1 and Dynamic().x == 1 and Dynamic.__name__ == 'Dynamic'
assert Dynamic.__qualname__ == 'Dynamic' and Dynamic.__module__ == '__main__' and Dynamic().__module__ == '__main__'
assert int_id == id(int)
assert type_tuple == (int, str, ValueError, KeyError)
try:
    raise json.JSONDecodeError
except ValueError:
    pass
caught = []
for t in type_tuple[2:]:
    try:
        raise t('x')
    except LookupError:
        caught.append('lookup')
    except Exception:
        caught.append('exception')
assert caught == ['exception', 'lookup']
'done'
";

/// The pre-refactor types fixture loads, resumes into the `ValueError` its
/// function raises, and every type-keyed value behaves as before.
#[test]
fn types_fixture_loads_and_resumes() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/types_v15.bin");
    let bytes = fs::read(&path).unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    let loaded = Dump::load(&bytes).expect("the pre-refactor types fixture loads");
    let Session::Suspended(progress) = loaded.state else {
        panic!("the types fixture was dumped suspended on a host call");
    };
    let call = progress.into_function_call().expect("suspended on host_call");
    assert_eq!(call.function_name, "host_call");
    let err = call
        .resume(MontyObject::int(7), PrintWriter::Stdout)
        .expect_err("the suspended function raises after calling type()");
    assert_snapshot!(err.error.summary(), @"ValueError: got 7");
    let mut repl = err.repl;
    let checked = repl.feed_run(TYPES_FIXTURE_CHECK, vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(checked, MontyObject::string("done"));
}

/// Dict and set entries persist their hash, so the hash of every kind of key
/// without a heap identity is part of the dump contract: a change here needs a
/// `DUMP_VERSION` bump.
#[test]
fn persisted_key_hashes_are_stable() {
    let mut repl = MontyRepl::new("hashes.py", ResourceTracker::default(), CompileOptions::default());
    let hashes = repl
        .feed_run(
            "import json, typing\n(hash(None), hash(...), hash(NotImplemented), hash(int), hash(ValueError), \
             hash(len), hash(json.dumps), hash(typing.Any))",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_snapshot!(hashes.py_repr(), @"(-7376904247260835724, -8418895208483869890, -7578619387304540654, -6751866591645121981, -8097107109803033201, 2456456309100923238, -5014982954702616963, 2858064283329581446)");
}

/// `id()` of an object without a heap identity is derived from its value, so a
/// session that stored one before a dump must see the same id after restoring.
#[test]
fn builtin_ids_are_stable() {
    let mut repl = MontyRepl::new("ids.py", ResourceTracker::default(), CompileOptions::default());
    let ids = repl
        .feed_run(
            "(id(len), id(type), id(ValueError), id(KeyError), id(int), id(list))",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_snapshot!(ids.py_repr(), @"(2097610, 2098122, 2105898, 2105642, 2113706, 2114058)");
}

/// Date and timedelta hashes must survive the storage-library migration because
/// dicts and sets persist them. Expected values come from the former storage types.
#[test]
fn persisted_calendar_hashes_are_stable() {
    let mut repl = MontyRepl::new("hashes.py", ResourceTracker::default(), CompileOptions::default());
    let hashes = repl
        .feed_run(
            "from datetime import date, timedelta\n\
         values = [date(1, 1, 1), date(1900, 3, 1), date(2000, 2, 29), date(2024, 6, 15), date.max, \
         timedelta(), timedelta(microseconds=-1), timedelta(days=-2, seconds=86399, microseconds=1), \
         timedelta(days=1, microseconds=1), timedelta.max]\n\
         tuple(hash(value) for value in values)",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_snapshot!(hashes.py_repr(), @"(5726848817805768197, -5905029044664614831, 8287707130111363081, -7491674403021461934, -4854198610469465321, 2435999049025295583, -7668848667738911443, 8954133621882991626, 1789700847611459173, -7132049192933483870)");
    repl.feed_run(
        "values.append(timedelta.min)\nby_value = {value: index for index, value in enumerate(values)}",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let bytes = dump("hashes.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("dump was idle");
    };
    let lookups = restored
        .feed_run(
            "tuple(by_value[value + timedelta(0)] for value in values)",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_snapshot!(lookups.py_repr(), @"(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10)");
}

/// Parsed timezones retain their Python identity and ownership across a dump.
#[test]
fn parsed_datetime_retains_timezone_identity() {
    let mut repl = MontyRepl::new("zones.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from datetime import datetime, timedelta\n\
         parsed = [datetime.strptime('2024-01-01 ' + offset, '%Y-%m-%d %z') \
         for offset in ['+0100', '-0530', '+0000']]\n\
         zones = [value.tzinfo for value in parsed]\n\
         identities = [id(zone) for zone in zones]",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let bytes = dump("zones.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("dump was idle");
    };
    let checked = restored
        .feed_run(
            r"for value, zone, identity in zip(parsed, zones, identities):
    assert value.tzinfo is zone
    assert id(value.tzinfo) == identity
    assert value.replace().tzinfo is zone
    assert value.timetz().tzinfo is zone
    assert (value + timedelta(days=1)).tzinfo is zone
True",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(checked, MontyObject::bool(true));
}

#[test]
fn bytes_regexes_survive_a_reload() {
    let mut repl = MontyRepl::new("regex.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
import re
pattern = re.compile(b'(?P<high>\xff)(!)?')
subject = bytes([97, 255])
match = pattern.search(subject)
valid_utf8 = re.compile(b'(ab)').match(b'ab')
lookahead = re.search(r'(?=(?P<suffix>é))', 'aé')
",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let bytes = dump("regex.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("dump was idle");
    };
    restored
        .feed_run(
            r"
assert pattern.pattern == b'(?P<high>\xff)(!)?'
assert pattern.fullmatch(b'\xff!').groups() == (b'\xff', b'!')
assert match.string is subject
assert match.group() == b'\xff'
assert match.groupdict() == {'high': b'\xff'}
assert match.span() == (1, 2)
assert valid_utf8.groups() == (b'ab',)
assert lookahead.group() == ''
assert lookahead.group('suffix') == 'é'
assert lookahead.span() == (1, 1)
assert lookahead.span(1) == (1, 2)
",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
}

/// The fixture for the current `DUMP_VERSION`; the name carries the version so
/// a bump creates a new fixture while older supported fixtures remain for compatibility tests.
fn fixture_path() -> PathBuf {
    fixture_path_for(DUMP_VERSION)
}

fn fixture_path_for(version: u16) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("dump_v{version}.bin"))
}

/// A record as an older build wrote it.
#[derive(Serialize)]
struct RecordV1 {
    id: u32,
    name: String,
    kind: KindV1,
    retired: bool,
}

#[derive(Serialize)]
enum KindV1 {
    Alpha,
    Beta(u8),
}

/// The same record after every kind of layout edit: a field inserted before
/// the others, one renamed, one removed, one appended, and a variant inserted
/// mid-enum.
#[derive(Debug, PartialEq, Deserialize)]
struct RecordV2 {
    #[serde(default)]
    inserted: Option<String>,
    id: u32,
    #[serde(alias = "name")]
    label: String,
    kind: KindV2,
    #[serde(default)]
    appended: u64,
}

#[derive(Debug, PartialEq, Deserialize)]
enum KindV2 {
    Alpha,
    Gamma,
    Beta(u8),
}

/// The codec property the fixture test relies on, asserted here rather than
/// assumed from upstream: an older layout loads into the edited one.
#[test]
fn layout_edits_load_older_encodings() {
    for (old, expected) in [
        (
            RecordV1 {
                id: 1,
                name: "one".to_owned(),
                kind: KindV1::Alpha,
                retired: true,
            },
            RecordV2 {
                inserted: None,
                id: 1,
                label: "one".to_owned(),
                kind: KindV2::Alpha,
                appended: 0,
            },
        ),
        (
            RecordV1 {
                id: 2,
                name: "two".to_owned(),
                kind: KindV1::Beta(7),
                retired: false,
            },
            RecordV2 {
                inserted: None,
                id: 2,
                label: "two".to_owned(),
                kind: KindV2::Beta(7),
                appended: 0,
            },
        ),
    ] {
        let bytes = minicbor_serde::to_vec(&old).unwrap();
        assert_eq!(minicbor_serde::from_slice::<RecordV2>(&bytes).unwrap(), expected);
    }
}

/// Native and vendored modules keep their session identity through a dump.
#[test]
fn cached_modules_survive_a_dump() {
    let mut repl = MontyRepl::new("imports.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"import posixpath
import os
import sys
import fnmatch
sys.argv.append('--flag')
assert fnmatch.fnmatch(b'a.py', b'*.py')",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    let bytes = dump("imports.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("dump was idle");
    };
    restored
        .feed_run(
            r"import posixpath as path_again
import os.path as dotted
import sys as sys_again
import fnmatch as fnmatch_again
assert path_again is posixpath
assert dotted is os.path is posixpath
assert sys_again is sys
assert sys_again.argv == ['imports.py', '--flag']
assert fnmatch_again is fnmatch
assert fnmatch_again.fnmatch(b'a.py', b'*.py')",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
}

/// `fnmatch_v17.bin` was written by v1.7.0 with a saved native callable and its `id()`.
#[test]
fn legacy_native_fnmatch_alias_survives_vendoring() {
    let bytes = include_bytes!("fixtures/fnmatch_v17.bin");
    let Session::Idle(mut repl) = Dump::load(bytes).unwrap().state else {
        panic!("dump was idle");
    };
    repl.feed_run(
        r"import fnmatch
assert id(old_match) == old_id
assert old_match(b'a.py', b'*.py')
assert fnmatch.fnmatch is not old_match
assert fnmatch.filterfalse(['a.py', 'b.txt'], '*.py') == ['b.txt']",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
}

/// Legacy wall-clock snapshots retain consumed time across a resume.
#[test]
fn legacy_wall_clock_snapshot_preserves_consumption() {
    let bytes = include_bytes!("fixtures/dump_v14.bin");
    let loaded = Dump::load(bytes).unwrap();
    let Session::Suspended(progress) = loaded.state else {
        panic!("legacy fixture must be suspended");
    };
    let consumed = progress.tracker().elapsed();
    // Durations encoded by the frozen version-14 fixture, before CPU accounting.
    assert_eq!(consumed, Duration::from_nanos(10_029_209));
    assert_eq!(progress.tracker().feed_elapsed(), Duration::from_nanos(79_167));
    thread::sleep(Duration::from_millis(30));
    assert_eq!(progress.tracker().elapsed(), consumed);
    let call = progress.into_function_call().unwrap();
    let completed = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
    let (repl, value) = completed.into_complete().unwrap();
    assert_eq!(value, MontyObject::int(42));
    assert!(repl.tracker().elapsed() >= consumed);
}

/// Functions whose tracebacks read the location table: a binary operator, a call
/// after a loop, and an `exec()` body compiled from a second source.
const LOCATIONS_STATE: &str = r"
def add(a, b):
    return a + b


def outer(x):
    total = 0
    for i in range(3):
        total += i
    return add(x, total) * 2


def run_exec(src):
    exec(src)
";

/// Calls that raise through the functions in [`LOCATIONS_STATE`].
const LOCATIONS_CALLS: [&str; 2] = ["outer('x')", "run_exec('y = 1\\nz = y + None')"];

/// A dumped location table restores the tracebacks of freshly compiled code.
#[test]
fn location_tables_round_trip_tracebacks() {
    let repl = locations_repl();
    let bytes = dump("locations.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    assert_eq!(location_tracebacks(&bytes), fresh_location_tracebacks());
}

/// The first byte-string layout of the location table still loads.
/// `location_table_v1.bin` must never be regenerated: it pins that layout once a new one lands.
#[test]
fn location_table_v1_fixture_loads() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/location_table_v1.bin");
    if env::var_os(UPDATE_FIXTURE).is_some() && !path.exists() {
        let repl = locations_repl();
        fs::write(&path, dump("locations.py", None, &[], SessionRef::Idle(&repl)).unwrap()).unwrap();
    }
    let tracebacks = location_tracebacks(&fs::read(&path).unwrap());
    assert_eq!(tracebacks, fresh_location_tracebacks());
    assert_snapshot!(tracebacks.join("\n"), @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        outer('x')
        ~~~~~~~~~~
      File "<python-input-0>", line 10, in outer
        return add(x, total) * 2
               ~~~~~~~~~~~~~
      File "<python-input-0>", line 3, in add
        return a + b
               ~~~~~
    TypeError: can only concatenate str (not "int") to str
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        run_exec('y = 1\nz = y + None')
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
      File "<python-input-0>", line 14, in run_exec
        exec(src)
        ~~~~~~~~~
      File "<string>", line 2, in <module>
    TypeError: unsupported operand type(s) for +: 'int' and 'NoneType'
    "#);
}

/// Dumps written before the byte-string layout hold a map per entry, which still loads.
#[test]
fn per_entry_location_maps_still_load() {
    let loaded = Dump::load(&fs::read(fixture_path_for(14)).unwrap()).unwrap();
    let Session::Suspended(progress) = loaded.state else {
        panic!("fixture was dumped suspended on a host call");
    };
    let call = progress.into_function_call().unwrap();
    let progress = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
    let (mut repl, _) = progress.into_complete().unwrap();
    let err = repl
        .feed_run("with_default(None)", vec![], PrintWriter::Stdout)
        .unwrap_err();
    assert_snapshot!(err.to_string(), @r#"
    Traceback (most recent call last):
      File "<python-input-2>", line 1, in <module>
        with_default(None)
        ~~~~~~~~~~~~~~~~~~
      File "<python-input-0>", line 114, in with_default
        return x + len(y)
               ~~~~~~~~~~
    TypeError: unsupported operand type(s) for +: 'NoneType' and 'int'
    "#);
}

/// A session holding [`LOCATIONS_STATE`].
fn locations_repl() -> MontyRepl {
    let mut repl = MontyRepl::new("locations.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(LOCATIONS_STATE, vec![], PrintWriter::Stdout).unwrap();
    repl
}

/// The traceback of each of [`LOCATIONS_CALLS`] in the session `bytes` restores.
fn location_tracebacks(bytes: &[u8]) -> Vec<String> {
    LOCATIONS_CALLS
        .iter()
        .map(|call| {
            let Session::Idle(mut repl) = Dump::load(bytes).unwrap().state else {
                panic!("locations were dumped idle");
            };
            repl.feed_run(call, vec![], PrintWriter::Stdout)
                .unwrap_err()
                .to_string()
        })
        .collect()
}

/// The traceback of each of [`LOCATIONS_CALLS`] in a session that was never dumped.
fn fresh_location_tracebacks() -> Vec<String> {
    LOCATIONS_CALLS
        .iter()
        .map(|call| {
            locations_repl()
                .feed_run(call, vec![], PrintWriter::Stdout)
                .unwrap_err()
                .to_string()
        })
        .collect()
}

#[test]
fn table_forward_ref_evaluation_can_suspend_and_restore() {
    let run = MontyRun::new(
        "from annotationlib import ForwardRef\nForwardRef.evaluate(ForwardRef('f()'), globals={'f': f})".to_owned(),
        "test.py",
        vec!["f".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = run
        .start(
            vec![MontyObject::function("fetch", None)],
            ResourceTracker::default(),
            PrintWriter::Disabled,
        )
        .unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a running session")
    };
    for progress in [progress, *restored] {
        let call = progress.into_function_call().expect("expected the fetch call");
        assert_eq!(call.function_name, "fetch");
        let result = call
            .resume(MontyObject::type_object(MontyType::Int), PrintWriter::Disabled)
            .unwrap()
            .into_complete()
            .unwrap();
        assert_eq!(result, MontyObject::type_object(MontyType::Int));
    }
}

/// Classes written before descriptor hints existed still apply data-getter precedence.
#[test]
fn legacy_classes_default_to_descriptor_lookup() {
    let loaded = Dump::load(&fs::read(fixture_path_for(14)).unwrap()).unwrap();
    let Session::Suspended(progress) = loaded.state else {
        panic!("legacy fixture was suspended")
    };
    let progress = progress
        .into_function_call()
        .unwrap()
        .resume(MontyObject::int(41), PrintWriter::Disabled)
        .unwrap();
    let (mut repl, _) = progress.into_complete().unwrap();
    repl.feed_run(
        "assert c.value == 11\nCounter.value = property(lambda self: 42)\nassert c.value == 42\nassert getattr(c, 'value') == 42",
        vec![],
        PrintWriter::Disabled,
    ).unwrap();
}

#[test]
fn unicode_string_access_caches_rebuild_after_dump() {
    let mut repl = MontyRepl::new("strings.py", ResourceTracker::default(), CompileOptions::default());
    let setup = "text = 'aé中🐍' * 4096\nfor i in range(1000):\n    assert text[(i * 7919) % len(text)] == 'aé中🐍'[(i * 7919) % 4]\n";
    repl.feed_run(setup, vec![], PrintWriter::Stdout).unwrap();
    let bytes = dump("strings.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected idle session");
    };
    restored.feed_run("for i in range(1000):\n    assert text[(i * 7919) % len(text)] == 'aé中🐍'[(i * 7919) % 4]\nassert len(text) == 16384\nassert text[-2] == '中'\nassert text.find('中🐍', 100) == 102\nassert text.rfind('中🐍') == 16382\n", vec![], PrintWriter::Stdout).unwrap();
    let after = dump("strings.py", None, &[], SessionRef::Idle(&restored)).unwrap();
    let Session::Idle(mut restored_again) = Dump::load(&after).unwrap().state else {
        panic!("expected idle session after rebuilding the cursor");
    };
    restored_again
        .feed_run(
            "assert text[8190:8194] == '中🐍aé'\nassert text.find('中🐍', 8190) == 8190\n",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
}
