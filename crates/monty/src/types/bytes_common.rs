//! Operations on interned and heap-allocated bytes.

use std::{array, str};

use memchr::memmem::{Finder, FinderRev};
use monty_macros::pyattrs;
use monty_types::{ResourceError, ResourceTracker};
use num_traits::ToPrimitive;

use super::{
    Bytes, PyTrait, Slice, Tuple, Type, TypeRef,
    bytes::{PyBytes, index_byte},
    iter::{checked_preallocation_hint, collect_owned_iterable},
    list::ListBuilder,
    sequence::SequenceItems,
    slice::{SearchRange, search_range_with_len, slice_len},
};
use crate::{
    args::{ArgValues, FromArgs, StrArg},
    bytecode::{CallResult, VM},
    codecs::Codec,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    heap::{DropGuard, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReader, HeapView},
    intern::{BytesId, StaticStrings},
    py_attrs::PyAttrs,
    py_value::PyValue,
    resource_checks::{check_ascii, check_estimated_size, check_repeat_size, repeated_len, try_vec_with_capacity},
    string_builder::{BytesBuilder, StringBuilder},
    value::Value,
};

/// Validate and collect each item before advancing the iterator.
pub(super) fn collect_iterator(iterator: Value, vm: &mut VM<'_>) -> RunResult<Vec<u8>> {
    defer_drop!(iterator, vm);
    let mut iterator = iterator.read(vm);
    let tracker = vm.heap.tracker();
    let hint = checked_preallocation_hint(iterator.iter_size_hint(vm), 1, tracker)?;
    let mut bytes = BytesBuilder::with_capacity(hint, tracker)?;

    while let Some(item) = iterator.py_next(vm)? {
        let byte = {
            defer_drop!(item, vm);
            index_byte(item, vm)?
        };
        bytes.push_slice(&[byte])?;
        tracker.check_memory_time_every(bytes.len())?;
    }

    Ok(bytes.finish())
}

/// Resolves each receiver against the current heap without copying its contents.
pub(super) enum BytesView<'a, 'h> {
    Interned(&'a [u8]),
    Heap(&'a HeapObjectRead<'h, Bytes>),
}

impl<'h> HeapView<'h, [u8]> for BytesView<'_, 'h> {
    fn get<'r>(&'r self, heap: &'r HeapReader<'h>) -> &'r [u8] {
        match self {
            Self::Interned(bytes) => bytes,
            Self::Heap(value) => value.get(heap).as_slice(),
        }
    }
}

impl<'h> BytesView<'_, 'h> {
    /// Concatenation preserves the left operand's type and reserves exactly one result buffer.
    pub(super) fn add(&self, other: &Value, vm: &VM<'h>) -> RunResult<Option<Value>> {
        let Some(rhs) = other.as_bytes(vm) else {
            return Ok(None);
        };
        let lhs = self.get(vm.heap);
        let len = lhs.len().saturating_add(rhs.len());
        check_repeat_size(len, 1, vm.heap.tracker())?;
        let mut result = try_vec_with_capacity(len)?;
        result.extend_from_slice(lhs);
        result.extend_from_slice(rhs);
        Ok(Some(Bytes::allocate(result, vm.heap)))
    }

    /// Repeat into a single preallocated result buffer.
    pub(super) fn repeat(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        let bytes = self.get(vm.heap);
        let total = repeated_len(bytes.len(), count, 1).map_err(|_| ExcType::repeated_bytes_too_long())?;
        check_repeat_size(bytes.len(), count, vm.heap.tracker())?;
        let mut result = try_vec_with_capacity(total)?;
        if total > 0 {
            result.extend_from_slice(bytes);
            fill_repeated(&mut result, total);
        }
        Ok(Some(Bytes::allocate(result, vm.heap)))
    }

    /// Convert a user index before borrowing the buffer for the lookup.
    pub(super) fn getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        if let Some(slice) = key.get_as::<Slice>(vm.heap) {
            let bytes = self.get(vm.heap);
            let (start, stop, step) = slice.indices(bytes.len())?;
            let count = slice_len(start, stop, step);
            vm.heap.tracker().check_allocation(count)?;
            let mut result = try_vec_with_capacity(count)?;
            let mut index = start;
            for i in 0..count {
                vm.heap.tracker().check_time_every(i)?;
                result.push(bytes[usize::try_from(index).expect("normalized slice index")]);
                index = index.saturating_add(step);
            }
            Ok(Bytes::allocate(result, vm.heap))
        } else {
            let index = key.as_index(vm, Type::Bytes)?;
            let bytes = self.get(vm.heap);
            let len = i64::try_from(bytes.len()).expect("buffer length fits i64");
            let index = if index < 0 { index + len } else { index };
            let byte = usize::try_from(index)
                .ok()
                .and_then(|i| bytes.get(i))
                .ok_or_else(ExcType::bytes_index_error)?;
            Ok(Value::Int(i64::from(*byte)))
        }
    }

    /// Membership accepts either a single byte index or a bytes-like substring.
    pub(super) fn contains(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        match item.py_index_impl_sync(vm) {
            Ok(Some(index)) => {
                defer_drop!(index, vm);
                let byte = byte_value(index, vm)?;
                Ok(self.get(vm.heap).contains(&byte))
            }
            // CPython falls back to a buffer probe when integer conversion raises.
            Ok(None) | Err(RunError::Exc(_)) => {
                let needle = item.try_as_bytes(vm)?;
                Ok(contains_subsequence(self.get(vm.heap), needle, vm.heap.tracker())?)
            }
            Err(err) => Err(err),
        }
    }
}

impl<'h> PyBytes<'h> {
    pub(super) fn view<'a>(&'a self, vm: &VM<'h>) -> BytesView<'a, 'h> {
        match self {
            Self::Interned(id) => BytesView::Interned(vm.interns.get_bytes(*id)),
            Self::Heap(value) => BytesView::Heap(value),
        }
    }
}

// Register shared methods once. Each descriptor calls its helper directly with a live view.
macro_rules! bytes_methods {
    ($($key:ident => $handler:ident),* $(,)?) => {
        #[pyattrs(pytrait_adapters(__iter__))]
        impl<'h> PyAttrs<'h> for PyBytes<'h> {
            type Receiver = PyBytes<'h>;

            $(
                #[pymethod($key)]
                fn $handler(this: &PyBytes<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
                    $handler(&this.view(vm), args, vm)
                }
            )*

            #[pystaticmethod(Maketrans)]
            fn maketrans(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
                bytes_maketrans(args, vm)
            }

            #[pyclassmethod(Fromhex)]
            fn fromhex(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
                bytes_fromhex(args, vm).map(CallResult::Value)
            }
        }
    };
}

bytes_methods! {
    Decode => bytes_decode,
    Lower => bytes_lower,
    Upper => bytes_upper,
    Capitalize => bytes_capitalize,
    Title => bytes_title,
    Swapcase => bytes_swapcase,
    Isalpha => bytes_isalpha,
    Isdigit => bytes_isdigit,
    Isalnum => bytes_isalnum,
    Isspace => bytes_isspace,
    Islower => bytes_islower,
    Isupper => bytes_isupper,
    Isascii => bytes_isascii,
    Istitle => bytes_istitle,
    Count => bytes_count,
    Find => bytes_find,
    Rfind => bytes_rfind,
    Index => bytes_index,
    Rindex => bytes_rindex,
    Startswith => bytes_startswith,
    Endswith => bytes_endswith,
    Strip => bytes_strip,
    Lstrip => bytes_lstrip,
    Rstrip => bytes_rstrip,
    Removeprefix => bytes_removeprefix,
    Removesuffix => bytes_removesuffix,
    Split => bytes_split,
    Rsplit => bytes_rsplit,
    Splitlines => bytes_splitlines,
    Partition => bytes_partition,
    Rpartition => bytes_rpartition,
    Replace => bytes_replace,
    Center => bytes_center,
    Ljust => bytes_ljust,
    Rjust => bytes_rjust,
    Zfill => bytes_zfill,
    Expandtabs => bytes_expandtabs,
    Join => bytes_join,
    Hex => bytes_hex,
    Translate => bytes_translate,
}

