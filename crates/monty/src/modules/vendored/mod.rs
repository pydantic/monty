//! CPython stdlib modules vendored as CPython's own Python source.
//!
//! `scripts/vendor_stdlib.py` copies the files listed in `crates/monty/stdlib/vendor.toml` from a pinned CPython
//! release, applies `crates/monty/stdlib/patches/`, and generates [`sources`]. An import finds these after the
//! native modules and before the host, compiles them lazily once per process into [`VendoredStore`], and caches
//! each session's module instance by name, with no OS call.

mod sources;
mod store;

pub(crate) use store::{CompiledVendoredModule, VendoredCompileState, VendoredStore};

/// A vendored module's source, embedded in the binary.
pub(crate) struct VendoredSource {
    /// The dotted module name, e.g. `colorsys` or `pkg.sub`.
    name: &'static str,
    /// The path under CPython's `Lib/`, e.g. `colorsys.py` or `pkg/__init__.py`.
    file: &'static str,
    source: &'static str,
}

impl VendoredSource {
    /// The vendored module called `name`, if there is one.
    #[expect(dead_code, reason = "kept for callers that do not need the index")]
    pub(crate) fn find(name: &str) -> Option<&'static Self> {
        sources::SOURCES.iter().find(|vendored| vendored.name == name)
    }

    /// The vendored module called `name` and its index in `sources::SOURCES`.
    pub(crate) fn find_with_index(name: &str) -> Option<(usize, &'static Self)> {
        sources::SOURCES
            .iter()
            .enumerate()
            .find(|(_, vendored)| vendored.name == name)
    }

    /// The vendored module at `index` in `sources::SOURCES`.
    pub(crate) fn by_index(index: usize) -> Option<&'static Self> {
        sources::SOURCES.get(index)
    }

    /// The dotted module name, e.g. `colorsys` or `pkg.sub`.
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    /// The module's `__file__`, which also names it in tracebacks; it is not a path in the sandbox's filesystem.
    pub(crate) fn path(&self) -> String {
        format!("{VENDORED_PREFIX}{}", self.file)
    }

    pub(crate) fn source(&self) -> &'static str {
        self.source
    }
}

/// The prefix of every vendored module's `__file__`, chosen so it cannot collide with a sandbox path.
pub(crate) const VENDORED_PREFIX: &str = "<stdlib>/";
