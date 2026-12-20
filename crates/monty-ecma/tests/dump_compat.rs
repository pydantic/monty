//! Dump compatibility across builds: a checked-in dump written by an earlier
//! build of the current `DUMP_VERSION` must still load and resume.

use std::{env, fs, path::PathBuf};

use monty_ecma::{DUMP_VERSION, JsDump, JsProgress, JsRepl, JsSessionRef, JsSuspensionKind, dump};
use monty_types::{ExtFunctionResult, MontyObject, NamedValues, PrintWriter, ResourceLimits};

/// Environment variable that rewrites the fixture instead of checking it.
const UPDATE_FIXTURE: &str = "UPDATE_DUMP_FIXTURE";

/// The state the fixture holds: the common heap kinds, closures, classes, a
/// live generator and iterator, the symbol registry and a cycle.
const FIXTURE_STATE: &str = r"
const big = 2 ** 60, neg = -7, f = 3.5, s = 'héllo';
const xs = [1, 2.5, 'three', null, true, undefined];
const d = { a: 1, b: [2, 3], 3: 'int key' };
const m = new Map([[1, 'one'], ['k', { deep: [1] }]]);
const st = new Set([1, 2, 3]);
const u8 = new Uint8Array([1, 2, 3, 4]);
const re = /a(b+)/g;
re.lastIndex = 1;
const tag = Symbol.for('fixture.tag');
const frozen = Object.freeze([1, 2]);
class Counter {
  static made = 0;
  constructor(start) { this.value = start; Counter.made++; }
  bump() { return ++this.value; }
}
class Doubler extends Counter { bump() { return super.bump() * 2; } }
const c = new Doubler(10);
c.bump();
function makeAdder(n) { return x => x + n; }
const add5 = makeAdder(5);
function* counting() { let i = 0; while (true) yield i++; }
const gen = counting();
gen.next();
const it = m.keys();
it.next();
const cyc = { name: 'cyc' };
cyc.self = cyc;
function strings(parts) { return parts; }
const site = () => strings`a${1}b`;
const first = site();
const url = new URL('https://x.example/p?q=1');
url.searchParams.append('r', '2');
";

/// The host call the fixture is suspended on, with heap values in its arguments.
const FIXTURE_SUSPEND: &str = "const answer = await hostCall(xs, d);";

/// Fed after restoring and resuming the fixture: every value must have survived.
const FIXTURE_CHECK: &str = r"
[
  big, neg, f, s, xs.length, d.b[1], d[3], m.get('k').deep[0], st.has(2), u8[3], re.exec('xabb')[1],
  Symbol.keyFor(tag), Object.isFrozen(frozen), c.bump(), Counter.made, add5(1), gen.next().value,
  it.next().value, cyc.self.self.name, site() === first, answer,
  (url.searchParams.set('q', '9'), url.href),
].join('|')
";

const EXPECTED: &str = "1152921504606847000|-7|3.5|héllo|6|3|int key|1|true|4|bb|fixture.tag|true|24|1|6|1|k|cyc|true|42|https://x.example/p?q=9&r=2";

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/dump_v{DUMP_VERSION}.bin"))
}

fn complete(progress: JsProgress) -> (JsRepl, MontyObject) {
    match progress {
        JsProgress::Complete { repl, value } => (repl, value),
        JsProgress::Failed { error, .. } => panic!("unexpected error: {}", error.summary()),
        JsProgress::Suspended(_) => panic!("unexpected suspension"),
    }
}

/// Checks that the current-version fixture still loads and runs. If it fails,
/// check compatibility in both directions before regenerating it with
/// `UPDATE_DUMP_FIXTURE=1 cargo test -p monty-ecma --test dump_compat`; never
/// overwrite the fixture of a published dump version to make this pass.
#[test]
fn fixture_dump_loads_and_resumes() {
    let path = fixture_path();
    if env::var_os(UPDATE_FIXTURE).is_some() {
        let repl = JsRepl::new("fixture.js", ResourceLimits::default()).expect("session");
        let (repl, _) = complete(repl.feed(FIXTURE_STATE, &NamedValues::new(), PrintWriter::Disabled));
        let JsProgress::Suspended(suspension) = repl.feed(FIXTURE_SUSPEND, &NamedValues::new(), PrintWriter::Disabled)
        else {
            panic!("the fixture must suspend on hostCall");
        };
        let bytes = dump(JsSessionRef::Suspended(&suspension)).expect("dump");
        fs::create_dir_all(path.parent().expect("parent")).expect("fixture directory");
        fs::write(&path, bytes).expect("write fixture");
    }
    let bytes = fs::read(&path).unwrap_or_else(|err| {
        panic!(
            "failed to read {}: {err}; regenerate with {UPDATE_FIXTURE}=1 cargo test -p monty-ecma --test dump_compat",
            path.display()
        )
    });
    let JsDump::Suspended(mut suspension) = JsDump::load(&bytes).expect("a supported fixture loads") else {
        panic!("the fixture is a suspended feed");
    };
    let JsSuspensionKind::FunctionCall { function_name, .. } = suspension.kind() else {
        panic!("the fixture is suspended on a host call");
    };
    assert_eq!(function_name, "hostCall");
    let resumed = suspension.resume_call(ExtFunctionResult::Return(MontyObject::int(42)), PrintWriter::Disabled);
    let (repl, _) = complete(resumed);
    let (_, value) = complete(repl.feed(FIXTURE_CHECK, &NamedValues::new(), PrintWriter::Disabled));
    assert_eq!(value, MontyObject::string(EXPECTED.to_owned()));
}
