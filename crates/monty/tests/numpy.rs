//! `numpy` behaviour that cannot be dual-run: features Monty rejects where NumPy
//! succeeds, and results that differ on purpose (see `limitations/numpy.md`).
//!
//! When a feature lands, move its case to `test_cases/numpy__*.py` instead of
//! updating the snapshot.

use std::{
    fmt::Write,
    time::{Duration, Instant},
};

use insta::assert_snapshot;
use monty::{Dump, MontyRun, RunProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, MontyObject, NameLookupResult, PrintWriter, ResourceLimits, ResourceTracker,
};

/// Runs `code`, returning its last expression's value or the exception it raised.
fn run(code: &str) -> Result<MontyObject, String> {
    let code = format!("import numpy as np\na = np.arange(6).reshape(2, 3)\n{code}");
    let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).expect("code should compile");
    // Bounded, so that a case which regresses into a loop fails and does not hang.
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_secs(20));
    run.run(vec![], ResourceTracker::new(limits), PrintWriter::Disabled)
        .map_err(|err| {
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

/// Arguments that once panicked or ran without end.
#[test]
fn edge_case_arguments_fail_cleanly() {
    assert_snapshot!(outcomes(&[
        "np.pad(a, ())",
        "np.pad(a, [[]])",
        "np.diff(a, 2**62).shape",
        "np.cov(a[::-1, ::2]).shape",
        "a[[], [5]]",
        "np.zeros((0, 2**40, 2**40)).sum(axis=(1, 2))",
        "np.diff(np.zeros((0, 2**62)), 2**62, axis=1).shape",
        "np.random.permutation(-1).tolist()",
        "np.fill_diagonal(np.zeros((0, 2**63 - 1)), 1)",
        "np.zeros((2**63 - 1, 0))[[2**62], []].shape",
        "np.zeros((2**32, 2**31 - 1, 0))[[2**31], [2**30]].shape",
        "np.count_nonzero(a, None, True)",
        "np.median(a, None, True)",
        "np.interp(2.0, [np.nan, 1, 3], [0.0, 10.0, -6.0])",
        "np.interp(0.5, [np.nan], [4.0])",
        "np.interp(2.0, [3, 1, 2.5], [0.0, 10.0, -6.0])",
        "repr(np.broadcast_to(np.zeros(1), (1,) * 200000))",
        "np.array([np.zeros((1,) * 64)[np.zeros(1, dtype=int)]]).ndim",
    ]), @"
    np.pad(a, ()) -> ValueError: pad_width must have one pair of widths for each axis
    np.pad(a, [[]]) -> ValueError: pad_width must have one pair of widths for each axis
    np.diff(a, 2**62).shape -> (2, 0)
    np.cov(a[::-1, ::2]).shape -> (2, 2)
    a[[], [5]] -> IndexError: index 5 is out of bounds for axis 1 with size 3
    np.zeros((0, 2**40, 2**40)).sum(axis=(1, 2)) -> Repr('array([], dtype=float64)')
    np.diff(np.zeros((0, 2**62)), 2**62, axis=1).shape -> (0, 0)
    np.random.permutation(-1).tolist() -> []
    np.fill_diagonal(np.zeros((0, 2**63 - 1)), 1) -> None
    np.zeros((2**63 - 1, 0))[[2**62], []].shape -> (0,)
    np.zeros((2**32, 2**31 - 1, 0))[[2**31], [2**30]].shape -> (1, 0)
    np.count_nonzero(a, None, True) -> TypeError: count_nonzero() takes from 1 to 2 positional arguments but 3 were given
    np.median(a, None, True) -> TypeError: median() takes from 1 to 2 positional arguments but 3 were given
    np.interp(2.0, [np.nan, 1, 3], [0.0, 10.0, -6.0]) -> 2.0
    np.interp(0.5, [np.nan], [4.0]) -> 4.0
    np.interp(2.0, [3, 1, 2.5], [0.0, 10.0, -6.0]) -> 0.0
    repr(np.broadcast_to(np.zeros(1), (1,) * 200000)) -> ValueError: maximum supported dimension for an ndarray is currently 64, found 200000
    np.array([np.zeros((1,) * 64)[np.zeros(1, dtype=int)]]).ndim -> ValueError: setting an array element with a sequence. The requested array would exceed the maximum number of dimension of 64.
    ");
}

#[test]
fn unsupported_features_name_themselves() {
    assert_snapshot!(outcomes(&[
        "a[0] = None",
        "a[a > 2] = np.zeros((1, 3))",
        "a[np.array([[0]])] = 1",
        "np.array([1], dtype='int32')",
        "np.array([1], dtype='complex128')",
        "np.zeros(1, dtype='i')",
        "np.zeros(1, dtype='f')",
        "np.zeros(2, dtype=str)",
        "np.array(['a', 'b'])",
        "np.array([None])",
        "np.array([1 + 2j])",
        "a.sum(axis=())",
        "np.roll(a, 1, axis=(0, 1))",
        "a.sum(axis=2)",
        "np.percentile(a, 50, axis=0)",
        "np.round(a, -1)",
        "np.square(a > 1)",
        "a.sum(dtype=float)",
        "np.zeros((2, 2, 2))[0, :, [0, 1]]",
        "a[None, [0, 1]]",
        "a[:, np.array([[0]])]",
        "a[True]",
        "np.zeros((2, 2, 2))[np.eye(2) > 0]",
        "np.array([True]) // np.array([True])",
        "np.ndarray((2, 2))",
        "np.concatenate(a)",
        "np.einsum",
        "a.view()",
        "np.random.poisson",
        "np.random.choice(3, 2, replace=False, p=[0.5, 0.25, 0.25])",
        "np.random.uniform([1, 2], 3)",
        "np.random.randint(3, dtype='int32')",
        "np.random.seed([1, 2])",
        "np.random.default_rng().bytes",
        "np.linalg.solve",
        "np.float32",
    ]), @"
    a[0] = None -> TypeError: cannot assign a 'NoneType' object to array elements
    a[a > 2] = np.zeros((1, 3)) -> NotImplementedError: numpy: assigning an array with more than one dimension through a boolean index is not supported
    a[np.array([[0]])] = 1 -> NotImplementedError: numpy: assigning through an index array with more than one dimension is not supported
    np.array([1], dtype='int32') -> NotImplementedError: numpy: dtype 'int32' is not supported
    np.array([1], dtype='complex128') -> NotImplementedError: numpy: dtype 'complex128' is not supported
    np.zeros(1, dtype='i') -> NotImplementedError: numpy: dtype 'i' is not supported
    np.zeros(1, dtype='f') -> NotImplementedError: numpy: dtype 'f' is not supported
    np.zeros(2, dtype=str) -> NotImplementedError: numpy: dtype 'str' is not supported
    np.array(['a', 'b']) -> NotImplementedError: numpy: string arrays are not supported
    np.array([None]) -> NotImplementedError: numpy: arrays of 'NoneType' objects are not supported
    np.array([1 + 2j]) -> NotImplementedError: numpy: arrays of 'complex' objects are not supported
    a.sum(axis=()) -> NotImplementedError: numpy: reducing over no axes is not supported
    np.roll(a, 1, axis=(0, 1)) -> NotImplementedError: numpy: several axes are not supported here
    a.sum(axis=2) -> ValueError: axis 2 is out of bounds for array of dimension 2
    np.percentile(a, 50, axis=0) -> NotImplementedError: numpy: percentile and quantile along an axis are not supported
    np.round(a, -1) -> NotImplementedError: numpy: rounding integers to a negative number of decimals is not supported
    np.square(a > 1) -> NotImplementedError: numpy: this operation on a bool array produces int8, which is not supported
    a.sum(dtype=float) -> TypeError: sum() got an unexpected keyword argument 'dtype'
    np.zeros((2, 2, 2))[0, :, [0, 1]] -> NotImplementedError: numpy: index arrays and integers separated by a slice are not supported
    a[None, [0, 1]] -> NotImplementedError: numpy: np.newaxis beside an index array is not supported
    a[:, np.array([[0]])] -> NotImplementedError: numpy: an index array inside a tuple must have one dimension
    a[True] -> NotImplementedError: numpy: indexing with a bool is not supported
    np.zeros((2, 2, 2))[np.eye(2) > 0] -> NotImplementedError: numpy: a boolean index with fewer dimensions than the array is not supported
    np.array([True]) // np.array([True]) -> NotImplementedError: numpy: this operation on two bool arrays produces int8, which is not supported
    np.ndarray((2, 2)) -> TypeError: cannot create 'numpy.ndarray' instances
    np.concatenate(a) -> NotImplementedError: numpy: the arrays to join must be given as a list or tuple
    np.einsum -> AttributeError: module 'numpy' has no attribute 'einsum'
    a.view() -> AttributeError: 'numpy.ndarray' object has no attribute 'view'
    np.random.poisson -> AttributeError: module 'numpy.random' has no attribute 'poisson'
    np.random.choice(3, 2, replace=False, p=[0.5, 0.25, 0.25]) -> NotImplementedError: numpy: choice without replacement is not supported with probabilities
    np.random.uniform([1, 2], 3) -> NotImplementedError: numpy: low given as a 'list' object
    np.random.randint(3, dtype='int32') -> NotImplementedError: numpy: dtype 'int32' is not supported
    np.random.seed([1, 2]) -> TypeError: seed must be an int or None, not 'list'
    np.random.default_rng().bytes -> AttributeError: 'numpy.random.Generator' object has no attribute 'bytes'
    np.linalg.solve -> AttributeError: module 'numpy.linalg' has no attribute 'solve'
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
        // dtypes and casts.
        "str(np.sqrt(np.array([True])).dtype)",
        "str(np.sin(np.array([True])).dtype)",
        "np.array([np.nan, np.inf, -np.inf, 1e30]).astype(int).tolist()",
        "type(a.dtype).__name__",
        "np.array([2**70])",
        "np.array([[1, 2], [3]])",
        // `empty` zero-fills.
        "np.empty(3).tolist()",
        "np.empty_like(a).tolist()",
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
    str(np.sqrt(np.array([True])).dtype) -> float64
    str(np.sin(np.array([True])).dtype) -> float64
    np.array([np.nan, np.inf, -np.inf, 1e30]).astype(int).tolist() -> [0, 9223372036854775807, -9223372036854775808, 9223372036854775807]
    type(a.dtype).__name__ -> dtype
    np.array([2**70]) -> OverflowError: Python int too large to convert to C long
    np.array([[1, 2], [3]]) -> ValueError: setting an array element with a sequence. The requested array has an inhomogeneous shape.
    np.empty(3).tolist() -> [0.0, 0.0, 0.0]
    np.empty_like(a).tolist() -> [[0, 0, 0], [0, 0, 0]]
    a -> Repr('array([[0, 1, 2],\n       [3, 4, 5]])')
    ");
}

/// Arrays of every dtype and a `dtype` object survive the dump format while a run is
/// suspended, and a view still writes through to its base afterwards.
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
view[0, 0] = -7
i[0] = 0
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
    assert_snapshot!(from_loaded, @r#"['array([[0.  ,  nan,  nan],\n       [0.25,  nan, -inf],\n       [0.5 ,  nan, -inf],\n       [0.75,  nan, -inf],\n       [1.  ,  nan, -inf]])', 'array([[ 0,  0,  0,  0],\n       [ 5,  6,  7,  8],\n       [ 9, -7, 11, 12]])', 'array([[ True, False, False,  True],\n       [False, False,  True, False],\n       [False,  True, False, False]])', 'array([[-7, 12],\n       [ 6,  8],\n       [ 0,  0]])', 'array([], shape=(0, 2), dtype=float64)', "dtype('float64')", 'bool', (3, 2)]"#);
}

/// Shared sublists make the walk over a nested list exponential, and their empty leaves
/// allocate nothing, so only the clock stops it.
#[test]
fn nested_list_conversion_respects_the_time_limit() {
    let code = "import numpy as np\nx = []\nfor _ in range(40):\n    x = [x] * 10\nnp.array(x)";
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let start = Instant::now();
    let exc = runner
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(start.elapsed() < Duration::from_secs(2), "took {:?}", start.elapsed());
}

/// An empty array can have an axis of any length; nothing may loop or allocate by that length.
#[test]
fn empty_arrays_with_huge_axes_cost_nothing() {
    assert_snapshot!(outcomes(&[
        "np.eye(9223372036854775807, 0).shape",
        "np.eye(0, 9223372036854775807, k=5).shape",
        "np.zeros((0, 2**62, 4)).sum()",
        "np.zeros((0, 2**62, 4)).T.mean(axis=0).shape",
        "np.sort(np.zeros((0, 10**12))).shape",
        "np.argsort(np.zeros((0, 10**12))).shape",
        "np.concatenate([np.zeros((2**62, 0))] * 3).shape",
    ]), @"
    np.eye(9223372036854775807, 0).shape -> (9223372036854775807, 0)
    np.eye(0, 9223372036854775807, k=5).shape -> (0, 9223372036854775807)
    np.zeros((0, 2**62, 4)).sum() -> 0.0
    np.zeros((0, 2**62, 4)).T.mean(axis=0).shape -> (4611686018427387904, 0)
    np.sort(np.zeros((0, 10**12))).shape -> (0, 1000000000000)
    np.argsort(np.zeros((0, 10**12))).shape -> (0, 1000000000000)
    np.concatenate([np.zeros((2**62, 0))] * 3).shape -> ValueError: array is too big; `arr.size * arr.dtype.itemsize` is larger than the maximum possible size.
    ");
}

/// `tolist()` of an array with no elements but many rows stops at the time limit.
#[test]
fn tolist_of_empty_rows_respects_the_time_limit() {
    // Many rows at one level, then few at each of many.
    for shape in ["(10**12, 0)", "(60,) * 10 + (0,)"] {
        let code = format!("import numpy as np\nnp.zeros({shape}).tolist()");
        let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
        let started = Instant::now();
        let error = run
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(error.exc_type(), ExcType::TimeoutError);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{shape} took {:?}",
            started.elapsed()
        );
    }
}

/// A matrix product is not linear in its operands, so it stops at the time limit.
#[test]
fn matrix_product_respects_the_time_limit() {
    let code = "import numpy as np\na = np.ones((1200, 1200))\nfor _ in range(50):\n    a @ a".to_owned();
    let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let started = Instant::now();
    let error = run
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::TimeoutError);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
}
