//! Compiled regex pattern type for the `re` module.
//!
//! `RePattern` wraps a compiled `fancy_regex::Regex` with the original Python pattern
//! source and flags. The `fancy_regex` crate supports backreferences, lookahead/lookbehind,
//! and other advanced features, but uses backtracking which means patterns are susceptible
//! to ReDoS. Monty's resource limits (time and allocation budgets) are the primary defense
//! against catastrophic backtracking in untrusted patterns.
//!
//! Patterns are translated from CPython's syntax by [`re_syntax::translate`] before `fancy_regex`
//! sees them, so CPython's errors are raised and `fancy_regex`'s own extensions are unreachable.
//!
//! Custom serde serializes only the pattern source and flags, recompiling the regex
//! on deserialization. This supports Monty's snapshot/restore feature.

use std::{cell::OnceCell, cmp::Ordering, fmt::Write, iter, rc::Rc};

use fancy_regex::{
    BytesMode, Captures, CompileError, Error as RegexError, Expr, Input, Regex, RegexInput, RegexOptionsBuilder,
};
use monty_macros::pyattrs;
use monty_types::{ResourceError, ResourceTracker};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use smallvec::SmallVec;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{HEAP_ENTRY_SIZE, HeapId, HeapItem, HeapObjectRead, HeapRead, HeapReader},
    intern::StaticStrings,
    modules::re::{ASCII, DOTALL, IGNORECASE, MULTILINE, VERBOSE},
    py_attrs::PyAttrs,
    string_builder::{BytesBuilder, StringBuilder},
    types::{
        LazyHeapSet, List, PyTrait, ReMatch, Type, TypeRef, allocate_tuple,
        re_syntax::{self, Replacement},
        re_text::{ReInput, ReText},
        str::{InlineStr, PyStr},
        tuple::TupleVec,
    },
    value::{VALUE_SIZE, Value},
};

type Span = (usize, usize);
type ReCaptures<'a> = Captures<'a, ReInput<'a>>;

/// A compiled regular expression pattern.
///
/// Wraps a `fancy_regex::Regex` with the original Python pattern and flags.
/// The `fancy_regex` crate supports backtracking features like backreferences and
/// lookaround, but this means patterns are susceptible to ReDoS — Monty's resource
/// limits are the defense against catastrophic backtracking.
///
/// Custom serde serializes only the pattern source and flags, recompiling the
/// regex on deserialization. This supports Monty's snapshot/restore feature.
#[derive(Debug, Clone)]
pub(crate) struct RePattern {
    /// The original Python regex source.
    pattern: ReText,
    /// Python regex flags bitmask (IGNORECASE=2, MULTILINE=8, DOTALL=16, VERBOSE=64, ASCII=256).
    flags: u16,
    /// The compiled Rust regex, unanchored.
    compiled: Regex,
    /// The regex anchored with `\A(?:...)` for `match()`, compiled lazily on first
    /// use (most patterns are only ever `search`/`split`/`sub`ed).
    ///
    /// Uses `\A` (absolute start anchor) instead of `^` so the MULTILINE flag
    /// doesn't cause it to match at line boundaries. This correctly handles
    /// alternations — e.g. `match('b|ab', 'ab')` must match `ab`, not fail
    /// because the engine found only `b` starting at position 1.
    compiled_match: OnceCell<Regex>,
    /// The regex anchored with `\A(?:...)\z` for `fullmatch()`, compiled lazily on
    /// first use (see `compiled_match`).
    ///
    /// Uses `\A`/`\z` (absolute anchors) instead of `^`/`$` so the MULTILINE flag
    /// doesn't cause them to match at line boundaries. This correctly handles
    /// alternations — e.g. `fullmatch('a|ab', 'ab')` must match `ab`, not fail
    /// because the engine found `a` first.
    compiled_fullmatch: OnceCell<Regex>,
    /// Lazy non-empty retry for a standalone pattern; `None` keeps it local to each scan.
    compiled_nonempty: Option<OnceCell<Option<Rc<Regex>>>>,
    /// The `delegate_size_limit` also applies to the lazy anchored variants.
    /// `None` uses the engine's default limit. Restored patterns use that default.
    delegate_size_limit: Option<usize>,
}

impl PartialEq for RePattern {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern && self.flags == other.flags
    }
}

/// Failure of [`RePattern::compile_bounded`], separating "valid pattern whose
/// compiled form exceeds the size cap" (the caller retries uncached at default
/// limits) from failures that must be reported to the user.
pub(crate) enum BoundedCompileError {
    /// The compiled regex exceeded the requested `delegate_size_limit`.
    TooBig,
    /// Compilation failed or was refused by the resource tracker.
    Invalid(RunError),
}

