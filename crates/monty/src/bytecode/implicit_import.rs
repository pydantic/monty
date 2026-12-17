//! Implicit imports: `json.loads(s)` with `json` never imported loads the `json` module.
//!
//! Agents often forget the `import`. The compiler marks a load of `name` in `name.attr` when the pair is listed in
//! [`IMPLICIT_IMPORTS`]; if the name is still unbound when that load runs, the VM imports the module rather than
//! raising `NameError` (see `VM::load_name`). The module is not bound to the name, so a later `json.foo` not listed
//! here still raises. Only sandbox modules qualify, checked at compile time, so an implicit import never reaches the
//! host.

use monty_types::SANDBOX_MODULE_NAMES;

/// The `module.attr` pairs that import `module` when its name is unbound.
///
/// Excludes `datetime.datetime` class methods called on the bare name (`datetime.now()`, `datetime.strptime()`, …):
/// code using them meant `from datetime import datetime`, and the module has no such attributes.
/// The qualified `datetime.datetime.now()` resolves through the listed `datetime.datetime`.
#[rustfmt::skip] // one module per row, wrapped by hand
const IMPLICIT_IMPORTS: &[(&str, &[&str])] = &[
    ("json", &["loads", "dumps", "load", "dump", "JSONDecodeError"]),
    ("re", &[
        "match", "search", "fullmatch", "findall", "finditer", "sub", "split", "compile", "escape", "IGNORECASE",
        "MULTILINE", "DOTALL",
    ]),
    ("math", &[
        "sqrt", "floor", "ceil", "pi", "e", "inf", "nan", "isclose", "log", "log2", "log10", "exp", "sin", "cos", "tan",
        "atan2", "hypot", "gcd", "lcm", "factorial", "comb", "perm", "prod", "fsum", "isqrt", "isnan", "isinf", "dist",
        "radians", "degrees", "trunc",
    ]),
    ("random", &[
        "random", "randint", "randrange", "choice", "choices", "shuffle", "sample", "uniform", "gauss", "seed",
    ]),
    ("itertools", &[
        "chain", "groupby", "product", "permutations", "combinations", "combinations_with_replacement", "islice",
        "accumulate", "count", "cycle", "repeat", "zip_longest", "starmap", "takewhile", "dropwhile", "pairwise",
        "batched", "tee", "compress", "filterfalse",
    ]),
    ("functools", &["reduce", "partial", "lru_cache", "cache"]),
    ("collections", &["Counter", "defaultdict", "deque", "namedtuple"]),
    ("copy", &["deepcopy", "copy"]),
    ("statistics", &[
        "mean", "fmean", "median", "median_low", "median_high", "mode", "multimode", "stdev", "pstdev", "variance",
        "quantiles",
    ]),
    ("heapq", &["heappush", "heappop", "heapify", "heappushpop", "nlargest", "nsmallest", "merge"]),
    ("bisect", &["bisect", "bisect_left", "bisect_right", "insort"]),
    ("base64", &["b64encode", "b64decode", "urlsafe_b64encode", "urlsafe_b64decode", "b32encode", "b16encode"]),
    ("hashlib", &["sha256", "sha1", "sha512", "md5", "new"]),
    ("textwrap", &["dedent", "wrap", "fill", "indent", "shorten"]),
    ("os", &["path", "environ", "getenv", "listdir", "makedirs", "getcwd", "walk", "sep"]),
    ("time", &["time", "time_ns", "sleep", "perf_counter", "monotonic", "strftime"]),
    ("datetime", &["datetime", "date", "timedelta", "timezone", "time"]),
    ("decimal", &["Decimal", "ROUND_HALF_UP", "getcontext"]),
    ("csv", &["reader", "writer", "DictReader", "DictWriter"]),
    ("io", &["StringIO", "BytesIO"]),
    ("dataclasses", &["dataclass", "field"]),
    ("typing", &["Any", "Optional", "List", "Dict", "Union", "Callable", "Literal", "cast", "TYPE_CHECKING"]),
    ("asyncio", &["gather", "sleep", "create_task", "run"]),
];

/// Whether an unbound `module` in `module.attr` should import `module`.
pub(crate) fn is_implicit_import(module: &str, attr: &str) -> bool {
    IMPLICIT_IMPORTS
        .iter()
        .any(|(name, attrs)| *name == module && attrs.contains(&attr))
}

// Every listed module is a sandbox module, so an implicit import never reaches the host.
const _: () = {
    let mut i = 0;
    while i < IMPLICIT_IMPORTS.len() {
        assert!(
            is_sandbox_module(IMPLICIT_IMPORTS[i].0),
            "IMPLICIT_IMPORTS lists a module outside SANDBOX_MODULE_NAMES"
        );
        i += 1;
    }
};

/// `SANDBOX_MODULE_NAMES.contains(&name)`, usable in a const context.
const fn is_sandbox_module(name: &str) -> bool {
    let mut i = 0;
    while i < SANDBOX_MODULE_NAMES.len() {
        if bytes_eq(SANDBOX_MODULE_NAMES[i].as_bytes(), name.as_bytes()) {
            return true;
        }
        i += 1;
    }
    false
}

/// `a == b`, usable in a const context.
const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}
