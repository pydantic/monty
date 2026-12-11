//! Implementations of the methods `str` and `bytes` share, written once over [`TextView`] and [`StrLike`].
//!
//! Searching runs on the UTF-8 / raw bytes through `memchr`, polling the time limit as it goes, so
//! `str` and `bytes` get the same search cost and the same resource checks.

use std::ops::{Index, Range};

use memchr::memmem::{Finder, FinderRev};
use monty_types::{ResourceError, ResourceTracker};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropGuard, Heap},
    resource_checks::check_estimated_size,
    types::{Tuple, list::ListBuilder, slice::SearchRange},
    value::Value,
};

/// The text operations `str` and `bytes` methods are built from.
///
/// Implemented for `str` (whose units are `char`s) and `[u8]` (whose units are bytes).
/// Ranges given to `Index` are byte offsets; a UTF-8 needle found in UTF-8 text starts and ends
/// on char boundaries, so byte-level search results always slice a `str` safely.
pub(crate) trait StrLike: Index<Range<usize>, Output = Self> {
    /// One element of the text: `char` for `str`, `u8` for `bytes`.
    type Unit: Copy;

    /// Whether search methods type-check `sub` before converting `start`/`end`.
    ///
    /// CPython's `str` methods do; its `bytes` methods convert the bounds first.
    const CHECKS_SUB_FIRST: bool;

    /// The underlying bytes, which every search runs over.
    fn as_bytes(&self) -> &[u8];

    /// Iterates `(byte offset, unit)` pairs.
    fn units(&self) -> impl DoubleEndedIterator<Item = (usize, Self::Unit)>;

    /// Byte length of one unit.
    fn unit_len(unit: Self::Unit) -> usize;

    /// Whether `unit` is whitespace for `split()`/`strip()` with no argument.
    fn is_space(unit: Self::Unit) -> bool;

    /// Whether `unit` occurs in this text, for `strip(chars)`.
    fn contains_unit(&self, unit: Self::Unit) -> bool;

    /// Borrows an argument of this type, or `None` for any other type.
    fn extract_arg<'a>(value: &'a Value, vm: &'a VM<'_>) -> Option<&'a Self>;

    /// The `TypeError` for a wrong-type argument; CPython words it per method family.
    ///
    /// `method` is the bare method name, e.g. `find`.
    fn arg_type_error(role: ArgRole, method: &str, value: &Value, vm: &VM<'_>) -> RunError;

    /// Converts a search method's integer `sub` to the one byte it names.
    ///
    /// `bytes` accepts an int there (`b'abc'.find(97) == 0`); `str` never does, returning `Ok(None)`.
    /// Also `Ok(None)` for a value of this type, which [`StrLike::extract_arg`] then borrows.
    fn byte_needle(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<u8>>;

    /// Allocates a copy of this text as a new Python value.
    fn allocate(&self, heap: &Heap) -> Value;

    /// The `ValueError` `index`/`rindex` raise when nothing matches.
    fn not_found_error() -> RunError;
}

/// A method receiver whose text [`StrLike`] operates on.
///
/// Separate from [`StrLike`] because `str` receivers convert character bounds to byte offsets
/// through cached counts that the bare `str` slice does not carry.
pub(crate) trait TextView<'h> {
    /// The text type the receiver borrows.
    type Text: StrLike + ?Sized;
    /// Where a byte window starts, as [`TextView::unit_index`] needs it back.
    type Start: Copy;

    /// Borrows the receiver's text.
    fn text<'a>(&'a self, vm: &'a VM<'h>) -> &'a Self::Text;

    /// Normalizes the `start`/`end` arguments of a search to a unit range.
    ///
    /// `(0, usize::MAX)` may stand for the whole text, sparing a length count.
    fn search_range(&self, bounds: &[Value], vm: &mut VM<'h>) -> RunResult<SearchRange>;

    /// Converts a unit range from [`TextView::search_range`] into a byte window.
    fn byte_window(&self, start: usize, end: usize, vm: &VM<'h>) -> RunResult<(Self::Start, Range<usize>)>;

    /// Converts a byte offset inside the window starting at `start` into a unit index.
    fn unit_index(&self, byte_offset: usize, start: Self::Start, vm: &VM<'h>) -> RunResult<usize>;

    /// Length in units, as Python's `len()` reports it.
    fn unit_count(&self, vm: &VM<'h>) -> RunResult<usize>;
}

/// Which argument a type check is for, choosing CPython's wording in [`StrLike::arg_type_error`].
#[derive(Clone, Copy)]
pub(crate) enum ArgRole {
    /// `sub` of `find`, `index`, `count` and their variants.
    Sub,
    /// `chars` of `strip` and its variants.
    Chars,
    /// The argument of `removeprefix` and `removesuffix`.
    Affix,
    /// `sep` of `partition` and `rpartition`.
    Separator,
    /// `sep` of `split` and `rsplit`.
    SplitSeparator,
}

/// Strips the type from a qualified method name (`str.find` → `find`), as most CPython errors name it.
pub(crate) fn bare_name(method: &str) -> &str {
    method.rsplit_once('.').map_or(method, |(_, name)| name)
}

/// Borrows an argument of type `T`, raising `T`'s `TypeError` for `role` otherwise.
fn extract<'a, T: StrLike + ?Sized>(value: &'a Value, role: ArgRole, method: &str, vm: &'a VM<'_>) -> RunResult<&'a T> {
    T::extract_arg(value, vm).ok_or_else(|| T::arg_type_error(role, bare_name(method), value, vm))
}

/// Which of the `find` family [`search`] implements; they share parsing and searching.
#[derive(Clone, Copy)]
pub(crate) enum SearchOp {
    Find,
    Rfind,
    Index,
    Rindex,
    Count,
}

/// Which end(s) [`strip`] removes units from.
#[derive(Clone, Copy)]
pub(crate) enum StripSide {
    Both,
    Start,
    End,
}

/// Whether a split or partition matches from the left or from the right.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Forward,
    Reverse,
}