/// Repeat a buffer into already reserved space, doubling the filled prefix each round.
pub(super) fn fill_repeated(data: &mut Vec<u8>, total: usize) {
    if data.is_empty() || total == 0 {
        data.clear();
        return;
    }
    while data.len() < total {
        let available = data.len().min(total - data.len());
        data.extend_from_within(..available);
    }
}

/// Applies `__index__` and rejects values outside `0..=255`, including oversized integers.
pub(super) fn byte_value(value: &Value, vm: &mut VM<'_>) -> RunResult<u8> {
    let n = value.saturating_index(vm)?;
    u8::try_from(n).map_err(|_| ExcType::value_error("byte must be in range(0, 256)"))
}

/// Both constructors use strict error handling unless the caller overrides it.
pub(super) fn encode_text(text: &str, encoding: &StrArg, errors: Option<&StrArg>, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    let encoding = encoding.as_str(vm);
    let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
    let errors = errors.map_or("strict", |value| value.as_str(vm));
    codec.encode(text, errors, vm.heap.tracker())
}

/// Allocates a zero-filled byte buffer for either constructor.
fn bytes_from_count(count: i64, vm: &VM<'_>) -> RunResult<Vec<u8>> {
    if count < 0 {
        return Err(ExcType::value_error_negative_bytes_count());
    }
    // A count that fits i64 can still exceed usize on wasm32.
    let size = usize::try_from(count).map_err(|_| ExcType::overflow_index_sized_int())?;
    check_repeat_size(size, 1, vm.heap.tracker())?;
    let mut bytes = try_vec_with_capacity(size)?;
    bytes.resize(size, 0);
    Ok(bytes)
}

/// Attempts to interpret `source` as an integer count for `bytes(count)` via `__index__`.
pub(super) fn try_bytes_from_size(source: &Value, vm: &mut VM<'_>) -> RunResult<Option<Vec<u8>>> {
    let count = match source {
        Value::Int(n) => *n,
        Value::Bool(b) => i64::from(*b),
        _ => {
            let index = match source.py_index_impl_sync(vm) {
                Ok(Some(index)) => index,
                Ok(None) => return Ok(None),
                Err(e) if e.is_catchable(ExcType::TypeError) => return Ok(None),
                Err(e) => return Err(e),
            };
            defer_drop!(index, vm);
            match index {
                Value::Int(n) => *n,
                Value::Bool(b) => i64::from(*b),
                _ => index
                    .as_long_int(vm)
                    .and_then(ToPrimitive::to_i64)
                    .ok_or_else(ExcType::overflow_index_sized_int)?,
            }
        }
    };
    bytes_from_count(count, vm).map(Some)
}

fn bytes_isascii<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.isascii", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    let tracker = vm.heap.tracker();
    let ascii = if tracker.has_time_limit() {
        check_ascii(bytes, || tracker.check_time())?
    } else {
        bytes.is_ascii()
    };
    Ok(Value::Bool(ascii))
}

/// Returns true if the byte is Python ASCII whitespace.
///
/// Python considers these bytes as whitespace: space, tab, newline, carriage return,
/// vertical tab (0x0b), and form feed (0x0c). Note: Rust's `is_ascii_whitespace()`
/// does not include vertical tab (0x0b).
#[inline]
fn is_py_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Implements Python's `bytes.decode([encoding[, errors]])` method.
///
/// Converts bytes to a string. Encoding-name resolution and the codec
/// implementations (UTF-8, ASCII, UTF-16/32 families) live in
/// [`crate::codecs`]. Like CPython, the error handler name is only looked up
/// (and validated) when a byte actually needs handling — see
/// `limitations/encoding.md` for the handful of decode divergences (the
/// surrogate-producing handlers raise `NotImplementedError`).
fn bytes_decode<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesDecodeArgs { encoding, errors } = BytesDecodeArgs::from_args(args, vm)?;
    defer_drop!(errors, vm);
    defer_drop!(encoding, vm);
    let encoding = encoding.as_ref().map_or("utf-8", |e| e.as_str(vm));
    let errors = errors.as_ref().map_or("strict", |e| e.as_str(vm));

    let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
    let s = codec.decode(bytes.get(vm.heap), errors, vm.heap.tracker())?;
    Ok(Value::from_str(s, vm.heap))
}

/// Argument shape for `bytes.decode(encoding='utf-8', errors='strict')`.
///
/// `bad_arg_named` opts in to CPython's `_PyArg_BadArgument` named wording
/// (`decode() argument 'encoding' must be str, not <type>`) so wrong-type
/// errors match the C implementation. Both fields default to absent;
/// CPython rejects explicit `None` here with the bad-arg error, which falls
/// out naturally because `Option<StrArg>::from_value` delegates to
/// `StrArg::from_value` and rejects `Value::None`.
#[derive(FromArgs)]
#[from_args(name = "decode", at_most_total, bad_arg_named)]
struct BytesDecodeArgs {
    #[from_args(default)]
    encoding: Option<StrArg>,
    #[from_args(default)]
    errors: Option<StrArg>,
}

// Substring scanning

// Every `bytes` substring operation funnels through the scanners below. A scan
// runs inside one bytecode instruction, so the VM's per-instruction
// `check_time()` cannot preempt it — hence the chunked polling.

/// Bytes scanned between `check_time()` polls.
const SCAN_CHUNK: usize = 64 * 1024;

/// UTF-8 strings and bytes have identical substring boundaries for a valid UTF-8 needle in a UTF-8 haystack.
pub(super) fn contains_subsequence(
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
fn finder_for<'n>(needle: &'n [u8], haystack: &[u8]) -> Option<Finder<'n>> {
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
fn find_with(finder: &Finder<'_>, haystack: &[u8], tracker: &ResourceTracker) -> Result<Option<usize>, ResourceError> {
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
fn count_non_overlapping(haystack: &[u8], needle: &[u8], tracker: &ResourceTracker) -> Result<usize, ResourceError> {
    let Some(finder) = finder_for(needle, haystack) else {
        return Ok(0);
    };
    let mut count = 0;
    let mut pos = 0;
    while let Some(found) = find_with(&finder, &haystack[pos..], tracker)? {
        count += 1;
        pos += found + needle.len();
    }
    Ok(count)
}

/// The five subsequence methods share conversion order and buffer lifetimes.
#[derive(Clone, Copy)]
enum Search {
    Count,
    Find,
    Rfind,
    Index,
    Rindex,
}

fn bytes_count<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_search(bytes, args, Search::Count, vm)
}

fn bytes_find<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_search(bytes, args, Search::Find, vm)
}

fn bytes_rfind<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_search(bytes, args, Search::Rfind, vm)
}

fn bytes_index<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_search(bytes, args, Search::Index, vm)
}

fn bytes_rindex<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_search(bytes, args, Search::Rindex, vm)
}

