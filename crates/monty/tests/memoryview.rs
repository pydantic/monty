use std::time::Duration;

use monty::{Dump, MontyRepl, MontyRun, Session, SessionRef, dump};
use monty_types::{CompileOptions, ExcType, MontyObject, PrintWriter, ResourceTracker};

#[test]
fn memoryview_core() {
    let mut runner = MontyRun::new(
        include_str!("../test_cases/memoryview__core.py").to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    runner.run_no_limits(vec![]).unwrap();
}

#[test]
fn memoryview_snapshot_preserves_aliases_and_exports() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "a = bytearray(b'abc')\nv = memoryview(a)\nw = v[::-1]\nv.release()\nit = iter(w)\nassert next(it) == 99",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut repl) = Dump::load(&bytes).unwrap().state else {
        panic!("idle dump");
    };
    repl.feed_run("w[0] = 90\nassert a == b'abZ'\nassert list(it) == [98, 97]\ntry:\n    a.append(1)\nexcept BufferError:\n    pass\nelse:\n    assert False\nw = None\na.append(1)\nassert a == b'abZ\\x01'", vec![], PrintWriter::Stdout).unwrap();
}

#[cfg(feature = "test-hooks")]
#[test]
fn memoryview_cycle_collection_releases_exports() {
    let mut runner = MontyRun::new("import gc\na = bytearray(b'abc')\nv = memoryview(a)\nc = [v]\nc.append(c)\nv = None\nc = None\ngc.collect()\na.append(1)\nassert a == b'abc\\x01'\nfor i in range(20):\n    a = bytearray(b'abc')\n    c = [a, memoryview(a)]\n    c.append(c)\n    a = None\n    c = None\n    gc.collect()".to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.run_no_limits(vec![]).unwrap();
}

#[test]
fn memoryview_snapshot_release_states_and_cached_hash() {
    for releases in ["", "v.release()", "w.release()", "v.release()\nw.release()"] {
        let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
        let source = format!(
            "a = bytearray(b'abc')\nv = memoryview(a)\nw = v[::-1]\nr = w.toreadonly()\nh = memoryview(b'abc')\nexpected_hash = hash(h)\nh.release()\n{releases}"
        );
        repl.feed_run(&source, vec![], PrintWriter::Stdout).unwrap();
        for _ in 0..3 {
            let bytes = dump("test.py", None, &[], SessionRef::Idle(&repl)).unwrap();
            let Session::Idle(restored) = Dump::load(&bytes).unwrap().state else {
                panic!("idle dump");
            };
            repl = *restored;
        }
        repl.feed_run("assert hash(h) == expected_hash\nassert r.obj is a\na[0] = 90\nassert r.tobytes() == b'cbZ'\nv.release()\nw.release()\nr.release()\na.append(1)\nassert a == b'Zbc\\x01'", vec![], PrintWriter::Stdout).unwrap();
    }
}

#[cfg(feature = "test-hooks")]
#[test]
fn memoryview_cycle_collection_preserves_live_sibling() {
    let mut runner = MontyRun::new("import gc\nfor i in range(100):\n    owner = bytearray(b'abcd')\n    live = memoryview(owner)\n    garbage = [memoryview(live)[::2], live.toreadonly()]\n    garbage.append(garbage)\n    garbage = None\n    gc.collect()\n    try:\n        owner.append(0)\n    except BufferError:\n        pass\n    else:\n        assert False\n    live = None\n    owner.append(0)\n    assert owner == b'abcd\\0'".to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.run_no_limits(vec![]).unwrap();
}

#[test]
fn memoryview_snapshot_preserves_pending_frame_buffers() {
    let repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    let progress = repl.feed_start("def run():\n    owner = bytearray(b'abc')\n    view = memoryview(owner)\n    host_call()\n    view[0] = 90\n    view.release()\n    owner.append(0)\n    return bytes(owner)\nrun()", vec![], PrintWriter::Stdout).unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    drop(progress.into_repl());
    let Session::Suspended(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("suspended dump");
    };
    let call = restored.into_function_call().expect("paused at host call");
    let progress = call.resume(MontyObject::none(), PrintWriter::Stdout).unwrap();
    let (_, value) = progress.into_complete().expect("completed after host call");
    assert_eq!(value, MontyObject::bytes(b"Zbc\0".as_slice()));
}

#[cfg(feature = "test-hooks")]
#[test]
fn memoryview_snapshot_pending_cycle_preserves_live_export() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("import gc\na = bytearray(b'abc')\nv = memoryview(a)\ngarbage = [memoryview(a)]\ngarbage.append(garbage)\ngarbage = None", vec![], PrintWriter::Stdout).unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("idle dump");
    };
    restored.feed_run("gc.collect()\ntry:\n    a.append(0)\nexcept BufferError:\n    pass\nelse:\n    assert False\nv.release()\na.append(0)\nassert a == b'abc\\0'", vec![], PrintWriter::Stdout).unwrap();
}

#[test]
fn memoryview_host_export_uses_sandbox_repr() {
    for (source, expected) in [
        ("memoryview(b'abc')", "<memory at 0x0>"),
        (
            "view = memoryview(b'abc')\nview.release()\nview",
            "<released memory at 0x0>",
        ),
        ("iter(memoryview(b'abc'))", "<memory_iterator object>"),
    ] {
        let mut runner = MontyRun::new(source.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        let result = runner.run_no_limits(vec![]).unwrap();
        assert_eq!(result, MontyObject::repr(expected));
    }
}

#[test]
fn memoryview_slice_assignment_stops_before_finishing_on_timeout() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "owner = bytearray(16 * 1024 * 1024)\nview = memoryview(owner)\nrhs = b'x' * (8 * 1024 * 1024)",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(10));
    let error = repl
        .feed_run("view[::2] = rhs", vec![], PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::TimeoutError);
    repl.tracker_mut().set_max_feed_duration(Duration::from_secs(10));
    repl.feed_run(
        "assert owner[-2] == 0\nview.release()\nowner.append(1)\nassert owner[-1] == 1",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
}
