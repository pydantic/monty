//! `numpy` behaviour that cannot be dual-run: features Monty rejects where NumPy
//! succeeds, and results that differ on purpose (see `limitations/numpy.md`).
//!
//! When a feature lands, move its case to `test_cases/numpy__*.py` instead of
//! updating the snapshot.

use std::fmt::Write;

use insta::assert_snapshot;
use monty::{Dump, MontyRun, RunProgress, Session, SessionRef, dump};
use monty_types::{CompileOptions, MontyObject, NameLookupResult, PrintWriter, ResourceTracker};

/// Runs `code`, returning its last expression's value or the exception it raised.
fn run(code: &str) -> Result<MontyObject, String> {
    let code = format!("import numpy as np\na = np.arange(6).reshape(2, 3)\n{code}");
    let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).expect("code should compile");
    run.run_no_limits(vec![]).map_err(|err| {
        let message = err.message().map_or_else(|| err.to_string(), ToOwned::to_owned);
        format!("{}: {message}", err.exc_type())
    })
}

/// One line per snippet: its source, then its result or exception.
fn outcomes(snippets: &[&str]) -> String {
    let mut report = String::new();
    for snippet in snippets {
        match run(snippet) {
            Ok(value) => writeln!(report, "{snippet} -> {value}").unwrap(),
            Err(error) => writeln!(report, "{snippet} -> {error}").unwrap(),
        }
    }
    report
}