/// Convert the bounds before the needle and keep its owner alive throughout the scan.
fn bytes_search<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, search: Search, vm: &mut VM<'h>) -> RunResult<Value> {
    let name = match search {
        Search::Count => "bytes.count",
        Search::Find => "bytes.find",
        Search::Rfind => "bytes.rfind",
        Search::Index => "bytes.index",
        Search::Rindex => "bytes.rindex",
    };
    let (sub, range) = search_args(name, bytes, args, vm)?;
    defer_drop!(sub, vm);
    let single;
    let needle = if let Some(index) = sub.py_index_impl_sync(vm)? {
        defer_drop!(index, vm);
        single = [byte_value(index, vm)?];
        &single[..]
    } else {
        sub.as_bytes(vm).ok_or_else(|| {
            ExcType::type_error(format_args!(
                "argument should be integer or bytes-like object, not '{}'",
                sub.py_type_name(vm)
            ))
        })?
    };

    let data = bytes.get(vm.heap);
    let tracker = vm.heap.tracker();
    if matches!(search, Search::Count) {
        let count = match range {
            None => 0,
            Some((start, end)) if needle.is_empty() => end - start + 1,
            Some((start, end)) => count_non_overlapping(&data[start..end], needle, tracker)?,
        };
        return Ok(Value::Int(i64::try_from(count).expect("count fits i64")));
    }

    let reverse = matches!(search, Search::Rfind | Search::Rindex);
    let found = match range {
        None => None,
        Some((start, end)) if needle.is_empty() => Some(if reverse { end } else { start }),
        Some((start, end)) => {
            let find = if reverse { rfind_subsequence } else { find_subsequence };
            find(&data[start..end], needle, tracker)?.map(|i| start + i)
        }
    };
    match found {
        Some(i) => Ok(Value::Int(i64::try_from(i).expect("index fits i64"))),
        None if matches!(search, Search::Index | Search::Rindex) => Err(ExcType::value_error_subsequence_not_found()),
        None => Ok(Value::Int(-1)),
    }
}

/// Positional arguments shared by substring and prefix/suffix searches.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = unpack)]
struct BytesSearchArgs {
    #[from_args(pos_only)]
    sub: Value,
    #[from_args(pos_only, default)]
    start: Option<Value>,
    #[from_args(pos_only, default)]
    end: Option<Value>,
}

/// Convert bounds in argument order before normalizing them.
fn search_args<'h>(
    name: &'static str,
    bytes: &BytesView<'_, 'h>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<(Value, SearchRange)> {
    // CPython qualifies the method name only for keyword errors.
    let args = args.reject_kwargs(name, vm.heap)?;
    let method = name.strip_prefix("bytes.").unwrap_or(name);
    let BytesSearchArgs { sub, start, end } = BytesSearchArgs::from_args(args, vm, method)?;
    defer_drop!(start, vm);
    defer_drop!(end, vm);
    let mut sub = DropGuard::new(sub, vm);
    let range = search_range_with_len(start.as_ref(), end.as_ref(), |vm| bytes.get(vm.heap).len(), sub.ctx())?;
    Ok((sub.into_inner(), range))
}

/// Implements Python's `bytes.startswith(prefix[, start[, end]])` method.
///
/// Accepts a bytes-like prefix or a tuple of them, stopping at the first match.
fn bytes_startswith<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_tailmatch("bytes.startswith", bytes, args, false, vm)
}

/// Implements Python's `bytes.endswith(suffix[, start[, end]])` method.
///
/// Accepts a bytes-like suffix or a tuple of them, stopping at the first match.
fn bytes_endswith<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_tailmatch("bytes.endswith", bytes, args, true, vm)
}

/// Borrows buffers after bound callbacks and validates tuple items only until a match.
fn bytes_tailmatch<'h>(
    name: &'static str,
    bytes: &BytesView<'_, 'h>,
    args: ArgValues,
    suffix: bool,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let (value, range) = search_args(name, bytes, args, vm)?;
    defer_drop!(value, vm);
    let matches = |candidate: &[u8]| {
        range.is_some_and(|(start, end)| {
            let slice = &bytes.get(vm.heap)[start..end];
            if suffix {
                slice.ends_with(candidate)
            } else {
                slice.starts_with(candidate)
            }
        })
    };

    if let Some(tuple) = value.ref_id().and_then(|id| SequenceItems::from_tuple(vm.heap.get(id))) {
        for candidate in tuple.map(|item| item.try_as_bytes(vm)) {
            if matches(candidate?) {
                return Ok(Value::Bool(true));
            }
        }
        Ok(Value::Bool(false))
    } else if let Some(candidate) = value.as_bytes(vm) {
        Ok(Value::Bool(matches(candidate)))
    } else {
        let method = name.strip_prefix("bytes.").unwrap_or(name);
        Err(ExcType::type_error_affix_arg(method, "bytes", &value.py_type_name(vm)))
    }
}

/// Bytes methods use a shorter type error than the general buffer converter.
fn extract_bytes_only<'a>(value: &Value, vm: &'a VM<'_>) -> RunResult<&'a [u8]> {
    value.as_bytes(vm).ok_or_else(|| bytes_only_error(value, vm))
}

/// The bytes-only argument error used by the native bytes methods.
fn bytes_only_error(value: &Value, vm: &VM<'_>) -> RunError {
    if value.is_str(vm.heap) {
        ExcType::type_error("a bytes-like object is required, not 'str'")
    } else {
        ExcType::type_error("a bytes-like object is required")
    }
}

/// Budgets a copy while its source is still live.
pub(super) fn copy_buffer(bytes: &[u8], heap: &HeapReader<'_>) -> RunResult<Vec<u8>> {
    heap.tracker().check_allocation(bytes.len())?;
    Ok(bytes.to_vec())
}

// Simple transformations (no arguments)

/// Implements Python's `bytes.lower()` method.
///
/// Returns a copy of the bytes with all ASCII uppercase characters converted to lowercase.
fn bytes_lower<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.lower", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker().check_allocation(bytes.len())?;
    let result: Vec<u8> = bytes.iter().map(|&b| b.to_ascii_lowercase()).collect();
    Ok(Bytes::allocate(result, vm.heap))
}

/// Implements Python's `bytes.upper()` method.
///
/// Returns a copy of the bytes with all ASCII lowercase characters converted to uppercase.
fn bytes_upper<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.upper", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker().check_allocation(bytes.len())?;
    let result: Vec<u8> = bytes.iter().map(|&b| b.to_ascii_uppercase()).collect();
    Ok(Bytes::allocate(result, vm.heap))
}

/// Implements Python's `bytes.capitalize()` method.
///
/// Returns a copy of the bytes with the first byte capitalized (if ASCII) and
/// the rest lowercased.
fn bytes_capitalize<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.capitalize", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker().check_allocation(bytes.len())?;
    let mut result = Vec::with_capacity(bytes.len());
    if let Some((&first, rest)) = bytes.split_first() {
        result.push(first.to_ascii_uppercase());
        for &b in rest {
            result.push(b.to_ascii_lowercase());
        }
    }
    Ok(Bytes::allocate(result, vm.heap))
}

/// Implements Python's `bytes.title()` method.
///
/// Returns a titlecased version of the bytes where words start with an uppercase
/// ASCII character and the remaining characters are lowercase.
fn bytes_title<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.title", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker().check_allocation(bytes.len())?;
    let mut result = Vec::with_capacity(bytes.len());
    let mut prev_is_cased = false;

    for &b in bytes {
        if prev_is_cased {
            result.push(b.to_ascii_lowercase());
        } else {
            result.push(b.to_ascii_uppercase());
        }
        prev_is_cased = b.is_ascii_alphabetic();
    }

    Ok(Bytes::allocate(result, vm.heap))
}

/// Implements Python's `bytes.swapcase()` method.
///
/// Returns a copy of the bytes with ASCII uppercase characters converted to
/// lowercase and vice versa.
fn bytes_swapcase<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.swapcase", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    vm.heap.tracker().check_allocation(bytes.len())?;
    let result: Vec<u8> = bytes
        .iter()
        .map(|&b| {
            if b.is_ascii_uppercase() {
                b.to_ascii_lowercase()
            } else if b.is_ascii_lowercase() {
                b.to_ascii_uppercase()
            } else {
                b
            }
        })
        .collect();
    Ok(Bytes::allocate(result, vm.heap))
}