/// Implements `find`, `rfind`, `index`, `rindex` and `count`, all `(sub[, start[, end]])`.
///
/// `method` is the qualified name (`str.find`), which the keyword-argument error uses.
pub(crate) fn search<'h, V: TextView<'h>>(
    s: &V,
    op: SearchOp,
    method: &str,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);
    let (sub_value, bounds) = match pos.as_slice() {
        [sub_value, bounds @ ..] if bounds.len() <= 2 => (sub_value, bounds),
        [] => return Err(ExcType::type_error_at_least(bare_name(method), 1, 0)),
        _ => return Err(ExcType::type_error_at_most(bare_name(method), 3, pos.len())),
    };
    if V::Text::CHECKS_SUB_FIRST {
        extract::<V::Text>(sub_value, ArgRole::Sub, method, vm)?;
    }
    let range = s.search_range(bounds, vm)?;
    let byte = V::Text::byte_needle(sub_value, vm)?;
    let byte_needle;
    let needle = match byte {
        Some(byte) => {
            byte_needle = [byte];
            &byte_needle[..]
        }
        None => extract::<V::Text>(sub_value, ArgRole::Sub, method, vm)?.as_bytes(),
    };

    // `start` past `end` finds nothing, even an empty `sub`: `'abc'.find('', 4) == -1`
    let Some((start, end)) = range else {
        return match op {
            SearchOp::Count => Ok(Value::Int(0)),
            SearchOp::Find | SearchOp::Rfind => Ok(Value::Int(-1)),
            SearchOp::Index | SearchOp::Rindex => Err(V::Text::not_found_error()),
        };
    };
    let (window_start, window) = s.byte_window(start, end, vm)?;
    let window_offset = window.start;
    let haystack = &s.text(vm).as_bytes()[window];
    let tracker = vm.heap.tracker();

    let found = match op {
        SearchOp::Count => {
            // The empty string matches between every unit, plus at both ends.
            let count = if needle.is_empty() {
                let units = if end == usize::MAX {
                    s.unit_count(vm)?
                } else {
                    end - start
                };
                units + 1
            } else {
                count_non_overlapping(haystack, needle, tracker)?
            };
            return Ok(Value::Int(to_i64(count)));
        }
        SearchOp::Find | SearchOp::Index if needle.is_empty() => Some(0),
        SearchOp::Find | SearchOp::Index => find_subsequence(haystack, needle, tracker)?,
        SearchOp::Rfind | SearchOp::Rindex if needle.is_empty() => Some(haystack.len()),
        SearchOp::Rfind | SearchOp::Rindex => rfind_subsequence(haystack, needle, tracker)?,
    };
    match (found, op) {
        (Some(pos), _) => Ok(Value::Int(to_i64(s.unit_index(
            window_offset + pos,
            window_start,
            vm,
        )?))),
        (None, SearchOp::Index | SearchOp::Rindex) => Err(V::Text::not_found_error()),
        (None, _) => Ok(Value::Int(-1)),
    }
}

