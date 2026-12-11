//! Regex match result type for the `re` module.
//!
//! Match objects keep capture spans into the original, immutable subject.

use std::{borrow::Cow, cell::OnceCell, cmp::Ordering, fmt::Write};

use monty_macros::pyattrs;
use smallvec::smallvec;

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, HeapId, HeapItem, HeapObjectRead, HeapRead, HeapReader},
    intern::StaticStrings,
    py_attrs::PyAttrs,
    string_builder::BytesBuilder,
    types::{
        Dict, LazyHeapSet, PyTrait, Tuple, Type, TypeRef,
        re_pattern::{append_replacement, check_mixed_expansion},
        re_syntax::{CaptureGroups, Replacement},
        re_text::ReInput,
        str::PyStr,
    },
    value::Value,
};

/// A regex match result, storing captured groups and positions.
///
/// The subject (`.string`) is shared across matches. Partial captures are copied
/// only when requested as Python values.
///
/// The `.re` attribute (reference back to the pattern) is intentionally omitted
/// to avoid circular references between Match and Pattern objects.
///
/// # Position semantics
///
/// Offsets are stored as byte offsets (what the `regex` crate produces) and
/// converted to the character offsets CPython reports lazily, only when
/// `.start()`/`.end()`/`.span()`/`repr` read them; the full match's conversion
/// is memoized (`char_span`). Bytes and ASCII text need no conversion.
///
/// # Group Indexing
///
/// Group 0 is the full match, groups 1..N are capture groups.
/// Both integer and named group access are supported — named groups are looked
/// up via the `named_groups` mapping.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReMatch {
    // Older dumps also store `full_match` and `groups`; the subject and spans suffice.
    /// Start byte position of the full match in the subject.
    start: usize,
    /// End byte position of the full match in the subject.
    end: usize,
    /// Span byte positions per captured group (index 0 = group 1). `None` for unmatched optional groups.
    group_spans: Vec<Option<(usize, usize)>>,
    /// Named groups: maps group name → 1-based group index.
    named_groups: Vec<(String, usize)>,
    /// The searched subject (the `.string` attribute), held as a refcounted heap
    /// reference so every match from one `finditer` shares one copy — tracked
    /// once, not per match.
    subject: Value,
    /// Whether Python positions equal byte offsets (bytes or ASCII text).
    #[serde(rename = "all_ascii")]
    byte_offsets: bool,
    /// Char-offset `(start, end)` of the full match, computed lazily by
    /// [`ReMatch::char_span`]. A pure cache — skipped by serde, rebuilt on demand.
    #[serde(skip)]
    char_span: OnceCell<(i64, i64)>,
}

impl ReMatch {
    /// Creates a `ReMatch` from the byte spans of one match: `spans[0]` is the full
    /// match, then one entry per capture group (`None` if it took no part).
    ///
    /// The caller transfers one owned reference to `subject`; `regex` supplies the named groups.
    pub fn from_spans(
        spans: &[Option<(usize, usize)>],
        subject: Value,
        byte_offsets: bool,
        regex: &fancy_regex::Regex,
    ) -> Self {
        let (start, end) = spans[0].expect("group 0 always exists on a successful match");
        let group_spans = spans[1..].to_vec();

        // Extract named group name→index mappings from the regex, sized exactly as
        // `estimated_size` charges: `filter_map` would `collect` into at least 4 slots.
        let mut named_groups = Vec::with_capacity(regex.capture_names().flatten().count());
        named_groups.extend(
            regex
                .capture_names()
                .enumerate()
                .filter_map(|(idx, name)| name.map(|name| (name.to_owned(), idx))),
        );

        Self {
            start,
            end,
            group_spans,
            named_groups,
            subject,
            byte_offsets,
            char_span: OnceCell::new(),
        }
    }

    /// Estimates the bytes [`from_spans`](Self::from_spans) allocates for one match
    /// with `group_count` groups and `names_len` bytes of group names over `name_count`
    /// names, excluding its heap slot.
    ///
    /// `finditer` sums this over every match to preflight the pass that builds them.
    pub fn estimated_size(group_count: usize, name_count: usize, names_len: usize) -> usize {
        size_of::<Self>()
            + group_count * size_of::<Option<(usize, usize)>>()
            + name_count * size_of::<(String, usize)>()
            + names_len
    }

