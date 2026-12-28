//! Sequence operations borrow the receiver's bytes and construct results in its Python type.

use std::str;

use monty_types::ResourceTracker;

use super::{
    SCAN_CHUNK, copy_buffer, is_py_whitespace,
    search::{
        contains_subsequence, count_non_overlapping, find_subsequence, find_with, finder_for, rfind_subsequence,
        rfind_with, rfinder_for,
    },
};
use crate::{
    args::{ArgValues, FromArgs, StrArg},
    bytecode::VM,
    codecs::Codec,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropGuard, Heap, HeapReader},
    resource_checks::{check_ascii, check_estimated_size, check_repeat_size, repeated_len, try_vec_with_capacity},
    string_builder::{BytesBuilder, StringBuilder},
    types::{
        ByteArray, PyTrait, Slice, Tuple, Type,
        bytearray::BufferExport,
        list::ListBuilder,
        sequence::SequenceItems,
        slice::{SearchRange, search_range_with_len, slice_len},
    },
    value::Value,
};

/// Python operations shared by byte sequences, independent of how their buffers are stored.
pub(in crate::types) trait ByteSequence<'h> {
    const TYPE: Type;

    /// A mutable receiver must stay the same size while callbacks use its buffer.
    fn export(&self, _vm: &mut VM<'h>) -> Option<BufferExport<'h>> {
        None
    }

    /// Borrow the current buffer after any argument conversions that can run Python.
    fn as_bytes<'a>(&'a self, vm: &'a VM<'h>) -> &'a [u8];

    /// Wrap an owned result in the receiver's Python type.
    fn allocate_result(bytes: Vec<u8>, heap: &Heap) -> Value;

    // Sequence operations

    /// Concatenation preserves the left operand's type and reserves exactly one result buffer.
    fn add(&self, other: &Value, vm: &VM<'h>) -> RunResult<Option<Value>> {
        let Some(rhs) = other.as_buffer(vm) else {
            return Ok(None);
        };
        let lhs = self.as_bytes(vm);
        let len = lhs.len().saturating_add(rhs.len());
        check_repeat_size(len, 1, vm.heap.tracker())?;
        let mut result = try_vec_with_capacity(len)?;
        result.extend_from_slice(lhs);
        result.extend_from_slice(rhs);
        Ok(Some(Self::allocate_result(result, vm.heap)))
    }

    /// Repeat into a single preallocated result buffer.
    fn repeat(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(count) = other.py_value(vm).repeat_count(vm)? else {
            return Ok(None);
        };
        let bytes = self.as_bytes(vm);
        let total = repeated_len(bytes.len(), count, 1).map_err(|err| match Self::TYPE {
            Type::Bytes => ExcType::repeated_bytes_too_long(),
            _ => err,
            // drop-lint: ignore drop RunError -- TODO: triage
        })?;
        check_repeat_size(bytes.len(), count, vm.heap.tracker())?;
        let mut result = try_vec_with_capacity(total)?;
        if total > 0 {
            result.extend_from_slice(bytes);
            fill_repeated(&mut result, total);
        }
        Ok(Some(Self::allocate_result(result, vm.heap)))
    }

    /// Convert a user index before borrowing the buffer for the lookup.
    fn getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        if let Some(slice) = key.get_as::<Slice>(vm.heap) {
            let bytes = self.as_bytes(vm);
            let (start, stop, step) = slice.indices(bytes.len())?;
            let count = slice_len(start, stop, step);
            vm.heap.tracker().check_allocation(count)?;
            let mut result = try_vec_with_capacity(count)?;
            // Both unit steps select a contiguous range. Copy it in bulk to avoid
            // computing and checking an index for each byte, even for [::-1].
            if step == 1 || step == -1 {
                // For a backwards slice the lowest included index is just past the exclusive stop.
                let first = if step == 1 { start } else { stop + 1 };
                let first = usize::try_from(first).expect("normalized slice start");
                result.extend_from_slice(&bytes[first..first + count]);
                if step == -1 {
                    result.reverse();
                }
            } else {
                let mut index = start;
                for i in 0..count {
                    vm.heap.tracker().check_time_every(i)?;
                    result.push(bytes[usize::try_from(index).expect("normalized slice index")]);
                    index = index.saturating_add(step);
                }
            }
            Ok(Self::allocate_result(result, vm.heap))
        } else {
            let index = key.as_index(vm, Self::TYPE)?;
            let bytes = self.as_bytes(vm);
            let len = i64::try_from(bytes.len()).expect("buffer length fits i64");
            let index = if index < 0 { index + len } else { index };
            let byte = usize::try_from(index)
                .ok()
                .and_then(|i| bytes.get(i))
                .ok_or_else(|| match Self::TYPE {
                    Type::ByteArray => ExcType::index_error_bytearray_out_of_range(),
                    _ => ExcType::bytes_index_error(),
                })?;
            Ok(Value::Int(i64::from(*byte)))
        }
    }

    /// Membership accepts either a single byte index or a bytes-like substring.
    fn contains(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        let export = self.export(vm);
        defer_drop!(export, vm);
        match item.py_index_impl_sync(vm) {
            Ok(Some(index)) => {
                defer_drop!(index, vm);
                let byte = byte_value(index, vm)?;
                Ok(self.as_bytes(vm).contains(&byte))
            }
            // CPython falls back to a buffer probe when integer conversion raises.
            Ok(None) | Err(RunError::Exc(_)) => {
                let needle = item.try_as_buffer(vm)?;
                Ok(contains_subsequence(self.as_bytes(vm), needle, vm.heap.tracker())?)
            }
            Err(err) => Err(err),
            // drop-lint: ignore 2 drop exception_private::RunError -- TODO: triage RunError discard
        }
    }

    // Decoding and case conversion

    /// Implements Python's `bytes.decode([encoding[, errors]])` method.
    ///
    /// Converts bytes to a string. Encoding-name resolution and the codec
    /// implementations (UTF-8, ASCII, UTF-16/32 families) live in
    /// [`crate::codecs`]. Like CPython, the error handler name is only looked up
    /// (and validated) when a byte actually needs handling — see
    /// `limitations/encoding.md` for the handful of decode divergences (the
    /// surrogate-producing handlers raise `NotImplementedError`).
    fn decode(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let BytesDecodeArgs { encoding, errors } = BytesDecodeArgs::from_args(args, vm)?;
        defer_drop!(errors, vm);
        defer_drop!(encoding, vm);
        let encoding = encoding.as_ref().map_or("utf-8", |e| e.as_str(vm));
        let errors = errors.as_ref().map_or("strict", |e| e.as_str(vm));

        let codec = Codec::find(encoding).ok_or_else(|| ExcType::lookup_error_unknown_encoding(encoding))?;
        let s = codec.decode(self.as_bytes(vm), errors, vm.heap.tracker())?;
        Ok(Value::from_str(s, vm.heap))
    }

    /// Implements Python's `bytes.lower()` method.
    ///
    /// Returns a copy of the bytes with all ASCII uppercase characters converted to lowercase.
    fn lower(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        vm.heap.tracker().check_allocation(bytes.len())?;
        let result: Vec<u8> = bytes.iter().map(|&b| b.to_ascii_lowercase()).collect();
        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.upper()` method.
    ///
    /// Returns a copy of the bytes with all ASCII lowercase characters converted to uppercase.
    fn upper(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        vm.heap.tracker().check_allocation(bytes.len())?;
        let result: Vec<u8> = bytes.iter().map(|&b| b.to_ascii_uppercase()).collect();
        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.capitalize()` method.
    ///
    /// Returns a copy of the bytes with the first byte capitalized (if ASCII) and
    /// the rest lowercased.
    fn capitalize(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        vm.heap.tracker().check_allocation(bytes.len())?;
        let mut result = Vec::with_capacity(bytes.len());
        if let Some((&first, rest)) = bytes.split_first() {
            result.push(first.to_ascii_uppercase());
            for &b in rest {
                result.push(b.to_ascii_lowercase());
            }
        }
        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.title()` method.
    ///
    /// Returns a titlecased version of the bytes where words start with an uppercase
    /// ASCII character and the remaining characters are lowercase.
    fn title(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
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

        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.swapcase()` method.
    ///
    /// Returns a copy of the bytes with ASCII uppercase characters converted to
    /// lowercase and vice versa.
    fn swapcase(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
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
        Ok(Self::allocate_result(result, vm.heap))
    }

    // ASCII classification

    /// Implements Python's `bytes.isalpha()` method.
    ///
    /// Returns True if all bytes in the bytes are ASCII letters and there is at least one byte.
    fn isalpha(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphabetic()),
        ))
    }

    /// Implements Python's `bytes.isdigit()` method.
    ///
    /// Returns True if all bytes in the bytes are ASCII digits and there is at least one byte.
    fn isdigit(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_digit()),
        ))
    }

    /// Implements Python's `bytes.isalnum()` method.
    ///
    /// Returns True if all bytes in the bytes are ASCII alphanumeric and there is at least one byte.
    fn isalnum(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_alphanumeric()),
        ))
    }

    /// Implements Python's `bytes.isspace()` method.
    ///
    /// Returns True if all bytes in the bytes are ASCII whitespace and there is at least one byte.
    fn isspace(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        Ok(Value::Bool(
            !bytes.is_empty() && bytes.iter().all(|&b| is_py_whitespace(b)),
        ))
    }

    /// Implements Python's `bytes.islower()` method.
    ///
    /// Returns True if all cased bytes are lowercase and there is at least one cased byte.
    fn islower(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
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
    fn isupper(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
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

    fn isascii(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
        let tracker = vm.heap.tracker();
        let ascii = if tracker.has_time_limit() {
            check_ascii(bytes, || tracker.check_time())?
        } else {
            bytes.is_ascii()
        };
        Ok(Value::Bool(ascii))
    }

    /// Implements Python's `bytes.istitle()` method.
    ///
    /// Returns True if the bytes are titlecased: uppercase characters follow
    /// uncased characters and lowercase characters follow cased characters.
    fn istitle(&self, vm: &VM<'h>) -> RunResult<Value> {
        let bytes = self.as_bytes(vm);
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

    // Search and prefix or suffix tests

    fn count(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.search(args, Search::Count, vm)
    }

    fn find(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.search(args, Search::Find, vm)
    }

    fn rfind(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.search(args, Search::Rfind, vm)
    }

    fn index(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.search(args, Search::Index, vm)
    }

    fn rindex(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.search(args, Search::Rindex, vm)
    }

    /// Convert the bounds before the needle and keep its owner alive throughout the scan.
    fn search(&self, args: ArgValues, search: Search, vm: &mut VM<'h>) -> RunResult<Value> {
        let name = match search {
            Search::Count => "count",
            Search::Find => "find",
            Search::Rfind => "rfind",
            Search::Index => "index",
            Search::Rindex => "rindex",
        };
        let (sub, range) = self.search_args(name, args, vm)?;
        defer_drop!(sub, vm);
        let export = self.export(vm);
        defer_drop!(export, vm);
        let single;
        let needle = if let Some(index) = sub.py_index_impl_sync(vm)? {
            defer_drop!(index, vm);
            single = [byte_value(index, vm)?];
            &single[..]
        } else {
            sub.as_buffer(vm).ok_or_else(|| {
                ExcType::type_error(format_args!(
                    "argument should be integer or bytes-like object, not '{}'",
                    sub.py_type_name(vm)
                ))
            })?
        };

        let data = self.as_bytes(vm);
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
            None if matches!(search, Search::Index | Search::Rindex) => {
                Err(ExcType::value_error_subsequence_not_found())
            }
            None => Ok(Value::Int(-1)),
        }
    }

    /// Convert bounds in argument order before normalizing them.
    fn search_args(&self, method: &'static str, args: ArgValues, vm: &mut VM<'h>) -> RunResult<(Value, SearchRange)> {
        // CPython qualifies the method name only for keyword errors.
        if args.has_kwargs() {
            defer_drop!(args, vm);
            return Err(ExcType::type_error_no_kwargs(&format!(
                "{}.{method}",
                Self::TYPE.name()
            )));
        }
        let BytesSearchArgs { sub, start, end } = BytesSearchArgs::from_args(args, vm, method)?;
        defer_drop!(start, vm);
        defer_drop!(end, vm);
        let mut sub = DropGuard::new(sub, vm);
        let range = search_range_with_len(start.as_ref(), end.as_ref(), |vm| self.as_bytes(vm).len(), sub.ctx())?;
        Ok((sub.into_inner(), range))
    }

    /// Implements Python's `bytes.startswith(prefix[, start[, end]])` method.
    ///
    /// Accepts a bytes-like prefix or a tuple of them, stopping at the first match.
    fn startswith(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.tailmatch("startswith", args, false, vm)
    }

    /// Implements Python's `bytes.endswith(suffix[, start[, end]])` method.
    ///
    /// Accepts a bytes-like suffix or a tuple of them, stopping at the first match.
    fn endswith(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.tailmatch("endswith", args, true, vm)
    }

    /// Borrows buffers after bound callbacks and validates tuple items only until a match.
    fn tailmatch(&self, name: &'static str, args: ArgValues, suffix: bool, vm: &mut VM<'h>) -> RunResult<Value> {
        let (value, range) = self.search_args(name, args, vm)?;
        defer_drop!(value, vm);
        let matches = |candidate: &[u8]| {
            range.is_some_and(|(start, end)| {
                let slice = &self.as_bytes(vm)[start..end];
                if suffix {
                    slice.ends_with(candidate)
                } else {
                    slice.starts_with(candidate)
                }
            })
        };

        if let Some(tuple) = value.ref_id().and_then(|id| SequenceItems::from_tuple(vm.heap.get(id))) {
            for candidate in tuple.map(|item| item.try_as_buffer(vm)) {
                if matches(candidate?) {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        } else if let Some(candidate) = value.as_buffer(vm) {
            Ok(Value::Bool(matches(candidate)))
        } else {
            Err(ExcType::type_error_affix_arg(name, "bytes", &value.py_type_name(vm)))
        }
    }

    // Trimming

    /// Implements Python's `bytes.strip([chars])` method.
    ///
    /// Returns a copy of the bytes with leading and trailing bytes removed.
    /// If chars is not specified, ASCII whitespace bytes are removed.
    fn strip(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_zero_one_arg("bytes.strip", vm.heap)?;
        defer_drop!(value, vm);
        let result = match value {
            None | Some(Value::None) => bytes_strip_whitespace_both(self.as_bytes(vm)),
            Some(v) => bytes_strip_both(self.as_bytes(vm), v.try_as_buffer(vm)?),
        };
        Ok(Self::allocate_result(copy_buffer(result, vm.heap)?, vm.heap))
    }

    /// Implements Python's `bytes.lstrip([chars])` method.
    ///
    /// Returns a copy of the bytes with leading bytes removed.
    fn lstrip(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_zero_one_arg("bytes.lstrip", vm.heap)?;
        defer_drop!(value, vm);
        let result = match value {
            None | Some(Value::None) => bytes_strip_whitespace_start(self.as_bytes(vm)),
            Some(v) => bytes_strip_start(self.as_bytes(vm), v.try_as_buffer(vm)?),
        };
        Ok(Self::allocate_result(copy_buffer(result, vm.heap)?, vm.heap))
    }

    /// Implements Python's `bytes.rstrip([chars])` method.
    ///
    /// Returns a copy of the bytes with trailing bytes removed.
    fn rstrip(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let value = args.get_zero_one_arg("bytes.rstrip", vm.heap)?;
        defer_drop!(value, vm);
        let result = match value {
            None | Some(Value::None) => bytes_strip_whitespace_end(self.as_bytes(vm)),
            Some(v) => bytes_strip_end(self.as_bytes(vm), v.try_as_buffer(vm)?),
        };
        Ok(Self::allocate_result(copy_buffer(result, vm.heap)?, vm.heap))
    }

    /// Implements Python's `bytes.removeprefix(prefix)` method.
    ///
    /// If the bytes start with the prefix, return bytes[len(prefix):].
    /// Otherwise, return a copy of the original bytes.
    fn removeprefix(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let prefix_value = args.get_one_arg("bytes.removeprefix", vm.heap)?;
        defer_drop!(prefix_value, vm);
        let prefix = prefix_value.try_as_buffer(vm)?;

        let bytes = self.as_bytes(vm);
        let result = if bytes.starts_with(prefix) {
            &bytes[prefix.len()..]
        } else {
            bytes
        };
        Ok(Self::allocate_result(copy_buffer(result, vm.heap)?, vm.heap))
    }

    /// Implements Python's `bytes.removesuffix(suffix)` method.
    ///
    /// If the bytes end with the suffix, return bytes[:-len(suffix)].
    /// Otherwise, return a copy of the original bytes.
    fn removesuffix(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let suffix_value = args.get_one_arg("bytes.removesuffix", vm.heap)?;
        defer_drop!(suffix_value, vm);
        let suffix = suffix_value.try_as_buffer(vm)?;

        let bytes = self.as_bytes(vm);
        let result = if bytes.ends_with(suffix) && !suffix.is_empty() {
            &bytes[..bytes.len() - suffix.len()]
        } else {
            bytes
        };
        Ok(Self::allocate_result(copy_buffer(result, vm.heap)?, vm.heap))
    }

    // Splitting, partitioning and replacement

    fn split(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let BytesSplitArgs { sep, maxsplit } = BytesSplitArgs::from_args(args, vm)?;
        self.split_impl(sep, maxsplit, false, vm)
    }

    fn rsplit(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let BytesRsplitArgs { sep, maxsplit } = BytesRsplitArgs::from_args(args, vm)?;
        self.split_impl(sep, maxsplit, true, vm)
    }

    /// Convert maxsplit before borrowing the separator and receiver.
    fn split_impl(&self, sep: Value, maxsplit: Value, reverse: bool, vm: &mut VM<'h>) -> RunResult<Value> {
        defer_drop!(sep, vm);
        defer_drop!(maxsplit, vm);
        let maxsplit = maxsplit.as_int(vm)?;
        let mut parts_guard = DropGuard::new(ListBuilder::new(vm.heap.tracker()), vm);
        let (parts, vm) = parts_guard.as_parts_mut();
        let sep = match sep {
            Value::None => None,
            _ => Some(sep.try_as_buffer(vm)?),
        };
        let bytes = self.as_bytes(vm);
        let max = usize::try_from(maxsplit).unwrap_or(usize::MAX);
        let mut push = |part: &[u8]| Self::push_part(parts, part, vm.heap);
        match sep {
            Some([]) => return Err(ExcType::value_error_empty_separator()),
            Some(sep) => {
                split_bytes_on_sep(bytes, sep, max, reverse, vm.heap.tracker(), push)?;
                if reverse {
                    parts.reverse();
                }
            }
            None if maxsplit < 0 => {
                for part in bytes.split(|&b| is_py_whitespace(b)).filter(|part| !part.is_empty()) {
                    push(part)?;
                }
            }
            None => {
                split_bytes_on_whitespace(bytes, max, reverse, push)?;
                if reverse {
                    parts.reverse();
                }
            }
        }
        let (parts, vm) = parts_guard.into_parts();
        Ok(parts.finish(vm.heap))
    }

    fn push_part(parts: &mut ListBuilder<'_>, part: &[u8], heap: &HeapReader<'_>) -> RunResult<()> {
        heap.tracker().check_memory_time_every(parts.len())?;
        parts.push_with(|| {
            check_estimated_size(part.len(), heap.tracker())?;
            Ok(Self::allocate_result(part.to_vec(), heap))
        })
    }

    /// Implements Python's `bytes.splitlines([keepends])` method.
    ///
    /// Returns a list of the lines in the bytes, breaking at line boundaries.
    fn splitlines(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let keepends = parse_bytes_splitlines_args(args, vm)?;

        let tracker = vm.heap.tracker();
        let mut lines_guard = DropGuard::new(ListBuilder::new(tracker), vm);
        let (lines, vm) = lines_guard.as_parts_mut();
        let mut start = 0;
        let bytes = self.as_bytes(vm);
        let len = bytes.len();

        while start < len {
            let mut end = start;
            let mut line_end = start;

            while end < len {
                tracker.check_time_every(end)?;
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
            Self::push_part(lines, line, vm.heap)?;
            start = end;
        }

        let (lines, vm) = lines_guard.into_parts();
        Ok(lines.finish(vm.heap))
    }

    /// A matching separator retains its identity.
    fn partition(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.partition_impl(args, false, vm)
    }

    fn rpartition(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        self.partition_impl(args, true, vm)
    }

    fn partition_impl(&self, args: ArgValues, reverse: bool, vm: &mut VM<'h>) -> RunResult<Value> {
        let name = if reverse { "bytes.rpartition" } else { "bytes.partition" };
        let sep_value = args.get_one_arg(name, vm.heap)?;
        defer_drop!(sep_value, vm);
        let sep = sep_value.try_as_buffer(vm)?;
        if sep.is_empty() {
            return Err(ExcType::value_error_empty_separator());
        }

        let bytes = self.as_bytes(vm);
        let find = if reverse { rfind_subsequence } else { find_subsequence };
        let pos = find(bytes, sep, vm.heap.tracker())?;
        let (before, after) = match pos {
            Some(i) => (&bytes[..i], &bytes[i + sep.len()..]),
            None if reverse => (&[][..], bytes),
            None => (bytes, &[][..]),
        };
        // bytes preserves the separator's identity. bytearray returns three fresh buffers.
        let copy_sep = pos.is_some() && matches!(Self::TYPE, Type::ByteArray);
        let size = before.len() + after.len() + if copy_sep { sep.len() } else { 0 };
        vm.heap.tracker().check_allocation(size)?;
        let middle = match pos {
            None => Self::allocate_result(Vec::new(), vm.heap),
            Some(_) if copy_sep => Self::allocate_result(sep.to_vec(), vm.heap),
            Some(_) => sep_value.clone_with_heap(vm.heap),
        };
        let before = Self::allocate_result(before.to_vec(), vm.heap);
        let after = Self::allocate_result(after.to_vec(), vm.heap);
        Ok(Tuple::three([before, middle, after], vm.heap))
    }

    /// Implements Python's `bytes.replace(old, new[, count])` method.
    ///
    /// Returns a copy with all occurrences of old replaced by new.
    fn replace(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let BytesReplaceArgs { old, new, count } = BytesReplaceArgs::from_args(args, vm)?;
        defer_drop!(old, vm);
        defer_drop!(new, vm);
        defer_drop!(count, vm);
        // The count callback may overwrite either buffer but cannot resize it.
        let old_export = old.export_buffer(vm)?;
        defer_drop!(old_export, vm);
        let new_export = new.export_buffer(vm)?;
        defer_drop!(new_export, vm);
        let limit = usize::try_from(count.as_int(vm)?).unwrap_or(usize::MAX);
        let old = old.try_as_buffer(vm)?;
        let new = new.try_as_buffer(vm)?;
        let bytes = self.as_bytes(vm);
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
        Ok(Self::allocate_result(result, vm.heap))
    }

    // Padding and tab expansion

    /// Implements Python's `bytes.center(width[, fillbyte])` method.
    ///
    /// Returns centered in a bytes of length width.
    fn center(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (width, fillbyte) = parse_bytes_justify_args("bytes.center", args, vm)?;

        let bytes = self.as_bytes(vm);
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

        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.ljust(width[, fillbyte])` method.
    ///
    /// Returns left-justified in a bytes of length width.
    fn ljust(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (width, fillbyte) = parse_bytes_justify_args("bytes.ljust", args, vm)?;

        let bytes = self.as_bytes(vm);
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

        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.rjust(width[, fillbyte])` method.
    ///
    /// Returns right-justified in a bytes of length width.
    fn rjust(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (width, fillbyte) = parse_bytes_justify_args("bytes.rjust", args, vm)?;

        let bytes = self.as_bytes(vm);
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

        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.zfill(width)` method.
    ///
    /// Returns a copy of the bytes left filled with ASCII '0' digits.
    fn zfill(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let width_value = args.get_one_arg("bytes.zfill", vm.heap)?;
        defer_drop!(width_value, vm);
        let width = padding_width(width_value, vm)?;
        let bytes = self.as_bytes(vm);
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

        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.expandtabs(tabsize=8)` method.
    fn expandtabs(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let BytesExpandtabsArgs { tabsize } = BytesExpandtabsArgs::from_args(args, vm)?;
        let tabsize = match tabsize {
            None => 8,
            Some(val) => {
                defer_drop!(val, vm);
                usize::try_from(extract_c_int_arg(val, vm)?).unwrap_or(0)
            }
        };

        let src = self.as_bytes(vm);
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
        Ok(Self::allocate_result(result, vm.heap))
    }

    // Joining, hexadecimal output and translation

    /// Borrow built-in sequences directly and stream other iterables into the result.
    fn join(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let iterable = args.get_one_arg("bytes.join", vm.heap)?;
        let export = self.export(vm);
        defer_drop!(export, vm);
        let mut input = DropGuard::new(iterable, vm);
        let (iterable, vm) = input.as_parts();
        if let Some(items) = SequenceItems::from_value(iterable, vm.heap) {
            self.join_items(items, vm)
        } else if !iterable.py_is_iterable(vm) {
            Err(ExcType::type_error_join_not_iterable())
        } else {
            let (iterable, vm) = input.into_parts();
            self.join_iter(iterable, vm)
        }
    }

    /// Stream immutable bytes until a later callback could change the result.
    /// Keep a mutable separator or the first mutable item and its successors live
    /// until iteration ends, then read their final contents.
    fn join_iter(&self, iterable: Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let iterator = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
        defer_drop!(iterator, vm);
        let mut iterator = iterator.read(vm);
        let mut output = BytesBuilder::new(vm.heap.tracker());
        let mut pending = DropGuard::new(ListBuilder::new(vm.heap.tracker()), vm);
        let (tail, vm) = pending.as_parts_mut();
        let mut index = 0;
        while let Some(item) = iterator.py_next(vm)? {
            if matches!(Self::TYPE, Type::ByteArray) || tail.len() > 0 || item.get_as::<ByteArray>(vm.heap).is_some() {
                tail.push(item, vm.heap)?;
                continue;
            }
            defer_drop!(item, vm);
            let Some(bytes) = item.as_bytes(vm) else {
                // Iterator errors take precedence over an invalid item.
                let err = ExcType::type_error_bytes_join_item(index, &item.py_type_name(vm));
                while let Some(extra) = iterator.py_next(vm)? {
                    defer_drop!(extra, vm);
                }
                return Err(err);
                // drop-lint: ignore drop exception_private::RunError -- TODO: triage
            };
            if index > 0 {
                output.push_slice(self.as_bytes(vm))?;
            }
            output.push_slice(bytes)?;
            index += 1;
        }
        let (tail, vm) = pending.into_parts();
        let items = tail.into_vec();
        defer_drop!(items, vm);
        for item in items {
            vm.heap.tracker().check_time_every(index)?;
            let bytes = item
                .as_buffer(vm)
                .ok_or_else(|| ExcType::type_error_bytes_join_item(index, &item.py_type_name(vm)))?;
            if index > 0 {
                output.push_slice(self.as_bytes(vm))?;
            }
            output.push_slice(bytes)?;
            index += 1;
        }
        Ok(Self::allocate_result(output.finish(), vm.heap))
    }

    /// Validate the items and reserve the exact joined size before copying any bytes.
    fn join_items(&self, items: SequenceItems<'_>, vm: &VM<'h>) -> RunResult<Value> {
        let separator = self.as_bytes(vm);
        let tracker = vm.heap.tracker();
        let buffer = |index| {
            tracker.check_time_every(index)?;
            items.map_item(index, |item| {
                item.as_buffer(vm)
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

        Ok(Self::allocate_result(result, vm.heap))
    }

    /// Implements Python's `bytes.hex([sep[, bytes_per_sep]])` method.
    ///
    /// Returns a string containing the hexadecimal representation of the bytes.
    fn hex(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (sep, bytes_per_sep) = parse_bytes_hex_args(args, vm)?;
        hex_data(self.as_bytes(vm), sep, bytes_per_sep, vm)
    }

    /// Deletes selected bytes and translates survivors through the optional table.
    fn translate(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let BytesTranslateArgs { table, delete } = BytesTranslateArgs::from_args(args, vm)?;
        defer_drop!(table, vm);
        defer_drop!(delete, vm);

        let table_arr: Option<[u8; 256]> = match table {
            Value::None => None,
            v => {
                let slice = v.try_as_buffer(vm)?;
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
                let slice = v.try_as_buffer(vm)?;
                for (i, &b) in slice.iter().enumerate() {
                    vm.heap.tracker().check_time_every(i)?;
                    delete_mask[usize::from(b)] = true;
                }
                !slice.is_empty()
            }
        };

        let src = self.as_bytes(vm);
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

        Ok(Self::allocate_result(result, vm.heap))
    }
}

/// Repeat a buffer into already reserved space, doubling the filled prefix each round.
pub(in crate::types) fn fill_repeated(data: &mut Vec<u8>, total: usize) {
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
pub(in crate::types) fn byte_value(value: &Value, vm: &mut VM<'_>) -> RunResult<u8> {
    // Append and indexed assignment loops usually pass plain integers that need only a range check.
    let n = match value {
        Value::Int(n) => *n,
        _ => value.saturating_index(vm)?,
    };
    u8::try_from(n).map_err(|_| ExcType::value_error("byte must be in range(0, 256)"))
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

/// The five subsequence methods share conversion order and buffer lifetimes.
#[derive(Clone, Copy)]
pub(in crate::types) enum Search {
    Count,
    Find,
    Rfind,
    Index,
    Rindex,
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

/// Reuses one finder per split; rightmost matches matter when the separator overlaps itself.
fn split_bytes_on_sep(
    mut rest: &[u8],
    sep: &[u8],
    maxsplit: usize,
    reverse: bool,
    tracker: &ResourceTracker,
    mut push: impl FnMut(&[u8]) -> RunResult<()>,
) -> RunResult<()> {
    // Avoid preprocessing a separator that cannot be used.
    if maxsplit > 0 {
        if reverse {
            if let Some(finder) = rfinder_for(sep, rest) {
                for _ in 0..maxsplit {
                    let Some(pos) = rfind_with(&finder, rest, tracker)? else {
                        break;
                    };
                    push(&rest[pos + sep.len()..])?;
                    rest = &rest[..pos];
                }
            }
        } else if let Some(finder) = finder_for(sep, rest) {
            for _ in 0..maxsplit {
                let Some(pos) = find_with(&finder, rest, tracker)? else {
                    break;
                };
                push(&rest[..pos])?;
                rest = &rest[pos + sep.len()..];
            }
        }
    }
    push(rest)
}

/// Leaves the unsplit remainder intact once `maxsplit` is reached.
fn split_bytes_on_whitespace(
    mut rest: &[u8],
    maxsplit: usize,
    reverse: bool,
    mut push: impl FnMut(&[u8]) -> RunResult<()>,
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
                    push(&rest[pos + 1..])?;
                    rest = &rest[..pos];
                    continue;
                }
            } else if let Some(pos) = rest.iter().position(|&b| is_py_whitespace(b)) {
                push(&rest[..pos])?;
                rest = &rest[pos + 1..];
                continue;
            }
        }
        push(rest)?;
        break;
    }
    Ok(())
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

/// Positional arguments shared by center, ljust and rjust.
#[derive(FromArgs)]
#[from_args(name = dynamic, style = unpack)]
struct BytesJustifyArgs {
    #[from_args(pos_only)]
    width: Value,
    #[from_args(pos_only, default)]
    fill: Option<Value>,
}

fn parse_bytes_justify_args(name: &'static str, args: ArgValues, vm: &mut VM<'_>) -> RunResult<(usize, u8)> {
    let args = args.reject_kwargs(name, vm.heap)?;
    let method = name.strip_prefix("bytes.").unwrap_or(name);
    let BytesJustifyArgs { width, fill } = BytesJustifyArgs::from_args(args, vm, method)?;
    defer_drop!(width, vm);
    defer_drop!(fill, vm);

    // CPython converts the width before checking the fill byte.
    let width = padding_width(width, vm)?;
    let byte = match fill {
        None => b' ',
        Some(value) => match value.as_buffer(vm) {
            Some([byte]) => *byte,
            Some(bytes) => {
                return Err(ExcType::type_error(format_args!(
                    "{method}(): argument 2 must be a byte string of length 1, not a {} object of length {}",
                    value.py_type_name(vm),
                    bytes.len()
                )));
            }
            None => {
                return Err(ExcType::type_error(format_args!(
                    "{method}() argument 2 must be a byte string of length 1, not {}",
                    value.py_type_name(vm)
                )));
            }
        },
    };
    Ok((width, byte))
}

/// Negative widths leave the input unpadded.
fn padding_width(value: &Value, vm: &mut VM<'_>) -> RunResult<usize> {
    Ok(usize::try_from(value.as_int(vm)?.max(0)).unwrap_or(usize::MAX))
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

    // CPython calls len() before checking the separator's type or ASCII range.
    if sep_value.py_len_sync(vm)? != 1 {
        return Err(ExcType::value_error("sep must be length 1."));
    }
    let sep = sep_value
        .as_str(vm)
        .map(str::as_bytes)
        .or_else(|| sep_value.as_bytes(vm))
        .ok_or_else(|| ExcType::type_error("sep must be str or bytes."))?;
    let sep_char = match sep {
        [byte] if byte.is_ascii() => char::from(*byte),
        _ => return Err(ExcType::value_error("sep must be ASCII.")),
    };
    Ok((Some(sep_char), bytes_per_sep))
}

#[derive(FromArgs)]
#[from_args(name = "hex", style = c_named, at_most_total)]
struct BytesHexArgs {
    #[from_args(default)]
    sep: Option<Value>,
    #[from_args(default)]
    bytes_per_sep: Option<Value>,
}

/// Argument shape for `bytes.translate(table, /, delete=b'')`.
#[derive(FromArgs)]
#[from_args(name = "translate", at_most_total)]
struct BytesTranslateArgs {
    #[from_args(pos_only)]
    table: Value,
    #[from_args(default)]
    delete: Option<Value>,
}