// Predicate methods (no arguments, return bool)

/// Implements Python's `bytes.isalpha()` method.
///
/// Returns True if all bytes in the bytes are ASCII letters and there is at least one byte.
fn bytes_isalpha<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.isalpha", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    Ok(Value::Bool(
        !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphabetic()),
    ))
}

/// Implements Python's `bytes.isdigit()` method.
///
/// Returns True if all bytes in the bytes are ASCII digits and there is at least one byte.
fn bytes_isdigit<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.isdigit", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    Ok(Value::Bool(
        !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_digit()),
    ))
}

/// Implements Python's `bytes.isalnum()` method.
///
/// Returns True if all bytes in the bytes are ASCII alphanumeric and there is at least one byte.
fn bytes_isalnum<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.isalnum", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    Ok(Value::Bool(
        !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphanumeric()),
    ))
}

/// Implements Python's `bytes.isspace()` method.
///
/// Returns True if all bytes in the bytes are ASCII whitespace and there is at least one byte.
fn bytes_isspace<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.isspace", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    Ok(Value::Bool(
        !bytes.is_empty() && bytes.iter().all(|&b| is_py_whitespace(b)),
    ))
}

/// Implements Python's `bytes.islower()` method.
///
/// Returns True if all cased bytes are lowercase and there is at least one cased byte.
fn bytes_islower<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.islower", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    let mut has_cased = false;
    for &b in bytes {
        if b.is_ascii_uppercase() {
            return Ok(Value::Bool(false));
        }
        if b.is_ascii_lowercase() {
            has_cased = true;
        }
    }
    Ok(Value::Bool(has_cased))
}

/// Implements Python's `bytes.isupper()` method.
///
/// Returns True if all cased bytes are uppercase and there is at least one cased byte.
fn bytes_isupper<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.isupper", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    let mut has_cased = false;
    for &b in bytes {
        if b.is_ascii_lowercase() {
            return Ok(Value::Bool(false));
        }
        if b.is_ascii_uppercase() {
            has_cased = true;
        }
    }
    Ok(Value::Bool(has_cased))
}

/// Implements Python's `bytes.istitle()` method.
///
/// Returns True if the bytes are titlecased: uppercase characters follow
/// uncased characters and lowercase characters follow cased characters.
fn bytes_istitle<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    args.check_zero_args("bytes.istitle", vm.heap)?;
    let bytes = bytes.get(vm.heap);
    if bytes.is_empty() {
        return Ok(Value::Bool(false));
    }

    let mut prev_cased = false;
    let mut has_cased = false;

    for &b in bytes {
        if b.is_ascii_uppercase() {
            if prev_cased {
                return Ok(Value::Bool(false));
            }
            prev_cased = true;
            has_cased = true;
        } else if b.is_ascii_lowercase() {
            if !prev_cased {
                return Ok(Value::Bool(false));
            }
            prev_cased = true;
            has_cased = true;
        } else {
            prev_cased = false;
        }
    }

    Ok(Value::Bool(has_cased))
}

// Strip/trim methods

/// Implements Python's `bytes.strip([chars])` method.
///
/// Returns a copy of the bytes with leading and trailing bytes removed.
/// If chars is not specified, ASCII whitespace bytes are removed.
fn bytes_strip<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let value = args.get_zero_one_arg("bytes.strip", vm.heap)?;
    defer_drop!(value, vm);
    let result = match value {
        None | Some(Value::None) => bytes_strip_whitespace_both(bytes.get(vm.heap)),
        Some(v) => bytes_strip_both(bytes.get(vm.heap), extract_bytes_only(v, vm)?),
    };
    Ok(Bytes::allocate(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Implements Python's `bytes.lstrip([chars])` method.
///
/// Returns a copy of the bytes with leading bytes removed.
fn bytes_lstrip<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let value = args.get_zero_one_arg("bytes.lstrip", vm.heap)?;
    defer_drop!(value, vm);
    let result = match value {
        None | Some(Value::None) => bytes_strip_whitespace_start(bytes.get(vm.heap)),
        Some(v) => bytes_strip_start(bytes.get(vm.heap), extract_bytes_only(v, vm)?),
    };
    Ok(Bytes::allocate(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Implements Python's `bytes.rstrip([chars])` method.
///
/// Returns a copy of the bytes with trailing bytes removed.
fn bytes_rstrip<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let value = args.get_zero_one_arg("bytes.rstrip", vm.heap)?;
    defer_drop!(value, vm);
    let result = match value {
        None | Some(Value::None) => bytes_strip_whitespace_end(bytes.get(vm.heap)),
        Some(v) => bytes_strip_end(bytes.get(vm.heap), extract_bytes_only(v, vm)?),
    };
    Ok(Bytes::allocate(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Strips bytes in `chars` from both ends of the byte slice.
fn bytes_strip_both<'a>(bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let start = bytes.iter().position(|b| !chars.contains(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !chars.contains(b))
        .map_or(start, |pos| pos + 1);
    &bytes[start..end]
}

/// Strips bytes in `chars` from the start of the byte slice.
fn bytes_strip_start<'a>(bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let start = bytes.iter().position(|b| !chars.contains(b)).unwrap_or(bytes.len());
    &bytes[start..]
}

/// Strips bytes in `chars` from the end of the byte slice.
fn bytes_strip_end<'a>(bytes: &'a [u8], chars: &[u8]) -> &'a [u8] {
    let end = bytes.iter().rposition(|b| !chars.contains(b)).map_or(0, |pos| pos + 1);
    &bytes[..end]
}

/// Strips ASCII whitespace from both ends of the byte slice.
fn bytes_strip_whitespace_both(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !is_py_whitespace(*b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_py_whitespace(*b))
        .map_or(start, |pos| pos + 1);
    &bytes[start..end]
}

/// Strips ASCII whitespace from the start of the byte slice.
fn bytes_strip_whitespace_start(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !is_py_whitespace(*b)).unwrap_or(bytes.len());
    &bytes[start..]
}

/// Strips ASCII whitespace from the end of the byte slice.
fn bytes_strip_whitespace_end(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|b| !is_py_whitespace(*b))
        .map_or(0, |pos| pos + 1);
    &bytes[..end]
}

/// Implements Python's `bytes.removeprefix(prefix)` method.
///
/// If the bytes start with the prefix, return bytes[len(prefix):].
/// Otherwise, return a copy of the original bytes.
fn bytes_removeprefix<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let prefix_value = args.get_one_arg("bytes.removeprefix", vm.heap)?;
    defer_drop!(prefix_value, vm);
    let prefix = extract_bytes_only(prefix_value, vm)?;

    let bytes = bytes.get(vm.heap);
    let result = if bytes.starts_with(prefix) {
        &bytes[prefix.len()..]
    } else {
        bytes
    };
    Ok(Bytes::allocate(copy_buffer(result, vm.heap)?, vm.heap))
}

/// Implements Python's `bytes.removesuffix(suffix)` method.
///
/// If the bytes end with the suffix, return bytes[:-len(suffix)].
/// Otherwise, return a copy of the original bytes.
fn bytes_removesuffix<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let suffix_value = args.get_one_arg("bytes.removesuffix", vm.heap)?;
    defer_drop!(suffix_value, vm);
    let suffix = extract_bytes_only(suffix_value, vm)?;

    let bytes = bytes.get(vm.heap);
    let result = if bytes.ends_with(suffix) && !suffix.is_empty() {
        &bytes[..bytes.len() - suffix.len()]
    } else {
        bytes
    };
    Ok(Bytes::allocate(copy_buffer(result, vm.heap)?, vm.heap))
}

// Split methods