    /// The subject `Value` this match keeps alive (its `.string`). Lets the heap
    /// walkers in `heap.rs` follow and release the shared subject reference.
    pub(crate) fn subject_ref(&self) -> &Value {
        &self.subject
    }

    fn subject_input<'a>(&'a self, vm: &'a VM<'_>) -> ReInput<'a> {
        ReInput::from_value(&self.subject, vm).expect("match subject is str or bytes")
    }

    /// The `(start, end)` char offsets of the full match — what `.start()`,
    /// `.end()`, `.span()`, and `repr` report. Memoized: a non-ASCII subject is
    /// scanned once (only up to the match end) on first access, O(1) after.
    fn char_span(&self, vm: &VM<'_>) -> (i64, i64) {
        *self.char_span.get_or_init(|| {
            let (start, end) = if self.byte_offsets {
                (self.start, self.end)
            } else {
                let text = self.subject.try_as_str(vm).expect("subject is always a str");
                let start = byte_to_char_offset(text, self.start);
                // Count only the matched slice for `end` instead of rescanning from zero.
                (start, start + text[self.start..self.end].chars().count())
            };
            (position_i64(start), position_i64(end))
        })
    }

    /// Converts a stored byte offset into the subject to the Unicode character
    /// offset CPython reports — used for capture-group positions (the full
    /// match's span goes through the memoized [`ReMatch::char_span`] instead).
    /// Bytes and ASCII text need no conversion; otherwise the subject text is read
    /// back from the heap for a forward scan.
    fn char_offset(&self, byte_offset: usize, vm: &VM<'_>) -> i64 {
        let char_offset = if self.byte_offsets {
            byte_offset
        } else {
            let text = self.subject.try_as_str(vm).expect("subject is always a str");
            byte_to_char_offset(text, byte_offset)
        };
        position_i64(char_offset)
    }

    /// A capture spanning the entire subject can return the original immutable value.
    fn capture_value(
        &self,
        subject: ReInput<'_>,
        (start, end): (usize, usize),
        heap: &HeapReader<'_>,
    ) -> RunResult<Value> {
        if start == 0 && end == subject.len() {
            Ok(self.subject.clone_with_heap(heap))
        } else {
            subject.slice(start, end).to_value(heap)
        }
    }

    /// Returns the match for a given group number.
    ///
    /// Group 0 is the full match, groups 1..N are capture groups.
    /// Returns `Value::None` for unmatched optional groups.
    /// Raises `IndexError` for invalid group numbers.
    fn get_group(&self, n: i64, vm: &VM<'_>) -> RunResult<Value> {
        let span = match n.cmp(&0) {
            Ordering::Equal => Some((self.start, self.end)),
            Ordering::Less => return Err(ExcType::re_match_group_index_error()),
            Ordering::Greater => *self
                .group_spans
                .get(group_index(n))
                .ok_or_else(ExcType::re_match_group_index_error)?,
        };
        match span {
            Some(span) => self.capture_value(self.subject_input(vm), span, vm.heap),
            None => Ok(Value::None),
        }
    }

    /// Returns the match for a named group, raising `IndexError` if the name is not found.
    fn get_group_by_name(&self, name: &str, vm: &VM<'_>) -> RunResult<Value> {
        self.get_group(self.group_number(name)?, vm)
    }

    /// Returns the number of a named group, raising `IndexError` if the name is not found.
    fn group_number(&self, name: &str) -> RunResult<i64> {
        for (group_name, idx) in &self.named_groups {
            if group_name == name {
                #[expect(clippy::cast_possible_wrap, reason = "group indices are always small")]
                return Ok(*idx as i64);
            }
        }
        Err(ExcType::re_match_group_index_error())
    }
}

impl<'h> HeapRead<'h, ReMatch> {
    /// Returns a dict mapping named group names to their matched strings.
    ///
    /// Groups that didn't participate in the match have the `default` value
    /// (typically `None`).
    fn get_groupdict(&self, default: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let mut pairs_guard = DropGuard::new(Vec::with_capacity(self.get(vm.heap).named_groups.len()), vm);
        let (pairs, vm) = pairs_guard.as_parts_mut();
        let this = self.get(vm.heap);
        let subject = this.subject_input(vm);
        for (name, idx) in &this.named_groups {
            let group = idx.checked_sub(1).and_then(|index| this.group_spans.get(index));
            let value = match group {
                Some(Some(span)) => this.capture_value(subject, *span, vm.heap)?,
                _ => default.clone_with_heap(vm),
            };
            let key = Value::from_str(name.as_str(), vm.heap);
            pairs.push((key, value));
        }
        let (pairs, vm) = pairs_guard.into_parts();
        Dict::allocate_from_pairs(pairs, vm)
    }