impl RePattern {
    /// Creates a compiled pattern from a Python regex source and flags.
    ///
    /// The anchored variants used by `match` and `fullmatch` compile on first use.
    ///
    /// # Errors
    ///
    /// Returns `re.PatternError` if the pattern is invalid, or `MemoryError` if compilation is over budget.
    pub fn compile(pattern: ReText, flags: u16, tracker: &ResourceTracker) -> RunResult<Self> {
        let source = re_syntax::translate(pattern.as_input(), flags, tracker)?;
        let compiled = regex_options(source.len(), flags, None, pattern.is_bytes(), tracker)?
            .build(source)
            .map_err(ExcType::re_pattern_error)?;
        Ok(Self::from_compiled(pattern, flags, None, compiled))
    }

    /// Compiles a module-cache entry with an approximate size limit per delegated
    /// regex. The anchored variants inherit the limit; empty-match retries are scan-local.
    pub(crate) fn compile_bounded(
        pattern: ReText,
        flags: u16,
        delegate_size_limit: usize,
        tracker: &ResourceTracker,
    ) -> Result<Self, BoundedCompileError> {
        let source = re_syntax::translate(pattern.as_input(), flags, tracker).map_err(BoundedCompileError::Invalid)?;
        let limit = Some(delegate_size_limit);
        let options = regex_options(source.len(), flags, limit, pattern.is_bytes(), tracker)
            .map_err(|err| BoundedCompileError::Invalid(err.into()))?;
        match options.build(source) {
            Ok(compiled) => Ok(Self::from_compiled(pattern, flags, limit, compiled)),
            Err(err) if is_size_limit_error(&err) => Err(BoundedCompileError::TooBig),
            Err(err) => Err(BoundedCompileError::Invalid(ExcType::re_pattern_error(err))),
        }
    }

    /// Copies a module-cache entry into a standalone Python pattern with its own retry cache.
    pub(crate) fn clone_for_python(&self, tracker: &ResourceTracker) -> RunResult<Self> {
        tracker.check_allocation(self.pattern.as_input().len())?;
        Ok(Self {
            compiled_nonempty: Some(OnceCell::new()),
            ..self.clone()
        })
    }

    /// True when this was compiled from exactly `(pattern, flags)`.
    ///
    /// Lets the `re` module's pattern cache confirm a slot on a hash hit without
    /// storing its own copy of the key — the compiled pattern already owns both,
    /// and duplicating the source text is what makes a cached entry expensive.
    pub(crate) fn is_compiled_from(&self, pattern: ReInput<'_>, flags: u16) -> bool {
        self.flags == flags && self.pattern.as_input() == pattern
    }

    /// Keeps the original pattern alongside the engine so it can be restored or recompiled.
    fn from_compiled(pattern: ReText, flags: u16, delegate_size_limit: Option<usize>, compiled: Regex) -> Self {
        Self {
            pattern,
            flags,
            compiled,
            compiled_match: OnceCell::new(),
            compiled_fullmatch: OnceCell::new(),
            compiled_nonempty: delegate_size_limit.is_none().then(OnceCell::new),
            delegate_size_limit,
        }
    }

    /// Returns the `\A(?:pattern)` regex for `match()`, compiling it on first use.
    ///
    /// The pattern is translated again rather than kept, since cached patterns should stay small.
    /// The wrapped pattern must fit the remaining budget at `match()` time.
    fn match_regex(&self, tracker: &ResourceTracker) -> RunResult<&Regex> {
        if let Some(regex) = self.compiled_match.get() {
            return Ok(regex);
        }
        let compiled = self.compile_anchored("", tracker)?;
        // `set` only fails on a concurrent init, impossible on the single-threaded VM.
        let _ = self.compiled_match.set(compiled);
        Ok(self.compiled_match.get().expect("cell was just initialised"))
    }

    /// Returns the `\A(?:pattern)\z` regex for `fullmatch()`, compiling on first use.
    fn fullmatch_regex(&self, tracker: &ResourceTracker) -> RunResult<&Regex> {
        if let Some(regex) = self.compiled_fullmatch.get() {
            return Ok(regex);
        }
        let compiled = self.compile_anchored("\\z", tracker)?;
        let _ = self.compiled_fullmatch.set(compiled);
        Ok(self.compiled_fullmatch.get().expect("cell was just initialised"))
    }

    /// Compiles an anchored variant with the same mode and limits as the original regex.
    fn compile_anchored(&self, suffix: &str, tracker: &ResourceTracker) -> RunResult<Regex> {
        let source = {
            let translated = re_syntax::translate(self.pattern.as_input(), self.flags, tracker)?;
            anchored_source(&translated, suffix, tracker)?
        };
        regex_options(
            source.len(),
            self.flags,
            self.delegate_size_limit,
            self.pattern.is_bytes(),
            tracker,
        )?
        .build(source)
        .map_err(ExcType::re_pattern_error)
    }