fn bytes_split<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesSplitArgs { sep, maxsplit } = BytesSplitArgs::from_args(args, vm)?;
    split_bytes(bytes, sep, maxsplit, false, vm)
}

fn bytes_rsplit<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesRsplitArgs { sep, maxsplit } = BytesRsplitArgs::from_args(args, vm)?;
    split_bytes(bytes, sep, maxsplit, true, vm)
}

/// Argument shape for `bytes.split(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "split", at_most_total)]
struct BytesSplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Argument shape for `bytes.rsplit(sep=None, maxsplit=-1)`.
#[derive(FromArgs)]
#[from_args(name = "rsplit", at_most_total)]
struct BytesRsplitArgs {
    #[from_args(default = Value::None)]
    sep: Value,
    #[from_args(default = Value::Int(-1))]
    maxsplit: Value,
}

/// Convert maxsplit before borrowing the separator and receiver.
fn split_bytes<'h>(
    bytes: &BytesView<'_, 'h>,
    sep: Value,
    maxsplit: Value,
    reverse: bool,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    defer_drop!(sep, vm);
    defer_drop!(maxsplit, vm);
    let maxsplit = maxsplit.as_int(vm)?;
    let mut parts_guard = DropGuard::new(ListBuilder::new(vm.heap.tracker()), vm);
    let (parts, vm) = parts_guard.as_parts_mut();
    let sep = match sep {
        Value::None => None,
        _ => Some(extract_bytes_only(sep, vm)?),
    };
    let bytes = bytes.get(vm.heap);
    let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
    match sep {
        Some([]) => return Err(ExcType::value_error_empty_separator()),
        Some(sep) => {
            split_bytes_on_sep(bytes, sep, max, reverse, parts, vm.heap)?;
            if reverse {
                parts.reverse();
            }
        }
        None if maxsplit < 0 => {
            for part in bytes.split(|&b| is_py_whitespace(b)).filter(|part| !part.is_empty()) {
                push_bytes_part(parts, part, vm.heap)?;
            }
        }
        None => {
            split_bytes_on_whitespace(bytes, max, reverse, parts, vm.heap)?;
            if reverse {
                parts.reverse();
            }
        }
    }
    let (parts, vm) = parts_guard.into_parts();
    Ok(parts.finish(vm.heap))
}

/// Reuses one finder per split; rightmost matches matter when the separator overlaps itself.
fn split_bytes_on_sep(
    mut rest: &[u8],
    sep: &[u8],
    maxsplit: usize,
    reverse: bool,
    parts: &mut ListBuilder<'_>,
    heap: &HeapReader<'_>,
) -> RunResult<()> {
    // Avoid preprocessing a separator that cannot be used.
    if maxsplit > 0 {
        let tracker = heap.tracker();
        if reverse {
            if let Some(finder) = rfinder_for(sep, rest) {
                for _ in 0..maxsplit {
                    let Some(pos) = rfind_with(&finder, rest, tracker)? else {
                        break;
                    };
                    push_bytes_part(parts, &rest[pos + sep.len()..], heap)?;
                    rest = &rest[..pos];
                }
            }
        } else if let Some(finder) = finder_for(sep, rest) {
            for _ in 0..maxsplit {
                let Some(pos) = find_with(&finder, rest, tracker)? else {
                    break;
                };
                push_bytes_part(parts, &rest[..pos], heap)?;
                rest = &rest[pos + sep.len()..];
            }
        }
    }
    push_bytes_part(parts, rest, heap)
}

/// Leaves the unsplit remainder intact once `maxsplit` is reached.
fn split_bytes_on_whitespace(
    mut rest: &[u8],
    maxsplit: usize,
    reverse: bool,
    parts: &mut ListBuilder<'_>,
    heap: &HeapReader<'_>,
) -> RunResult<()> {
    for count in 0..=maxsplit {
        rest = if reverse {
            bytes_strip_whitespace_end(rest)
        } else {
            bytes_strip_whitespace_start(rest)
        };
        if rest.is_empty() {
            break;
        }
        if count < maxsplit {
            if reverse {
                if let Some(pos) = rest.iter().rposition(|&b| is_py_whitespace(b)) {
                    push_bytes_part(parts, &rest[pos + 1..], heap)?;
                    rest = &rest[..pos];
                    continue;
                }
            } else if let Some(pos) = rest.iter().position(|&b| is_py_whitespace(b)) {
                push_bytes_part(parts, &rest[..pos], heap)?;
                rest = &rest[pos + 1..];
                continue;
            }
        }
        push_bytes_part(parts, rest, heap)?;
        break;
    }
    Ok(())
}

fn push_bytes_part(parts: &mut ListBuilder<'_>, part: &[u8], heap: &HeapReader<'_>) -> RunResult<()> {
    heap.tracker().check_memory_time_every(parts.len())?;
    parts.push_with(|| {
        check_estimated_size(part.len(), heap.tracker())?;
        Ok(Bytes::allocate(part.to_vec(), heap))
    })
}

/// Implements Python's `bytes.splitlines([keepends])` method.
///
/// Returns a list of the lines in the bytes, breaking at line boundaries.
fn bytes_splitlines<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let keepends = parse_bytes_splitlines_args(args, vm)?;

    let mut lines_guard = DropGuard::new(ListBuilder::new(vm.heap.tracker()), vm);
    let (lines, vm) = lines_guard.as_parts_mut();
    let mut start = 0;
    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    while start < len {
        vm.heap.tracker().check_memory_time_every(lines.len())?;

        let mut end = start;
        let mut line_end = start;

        while end < len {
            match bytes[end] {
                b'\n' => {
                    line_end = end;
                    end += 1;
                    break;
                }
                b'\r' => {
                    line_end = end;
                    end += 1;
                    if end < len && bytes[end] == b'\n' {
                        end += 1;
                    }
                    break;
                }
                _ => {
                    end += 1;
                    line_end = end;
                }
            }
        }

        let line = if keepends {
            &bytes[start..end]
        } else {
            &bytes[start..line_end]
        };
        push_bytes_part(lines, line, vm.heap)?;
        start = end;
    }

    let (lines, vm) = lines_guard.into_parts();
    Ok(lines.finish(vm.heap))
}

/// Parses arguments for bytes.splitlines method.
fn parse_bytes_splitlines_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<bool> {
    let BytesSplitlinesArgs { keepends } = BytesSplitlinesArgs::from_args(args, vm)?;
    let result = match keepends {
        None => false,
        Some(v) => {
            let result = v.py_bool_sync(vm);
            v.drop_with(vm.heap);
            result?
        }
    };
    Ok(result)
}

/// Argument shape for `bytes.splitlines(keepends=False)`. CPython evaluates
/// `keepends` for truthiness rather than strict-typing, so the field stays as
/// a raw `Value` for `py_bool_sync` to inspect.
#[derive(FromArgs)]
#[from_args(name = "splitlines", at_most_total)]
struct BytesSplitlinesArgs {
    #[from_args(default)]
    keepends: Option<Value>,
}

/// A matching separator retains its identity.
fn bytes_partition<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_partition_impl(bytes, args, false, vm)
}

fn bytes_rpartition<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    bytes_partition_impl(bytes, args, true, vm)
}