    /// Returns all captures, with `default` for unmatched groups.
    fn get_groups(&self, default: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let mut elements_guard = DropGuard::new(smallvec![], vm);
        let (elements, vm) = elements_guard.as_parts_mut();
        let this = self.get(vm.heap);
        let subject = this.subject_input(vm);
        for &span in &this.group_spans {
            elements.push(match span {
                Some(span) => this.capture_value(subject, span, vm.heap)?,
                None => default.clone_with_heap(vm),
            });
        }
        let (elements, vm) = elements_guard.into_parts();
        Ok(Tuple::allocate(elements, vm.heap))
    }
}

impl ReMatch {
    /// Returns the start character position for a given group.
    ///
    /// Group 0 is the full match. Returns -1 for unmatched optional groups
    fn get_start(&self, n: i64, vm: &VM<'_>) -> RunResult<Value> {
        match n.cmp(&0) {
            Ordering::Equal => Ok(Value::Int(self.char_span(vm).0)),
            Ordering::Less => Err(ExcType::re_match_group_index_error()),
            Ordering::Greater => {
                let idx = group_index(n);
                if idx >= self.group_spans.len() {
                    return Err(ExcType::re_match_group_index_error());
                }
                match &self.group_spans[idx] {
                    Some((s, _)) => Ok(Value::Int(self.char_offset(*s, vm))),
                    None => Ok(Value::Int(-1)),
                }
            }
        }
    }

    /// Returns the end character position for a given group.
    ///
    /// Group 0 is the full match. Returns -1 for unmatched optional groups
    fn get_end(&self, n: i64, vm: &VM<'_>) -> RunResult<Value> {
        match n.cmp(&0) {
            Ordering::Equal => Ok(Value::Int(self.char_span(vm).1)),
            Ordering::Less => Err(ExcType::re_match_group_index_error()),
            Ordering::Greater => {
                let idx = group_index(n);
                if idx >= self.group_spans.len() {
                    return Err(ExcType::re_match_group_index_error());
                }
                match &self.group_spans[idx] {
                    Some((_, e)) => Ok(Value::Int(self.char_offset(*e, vm))),
                    None => Ok(Value::Int(-1)),
                }
            }
        }
    }

    /// Returns the raw byte span of capture `group` (0 for the full match, 1..=N for groups).
    fn group_span(&self, group: usize) -> Option<(usize, usize)> {
        if group == 0 {
            Some((self.start, self.end))
        } else {
            self.group_spans.get(group - 1).copied().flatten()
        }
    }

    /// Expands a replacement template against this match's captures, matching `re.Match.expand`.
    fn expand(&self, template: &Value, vm: &VM<'_>) -> RunResult<Value> {
        let template_input = ReInput::from_value(template, vm)
            .ok_or_else(|| ExcType::type_error_decoding_need_bytes(template.py_type_name(vm)))?;
        let heap = &*vm.heap;
        let tracker = heap.tracker();
        let groups = CaptureGroups::Match {
            captures_len: self.group_spans.len() + 1,
            named_groups: &self.named_groups,
        };
        let replacement = Replacement::parse(template_input, groups, tracker)?;
        if replacement.groups.is_empty() && matches!(replacement.literals, Cow::Borrowed(_)) {
            return Ok(template.clone_with_heap(heap));
        }
        let subject = self.subject_input(vm);
        if template_input.is_bytes() != subject.is_bytes() {
            check_mixed_expansion(&replacement, |g| self.group_span(g), template_input.is_bytes(), tracker)?;
        }
        let mut output = BytesBuilder::from_existing(Vec::new(), tracker);
        append_replacement(
            &replacement,
            |g| self.group_span(g),
            subject.as_bytes(),
            &mut output,
            tracker,
        )?;
        Ok(template_input.output_value(output.finish(), heap))
    }

