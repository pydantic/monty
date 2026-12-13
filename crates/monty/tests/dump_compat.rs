//! Current and frozen v40 snapshot round trips, plus rejection of older formats.

use insta::assert_snapshot;
use monty::{
    DUMP_VERSION, Dump, DumpError, MIN_SUPPORTED_DUMP_VERSION, MontyRepl, MontyRun, ReplProgress, Session, SessionRef,
    dump,
};
use monty_types::{
    CompileOptions, ExecutionClock, MontyObject, MontyType, NameLookupResult, PrintWriter, ResourceTracker,
};
use serde::{Deserialize, Serialize};

/// Builds the state the fixture holds: the common heap types, live iterators,
/// functions, classes and a cycle, ahead of a suspension on a host call whose
/// arguments carry heap values.
const FIXTURE_STATE: &str = concat!(
    include_str!("fixtures/concurrency/baseline/idle_state.py"),
    "\nrows = map(next, [iter([3]), iter([]), iter([5])])\n\ndef consume_rows():\n    return [value for value in rows]\n"
);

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
assert next(new_generator) is cycle
assert new_generator.send(cycle) is cycle
assert dormant_generator.send(cycle) is cycle
assert next(new_generator, 'done') == 'done'
assert next(dormant_generator, 'done') == 'done'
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
assert functools.reduce(lambda a, b: a + b, [1, 2, 3]) == 6
assert add5(2) == 7
(result, c.value)
";

/// Retained names share identity with the original string.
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

/// Current snapshots preserve the common heap types and suspended frames.
#[test]
fn current_dump_loads_and_resumes() {
    let bytes = current_fixture_dump();
    for _ in 0..2 {
        check_fixture_dump(&bytes);
    }
}

/// Header-only protocol probes: unsupported versions must fail before CBOR decoding.
#[test]
fn unsupported_versions_are_rejected_before_payload() {
    assert_eq!((MIN_SUPPORTED_DUMP_VERSION, DUMP_VERSION), (40, 62));
    for version in 0..MIN_SUPPORTED_DUMP_VERSION {
        let mut header = b"MONTY\0".to_vec();
        header.extend_from_slice(&version.to_le_bytes());
        assert_eq!(
            Dump::load(&header).unwrap_err(),
            DumpError::VersionTooOld {
                found: version,
                min_supported: MIN_SUPPORTED_DUMP_VERSION,
            }
        );
    }
    for version in [DUMP_VERSION + 1, u16::MAX] {
        let mut header = b"MONTY\0".to_vec();
        header.extend_from_slice(&version.to_le_bytes());
        assert_eq!(
            Dump::load(&header).unwrap_err(),
            DumpError::VersionTooNew {
                found: version,
                max_supported: DUMP_VERSION,
            }
        );
    }
}

/// Genuine v40 state loads without migration and re-dumps with the current header.
#[test]
fn frozen_v40_redumps_as_current_format() {
    for bytes in [
        include_bytes!("fixtures/baseline_v40/snapshots/idle.bin").as_slice(),
        include_bytes!("fixtures/baseline_v40/snapshots/handled.bin").as_slice(),
        include_bytes!("fixtures/baseline_v40/snapshots/unwinding.bin").as_slice(),
        include_bytes!("fixtures/baseline_v40/snapshots/internal.bin").as_slice(),
        include_bytes!("fixtures/baseline_v40/snapshots/queue.bin").as_slice(),
        include_bytes!("fixtures/baseline_v40/snapshots/host.bin").as_slice(),
    ] {
        assert_eq!(&bytes[..8], b"MONTY\0\x28\0");
        let loaded = Dump::load(bytes).unwrap();
        let state = match &loaded.state {
            Session::Idle(repl) => SessionRef::Idle(repl),
            Session::Suspended(progress) => SessionRef::Suspended(progress),
            Session::Running(progress) => SessionRef::Running(progress),
        };
        let current = dump("baseline.py", None, &[], state).unwrap();
        assert_eq!(u16::from_le_bytes([current[6], current[7]]), DUMP_VERSION);
        for state in [loaded.state, Dump::load(&current).unwrap().state] {
            match state {
                Session::Idle(repl) => drop(repl),
                Session::Suspended(progress) => drop(progress.into_repl()),
                Session::Running(_) => unreachable!("the frozen baseline contains REPL states"),
            }
        }
    }
}