fn bytes_partition_impl<'h>(
    bytes: &BytesView<'_, 'h>,
    args: ArgValues,
    reverse: bool,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let name = if reverse { "bytes.rpartition" } else { "bytes.partition" };
    let sep_value = args.get_one_arg(name, vm.heap)?;
    defer_drop!(sep_value, vm);
    let sep = extract_bytes_only(sep_value, vm)?;
    if sep.is_empty() {
        return Err(ExcType::value_error_empty_separator());
    }

    let bytes = bytes.get(vm.heap);
    let find = if reverse { rfind_subsequence } else { find_subsequence };
    let pos = find(bytes, sep, vm.heap.tracker())?;
    let (before, after) = match pos {
        Some(i) => (&bytes[..i], &bytes[i + sep.len()..]),
        None if reverse => (&[][..], bytes),
        None => (bytes, &[][..]),
    };
    vm.heap.tracker().check_allocation(before.len() + after.len())?;
    let middle = match pos {
        None => Bytes::allocate(Vec::new(), vm.heap),
        Some(_) => sep_value.clone_with_heap(vm.heap),
    };
    let before = Bytes::allocate(before.to_vec(), vm.heap);
    let after = Bytes::allocate(after.to_vec(), vm.heap);
    Ok(Tuple::three([before, middle, after], vm.heap))
}

// Replace/padding methods

/// Implements Python's `bytes.replace(old, new[, count])` method.
///
/// Returns a copy with all occurrences of old replaced by new.
fn bytes_replace<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesReplaceArgs { old, new, count } = BytesReplaceArgs::from_args(args, vm)?;
    defer_drop!(old, vm);
    defer_drop!(new, vm);
    defer_drop!(count, vm);
    // Validate both arguments before calling the count's __index__.
    extract_bytes_only(old, vm)?;
    extract_bytes_only(new, vm)?;
    let limit = usize::try_from(count.as_int(vm)?).unwrap_or(usize::MAX);
    let old = extract_bytes_only(old, vm)?;
    let new = extract_bytes_only(new, vm)?;
    let bytes = bytes.get(vm.heap);
    let tracker = vm.heap.tracker();
    let result = if old.is_empty() {
        insert_between_bytes(bytes, new, limit, tracker)?
    } else {
        let mut result = BytesBuilder::new(tracker);
        let mut tail = bytes;
        tracker.check_time()?;
        if limit != 0
            && let Some(finder) = finder_for(old, tail)
        {
            for index in 0..limit {
                tracker.check_time_every(index)?;
                let Some(pos) = find_with(&finder, tail, tracker)? else {
                    break;
                };
                result.push_slice(&tail[..pos])?;
                result.push_slice(new)?;
                tail = &tail[pos + old.len()..];
            }
        }
        result.push_slice(tail)?;
        result.finish()
    };
    Ok(Bytes::allocate(result, vm.heap))
}

/// Argument shape for `bytes.replace(old, new, count=-1)`.
#[derive(FromArgs)]
#[from_args(name = "replace", style = c_named, at_most_total)]
struct BytesReplaceArgs {
    #[from_args(pos_only)]
    old: Value,
    #[from_args(pos_only)]
    new: Value,
    #[from_args(default = Value::Int(-1))]
    count: Value,
}

/// Replaces an empty pattern, including the boundary after the last byte.
fn insert_between_bytes(bytes: &[u8], new: &[u8], limit: usize, tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    tracker.check_time()?;
    let count = limit.min(bytes.len() + 1);
    let capacity = bytes.len().saturating_add(count.saturating_mul(new.len()));
    let mut result = BytesBuilder::with_capacity(capacity, tracker)?;
    if new.is_empty() {
        result.push_slice(bytes)?;
    } else {
        let (head, tail) = bytes.split_at(count.min(bytes.len()));
        for (index, &byte) in head.iter().enumerate() {
            tracker.check_time_every(index)?;
            result.push_slice(new)?;
            result.push_slice(&[byte])?;
        }
        if count > bytes.len() {
            result.push_slice(new)?;
        }
        result.push_slice(tail)?;
    }
    Ok(result.finish())
}

/// Implements Python's `bytes.center(width[, fillbyte])` method.
///
/// Returns centered in a bytes of length width.
fn bytes_center<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (width, fillbyte) = parse_bytes_justify_args("bytes.center", args, vm)?;

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, vm.heap.tracker())?;
        let total_pad = width - len;
        // CPython puts the odd fill unit on the left only when `width` is also odd.
        let left_pad = total_pad / 2 + (total_pad & width & 1);
        let right_pad = total_pad - left_pad;
        let mut result = try_vec_with_capacity(width)?;
        for _ in 0..left_pad {
            result.push(fillbyte);
        }
        result.extend_from_slice(bytes);
        for _ in 0..right_pad {
            result.push(fillbyte);
        }
        result
    };

    Ok(Bytes::allocate(result, vm.heap))
}

/// Implements Python's `bytes.ljust(width[, fillbyte])` method.
///
/// Returns left-justified in a bytes of length width.
fn bytes_ljust<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (width, fillbyte) = parse_bytes_justify_args("bytes.ljust", args, vm)?;

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, vm.heap.tracker())?;
        let pad = width - len;
        let mut result = try_vec_with_capacity(width)?;
        result.extend_from_slice(bytes);
        for _ in 0..pad {
            result.push(fillbyte);
        }
        result
    };

    Ok(Bytes::allocate(result, vm.heap))
}

/// Implements Python's `bytes.rjust(width[, fillbyte])` method.
///
/// Returns right-justified in a bytes of length width.
fn bytes_rjust<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (width, fillbyte) = parse_bytes_justify_args("bytes.rjust", args, vm)?;

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, vm.heap.tracker())?;
        let pad = width - len;
        let mut result = try_vec_with_capacity(width)?;
        for _ in 0..pad {
            result.push(fillbyte);
        }
        result.extend_from_slice(bytes);
        result
    };

    Ok(Bytes::allocate(result, vm.heap))
}

/// Parses arguments for bytes justify methods (center, ljust, rjust).
fn parse_bytes_justify_args(method: &str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<(usize, u8)> {
    let pos = args.into_pos_only(method, vm.heap)?;
    defer_drop!(pos, vm);

    // Free functions rather than closures: `extract_width` needs `&mut VM` for a
    // user `__index__`, which cannot coexist with a second closure capturing the
    // same `vm` immutably.
    match pos.as_slice() {
        [width_value] => Ok((extract_justify_width(width_value, vm)?, b' ')),
        [width_value, fillbyte_value] => {
            // Width first, so its error wins for `center('x', 'y')` as in CPython.
            let width = extract_justify_width(width_value, vm)?;
            Ok((width, extract_justify_fill(method, fillbyte_value, vm)?))
        }
        [] => Err(ExcType::type_error_at_least(method, 1, 0)),
        _ => Err(ExcType::type_error_at_most(method, 2, pos.len())),
    }
}

/// Reads a justify method's `width`, clamping negatives to zero as CPython does.
fn extract_justify_width(value: &Value, vm: &mut VM<'_>) -> RunResult<usize> {
    let width = value.as_int(vm)?;
    Ok(if width < 0 {
        0
    } else {
        usize::try_from(width).unwrap_or(usize::MAX)
    })
}

/// Reads a justify method's `fillbyte`, which must be exactly one byte.
fn extract_justify_fill(method: &str, value: &Value, vm: &VM<'_>) -> RunResult<u8> {
    let fill_bytes = extract_bytes_only(value, vm)?;
    if fill_bytes.len() == 1 {
        Ok(fill_bytes[0])
    } else {
        Err(ExcType::type_error(format!(
            "{method}() argument 2 must be a byte string of length 1, not bytes of length {}",
            fill_bytes.len()
        )))
    }
}

/// Implements Python's `bytes.zfill(width)` method.
///
/// Returns a copy of the bytes left filled with ASCII '0' digits.
fn bytes_zfill<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let width_value = args.get_one_arg("bytes.zfill", vm.heap)?;
    defer_drop!(width_value, vm);
    let width_i64 = width_value.as_int(vm)?;

    let width = if width_i64 < 0 {
        0
    } else {
        usize::try_from(width_i64).unwrap_or(usize::MAX)
    };

    let bytes = bytes.get(vm.heap);
    let len = bytes.len();

    let result = if width <= len {
        copy_buffer(bytes, vm.heap)?
    } else {
        check_repeat_size(width, 1, vm.heap.tracker())?;
        let pad = width - len;
        let mut result = try_vec_with_capacity(width)?;

        // Handle sign prefix
        if !bytes.is_empty() && (bytes[0] == b'+' || bytes[0] == b'-') {
            result.push(bytes[0]);
            result.resize(pad + 1, b'0');
            result.extend_from_slice(&bytes[1..]);
        } else {
            result.resize(pad, b'0');
            result.extend_from_slice(bytes);
        }
        result
    };

    Ok(Bytes::allocate(result, vm.heap))
}