    /// Borrows a subject of the same kind as the pattern.
    pub(crate) fn subject_input<'a>(
        &self,
        value: &'a Value,
        vm: &'a VM<'_>,
        invalid_type: impl FnOnce() -> RunError,
    ) -> RunResult<ReInput<'a>> {
        let input = ReInput::from_value(value, vm).ok_or_else(invalid_type)?;
        if input.is_bytes() == self.pattern.is_bytes() {
            Ok(input)
        } else {
            Err(ExcType::re_subject_mismatch(self.pattern.is_bytes()))
        }
    }

    /// Borrows a method subject, retaining Monty's wording for other input types.
    fn method_subject<'a>(&self, subject: &'a Value, vm: &'a VM<'_>) -> RunResult<ReInput<'a>> {
        self.subject_input(subject, vm, || method_subject_error(subject, vm))
    }

    /// Finds a single match, keeping up to seven capture spans on the stack.
    fn find_match(&self, regex: &Regex, subject: &Value, text: ReInput<'_>, heap: &HeapReader<'_>) -> RunResult<Value> {
        let Some(captures) = regex.captures(&text).map_err(ExcType::re_pattern_error)? else {
            return Ok(Value::None);
        };
        let spans: SmallVec<[Option<Span>; 8]> = captures.iter().collect();
        Ok(self.build_match(&spans, subject, text.byte_offsets(), heap))
    }

    /// Builds a match from spans and keeps its original subject alive by refcount.
    fn build_match(&self, spans: &[Option<Span>], subject: &Value, byte_offsets: bool, heap: &HeapReader<'_>) -> Value {
        let m = ReMatch::from_spans(spans, subject.clone_with_heap(heap), byte_offsets, &self.compiled);
        Value::allocate(m, heap)
    }

    /// `pattern.search(string)` — find first match anywhere in the string.
    ///
    /// `subject` is the subject `Value` (stored by the match); `text` is its
    /// borrowed contents. Returns a `ReMatch` heap object, or `Value::None`.
    pub fn search(&self, subject: &Value, text: ReInput<'_>, heap: &HeapReader<'_>) -> RunResult<Value> {
        self.find_match(&self.compiled, subject, text, heap)
    }

    /// `pattern.match(string)` — match anchored at the start of the string.
    ///
    /// Uses a pre-compiled `\A(?:pattern)` regex to correctly handle alternations.
    /// For example, `match('b|ab', 'ab')` correctly matches `ab` because the
    /// anchor forces the engine to try all alternatives at position 0.
    ///
    /// Returns a `ReMatch` heap object on success, or `Value::None` if no match.
    pub fn match_start(&self, subject: &Value, text: ReInput<'_>, heap: &HeapReader<'_>) -> RunResult<Value> {
        self.find_match(self.match_regex(heap.tracker())?, subject, text, heap)
    }

    /// `pattern.fullmatch(string)` — match the entire string.
    ///
    /// Uses a pre-compiled `\A(?:pattern)\z` regex to correctly handle alternations.
    /// For example, `fullmatch('a|ab', 'ab')` correctly matches `ab` because the
    /// anchors force the engine to try all alternatives for a full-string match.
    ///
    /// Returns a `ReMatch` heap object on success, or `Value::None` if no match.
    pub fn fullmatch(&self, subject: &Value, text: ReInput<'_>, heap: &HeapReader<'_>) -> RunResult<Value> {
        self.find_match(self.fullmatch_regex(heap.tracker())?, subject, text, heap)
    }

    /// Returns matches, one capture per match, or tuples of captures, depending on the group count.
    pub fn findall(&self, text: ReInput<'_>, heap: &HeapReader<'_>) -> RunResult<Value> {
        let groups = self.compiled.captures_len() - 1;
        let mut spans = Vec::new();
        if groups == 0 {
            for span in self.matches(&text, heap.tracker()) {
                check_slice_growth(&spans, heap)?;
                spans.push(Some(span?));
            }
        } else {
            for captures in self.captures(&text, heap.tracker()) {
                for capture in captures?.iter().skip(1) {
                    check_slice_growth(&spans, heap)?;
                    spans.push(Some(capture.unwrap_or((0, 0))));
                }
            }
        }
        allocate_slices(text, &spans, groups, heap)
    }

    /// Validates the template before the subject, even for a negative count.
    pub(crate) fn sub(
        &self,
        repl: &Value,
        subject: &Value,
        count: Option<usize>,
        vm: &VM<'_>,
        invalid_subject: impl FnOnce() -> RunError,
    ) -> RunResult<Value> {
        let repl = ReInput::from_value(repl, vm).ok_or_else(|| {
            if repl.is_callable(vm) {
                ExcType::type_error("callable replacement is not yet supported in re.sub()")
            } else {
                ExcType::type_error_decoding_need_bytes(repl.py_type_name(vm))
            }
        })?;
        let heap = &*vm.heap;
        let tracker = heap.tracker();
        let replacement = Replacement::parse(repl, &self.compiled, tracker)?;
        let text = self.subject_input(subject, vm, invalid_subject)?;
        let Some(count) = count else {
            return Ok(subject.clone_with_heap(heap));
        };
        let limit = if count == 0 { usize::MAX } else { count };
        let bytes = text.as_bytes();
        let mixed = repl.is_bytes() != text.is_bytes();
        let mut output = BytesBuilder::from_existing(Vec::new(), tracker);
        let mut last_end = 0;
        let mut mixed_at = None;
        for (i, caps) in self.captures(&text, tracker).take(limit).enumerate() {
            tracker.check_time_every(i)?;
            let caps = caps?;
            let (start, end) = full_span(&caps);
            if mixed {
                check_mixed_expansion(&replacement, &caps, repl.is_bytes(), tracker)?;
                mixed_at.get_or_insert(usize::from(start != 0));
            } else {
                output.push_slice(&bytes[last_end..start])?;
                append_replacement(&replacement, &caps, bytes, &mut output, tracker)?;
            }
            last_end = end;
        }
        if let Some(index) = mixed_at {
            Err(sub_join_error(text.is_bytes(), index))
        } else if last_end == 0 && output.is_empty() {
            Ok(subject.clone_with_heap(heap))
        } else {
            output.push_slice(&bytes[last_end..])?;
            Ok(text.output_value(output.finish(), heap))
        }
    }

    /// Splits at most `maxsplit` times, retaining capture groups (`None` for unmatched groups).
    pub fn split(&self, text: ReInput<'_>, maxsplit: i64, heap: &HeapReader<'_>) -> RunResult<Value> {
        let limit = match maxsplit.cmp(&0) {
            Ordering::Less => 0,
            Ordering::Equal => usize::MAX,
            Ordering::Greater => usize::try_from(maxsplit).unwrap_or(usize::MAX),
        };
        let mut pieces = Vec::new();
        let mut push_piece = |span| -> RunResult<()> {
            check_slice_growth(&pieces, heap)?;
            pieces.push(span);
            Ok(())
        };
        let mut last_end = 0;
        if self.compiled.captures_len() == 1 {
            for span in self.matches(&text, heap.tracker()).take(limit) {
                let (start, end) = span?;
                push_piece(Some((last_end, start)))?;
                last_end = end;
            }
        } else {
            for caps in self.captures(&text, heap.tracker()).take(limit) {
                let caps = caps?;
                let (start, end) = full_span(&caps);
                push_piece(Some((last_end, start)))?;
                for group in caps.iter().skip(1) {
                    push_piece(group)?;
                }
                last_end = end;
            }
        }
        push_piece(Some((last_end, text.len())))?;
        allocate_slices(text, &pieces, 0, heap)
    }

    /// `pattern.finditer(string)` — return all matches as a list.
    ///
    /// Unlike CPython's lazy `callable_iterator`, every match is found and built when
    /// `finditer` is called, so errors are raised by the call itself, `next()` on the
    /// result raises `TypeError`, and the list can be iterated again.
    ///
    /// The scan records each match's spans in one flat buffer, so its growth checks
    /// see the whole cost, and a scan error leaves no half-built match objects behind.
    /// The build pass that follows is preflighted as a whole, since it cannot stop
    /// part way without leaking the matches it has built.
    pub fn finditer(&self, subject: &Value, text: ReInput<'_>, heap: &HeapReader<'_>) -> RunResult<Value> {
        let stride = self.compiled.captures_len();
        let mut spans = Vec::new();
        for (count, caps) in self.captures(&text, heap.tracker()).enumerate() {
            let caps = caps?;
            heap.tracker().check_time_every(count)?;
            heap.tracker()
                .check_growth(spans.len() + stride - 1, spans.capacity(), size_of::<Option<Span>>())?;
            spans.reserve(stride);
            spans.extend(caps.iter());
        }

        let count = spans.len() / stride;
        let (name_count, names_len) = self
            .compiled
            .capture_names()
            .flatten()
            .fold((0, 0), |(count, len), name| (count + 1, len + name.len()));
        let per_match = VALUE_SIZE + HEAP_ENTRY_SIZE + ReMatch::estimated_size(stride - 1, name_count, names_len);
        heap.tracker().check_allocation(count.saturating_mul(per_match))?;
        // Every match shares one refcounted subject reference, not a copy each.
        let byte_offsets = text.byte_offsets();
        let results = spans
            .chunks_exact(stride)
            .map(|spans| self.build_match(spans, subject, byte_offsets, heap))
            .collect();
        Ok(Value::allocate(List::new(results), heap))
    }

    /// Visits matches without collecting captures.
    fn matches<'a>(
        &'a self,
        text: &'a ReInput<'a>,
        tracker: &'a ResourceTracker,
    ) -> impl Iterator<Item = RunResult<Span>> + 'a {
        self.scan(text, tracker, |regex, input| regex.find_input(input), |span| *span)
    }

    /// Visits captures with Python's empty-match progression.
    fn captures<'a>(
        &'a self,
        text: &'a ReInput<'a>,
        tracker: &'a ResourceTracker,
    ) -> impl Iterator<Item = RunResult<ReCaptures<'a>>> + 'a {
        self.scan(text, tracker, Regex::captures_input, full_span)
    }

    /// After an empty match, retry a non-empty match at the same position before advancing.
    fn scan<'a, T: 'a>(
        &'a self,
        text: &'a ReInput<'a>,
        tracker: &'a ResourceTracker,
        search: impl Fn(&Regex, RegexInput<'a, ReInput<'a>>) -> Result<Option<T>, RegexError> + 'a,
        span: impl Fn(&T) -> Span + 'a,
    ) -> impl Iterator<Item = RunResult<T>> + 'a {
        let mut pos = 0;
        let mut after_empty = false;
        let mut nonempty = None;
        iter::from_fn(move || {
            let mut next = || -> RunResult<Option<T>> {
                while pos <= text.len() {
                    let input = RegexInput::new(text).from_pos(pos);
                    let found = if after_empty {
                        if pos == text.len() {
                            return Ok(None);
                        }
                        after_empty = false;
                        if nonempty.is_none() {
                            tracker.check_time()?;
                            nonempty = Some(self.nonempty_regex(tracker)?);
                        }
                        let found = if let Some(Some(regex)) = &nonempty {
                            // A failed retry can still scan the entire remaining suffix.
                            tracker.check_time()?;
                            let found = search(regex, input.anchored(true));
                            tracker.check_time()?;
                            found.map_err(ExcType::re_pattern_error)?
                        } else {
                            None
                        };
                        if found.is_none() {
                            pos = text.advance_position(pos);
                            continue;
                        }
                        found
                    } else {
                        search(&self.compiled, input).map_err(ExcType::re_pattern_error)?
                    };
                    return Ok(found.inspect(|found| {
                        let (start, end) = span(found);
                        pos = end;
                        after_empty = start == end;
                    }));
                }
                Ok(None)
            };
            next().transpose()
        })
    }

    /// Standalone patterns retain their retry across scans; module-cache entries do not.
    fn nonempty_regex(&self, tracker: &ResourceTracker) -> RunResult<Option<Rc<Regex>>> {
        let cache = self.compiled_nonempty.as_ref();
        if let Some(regex) = cache.and_then(OnceCell::get) {
            return Ok(regex.clone());
        }
        let regex = self.compile_nonempty(tracker)?.map(Rc::new);
        if let Some(cache) = cache {
            cache.get_or_init(|| regex.clone());
        }
        Ok(regex)
    }

    /// A pattern that can only match empty needs no retry engine.
    fn compile_nonempty(&self, tracker: &ResourceTracker) -> RunResult<Option<Regex>> {
        let source = re_syntax::translate(self.pattern.as_input(), self.flags, tracker)?;
        match regex_options(source.len(), self.flags, None, self.pattern.is_bytes(), tracker)?
            .find_not_empty(true)
            .build(source)
        {
            Ok(regex) => Ok(Some(regex)),
            Err(RegexError::CompileError(err)) if matches!(*err, CompileError::PatternCanNeverMatch) => Ok(None),
            Err(err) => Err(ExcType::re_pattern_error(err)),
        }
    }
}