/// Converts a length or index to a Python int; no real text reaches `i64::MAX`.
fn to_i64(n: usize) -> i64 {
    i64::try_from(n).expect("index exceeds i64::MAX")
}

/// Implements `strip`, `lstrip` and `rstrip`, all `([chars])`.
///
/// With no argument or `None`, strips whitespace as [`StrLike::is_space`] defines it.
pub(crate) fn strip<'h, V: TextView<'h>>(
    s: &V,
    side: StripSide,
    method: &str,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);
    let chars = match pos.as_slice() {
        [] => None,
        [chars] => Some(chars),
        _ => return Err(ExcType::type_error_at_most(bare_name(method), 1, pos.len())),
    };
    let text = s.text(vm);
    let stripped = match chars {
        None | Some(Value::None) => trim(text, side, V::Text::is_space),
        Some(chars) => {
            let chars = extract::<V::Text>(chars, ArgRole::Chars, method, vm)?;
            trim(text, side, |unit| chars.contains_unit(unit))
        }
    };
    Ok(stripped.allocate(vm.heap))
}

/// Removes leading and/or trailing units matching `strip_unit`.
fn trim<T: StrLike + ?Sized>(s: &T, side: StripSide, strip_unit: impl Fn(T::Unit) -> bool) -> &T {
    let len = s.as_bytes().len();
    let start = match side {
        StripSide::Both | StripSide::Start => s
            .units()
            .find(|&(_, unit)| !strip_unit(unit))
            .map_or(len, |(offset, _)| offset),
        StripSide::End => 0,
    };
    let end = match side {
        // Stripping everything from the start leaves `start == len`, so the fallback stays in range.
        StripSide::Both | StripSide::End => s
            .units()
            .rev()
            .find(|&(_, unit)| !strip_unit(unit))
            .map_or(start, |(offset, unit)| offset + T::unit_len(unit)),
        StripSide::Start => len,
    };
    &s[start..end]
}

/// Implements `removeprefix(prefix)`: `s[len(prefix):]` if `s` starts with `prefix`, else a copy.
pub(crate) fn remove_prefix<'h, V: TextView<'h>>(
    s: &V,
    method: &str,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let prefix = args.get_one_arg(method, vm.heap)?;
    defer_drop!(prefix, vm);
    let prefix = extract::<V::Text>(prefix, ArgRole::Affix, method, vm)?.as_bytes();
    let text = s.text(vm);
    let len = text.as_bytes().len();
    let rest = if text.as_bytes().starts_with(prefix) {
        &text[prefix.len()..len]
    } else {
        text
    };
    Ok(rest.allocate(vm.heap))
}

/// Implements `removesuffix(suffix)`: `s[:-len(suffix)]` if `s` ends with `suffix`, else a copy.
pub(crate) fn remove_suffix<'h, V: TextView<'h>>(
    s: &V,
    method: &str,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let suffix = args.get_one_arg(method, vm.heap)?;
    defer_drop!(suffix, vm);
    let suffix = extract::<V::Text>(suffix, ArgRole::Affix, method, vm)?.as_bytes();
    let text = s.text(vm);
    let len = text.as_bytes().len();
    let rest = if text.as_bytes().ends_with(suffix) {
        &text[0..len - suffix.len()]
    } else {
        text
    };
    Ok(rest.allocate(vm.heap))
}

/// Implements `partition(sep)` and `rpartition(sep)`, returning `(before, sep, after)`.
///
/// When `sep` is absent, `partition` returns `(s, '', '')` and `rpartition` `('', '', s)`.
pub(crate) fn partition<'h, V: TextView<'h>>(
    s: &V,
    direction: Direction,
    method: &str,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let sep = args.get_one_arg(method, vm.heap)?;
    defer_drop!(sep, vm);
    let sep = extract::<V::Text>(sep, ArgRole::Separator, method, vm)?;
    let needle = sep.as_bytes();
    if needle.is_empty() {
        return Err(ExcType::value_error_empty_separator());
    }

    let text = s.text(vm);
    let haystack = text.as_bytes();
    let tracker = vm.heap.tracker();
    let found = match direction {
        Direction::Forward => find_subsequence(haystack, needle, tracker)?,
        Direction::Reverse => rfind_subsequence(haystack, needle, tracker)?,
    };
    let empty = &text[0..0];
    let (before, sep, after) = match (found, direction) {
        (Some(pos), _) => (&text[0..pos], sep, &text[pos + needle.len()..haystack.len()]),
        (None, Direction::Forward) => (text, empty, empty),
        (None, Direction::Reverse) => (empty, empty, text),
    };
    let parts = [before.allocate(vm.heap), sep.allocate(vm.heap), after.allocate(vm.heap)];
    Ok(Tuple::three(parts, vm.heap))
}