/// Argument shape for `bytes.expandtabs(tabsize=8)`.
#[derive(FromArgs)]
#[from_args(name = "expandtabs", at_most_total)]
struct BytesExpandtabsArgs {
    #[from_args(default)]
    tabsize: Option<Value>,
}

/// Extracts a C `int`-bounded integer, matching CPython's clinic `int` converter.
fn extract_c_int_arg(value: &Value, vm: &mut VM<'_>) -> RunResult<i32> {
    let as_i64 = value.as_int_with_overflow(vm, ExcType::overflow_c_int)?;
    i32::try_from(as_i64).map_err(|_| ExcType::overflow_c_int())
}

/// Implements Python's `bytes.expandtabs(tabsize=8)` method.
fn bytes_expandtabs<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesExpandtabsArgs { tabsize } = BytesExpandtabsArgs::from_args(args, vm)?;
    let tabsize = match tabsize {
        None => 8,
        Some(val) => {
            defer_drop!(val, vm);
            usize::try_from(extract_c_int_arg(val, vm)?).unwrap_or(0)
        }
    };

    let src = bytes.get(vm.heap);
    let tracker = vm.heap.tracker();
    // Count first so even a single very wide tab is budgeted before allocating.
    let widths = || {
        let mut column = 0usize;
        src.iter().map(move |&byte| {
            let width = match byte {
                b'\t' if tabsize == 0 => 0,
                b'\t' => tabsize - column % tabsize,
                _ => 1,
            };
            column = if matches!(byte, b'\n' | b'\r') {
                0
            } else {
                column.saturating_add(width)
            };
            (byte, width)
        })
    };
    let mut size = 0usize;
    for (index, (_, width)) in widths().enumerate() {
        tracker.check_time_every(index)?;
        size = size.saturating_add(width);
    }
    check_repeat_size(size, 1, tracker)?;
    let mut result = try_vec_with_capacity(size)?;
    for (index, (byte, width)) in widths().enumerate() {
        tracker.check_time_every(index)?;
        if byte == b'\t' {
            let end = result.len() + width;
            while end - result.len() > SCAN_CHUNK {
                result.resize(result.len() + SCAN_CHUNK, b' ');
                tracker.check_time()?;
            }
            result.resize(end, b' ');
        } else {
            result.push(byte);
        }
    }
    Ok(Bytes::allocate(result, vm.heap))
}

// Join method

/// Borrow built-in sequences directly. Other iterables must finish before validation.
fn bytes_join<'h>(separator: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let mut input = DropGuard::new(args.get_one_arg("bytes.join", vm.heap)?, vm);
    let (iterable, vm) = input.as_parts();
    if let Some(items) = SequenceItems::from_value(iterable, vm.heap) {
        join_bytes(separator.get(vm.heap), items, vm)
    } else if !iterable.py_is_iterable(vm) {
        Err(ExcType::type_error_join_not_iterable())
    } else {
        let (iterable, vm) = input.into_parts();
        let items: Vec<Value> = collect_owned_iterable(iterable, vm)?;
        defer_drop!(items, vm);
        join_bytes(separator.get(vm.heap), SequenceItems::from_slice(items), vm)
    }
}

/// Validate the items and reserve the exact joined size before copying any bytes.
fn join_bytes(separator: &[u8], items: SequenceItems<'_>, vm: &VM<'_>) -> RunResult<Value> {
    let tracker = vm.heap.tracker();
    let buffer = |index| {
        tracker.check_time_every(index)?;
        items.map_item(index, |item| {
            item.as_bytes(vm)
                .ok_or_else(|| ExcType::type_error_bytes_join_item(index, &item.py_type_name(vm)))
        })
    };
    let mut size = separator.len().saturating_mul(items.len().saturating_sub(1));
    for index in 0..items.len() {
        size = size.saturating_add(buffer(index)?.len());
    }

    tracker.check_allocation(size)?;
    let mut result = try_vec_with_capacity(size)?;
    for index in 0..items.len() {
        if index > 0 {
            result.extend_from_slice(separator);
        }
        result.extend_from_slice(buffer(index)?);
    }

    Ok(Bytes::allocate(result, vm.heap))
}

// Hex method

/// Implements Python's `bytes.hex([sep[, bytes_per_sep]])` method.
///
/// Returns a string containing the hexadecimal representation of the bytes.
fn bytes_hex<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let (sep, bytes_per_sep) = parse_bytes_hex_args(args, vm)?;
    hex_data(bytes.get(vm.heap), sep, bytes_per_sep, vm)
}

fn hex_data(bytes: &[u8], sep: Option<char>, bytes_per_sep: i64, vm: &VM<'_>) -> RunResult<Value> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let group = usize::try_from(bytes_per_sep.unsigned_abs()).unwrap_or(usize::MAX);
    let separators = if sep.is_some() && group != 0 && !bytes.is_empty() {
        (bytes.len() - 1) / group
    } else {
        0
    };
    let capacity = bytes
        .len()
        .checked_mul(2)
        .and_then(|size| size.checked_add(separators))
        .ok_or_else(ExcType::allocation_too_large)?;
    let mut result = StringBuilder::with_capacity(capacity, vm.heap.tracker())?;
    for (index, byte) in bytes.iter().enumerate() {
        vm.heap.tracker().check_time_every(index)?;
        if index != 0
            && group != 0
            && let Some(sep) = sep
        {
            let boundary = if bytes_per_sep > 0 {
                (bytes.len() - index).is_multiple_of(group)
            } else {
                index.is_multiple_of(group)
            };
            if boundary {
                result.push(sep)?;
            }
        }
        result.push(char::from(HEX[usize::from(byte >> 4)]))?;
        result.push(char::from(HEX[usize::from(byte & 0xf)]))?;
    }
    result.finish(vm.heap)
}

/// Parses arguments for bytes.hex method.
fn parse_bytes_hex_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<(Option<char>, i64)> {
    let BytesHexArgs { sep, bytes_per_sep } = BytesHexArgs::from_args(args, vm)?;
    defer_drop!(sep, vm);
    defer_drop!(bytes_per_sep, vm);

    let bytes_per_sep = match bytes_per_sep {
        None => 1,
        Some(value) => value.as_int_with_overflow(vm, ExcType::overflow_c_ssize_t)?,
    };

    let Some(sep_value) = sep else {
        return Ok((None, bytes_per_sep));
    };

    let sep_char = match sep_value.py_value(vm) {
        PyValue::Str(sep) => match sep.as_str(vm).as_bytes() {
            [b] if b.is_ascii() => *b as char,
            _ => {
                return Err(
                    SimpleException::new_msg(ExcType::ValueError, "sep must be a single ASCII character").into(),
                );
            }
        },
        PyValue::Bytes(sep) => match sep.as_slice(vm) {
            [b] if b.is_ascii() => *b as char,
            _ => {
                return Err(
                    SimpleException::new_msg(ExcType::ValueError, "sep must be a single ASCII character").into(),
                );
            }
        },
        _ => return Err(ExcType::type_error("sep must be str or bytes")),
    };

    Ok((Some(sep_char), bytes_per_sep))
}