    /// Returns a `(start, end)` tuple for a given group.
    ///
    /// Group 0 is the full match. Returns `(-1, -1)` for unmatched optional groups
    fn get_span(&self, n: i64, vm: &VM<'_>) -> RunResult<Value> {
        match n.cmp(&0) {
            Ordering::Equal => {
                let (start, end) = self.char_span(vm);
                Ok(Tuple::two([Value::Int(start), Value::Int(end)], vm.heap))
            }
            Ordering::Less => Err(ExcType::re_match_group_index_error()),
            Ordering::Greater => {
                let idx = group_index(n);
                if idx >= self.group_spans.len() {
                    return Err(ExcType::re_match_group_index_error());
                }
                let (s, e) = match &self.group_spans[idx] {
                    Some((s, e)) => (self.char_offset(*s, vm), self.char_offset(*e, vm)),
                    None => (-1, -1),
                };
                Ok(Tuple::two([Value::Int(s), Value::Int(e)], vm.heap))
            }
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, ReMatch> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::ReMatch.into()
    }

    fn py_eq_impl(&self, _other: &Value, _vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // Match objects use identity equality (handled before the heap read).
        Ok(None)
    }

    fn py_bool(&self, _vm: &mut VM<'h>) -> RunResult<bool> {
        // Match objects are always truthy
        Ok(true)
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let m = self.get(vm.heap);
        let (start, end) = m.char_span(vm);
        write!(f, "<re.Match object; span=({start}, {end}), match=")?;
        m.subject_input(vm).slice(m.start, m.end).repr_fmt(f)?;
        Ok(f.write_char('>')?)
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        match attr.static_string(vm) {
            Some(StaticStrings::StringAttr) => {
                // Hand back the same subject object (CPython's `m.string is s`),
                // bumping its refcount rather than allocating a fresh copy.
                let v = self.get(vm.heap).subject.clone_with_heap(vm);
                Ok(Some(CallResult::Value(v)))
            }
            _ => Ok(None),
        }
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        match key {
            Value::Int(n) => self.get(vm.heap).get_group(*n, vm),
            Value::Bool(b) => self.get(vm.heap).get_group(i64::from(*b), vm),
            _ => match key.as_str(vm) {
                Some(name) => self.get(vm.heap).get_group_by_name(name, vm),
                None => Err(ExcType::re_match_group_index_error()),
            },
        }
    }
}

impl HeapItem for ReMatch {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        // Release the shared subject reference (no-op for an interned subject).
        // `dec_ref_forget` neutralises the `Ref` so the struct's own `Drop`
        // does not trip the `memory-model-checks` leak assertion.
        if let Value::Ref(id) = &mut self.subject {
            stack.push(*id);
            #[cfg(feature = "memory-model-checks")]
            self.subject.dec_ref_forget();
        }
    }
}

/// Resolves a single group argument — integer, bool, or string (named group).
fn resolve_group_arg(m: &ReMatch, val: &Value, vm: &VM<'_>) -> RunResult<Value> {
    match val {
        Value::Int(n) => m.get_group(*n, vm),
        Value::Bool(b) => m.get_group(i64::from(*b), vm),
        _ => match val.as_str(vm) {
            Some(name) => m.get_group_by_name(name, vm),
            None => Err(ExcType::re_match_group_index_error()),
        },
    }
}

/// Extracts the optional group argument of `start`, `end` and `span` as a group number.
///
/// The group is a number or a named group's name, and defaults to 0, the whole match.
fn extract_optional_group_arg<'h>(
    m: &HeapRead<'h, ReMatch>,
    args: ArgValues,
    name: &str,
    vm: &mut VM<'h>,
) -> RunResult<i64> {
    let Some(group) = args.get_zero_one_arg(name, vm.heap)? else {
        return Ok(0);
    };
    defer_drop!(group, vm);
    match group {
        Value::Int(n) => Ok(*n),
        // CPython treats bool as int subclass: True=1, False=0.
        Value::Bool(b) => Ok(i64::from(*b)),
        _ => match group.as_str(vm) {
            Some(group_name) => m.get(vm.heap).group_number(group_name),
            None => Err(ExcType::re_match_group_index_error()),
        },
    }
}