/// Implements `split(sep=None, maxsplit=-1)` and `rsplit(sep=None, maxsplit=-1)`.
///
/// `maxsplit` converts before `sep` is type-checked, as in CPython. A negative `maxsplit`
/// means no limit; `sep=None` splits on runs of whitespace and drops empty parts.
pub(crate) fn split<'h, V: TextView<'h>>(
    s: &V,
    direction: Direction,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    // Separate shapes only so each error names its own method.
    let (sep, maxsplit, method) = match direction {
        Direction::Forward => {
            let SplitArgs { sep, maxsplit } = SplitArgs::from_args(args, vm)?;
            (sep, maxsplit, "split")
        }
        Direction::Reverse => {
            let RsplitArgs { sep, maxsplit } = RsplitArgs::from_args(args, vm)?;
            (sep, maxsplit, "rsplit")
        }
    };
    defer_drop!(sep, vm);
    defer_drop!(maxsplit, vm);
    let maxsplit = usize::try_from(maxsplit.as_int(vm)?).ok();
    let sep = match sep {
        Value::None => None,
        sep => Some(sep),
    };
    if let Some(sep) = sep
        && extract::<V::Text>(sep, ArgRole::SplitSeparator, method, vm)?
            .as_bytes()
            .is_empty()
    {
        return Err(ExcType::value_error_empty_separator());
    }

    let tracker = vm.heap.tracker();
    let mut parts_guard = DropGuard::new(ListBuilder::new(tracker), vm);
    let (parts, vm) = parts_guard.as_parts_mut();
    let mut sink = PartSink {
        parts,
        heap: vm.heap,
        tracker,
    };
    let text = s.text(vm);
    // Checked above, so the separator borrows again without failing.
    match sep.and_then(|sep| V::Text::extract_arg(sep, vm)) {
        Some(sep) => split_by(text, sep, maxsplit, direction, &mut sink)?,
        None => split_whitespace(text, maxsplit, direction, &mut sink)?,
    }
    if direction == Direction::Reverse {
        sink.parts.reverse();
    }
    let (parts, vm) = parts_guard.into_parts();
    Ok(parts.finish(vm.heap))
}