/// The full match of a successful capture search.
fn full_span(caps: &ReCaptures<'_>) -> Span {
    caps.get(0).expect("capture group 0 always exists")
}

fn method_subject_error(subject: &Value, vm: &VM<'_>) -> RunError {
    ExcType::type_error(format!("expected string, not {}", subject.py_type_name(vm)))
}

/// Preflights the span buffer's growth while scanning, before the output list exists.
fn check_slice_growth(spans: &Vec<Option<Span>>, heap: &HeapReader<'_>) -> RunResult<()> {
    heap.tracker().check_time_every(spans.len())?;
    Ok(heap
        .tracker()
        .check_growth(spans.len(), spans.capacity(), size_of::<Option<Span>>())?)
}

/// Preflights the list, any tuple rows, and the copied payloads before allocating Python values.
fn allocate_slices(
    text: ReInput<'_>,
    spans: &[Option<Span>],
    groups: usize,
    heap: &HeapReader<'_>,
) -> RunResult<Value> {
    let mut size = spans.len().saturating_mul(VALUE_SIZE);
    if groups > 1 {
        size = size.saturating_add((spans.len() / groups).saturating_mul(HEAP_ENTRY_SIZE + VALUE_SIZE));
    }
    for &(start, end) in spans.iter().flatten() {
        let len = end - start;
        if text.is_bytes() || len > InlineStr::CAPACITY {
            size = size.saturating_add(HEAP_ENTRY_SIZE).saturating_add(len);
        }
    }
    heap.tracker().check_allocation(size)?;
    let copy = |span: &Option<Span>| span.map_or(Value::None, |(start, end)| text.slice(start, end).copy_value(heap));
    let results = if groups > 1 {
        spans
            .chunks_exact(groups)
            .map(|row| {
                let values: TupleVec = row.iter().map(copy).collect();
                allocate_tuple(values, heap)
            })
            .collect()
    } else {
        spans.iter().map(copy).collect()
    };
    Ok(Value::allocate(List::new(results), heap))
}

