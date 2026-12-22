//! Host-side tests of the experimental native compiler: dumping and restoring a session.
//! Its behaviour on Python code is covered by the `jit__*.py` test cases.

#![cfg(feature = "jit")]

use monty::{Dump, MontyRepl, ReplProgress, Session, SessionRef, dump, jit_native_runs};
use monty_types::{CompileOptions, MontyObject, PrintWriter, ResourceTracker};

/// Calls `total` often enough to make its entry and its loop hot.
const WARM_UP: &str = "\
def total(n):
    s = 0
    for i in range(n):
        s += i
    return s

for _ in range(3000):
    total(6)
";

fn warm_repl() -> MontyRepl {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(WARM_UP, vec![], PrintWriter::Disabled).unwrap();
    repl
}

fn reload(repl: &MontyRepl) -> MontyRepl {
    let bytes = dump("repl.py", None, &[], SessionRef::Idle(repl)).unwrap();
    let Session::Idle(loaded) = Dump::load(&bytes).unwrap().state else {
        panic!("dumped an idle session, loaded something else");
    };
    *loaded
}

/// One call is far too few to become hot, so native code ran only because the dump said
/// `total` already was.
#[test]
fn a_restored_session_keeps_its_hot_regions() {
    let mut loaded = reload(&warm_repl());
    let before = jit_native_runs();
    let result = loaded.feed_run("total(50)", vec![], PrintWriter::Disabled).unwrap();
    assert_eq!(result, MontyObject::int(1225));
    assert!(
        jit_native_runs() > before,
        "the restored function ran in the interpreter"
    );
}

#[test]
fn hot_regions_survive_a_load_that_never_runs_them() {
    let once = reload(&warm_repl());
    let mut twice = reload(&once);
    let before = jit_native_runs();
    twice.feed_run("total(50)", vec![], PrintWriter::Disabled).unwrap();
    assert!(jit_native_runs() > before, "the second dump lost the hot regions");
}

/// The session suspends for the host between runs of a hot loop; restored, it runs natively again.
#[test]
fn a_suspended_session_restored_compiles_again() {
    let code = "\
def work(n):
    s = 0
    for i in range(n):
        s += i
    return s

s = 0
for chunk in range(3):
    s += work(3000)
    s += fetch()
s
";
    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let progress = repl.feed_start(code, vec![], PrintWriter::Disabled).unwrap();
    let bytes = dump("repl.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    let Session::Suspended(loaded) = Dump::load(&bytes).unwrap().state else {
        panic!("dumped a suspended session, loaded something else");
    };

    let before = jit_native_runs();
    let mut progress = *loaded;
    let result = loop {
        progress = match progress {
            ReplProgress::FunctionCall(call) => call.resume(MontyObject::int(5), PrintWriter::Disabled).unwrap(),
            other => break other.into_complete().unwrap().1,
        };
    };
    assert_eq!(result, MontyObject::int(13_495_515));
    assert!(jit_native_runs() > before, "the restored loop ran in the interpreter");
}