/// Converts a byte offset in a UTF-8 string to a character (code point) offset.
///
/// The Rust `regex` crate operates on byte offsets, but Python's `re` module
/// returns character positions. For ASCII-only strings, these are identical.
/// For multi-byte UTF-8 characters, this counts actual code points up to the
/// byte position.
fn byte_to_char_offset(s: &str, byte_offset: usize) -> usize {
    s[..byte_offset].chars().count()
}

/// Converts a position to the `i64` Python-facing APIs report, saturating on
/// the (practically impossible) overflow rather than wrapping negative.
fn position_i64(offset: usize) -> i64 {
    i64::try_from(offset).unwrap_or(i64::MAX)
}

/// Converts a positive group number (1-based) to a 0-based index.
///
/// The caller must ensure `n > 0`.
#[expect(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    reason = "n is always positive (checked by caller via match on Ordering::Greater)"
)]
fn group_index(n: i64) -> usize {
    (n - 1) as usize
}

/// Argument shape for `re.Match.expand(template)`.
#[derive(FromArgs)]
#[from_args(name = "expand", style = c_named, at_most_total)]
struct ExpandArgs {
    template: Value,
}

/// Argument shape for `re.Match.groups(default=None)` — one optional
/// pos-or-keyword `default` value used to fill groups that didn't match.
#[derive(FromArgs)]
#[from_args(name = "groups", at_most_total)]
struct GroupsArgs {
    #[from_args(default)]
    default: Option<Value>,
}

/// Argument shape for `re.Match.groupdict(default=None)`, as for [`GroupsArgs`].
#[derive(FromArgs)]
#[from_args(name = "groupdict", at_most_total)]
struct GroupdictArgs {
    #[from_args(default)]
    default: Option<Value>,
}

pub(crate) struct PyReMatchImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyReMatchImpl {
    type Receiver = HeapRead<'heap, ReMatch>;

    /// Handles `m.group(...)` calls, supporting zero, one, or multiple arguments.
    ///
    /// - `m.group()` → equivalent to `m.group(0)`, returns full match string
    /// - `m.group(n)` → returns the nth group (integer or named string)
    /// - `m.group(n1, n2, ...)` → returns a tuple of groups
    #[pymethod(Group)]
    fn group<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        match args {
            ArgValues::Empty => m.get(vm.heap).get_group(0, vm),
            ArgValues::One(v) => {
                let result = resolve_group_arg(m.get(vm.heap), &v, vm);
                v.drop_with(vm);
                result
            }
            other => {
                let pos = other.into_pos_only("re.Match.group", vm.heap)?;
                defer_drop_mut!(pos, vm);
                let mut elements_guard = DropGuard::new(smallvec::smallvec![], vm);
                let (elements, vm) = elements_guard.as_parts_mut();
                for val in pos.as_slice() {
                    elements.push(resolve_group_arg(m.get(vm.heap), val, vm)?);
                }
                let (elements, vm) = elements_guard.into_parts();
                Ok(Tuple::allocate(elements, vm.heap))
            }
        }
    }

    #[pymethod(Groups)]
    fn groups<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let GroupsArgs { default } = GroupsArgs::from_args(args, vm)?;
        let default = default.unwrap_or(Value::None);
        defer_drop!(default, vm);
        m.get_groups(default, vm)
    }

    #[pymethod(Groupdict)]
    fn groupdict<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let GroupdictArgs { default } = GroupdictArgs::from_args(args, vm)?;
        let default = default.unwrap_or(Value::None);
        defer_drop!(default, vm);
        m.get_groupdict(default, vm)
    }

    #[pymethod(Start)]
    fn start<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let n = extract_optional_group_arg(m, args, "re.Match.start", vm)?;
        m.get(vm.heap).get_start(n, vm)
    }

    #[pymethod(End)]
    fn end<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let n = extract_optional_group_arg(m, args, "re.Match.end", vm)?;
        m.get(vm.heap).get_end(n, vm)
    }

    #[pymethod(Span)]
    fn span<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let n = extract_optional_group_arg(m, args, "re.Match.span", vm)?;
        m.get(vm.heap).get_span(n, vm)
    }

    #[pymethod(Expand)]
    fn expand<'h>(m: &HeapRead<'h, ReMatch>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let ExpandArgs { template } = ExpandArgs::from_args(args, vm)?;
        defer_drop!(template, vm);
        m.get(vm.heap).expand(template, vm)
    }
}