/// Writes cooked literals and matched groups in template order.
fn append_replacement(
    replacement: &Replacement<'_>,
    caps: &ReCaptures<'_>,
    subject: &[u8],
    output: &mut BytesBuilder<'_>,
    tracker: &ResourceTracker,
) -> RunResult<()> {
    let mut start = 0;
    for (i, &(end, group)) in replacement.groups.iter().enumerate() {
        tracker.check_time_every(i)?;
        output.push_slice(&replacement.literals[start..end])?;
        if let Some((start, end)) = caps.get(group) {
            output.push_slice(&subject[start..end])?;
        }
        start = end;
    }
    Ok(output.push_slice(&replacement.literals[start..])?)
}

/// A mixed template's inner join starts with a literal (even when empty), then skips
/// unmatched captures and empty intervening literals, as in [CPython's `expand_template`].
///
/// [CPython's `expand_template`]: https://github.com/python/cpython/blob/b703b2c5e704341d61e367b9b940b77ed11dded0/Modules/_sre/sre.c#L3024-L3075
fn check_mixed_expansion(
    replacement: &Replacement<'_>,
    caps: &ReCaptures<'_>,
    bytes: bool,
    tracker: &ResourceTracker,
) -> RunResult<()> {
    let mut index = 1;
    let mut last = None;
    for (i, &(offset, group)) in replacement.groups.iter().enumerate() {
        tracker.check_time_every(i)?;
        if last.is_some_and(|start| start != offset) {
            index += 1;
        }
        if caps.get(group).is_some() {
            return Err(sub_join_error(bytes, index));
        }
        last = Some(offset);
    }
    Ok(())
}