#[test]
fn unsupported_features_name_themselves() {
    assert_snapshot!(outcomes(&[
        "a[0] = 1",
        "a[a > 2] = 0",
        "np.array([1], dtype='int32')",
        "np.array([1], dtype='complex128')",
        "np.zeros(2, dtype=str)",
        "np.array(['a', 'b'])",
        "np.array([None])",
        "np.array([1 + 2j])",
        "a.sum(axis=0)",
        "np.max(a, axis=1)",
        "a.sum(keepdims=True)",
        "a[[0, 1]]",
        "a[np.array([0, 1])]",
        "a[0, [0, 1]]",
        "a[True]",
        "a[np.array([True, False])]",
        "a @ a.T",
        "np.dot(a, a)",
        "np.array([True]) // np.array([True])",
        "np.ndarray((2, 2))",
        "np.concatenate",
        "a.flatten()",
        "np.random",
        "np.float32",
    ]), @"
    a[0] = 1 -> TypeError: 'numpy.ndarray' object does not support item assignment
    a[a > 2] = 0 -> TypeError: 'numpy.ndarray' object does not support item assignment
    np.array([1], dtype='int32') -> NotImplementedError: numpy: dtype 'int32' is not supported
    np.array([1], dtype='complex128') -> NotImplementedError: numpy: dtype 'complex128' is not supported
    np.zeros(2, dtype=str) -> NotImplementedError: numpy: dtype 'str' is not supported
    np.array(['a', 'b']) -> NotImplementedError: numpy: string arrays are not supported
    np.array([None]) -> NotImplementedError: numpy: arrays of 'NoneType' objects are not supported
    np.array([1 + 2j]) -> NotImplementedError: numpy: arrays of 'complex' objects are not supported
    a.sum(axis=0) -> NotImplementedError: numpy: the axis argument is not supported
    np.max(a, axis=1) -> NotImplementedError: numpy: the axis argument is not supported
    a.sum(keepdims=True) -> TypeError: sum() got an unexpected keyword argument 'keepdims'
    a[[0, 1]] -> NotImplementedError: numpy: indexing with a list is not supported
    a[np.array([0, 1])] -> NotImplementedError: numpy: indexing with an integer array is not supported
    a[0, [0, 1]] -> NotImplementedError: numpy: indexing with an array or list inside a tuple is not supported
    a[True] -> NotImplementedError: numpy: indexing with a bool is not supported
    a[np.array([True, False])] -> NotImplementedError: numpy: a boolean index with fewer dimensions than the array is not supported
    a @ a.T -> NotImplementedError: numpy: dot is only supported for 1-D arrays
    np.dot(a, a) -> NotImplementedError: numpy: dot is only supported for 1-D arrays
    np.array([True]) // np.array([True]) -> NotImplementedError: numpy: this operation on two bool arrays produces int8, which is not supported
    np.ndarray((2, 2)) -> TypeError: cannot create 'numpy.ndarray' instances
    np.concatenate -> AttributeError: module 'numpy' has no attribute 'concatenate'
    a.flatten() -> AttributeError: 'numpy.ndarray' object has no attribute 'flatten'
    np.random -> AttributeError: module 'numpy' has no attribute 'random'
    np.float32 -> AttributeError: module 'numpy' has no attribute 'float32'
    ");
}

#[test]
fn documented_differences_from_numpy() {
    assert_snapshot!(outcomes(&[
        // Elements and reductions are Python scalars.
        "type(a[0, 0]).__name__",
        "repr(a[0, 0])",
        "type(a.sum()).__name__",
        "type(np.zeros(2).sum()).__name__",
        "type(np.float64(1)).__name__",
        "isinstance(np.float64(1), np.float64)",
        "a.sum().item()",
        "list(np.arange(3))",
        // A slice shares elements only until one side is updated in place.
        "row = a[0]\nrow += 10\n(a.tolist(), row.tolist())",
        "row = a[0]\na += 10\n(a.tolist(), row.tolist())",
        "b = a\nb += 1\n(a is b, a.tolist())",
        // dtypes and casts.
        "str(np.sqrt(np.array([True])).dtype)",
        "np.array([np.nan, np.inf, -np.inf, 1e30]).astype(int).tolist()",
        "type(a.dtype).__name__",
        "np.array([2**70])",
        "np.array([[1, 2], [3]])",
        // An array crosses to the host as its repr.
        "a",
    ]), @r"
    type(a[0, 0]).__name__ -> int
    repr(a[0, 0]) -> 0
    type(a.sum()).__name__ -> int
    type(np.zeros(2).sum()).__name__ -> float
    type(np.float64(1)).__name__ -> float
    isinstance(np.float64(1), np.float64) -> False
    a.sum().item() -> AttributeError: 'int' object has no attribute 'item'
    list(np.arange(3)) -> [0, 1, 2]
    row = a[0]
    row += 10
    (a.tolist(), row.tolist()) -> ([[0, 1, 2], [3, 4, 5]], [10, 11, 12])
    row = a[0]
    a += 10
    (a.tolist(), row.tolist()) -> ([[10, 11, 12], [13, 14, 15]], [0, 1, 2])
    b = a
    b += 1
    (a is b, a.tolist()) -> (True, [[1, 2, 3], [4, 5, 6]])
    str(np.sqrt(np.array([True])).dtype) -> float64
    np.array([np.nan, np.inf, -np.inf, 1e30]).astype(int).tolist() -> [0, 9223372036854775807, -9223372036854775808, 9223372036854775807]
    type(a.dtype).__name__ -> dtype
    np.array([2**70]) -> OverflowError: Python int too large to convert to C long
    np.array([[1, 2], [3]]) -> ValueError: setting an array element with a sequence. The requested array has an inhomogeneous shape.
    a -> Repr('array([[0, 1, 2],\n       [3, 4, 5]])')
    ");
}

/// Arrays of every dtype, a strided slice sharing its source's buffer and a `dtype`
/// object survive the dump format while a run is suspended.
#[test]
fn arrays_survive_a_dump() {
    let code = r"
import numpy as np

f = np.linspace(0.0, 1.0, 5).reshape(5, 1) * np.array([1.0, np.nan, -np.inf])
i = np.arange(12).reshape(3, 4)
b = i % 3 == 0
view = i[::-1, 1::2]
empty = np.zeros((0, 2))
dt = f.dtype
ext_fn(0)
i += 1
[repr(f), repr(i), repr(b), repr(view), repr(empty), repr(dt), str(b.dtype), view.shape]
"
    .to_owned();
    let runner = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
    let mut progress = runner
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    while let RunProgress::NameLookup(lookup) = progress {
        let function = MontyObject::function(lookup.name.clone(), None);
        progress = lookup
            .resume(NameLookupResult::Value(function), PrintWriter::Stdout)
            .unwrap();
    }
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(loaded) = Dump::load(&bytes).unwrap().state else {
        panic!("dumped a running session, loaded something else");
    };

    let finish = |progress: RunProgress| {
        let call = progress.into_function_call().expect("should be at function call");
        let done = call.resume(MontyObject::int(0), PrintWriter::Stdout).unwrap();
        done.into_complete().unwrap()
    };
    let from_loaded = finish(*loaded);
    assert_eq!(from_loaded, finish(progress));
    assert_snapshot!(from_loaded, @r#"['array([[0.  ,  nan,  nan],\n       [0.25,  nan, -inf],\n       [0.5 ,  nan, -inf],\n       [0.75,  nan, -inf],\n       [1.  ,  nan, -inf]])', 'array([[ 1,  2,  3,  4],\n       [ 5,  6,  7,  8],\n       [ 9, 10, 11, 12]])', 'array([[ True, False, False,  True],\n       [False, False,  True, False],\n       [False,  True, False, False]])', 'array([[ 9, 11],\n       [ 5,  7],\n       [ 1,  3]])', 'array([], shape=(0, 2), dtype=float64)', "dtype('float64')", 'bool', (3, 2)]"#);
}