#[derive(FromArgs)]
#[from_args(name = "bytes.hex", style = c_named, at_most_total)]
struct BytesHexArgs {
    #[from_args(default)]
    sep: Option<Value>,
    #[from_args(default)]
    bytes_per_sep: Option<Value>,
}

// Class and static methods on bytes type

/// Implements Python's `bytes.fromhex(string)` classmethod.
///
/// Creates bytes from a hexadecimal string. Whitespace is allowed between byte pairs,
/// but not between the two digits of a byte.
fn bytes_fromhex(args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    let hex_value = args.get_one_arg("bytes.fromhex", vm.heap)?;
    defer_drop!(hex_value, vm);

    let input = hex_value
        .as_str(vm)
        .map(str::as_bytes)
        .or_else(|| hex_value.as_bytes(vm))
        .ok_or_else(|| {
            ExcType::type_error(format!(
                "fromhex() argument must be str or bytes-like, not {}",
                hex_value.py_type_name(vm)
            ))
        })?;
    let mut result = BytesBuilder::with_capacity(0, vm.heap.tracker())?;
    let mut high = None;
    for (index, &byte) in input.iter().enumerate() {
        vm.heap.tracker().check_time_every(index)?;
        if high.is_none() && is_py_whitespace(byte) {
            continue;
        }
        let digit = hex_digit_value(byte).ok_or_else(|| {
            SimpleException::new_msg(
                ExcType::ValueError,
                format!("non-hexadecimal number found in fromhex() arg at position {index}"),
            )
        })?;
        if let Some(hi) = high.take() {
            result.push_slice(&[(hi << 4) | digit])?;
        } else {
            high = Some(digit);
        }
    }
    if high.is_some() {
        return Err(ExcType::value_error(
            "fromhex() arg must contain an even number of hexadecimal digits",
        ));
    }
    Ok(Bytes::allocate(result.finish(), vm.heap))
}

/// Converts a hex character to its numeric value.
fn hex_digit_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Build an immutable translation table.
fn bytes_maketrans(args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let args = args.reject_kwargs("bytes.maketrans", vm.heap)?;
    let (frm_val, to_val) = args.get_two_args("maketrans", vm.heap)?;
    defer_drop!(frm_val, vm);
    defer_drop!(to_val, vm);

    let frm = frm_val.try_as_bytes(vm)?;
    let to = to_val.try_as_bytes(vm)?;

    if frm.len() != to.len() {
        return Err(ExcType::value_error("maketrans arguments must have same length"));
    }

    let mut table: [u8; 256] = array::from_fn(|i| u8::try_from(i).unwrap_or(0));
    for (i, (&f, &t)) in frm.iter().zip(to.iter()).enumerate() {
        vm.heap.tracker().check_time_every(i)?;
        table[usize::from(f)] = t;
    }

    Ok(CallResult::Value(Bytes::allocate(table.to_vec(), vm.heap)))
}

// Translation

/// Argument shape for `bytes.translate(table, /, delete=b'')`.
#[derive(FromArgs)]
#[from_args(name = "translate", at_most_total)]
struct BytesTranslateArgs {
    #[from_args(pos_only)]
    table: Value,
    #[from_args(default)]
    delete: Option<Value>,
}

/// Deletes selected bytes and translates survivors through the optional table.
fn bytes_translate<'h>(bytes: &BytesView<'_, 'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let BytesTranslateArgs { table, delete } = BytesTranslateArgs::from_args(args, vm)?;
    defer_drop!(table, vm);
    defer_drop!(delete, vm);

    let table_arr: Option<[u8; 256]> = match table {
        Value::None => None,
        v => {
            let slice = v.try_as_bytes(vm)?;
            let Ok(arr) = <[u8; 256]>::try_from(slice) else {
                return Err(ExcType::value_error("translation table must be 256 characters long"));
            };
            Some(arr)
        }
    };

    let mut delete_mask = [false; 256];
    let has_delete = match delete {
        None => false,
        Some(v) => {
            let slice = v.try_as_bytes(vm)?;
            for (i, &b) in slice.iter().enumerate() {
                vm.heap.tracker().check_time_every(i)?;
                delete_mask[usize::from(b)] = true;
            }
            !slice.is_empty()
        }
    };

    let src = bytes.get(vm.heap);
    check_repeat_size(src.len(), 1, vm.heap.tracker())?;
    let mut result = try_vec_with_capacity(src.len())?;

    for chunk in src.chunks(SCAN_CHUNK) {
        vm.heap.tracker().check_time()?;
        match (&table_arr, has_delete) {
            (None, false) => result.extend_from_slice(chunk),
            (None, true) => {
                for &b in chunk {
                    if !delete_mask[usize::from(b)] {
                        result.push(b);
                    }
                }
            }
            (Some(tab), false) => {
                for &b in chunk {
                    result.push(tab[usize::from(b)]);
                }
            }
            (Some(tab), true) => {
                for &b in chunk {
                    if !delete_mask[usize::from(b)] {
                        result.push(tab[usize::from(b)]);
                    }
                }
            }
        }
    }

    Ok(Bytes::allocate(result, vm.heap))
}

/// Source representation retained by a bytes iterator.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum BytesIteratorSource {
    Intern(BytesId),
    Heap(HeapId),
}

/// Iterator yielding integer elements from bytes storage.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct BytesIterator {
    source: BytesIteratorSource,
    index: usize,
}

impl BytesIterator {
    /// Allocates an iterator over interned bytes.
    pub(crate) fn from_intern(id: BytesId, vm: &mut VM<'_>) -> Value {
        Self::allocate(BytesIteratorSource::Intern(id), vm)
    }

    /// Allocates an iterator retaining heap bytes.
    pub(crate) fn from_heap(id: HeapId, vm: &mut VM<'_>) -> Value {
        Self::allocate(BytesIteratorSource::Heap(id), vm)
    }

    /// Returns a retained heap source, if the bytes are not interned.
    pub(crate) fn source_id(&self) -> Option<HeapId> {
        match self.source {
            BytesIteratorSource::Intern(_) => None,
            BytesIteratorSource::Heap(id) => Some(id),
        }
    }

    /// Returns the number of bytes not yet yielded.
    pub(crate) fn size_hint(&self, vm: &VM<'_>) -> usize {
        self.as_slice(vm).len().saturating_sub(self.index)
    }

    /// Borrows the source bytes.
    fn as_slice<'a>(&self, vm: &'a VM<'_>) -> &'a [u8] {
        match self.source {
            BytesIteratorSource::Intern(id) => vm.interns.get_bytes(id),
            BytesIteratorSource::Heap(id) => match vm.heap.get(id) {
                HeapData::Bytes(bytes) => bytes.as_slice(),
                _ => unreachable!("bytes iterator must retain bytes"),
            },
        }
    }

    /// Allocates an iterator and retains a heap source when present.
    fn allocate(source: BytesIteratorSource, vm: &mut VM<'_>) -> Value {
        let source_id = match source {
            BytesIteratorSource::Heap(id) => Some(id),
            BytesIteratorSource::Intern(_) => None,
        };
        let iterator = Value::allocate(Self { source, index: 0 }, vm.heap);
        if let Some(source_id) = source_id {
            vm.heap.inc_ref(source_id);
        }
        iterator
    }
}

impl HeapItem for BytesIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(id) = self.source_id() {
            stack.push(id);
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, BytesIterator> {
    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::BytesIterator.into()
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let byte = {
            let iter = self.get(vm.heap);
            iter.as_slice(vm).get(iter.index).copied()
        };
        if let Some(byte) = byte {
            self.get_mut(vm.heap).index += 1;
            Ok(Some(CallResult::Value(Value::Int(i64::from(byte)))))
        } else {
            Ok(None)
        }
    }
}