fn sub_join_error(bytes: bool, index: usize) -> RunError {
    if bytes {
        ExcType::type_error_bytes_join_item(index, "str")
    } else {
        ExcType::type_error_join_item(index, "bytes")
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, RePattern> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::RePattern.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<RePattern>(vm.heap) else {
            return Ok(None);
        };
        Ok(Some(self.get(vm.heap) == other.get(vm.heap)))
    }

    fn py_bool(&self, _vm: &mut VM<'h>) -> RunResult<bool> {
        // Pattern objects are always truthy (matching CPython).
        Ok(true)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let this = self.get(vm.heap);
        write!(f, "re.compile(")?;
        this.pattern.as_input().repr_fmt(f)?;
        if this.flags != 0 {
            let mut flag_parts = SmallVec::<[&'static str; 5]>::new();
            if this.flags & IGNORECASE != 0 {
                flag_parts.push("re.IGNORECASE");
            }
            if this.flags & MULTILINE != 0 {
                flag_parts.push("re.MULTILINE");
            }
            if this.flags & DOTALL != 0 {
                flag_parts.push("re.DOTALL");
            }
            if this.flags & VERBOSE != 0 {
                flag_parts.push("re.VERBOSE");
            }
            if this.flags & ASCII != 0 {
                flag_parts.push("re.ASCII");
            }
            write!(f, ", {}", flag_parts.join("|"))?;
        }
        Ok(write!(f, ")")?)
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        match attr.static_string(vm) {
            Some(StaticStrings::PatternAttr) => {
                let v = self.get(vm.heap).pattern.as_input().to_value(vm.heap)?;
                Ok(Some(CallResult::Value(v)))
            }
            Some(StaticStrings::Flags) => Ok(Some(CallResult::Value(Value::Int(i64::from(self.get(vm.heap).flags))))),
            _ => Ok(None),
        }
    }
}

impl HeapItem for RePattern {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // No heap references — all data is owned.
    }
}