/// Argument shape for `split(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "split", at_most_total)]
struct SplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Argument shape for `rsplit(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "rsplit", at_most_total)]
struct RsplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Collects split parts straight into the result list, without staging borrowed slices.
struct PartSink<'a, 'h> {
    parts: &'a mut ListBuilder<'h>,
    heap: &'a Heap,
    tracker: &'h ResourceTracker,
}

impl PartSink<'_, '_> {
    /// Allocates `part` and appends it, polling memory and time as the list grows.
    fn push<T: StrLike + ?Sized>(&mut self, part: &T) -> RunResult<()> {
        self.tracker.check_memory_time_every(self.parts.len())?;
        self.parts.push_with(|| {
            check_estimated_size(part.as_bytes().len(), self.tracker)?;
            Ok(part.allocate(self.heap))
        })
    }
}

/// Splits `s` on a non-empty `sep`, making at most `maxsplit` splits from the given end.
///
/// Parts arrive in splitting order, so a reverse split must reverse them. Matches are found from
/// the splitting end, so overlapping separators split as CPython does: `'aaa'.rsplit('aa') == ['a', '']`.
fn split_by<T: StrLike + ?Sized>(
    s: &T,
    sep: &T,
    maxsplit: Option<usize>,
    direction: Direction,
    sink: &mut PartSink<'_, '_>,
) -> RunResult<()> {
    let (haystack, needle) = (s.as_bytes(), sep.as_bytes());
    let tracker = sink.tracker;
    let mut splits = 0;
    let mut can_split = || {
        let allowed = maxsplit.is_none_or(|max| splits < max);
        splits += 1;
        allowed
    };
    // `maxsplit=0` permits no splits, so build no finder: its preprocessing runs ahead of any `check_time()`.
    match direction {
        Direction::Forward => {
            let mut start = 0;
            if maxsplit != Some(0)
                && let Some(finder) = finder_for(needle, haystack)
            {
                while can_split()
                    && let Some(pos) = find_with(&finder, &haystack[start..], tracker)?
                {
                    sink.push(&s[start..start + pos])?;
                    start += pos + needle.len();
                }
            }
            sink.push(&s[start..haystack.len()])
        }
        Direction::Reverse => {
            let mut end = haystack.len();
            if maxsplit != Some(0)
                && let Some(finder) = rfinder_for(needle, haystack)
            {
                while can_split()
                    && let Some(pos) = rfind_with(&finder, &haystack[..end], tracker)?
                {
                    sink.push(&s[pos + needle.len()..end])?;
                    end = pos;
                }
            }
            sink.push(&s[0..end])
        }
    }
}

/// Splits `s` on runs of whitespace, making at most `maxsplit` splits from the given end.
///
/// Leading and trailing whitespace never produce empty parts, but once `maxsplit` is reached the
/// remainder is kept whole, including whitespace at the far end: `' a b '.split(None, 1) == ['a', 'b ']`.
/// One pass: a single unit iterator alternately skips a whitespace run and finds the end of a word.
fn split_whitespace<T: StrLike + ?Sized>(
    s: &T,
    maxsplit: Option<usize>,
    direction: Direction,
    sink: &mut PartSink<'_, '_>,
) -> RunResult<()> {
    let len = s.as_bytes().len();
    let mut splits = 0;
    match direction {
        Direction::Forward => {
            let mut units = s.units();
            while let Some((start, _)) = units.find(|&(_, unit)| !T::is_space(unit)) {
                // Once the split budget is spent, the rest from this word on is the final part.
                let end = if maxsplit == Some(splits) {
                    None
                } else {
                    units.find(|&(_, unit)| T::is_space(unit))
                };
                match end {
                    Some((end, _)) => sink.push(&s[start..end])?,
                    None => return sink.push(&s[start..len]),
                }
                splits += 1;
            }
        }
        Direction::Reverse => {
            let mut units = s.units().rev();
            while let Some((offset, unit)) = units.find(|&(_, unit)| !T::is_space(unit)) {
                let end = offset + T::unit_len(unit);
                let start = if maxsplit == Some(splits) {
                    None
                } else {
                    units.find(|&(_, unit)| T::is_space(unit))
                };
                match start {
                    Some((offset, unit)) => sink.push(&s[offset + T::unit_len(unit)..end])?,
                    None => return sink.push(&s[0..end]),
                }
                splits += 1;
            }
        }
    }
    Ok(())
}

// =============================================================================
// Time-polled byte search
// =============================================================================
//
// Every substring operation funnels through the scanners below. A scan runs inside one
// bytecode instruction, so the VM's per-instruction `check_time()` cannot preempt it —
// hence the chunked polling.

/// Bytes scanned between `check_time()` polls.
pub(crate) const SCAN_CHUNK: usize = 64 * 1024;

/// Whether `needle` occurs in `haystack`; the empty needle occurs everywhere.
///
/// UTF-8 strings and bytes have identical substring boundaries for a valid UTF-8 needle in a UTF-8 haystack.
pub(crate) fn contains_subsequence(
    haystack: &[u8],
    needle: &[u8],
    tracker: &ResourceTracker,
) -> Result<bool, ResourceError> {
    Ok(needle.is_empty() || find_subsequence(haystack, needle, tracker)?.is_some())
}

/// Finds the first occurrence of `needle` in `haystack`.
///
/// Callers must handle the empty needle: it would spin [`count_non_overlapping`].
/// Repeated scans for the same needle should build one [`Finder`] via
/// [`finder_for`] and call [`find_with`] instead — see their docstrings.
fn find_subsequence(haystack: &[u8], needle: &[u8], tracker: &ResourceTracker) -> Result<Option<usize>, ResourceError> {
    match finder_for(needle, haystack) {
        Some(finder) => find_with(&finder, haystack, tracker),
        None => Ok(None),
    }
}

/// Builds a forward finder, or `None` when `needle` cannot fit in `haystack`.
///
/// [`Finder::new`] runs Two-Way preprocessing over the whole needle *before*
/// [`find_with`] reaches its first `check_time()`, so a host-supplied needle
/// longer than the haystack would burn unpolled time on a search that provably
/// cannot match. Every finder must be built through this or [`rfinder_for`].
pub(crate) fn finder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<Finder<'n>> {
    (needle.len() <= haystack.len()).then(|| Finder::new(needle))
}

/// Builds a reverse finder, or `None` when `needle` cannot fit in `haystack`.
///
/// The mirror of [`finder_for`], with the same preprocessing rationale.
fn rfinder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<FinderRev<'n>> {
    (needle.len() <= haystack.len()).then(|| FinderRev::new(needle))
}

/// Finds the first occurrence of `finder`'s needle in `haystack`.
///
/// Chunks overlap by `needle.len() - 1` so boundary-straddling matches are
/// found; the stride never drops below the needle length so that overlap cannot
/// dominate. Above that floor a chunk spans up to `2 * needle.len()`, so a long
/// needle widens the time-limit overshoot — a window shorter than the
/// needle cannot hold a match.
///
/// Takes the [`Finder`] by reference because constructing one runs Two-Way
/// preprocessing over the needle; callers scanning in a loop (counting,
/// splitting, replacing) build it once rather than per match.
pub(crate) fn find_with(
    finder: &Finder<'_>,
    haystack: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    let needle_len = finder.needle().len();
    debug_assert!(needle_len > 0, "callers must handle the empty needle");
    let stride = SCAN_CHUNK.max(needle_len);
    let mut start = 0;
    while start < haystack.len() {
        tracker.check_time()?;
        let end = start
            .saturating_add(stride + needle_len.saturating_sub(1))
            .min(haystack.len());
        if let Some(pos) = finder.find(&haystack[start..end]) {
            return Ok(Some(start + pos));
        }
        start += stride;
    }
    Ok(None)
}

/// Finds the last occurrence of `needle` in `haystack`.
///
/// The mirror of [`find_subsequence`]; [`rfind_with`] is the reusable form.
fn rfind_subsequence(
    haystack: &[u8],
    needle: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    match rfinder_for(needle, haystack) {
        Some(finder) => rfind_with(&finder, haystack, tracker),
        None => Ok(None),
    }
}

/// Finds the last occurrence of `finder`'s needle in `haystack`.
///
/// The mirror of [`find_with`], walking chunks from the end; the same
/// preprocessing-reuse rationale applies.
fn rfind_with(
    finder: &FinderRev<'_>,
    haystack: &[u8],
    tracker: &ResourceTracker,
) -> Result<Option<usize>, ResourceError> {
    let needle_len = finder.needle().len();
    debug_assert!(needle_len > 0, "callers must handle the empty needle");
    let stride = SCAN_CHUNK.max(needle_len);
    let mut end = haystack.len();
    while end > 0 {
        tracker.check_time()?;
        let start = end.saturating_sub(stride + needle_len.saturating_sub(1));
        if let Some(pos) = finder.rfind(&haystack[start..end]) {
            return Ok(Some(start + pos));
        }
        end = end.saturating_sub(stride);
    }
    Ok(None)
}

/// Counts non-overlapping occurrences of `needle` in `haystack`.
///
/// Scans a chunk at a time, polling `check_time()` once per chunk rather than restarting a
/// search per match. A one-byte needle is a SIMD byte count; longer needles iterate matches over
/// a window reaching `needle.len() - 1` past the chunk, then resume after the last match.
fn count_non_overlapping(haystack: &[u8], needle: &[u8], tracker: &ResourceTracker) -> Result<usize, ResourceError> {
    if let &[byte] = needle {
        let mut count = 0;
        for chunk in haystack.chunks(SCAN_CHUNK) {
            tracker.check_time()?;
            count += bytecount::count(chunk, byte);
        }
        return Ok(count);
    }
    let Some(finder) = finder_for(needle, haystack) else {
        return Ok(0);
    };
    let stride = SCAN_CHUNK.max(needle.len());
    let mut count = 0;
    let mut pos = 0;
    while pos < haystack.len() {
        tracker.check_time()?;
        let chunk_end = pos.saturating_add(stride).min(haystack.len());
        let window_end = chunk_end.saturating_add(needle.len() - 1).min(haystack.len());
        let mut next = chunk_end;
        for found in finder.find_iter(&haystack[pos..window_end]) {
            count += 1;
            next = pos + found + needle.len();
        }
        pos = next.max(chunk_end);
    }
    Ok(count)
}
