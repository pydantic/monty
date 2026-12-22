use monty::{Dump, MontyRepl, MontyRun, Session, SessionRef, dump};
use monty_types::{CompileOptions, PrintWriter, ResourceTracker};

#[test]
fn bytearray_snapshot_retains_aliases_and_iterator_position() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
a = bytearray(b'abc')
b = a
push = getattr(a, 'append')
it = iter(a)
assert next(it) == 97
done = iter(a)
assert list(done) == [97, 98, 99]
",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(mut restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected idle snapshot");
    };
    restored
        .feed_run(
            r"
a[1] = 90
assert b is a
assert next(it) == 90
assert list(it) == [99]
push(1)
assert b == b'aZc\x01'
assert list(it) == []
assert next(done, None) is None
",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
}

#[test]
fn bytearray_search_exports() {
    // Adapted from CPython's gh-142560 search-callback regression.
    let source = r"
for method in ['find', 'rfind', 'count', 'index', 'rindex']:
    data = bytearray(b'abc')

    class Needle:
        def __index__(self):
            data.clear()
            return 97

    try:
        if method == 'find':
            data.find(Needle())
        elif method == 'rfind':
            data.rfind(Needle(), -3)
        elif method == 'count':
            data.count(Needle(), None, None)
        elif method == 'index':
            data.index(Needle(), 100, 0)
        else:
            data.rindex(Needle())
    except BufferError as exc:
        assert str(exc) == 'Existing exports of data: object cannot be re-sized'
    else:
        assert False, method
    assert data == b'abc'
    data.append(33)
    assert data == b'abc!'
";
    let mut runner = MontyRun::new(source.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.run_no_limits(vec![]).unwrap();
}