/// Argument shape for `Pattern.sub(repl, string, count=0)`.
///
/// `string` uses `static_string = "StringAttr"` because `StringAttr` is the
/// `StaticStrings` entry that interns `"string"` (the bare `String` variant
/// is taken by the `re.Pattern.string` attribute name in CPython's class
/// hierarchy).
#[derive(FromArgs)]
#[from_args(name = "sub", style = c_named, at_most_total)]
struct PatternSubArgs {
    repl: Value,
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default)]
    count: Option<Value>,
}

/// Argument shape for `Pattern.split(string, maxsplit=0)`.
///
/// See `PatternSubArgs` for why `string` uses `static_string`.
#[derive(FromArgs)]
#[from_args(name = "split", style = c_named, at_most_total)]
struct PatternSplitArgs {
    #[from_args(static_string = "StringAttr")]
    string: Value,
    #[from_args(default)]
    maxsplit: Option<Value>,
}

/// Extracts a `maxsplit` value from an optional `Value` for [`RePattern::split`].
///
/// Returns 0 (split all) if not provided; negatives pass through — the split
/// loop then runs zero times, matching CPython. Non-ints get CPython's
/// argument-clinic message. Shared by `Pattern.split` and module-level
/// `re.split`.
pub(crate) fn extract_maxsplit(val: Option<Value>, vm: &mut VM<'_>) -> RunResult<i64> {
    match val {
        None => Ok(0),
        Some(Value::Int(n)) => Ok(n),
        Some(Value::Bool(b)) => Ok(i64::from(b)),
        Some(other) => {
            let t = other.py_type_name(vm);
            other.drop_with(vm);

            Err(ExcType::type_error(format!(
                "'{t}' object cannot be interpreted as an integer"
            )))
        }
    }
}

/// Extracts a `count` value from an optional `Value` for [`RePattern::sub`].
///
/// Returns `Ok(None)` for a negative count, which callers turn into "return
/// the subject unchanged" (CPython's match loop runs zero times there).
/// Non-ints get CPython's argument-clinic message. Shared by `Pattern.sub`
/// and module-level `re.sub`.
pub(crate) fn extract_count(val: Option<Value>, vm: &mut VM<'_>) -> RunResult<Option<usize>> {
    match val {
        None => Ok(Some(0)),
        // Saturate rather than `as`-cast: on 32-bit targets (wasm) a count
        // above usize::MAX would otherwise truncate — e.g. 2**32 to 0, which
        // means "replace all" instead of an unreachably large cap.
        Some(Value::Int(n)) if n >= 0 => Ok(Some(usize::try_from(n).unwrap_or(usize::MAX))),
        Some(Value::Bool(b)) => Ok(Some(usize::from(b))),
        Some(Value::Int(_)) => Ok(None),
        Some(other) => {
            let t = other.py_type_name(vm);
            other.drop_with(vm);

            Err(ExcType::type_error(format!(
                "'{t}' object cannot be interpreted as an integer"
            )))
        }
    }
}

/// Returns `\A(?:pattern)` followed by `suffix`: the anchored source for `match()` and `fullmatch()`.
///
/// A `(?x)` pattern can end in a `#` comment, which runs to the next line break and would hide the closing `)`.
/// So the group closes on a new line.
/// If VERBOSE is off at the end of the pattern, the `(?x)` before the line break makes it whitespace, not a literal.
/// The group's `)` ends that flag, so it does not apply to `suffix`.
fn anchored_source(pattern: &str, suffix: &str, tracker: &ResourceTracker) -> RunResult<String> {
    const PREFIX: &str = "\\A(?:";
    const CLOSE: &str = "(?x)\n)";
    let len = pattern.len().saturating_add(PREFIX.len() + CLOSE.len() + suffix.len());
    let mut source = StringBuilder::with_capacity(len, tracker)?;
    source.push_str(PREFIX)?;
    source.push_str(pattern)?;
    source.push_str(CLOSE)?;
    source.push_str(suffix)?;
    source.finish_raw()
}