/// Identity-only state and retained named helpers survive independent restores.
#[test]
fn anyio_group_identity_roundtrips() {
    for named in [false, true] {
        let binding = if named {
            "method = group.start_soon"
        } else {
            "create_task_group = None"
        };
        let invocation = if named {
            "method(child, 42)"
        } else {
            "group.start_soon(child, 42)"
        };
        let preflight = if named {
            "assert method(child, 0) is None"
        } else {
            "pass"
        };
        let expected = if named { "[0, 42]" } else { "[42]" };
        let source = format!(
            r"
import asyncio
from anyio import create_task_group
group = create_task_group()
{binding}
results = []
async def child(value):
    results.append(value)
async def main():
    async with group:
        {preflight}
        assert host_call() == 41
        try:
            group.create_task
            assert False
        except AttributeError:
            pass
        assert {invocation} is None
    assert results == {expected}
    return 42
asyncio.run(main())
"
        );
        let repl = MontyRepl::new("anyio.py", ResourceTracker::default(), CompileOptions::default());
        let mut progress = repl.feed_start(&source, vec![], PrintWriter::Stdout).unwrap();
        while let ReplProgress::NameLookup(lookup) = progress {
            let host = MontyObject::function(lookup.name.clone(), None);
            progress = lookup
                .resume(NameLookupResult::Value(host), PrintWriter::Stdout)
                .unwrap();
        }
        assert!(matches!(&progress, ReplProgress::FunctionCall(call) if call.function_name == "host_call"));
        let bytes = dump("anyio.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
        drop(progress.into_function_call().unwrap().into_repl());
        let frozen_name = b"anyio.TaskGroup.start_soon";
        assert_eq!(bytes.windows(frozen_name.len()).any(|part| part == frozen_name), named);
        for _ in 0..2 {
            let Session::Suspended(progress) = Dump::load(&bytes).unwrap().state else {
                panic!("expected host_call suspension");
            };
            let call = progress.into_function_call().unwrap();
            assert_eq!(call.function_name, "host_call");
            let progress = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
            let (_, value) = progress.into_complete().unwrap();
            assert_eq!(value, MontyObject::int(42));
        }
    }
}

fn current_fixture_dump() -> Vec<u8> {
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
    // Snapshots own manual heap references; abandon them contextually.
    drop(progress.into_function_call().unwrap().into_repl());
    bytes
}

fn check_fixture_dump(bytes: &[u8]) {
    let loaded = Dump::load(bytes).expect("the current snapshot loads");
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
    repl.feed_run(
        "assert owned_completion.value is cycle and cycle[1] is owned_completion\nassert owned_completion.args is owned_completion.args\nassert delegated_generator.send(cycle) is cycle\ntry:\n    next(delegated_generator)\n    assert False\nexcept StopIteration as done:\n    assert done.value is cycle and done.args[0] is cycle",
        vec![], PrintWriter::Stdout,
    ).unwrap();
    let checked = repl.feed_run(FIXTURE_CHECK, vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(
        checked,
        MontyObject::tuple(vec![MontyObject::int(42), MontyObject::int(13)])
    );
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
    let bytes = include_bytes!("fixtures/types_v50.bin");
    let loaded = Dump::load(bytes).expect("the pre-refactor types fixture loads");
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

/// Named-field codec behavior, independent of the supported dump version range.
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

/// Current state preserves a cancelled ancestor, active shield and exact signal.
#[test]
fn anyio_scope_snapshot_resumes_twice() {
    let repl = MontyRepl::new("scope.py", ResourceTracker::default(), CompileOptions::default());
    let mut progress = repl
        .feed_start(
            r"
import asyncio
import anyio
async def main():
    with anyio.CancelScope() as scope:
        scope.cancel()
        try:
            await rejected()
        except asyncio.CancelledError as caught:
            signal = caught
        with anyio.CancelScope(shield=True) as shield:
            assert host_call() == 41
            assert scope.cancel_called and not scope.cancelled_caught
            assert isinstance(signal, anyio.get_cancelled_exc_class())
        await rejected()
    assert scope.cancelled_caught
    return 42
asyncio.run(main())
",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    while let ReplProgress::NameLookup(lookup) = progress {
        let host = MontyObject::function(lookup.name.clone(), None);
        progress = lookup
            .resume(NameLookupResult::Value(host), PrintWriter::Disabled)
            .unwrap();
    }
    assert!(matches!(&progress, ReplProgress::FunctionCall(call) if call.function_name == "host_call"));
    let bytes = dump("scope.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    drop(progress.into_function_call().unwrap().into_repl());
    for _ in 0..2 {
        let Session::Suspended(progress) = Dump::load(&bytes).unwrap().state else {
            panic!("suspended");
        };
        let progress = progress
            .into_function_call()
            .unwrap()
            .resume(MontyObject::int(41), PrintWriter::Disabled)
            .unwrap();
        let (_, value) = progress.into_complete().unwrap();
        assert_eq!(value, MontyObject::int(42));
    }
}

/// These genuine producers represent upstream state and the incompatible
/// cancellation signal before queue accounting. Never regenerate.
#[test]
fn historical_snapshots_are_rejected() {
    assert_eq!((MIN_SUPPORTED_DUMP_VERSION, DUMP_VERSION), (40, 62));
    for (bytes, version) in [
        (include_bytes!("fixtures/dump_v14.bin").as_slice(), 14),
        (include_bytes!("fixtures/location_table_v1.bin").as_slice(), 15),
        (include_bytes!("fixtures/types_v15.bin").as_slice(), 15),
        (include_bytes!("fixtures/dump_v16.bin").as_slice(), 16),
        (include_bytes!("fixtures/dump_v16_main.bin").as_slice(), 16),
        (include_bytes!("fixtures/names_v15.bin").as_slice(), 15),
        (include_bytes!("fixtures/iteration_v16_loop.bin").as_slice(), 16),
        (include_bytes!("fixtures/iteration_v16_default.bin").as_slice(), 16),
        (include_bytes!("fixtures/dump_v17.bin").as_slice(), 17),
        (include_bytes!("fixtures/fnmatch_v17.bin").as_slice(), 17),
        (include_bytes!("fixtures/dump_v18.bin").as_slice(), 18),
        (include_bytes!("fixtures/anyio_scope_v35.bin").as_slice(), 35),
        (include_bytes!("fixtures/dump_v36.bin").as_slice(), 36),
        (include_bytes!("fixtures/dump_v37.bin").as_slice(), 37),
    ] {
        assert_eq!(&bytes[..6], b"MONTY\0");
        assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), version);
        assert_eq!(
            Dump::load(bytes).unwrap_err(),
            DumpError::VersionTooOld {
                found: version,
                min_supported: MIN_SUPPORTED_DUMP_VERSION,
            }
        );
    }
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
    let tracebacks = location_tracebacks(&bytes);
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
    let loaded = Dump::load(include_bytes!("fixtures/baseline_v40/snapshots/idle.bin")).unwrap();
    let Session::Idle(mut repl) = loaded.state else {
        panic!("v40 fixture was dumped idle");
    };
    let err = repl
        .feed_run("with_default(None)", vec![], PrintWriter::Stdout)
        .unwrap_err();
    assert_snapshot!(err.to_string(), @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        with_default(None)
        ~~~~~~~~~~~~~~~~~~
      File "<python-input-0>", line 137, in with_default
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