/// Preflights the parser's working memory and configures the engine for the translated source.
fn regex_options(
    source_len: usize,
    flags: u16,
    delegate_size_limit: Option<usize>,
    is_bytes: bool,
    tracker: &ResourceTracker,
) -> Result<RegexOptionsBuilder, ResourceError> {
    // Dense patterns can create one expression per source byte before engine size limits apply.
    // Allow for geometric growth of the parser's concatenation and alternation vectors.
    let ast_bytes = source_len.saturating_add(1).saturating_mul(2 * size_of::<Expr>());
    tracker.check_allocation(ast_bytes)?;

    let mut builder = RegexOptionsBuilder::new();
    builder
        .case_insensitive(flags & IGNORECASE != 0)
        .multi_line(flags & MULTILINE != 0)
        .dot_matches_new_line(flags & DOTALL != 0)
        .max_prog_size(MAX_PROG_SIZE);
    // `re.ASCII` has no effect on str patterns; bytes patterns are always ASCII-mode.
    if is_bytes {
        builder.bytes_mode(BytesMode::Ascii);
    }
    if let Some(limit) = delegate_size_limit {
        builder.delegate_size_limit(limit);
    }
    Ok(builder)
}

/// Cap on the backtracking VM's instructions; translated patterns grow it only linearly with their length.
const MAX_PROG_SIZE: usize = 1_000_000;

/// True when `err` is the delegated engine's exceeded-size-limit error: the
/// pattern is valid, its compiled form just doesn't fit the requested cap.
fn is_size_limit_error(err: &RegexError) -> bool {
    match err {
        RegexError::CompileError(compile_error) => match &**compile_error {
            CompileError::InnerError(inner) => inner.size_limit().is_some(),
            _ => false,
        },
        _ => false,
    }
}

impl Serialize for RePattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The regex is recompiled on deserialize.
        (&self.pattern, self.flags).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RePattern {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (pattern, flags): (ReText, u16) = Deserialize::deserialize(deserializer)?;
        Self::compile(pattern, flags, &ResourceTracker::default()).map_err(|e| de::Error::custom(format!("{e:?}")))
    }
}

pub(crate) struct PyRePatternImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyRePatternImpl {
    type Receiver = HeapRead<'heap, RePattern>;

    #[pymethod(Search)]
    fn search<'h>(value: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let arg = args.get_one_arg("Pattern.search", vm.heap)?;
        defer_drop!(arg, vm);
        let pattern = value.get(vm.heap);
        pattern.search(arg, pattern.method_subject(arg, vm)?, vm.heap)
    }

    #[pymethod(Match)]
    fn r#match<'h>(value: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let arg = args.get_one_arg("Pattern.match", vm.heap)?;
        defer_drop!(arg, vm);
        let pattern = value.get(vm.heap);
        pattern.match_start(arg, pattern.method_subject(arg, vm)?, vm.heap)
    }

    #[pymethod(Fullmatch)]
    fn fullmatch<'h>(value: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let arg = args.get_one_arg("Pattern.fullmatch", vm.heap)?;
        defer_drop!(arg, vm);
        let pattern = value.get(vm.heap);
        pattern.fullmatch(arg, pattern.method_subject(arg, vm)?, vm.heap)
    }

    #[pymethod(Findall)]
    fn findall<'h>(value: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let arg = args.get_one_arg("Pattern.findall", vm.heap)?;
        defer_drop!(arg, vm);
        let pattern = value.get(vm.heap);
        pattern.findall(pattern.method_subject(arg, vm)?, vm.heap)
    }

    /// Handles `pattern.sub(repl, string, count=0)` argument extraction and dispatch.
    ///
    /// Supports `count` as either positional or keyword argument.
    #[pymethod(Sub)]
    fn sub<'h>(pattern: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let PatternSubArgs {
            repl: repl_val,
            string: string_val,
            count: count_val,
        } = PatternSubArgs::from_args(args, vm)?;
        defer_drop!(repl_val, vm);
        defer_drop!(string_val, vm);

        let count = extract_count(count_val, vm)?;
        pattern
            .get(vm.heap)
            .sub(repl_val, string_val, count, vm, || method_subject_error(string_val, vm))
    }

    /// Handles `pattern.split(string, maxsplit=0)` argument extraction and dispatch.
    ///
    /// Supports `maxsplit` as either positional or keyword argument.
    #[pymethod(Split)]
    fn split<'h>(pattern: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let PatternSplitArgs {
            string: string_val,
            maxsplit: maxsplit_val,
        } = PatternSplitArgs::from_args(args, vm)?;
        defer_drop!(string_val, vm);

        let maxsplit = extract_maxsplit(maxsplit_val, vm)?;
        let pattern = pattern.get(vm.heap);
        pattern.split(pattern.method_subject(string_val, vm)?, maxsplit, vm.heap)
    }

    #[pymethod(Finditer)]
    fn finditer<'h>(value: &HeapRead<'h, RePattern>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let arg = args.get_one_arg("Pattern.finditer", vm.heap)?;
        defer_drop!(arg, vm);
        let pattern = value.get(vm.heap);
        pattern.finditer(arg, pattern.method_subject(arg, vm)?, vm.heap)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/re_pattern.rs"]
mod tests;
