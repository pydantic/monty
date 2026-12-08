"""Report potential context-free drops in stable rustc's textual MIR.

From the repository root, emit Monty MIR and run the lint with::

    mkdir -p playground
    cargo rustc -p monty --lib --features memory-model-checks -- --emit=mir="$PWD/playground/monty-refcounts.mir"
    python3 scripts/check_refcounts.py playground/monty-refcounts.mir --transfer-policy scripts/vm_exception_refcounts.toml

Add `--discover-owners` for the whole-crate inventory. Its policy may exclude
receivers whose `drop_with` needs no context. Add `--explicit-discards` to enforce
only operations that can explicitly discard ownership, with audited site exceptions.
Omit `--transfer-policy` for a drop-only scan. Use a new output path if Cargo reports a fresh build but the dump was deleted.
`memory-model-checks` gives `Value` Rust drop glue. `--owned-type` overrides
Monty's default (`value::Value`) with one or more MIR type names. An unqualified
name also matches that type's qualified spelling in MIR.

This is a local lint, not a proof of refcount balance. It checks MIR drop
terminators and a few standard-library discard operations, following ownership
through common containers but not arbitrary structs. `--transfer-policy` also
rejects explicit transfers of tracked owners into unmodeled calls and storage.
The whole-crate scan also follows concrete parameters into matching
emitted bodies and discovers owning wrappers from MIR construction. It models
some standard collection borrows and calls, but not general aliasing or callees'
effects. It relies on recognizable MIR move/drop sites and tracked owner types.
Panic cleanup blocks are omitted unless `--include-unwind` is given.
The whole-crate scan also checks origin in generated snapshot visitors: values
proven to come only from detached decoding do not own live references.
Use `--detached-report` to send unresolved visitor findings to a separate file.
Use `--ignored-report` to enforce exact whole-crate finding ignores. Audited
sites use `// drop-lint: ignore ID — reason` in the Rust source; several IDs
sharing a reason can be comma-separated. TOML finding ignores track triage debt.
Each ID must match exactly one finding in the same MIR body. New findings print
both the body fingerprint and site ID; review the match before refreshing either.
"""

import argparse
import hashlib
import itertools
import re
import tomllib
from collections import Counter, defaultdict, deque
from collections.abc import Iterable, Iterator
from contextlib import nullcontext
from dataclasses import dataclass, field, replace
from functools import lru_cache
from pathlib import Path

FUNCTION = re.compile(r'^fn (.*?)\((?=_1: |\) -> )')
LOCAL = re.compile(r'(_\d+): (.+)')
TYPE_PATH = re.compile(r'(?:(?:r#)?\w+::)*((?:r#)?\w+)')
TYPE_TOKEN = re.compile(r'\b(?:(?:r#)?\w+::)*(?:r#)?\w+\b')
BLOCK = re.compile(r'(bb\d+)( \(cleanup\))?: \{')
DROP = re.compile(r'drop\((.+)\) -> ')
DISCARD = re.compile(
    r'_\d+ = (std::mem::(?:drop|forget)|(?:std::result::)?Result|(?:std::option::)?Option'
    r'|(?:std::vec::)?Vec|(?:std::collections::)?VecDeque|(?:(?:__)?core|std)::bool::<impl bool>::then_some)::<'
)
SEQUENCE_DISCARDS = ('clear', 'truncate', 'retain', 'retain_mut')
EXPLICIT_DISCARDS = {
    'std::mem::drop',
    'std::mem::forget',
    'Result::ok',
    'Result::err',
    'Option::filter',
    'Option::insert',
    'Option::unwrap_or',
    'Option::map_or',
    'bool::then_some',
    *(f'{container}::{method}' for container in ('Vec', 'VecDeque') for method in SEQUENCE_DISCARDS),
}
CALL = re.compile(r'\((.+)\) -> ')
MOVE = re.compile(r'\b(?:move|copy) (?=\(|_\d+)')
MIR_LOCAL = re.compile(r'\b_\d+\b')
IMMEDIATE = re.compile(
    r'(?:(?:value::)?Value::(?:None|Undefined|NotImplemented|Bool\(.+\)|Int\(.+\)|Float\(.+\)|InternString\(.+\))'
    r'|(?:value::)?EitherStr::Interned\(.+\)|(?:args::)?ArgValues::Empty)'
)
IMMEDIATE_ASSIGN = re.compile(r'(_\d+) = (.+);')
OPTION_EAGER = re.compile(r'(?:std::option::)?Option::<')
OPTION_REPLACE = re.compile(r'(?:std::option::)?Option::<.+>::replace')
OPTION_TRY = re.compile(r'<(?:std::option::)?Option<.+> as (?:std::ops::)?Try>::branch')
OPTION_TRANSPOSE = re.compile(r'(?:std::option::)?Option::<(?:std::result::)?Result<.+>>::transpose')
NATIVE_BIND = re.compile(r'(?:bind_native::)?bind(?:_slow)?::<(?:\d+|N)>')
NATIVE_ARGS = re.compile(r'(?:args::)?ArgValues')
PAYLOAD_MAP = re.compile(r'(?:(?:std::result::)?Result|(?:std::option::)?Option)::<.+>::map::<.+>')
PAYLOAD_ADAPTER = re.compile(
    r'(?:(?:std::result::)?Result|(?:std::option::)?Option)::<.+>::(map|and_then|unwrap_or_else)::<.+>'
)
BORROWING_CLOSURE = re.compile(r'(\{closure@[^}]+\}) \{ (.+) \}')
ARGS_MAP_OR = re.compile(
    r'(?:std::option::)?Option::<(?:value::)?Value>::map_or::<(?:args::)?ArgValues, '
    r'fn\((?:value::)?Value\) -> (?:args::)?ArgValues \{(?:args::)?ArgValues::One\}>'
)
PAYLOAD_MAPPER = re.compile(
    r'(?:\{(?:bytecode::vm::call::)?CallResult::Value\}'
    r'|\{(?:std::option::)?Option::<.+>::Some\}'
    r'|\{<(.+) as (?:std::convert::)?Into<\1>>::into\}'
    r'|\{<value::Value as (?:std::convert::)?Into<(?:bytecode::vm::call::)?CallResult>>::into\})>$'
)
AGGREGATE = re.compile(r'([\w:]+(?:<.*>(?:::\w+)?)?) ?[({]')
BORROW = re.compile(r"^&(?:'\w+ )?mut (.+)")
MEM_TRANSFER = re.compile(r'std::mem::(?:replace|swap|take)::<.+>')
RESULT_TRY = re.compile(r'<Result<.+> as (?:std::ops::)?Try>::branch')
RESULT_RESIDUAL = re.compile(r'<Result<.+> as (?:std::ops::)?FromResidual<Result<.+>>>::from_residual')
OPTION_FORWARD = re.compile(
    r'(?:std::option::)?Option::<.+>::(unwrap|expect|unwrap_or|unwrap_or_default|unwrap_or_else|ok_or_else)(?:::<.+>)?'
)
VEC_FORWARD = re.compile(r'(?:std::vec::)?Vec::<.+>::(?:pop|remove|swap_remove|split_off|drain)(?:::<.+>)?')
SEQUENCE_INTO_ITER = re.compile(
    r'<(?:(?:std::vec::)?Vec|(?:std::collections::)?VecDeque|(?:smallvec::)?SmallVec)<.+> as (?:std::iter::)?IntoIterator>::into_iter'
)
SEQUENCE_ITER_NEXT = re.compile(
    r'<std::(?:vec|collections::vec_deque)::(?:IntoIter|Drain)<.+>'
    r' as (?:std::iter::)?(?:Iterator>::next|DoubleEndedIterator>::next_back)'
)
DEQUE_FORWARD = re.compile(
    r'(?:std::collections::)?VecDeque::<.+>::(?:pop_front|pop_back|remove|swap_remove_front|swap_remove_back|split_off|drain)'
    r'(?:::<.+>)?'
)
DEQUE_FROM_VEC = re.compile(
    r'<(?:std::collections::)?VecDeque<.+> as (?:std::convert::)?From<(?:std::vec::)?Vec<.+>>>::from'
)
SMALLVEC_FROM_VEC = re.compile(r'(?:smallvec::)?SmallVec::<.+>::(?:from_vec|into_vec)')
STRAIGHT_ITERATOR = re.compile(
    r'<(?:std::vec|std::collections::vec_deque)::(?:IntoIter|Drain)<.+> as (?:std::iter::)?Iterator>::(?:rev|enumerate)'
    r'|<\[.+\] as (?:std::iter::)?IntoIterator>::into_iter'
    r'|<std::vec::Vec<.+> as (?:std::convert::)?Into<SmallVec<.+>>>::into'
    r'|<(?:std::vec::(?:IntoIter|Drain)|std::array::IntoIter|std::collections::vec_deque::Drain|smallvec::IntoIter)<.+>'
    r' as (?:std::iter::)?Iterator>'
    r'::collect::<(?:std::vec::Vec|SmallVec)<.+>>'
    r'|<(?:(?:std::iter::)?Rev<std::vec::(?:IntoIter|Drain)<.+>>|std::vec::(?:IntoIter|Drain)<.+>)'
    r' as (?:std::iter::)?IntoIterator>::into_iter'
    r'|<std::iter::Chain<std::array::IntoIter<.+>, std::vec::IntoIter<.+>> as (?:std::iter::)?Iterator>'
    r'::collect::<std::vec::Vec<.+>>'
    r'|<std::iter::Chain<std::iter::Map<std::vec::IntoIter<u32>, \{closure@[^}]+\}>, std::iter::Once<value::Value>>'
    r' as (?:std::iter::)?Iterator>::collect::<(?:smallvec::)?SmallVec<\[value::Value; \d+\]>>'
    r'|(?:std::iter::)?once::<.+>'
    r'|(?:std::vec::)?Vec::<.+>::into_boxed_slice|(?:std::cell::)?UnsafeCell::<.+>::(?:new|into_inner)'
)
SEQUENCE_EXTEND = re.compile(
    r'<std::vec::Vec<.+> as Extend<.+>>::extend::<'
    r'(?:std::vec::(?:Vec|IntoIter|Drain)<.+>|std::option::Option<.+>|&?(?:mut )?(?:args::)?ArgPosIter|\[.+\])>'
    r'|<(?P<seq>(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)<.+> as Extend<.+>>::extend::<(?P=seq)<.+>>'
)
BORROWED_MAP_EXTEND = re.compile(
    r'<std::vec::Vec<.+> as Extend<.+>>::extend::<(?P<rev>(?:std::iter::)?Rev<)?'
    r'std::iter::Map<(?P<filter>std::iter::Filter<)?std::slice::Iter<.+>'
    r'(?(filter), \{closure@[^}]+\}>), \{closure@[^}]+\}>(?(rev)>)>'
)
SEQUENCE_FORWARD = (
    VEC_FORWARD,
    DEQUE_FORWARD,
    SEQUENCE_INTO_ITER,
    SEQUENCE_ITER_NEXT,
    DEQUE_FROM_VEC,
    SMALLVEC_FROM_VEC,
    STRAIGHT_ITERATOR,
    OPTION_TRY,
    OPTION_TRANSPOSE,
    re.compile(r'(?:std::option::)?Option::<(?:std::option::)?Option<.+>>::flatten'),
)
SEQUENCE_BORROW = re.compile(
    r'<(?:std::vec::Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)<.+>'
    r' as (?:std::ops::)?(?:DerefMut>::deref_mut|IndexMut<.+>>::index_mut)'
    r'|(?:core|std)::slice::<impl \[.+\]>::(?:iter_mut|swap|swap_with_slice|reverse|rotate_left|rotate_right|last_mut|first_mut)'
    r'|(?:std::collections::)?VecDeque::<.+>::(?:make_contiguous|rotate_left|rotate_right)'
    r'|(?:std::vec::Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)::<.+>::(?:try_)?reserve(?:_exact)?'
    r'|<&mut (?:std::vec::(?:Vec|IntoIter|Drain)<.+>|(?:std::collections::)?VecDeque<.+>|(?:smallvec::)?SmallVec<.+>|\[.+\])'
    r' as (?:std::iter::)?IntoIterator>::into_iter'
    r'|(?:std::cell::)?UnsafeCell::<.+>::get_mut'
    r'|(?:std::vec::)?Vec::<.+>::as_mut_slice'
    r'|<&mut (?:std::boxed::)?Box<\[.+\]> as (?:std::iter::)?IntoIterator>::into_iter'
    r'|(?:std::iter::)?once::<&mut .+>'
    r'|<std::iter::Once<&mut .+> as (?:std::iter::)?Iterator>::chain::<&mut std::vec::Vec<.+>>'
    r'|(?:std|core)::slice::<impl \[.+\]>::sort_by::<.+>'
    r'|(?:core|std)::slice::<impl \[.+\]>::get_mut::<usize>'
    r'|(?:std::option::)?Option::<(?:std::boxed::)?Box<.+>>::as_deref_mut'
    r'|<std::vec::(?:IntoIter|Drain)<.+> as (?:std::iter::)?Iterator>::by_ref'
)
SEQUENCE_PUSH = re.compile(
    r'(?:(?:std::vec::)?Vec::<.+>::(?:push|insert|append)'
    r'|(?:smallvec::)?SmallVec::<.+>::push|(?:std::collections::)?VecDeque::<.+>::(?:insert|push_(?:front|back)))'
)
SEQUENCE_DISCARD = re.compile(rf'::({"|".join(SEQUENCE_DISCARDS)})(?=\(|::<)')
RESULT_FORWARD = re.compile(r'(?:std::result::)?Result::<.+>::(unwrap|expect|map_err)(?:::<.+>)?')
CONTAINERS = {
    'Box',
    'ControlFlow',
    'Option',
    'Poll',
    'Result',
    'SmallVec',
    'Vec',
    'VecDeque',
    'smallvec::SmallVec',
    'smallvec::IntoIter',
    'std::collections::VecDeque',
    'std::collections::vec_deque::Drain',
    'std::collections::vec_deque::IntoIter',
    'std::boxed::Box',
    'std::ops::ControlFlow',
    'std::task::Poll',
    'std::option::Option',
    'std::result::Result',
    'std::vec::Vec',
    'std::vec::Drain',
    'std::vec::IntoIter',
    'std::array::IntoIter',
    'std::cell::UnsafeCell',
    'UnsafeCell',
    'std::iter::Chain',
    'std::iter::Once',
    'std::iter::Rev',
    'std::iter::Enumerate',
}


@dataclass(frozen=True)
class Finding:
    line: int
    function: str
    block: str
    operation: str
    place: str
    ty: str


MIR_SOURCE_SPAN = re.compile(r'((?:crates|scripts)/[^\s:{}<>"\']+\.rs):\d+:\d+(?:: \d+:\d+)?')


def without_span_offsets(text: str) -> str:
    return MIR_SOURCE_SPAN.sub(r'\1', text)


def finding_site(finding: Finding) -> str:
    return without_span_offsets(
        f'{finding.function} ({finding.block}): {finding.operation} of {finding.place}: {finding.ty}'
    )


def finding_body_fingerprints(lines: Iterable[str], sites: set[int]) -> dict[int, str]:
    """Tie an ignore to the emitted body, not just reusable MIR local/block numbers."""
    result: dict[int, str] = {}
    found: list[int] = []
    body: list[str] = []
    ctfe = False
    for number, line in enumerate(lines, 1):
        if line.startswith('fn '):
            body = ['// MIR FOR CTFE\n', line] if ctfe else [line]
            found = []
        elif body:
            if number in sites:
                found.append(number)
            if line.startswith('}'):
                if found:
                    normalized = without_span_offsets(''.join(body))
                    digest = hashlib.sha256(normalized.encode()).hexdigest()
                    result.update(dict.fromkeys(found, digest))
                body = []
            elif not line.lstrip().startswith(('debug ', 'scope ')):
                body.append(line)
        ctfe = line.strip() == '// MIR FOR CTFE'
    return result


IGNORE_ID = r'[0-9a-f]{16}'
INLINE_IGNORE = re.compile(rf'// drop-lint: ignore ({IGNORE_ID}(?:,{IGNORE_ID})*) — (\S.*)')


def finding_ignore_id(site: str, body: str) -> str:
    return hashlib.sha256(f'{site}\n{body}'.encode()).hexdigest()[:16]


def inline_finding_ignores(root: Path) -> Iterator[tuple[str, str, str]]:
    """Read audited annotations with their source locations for stale-ignore errors."""
    for path in sorted(root.rglob('*.rs')):
        for number, line in enumerate(path.read_text(encoding='utf-8').splitlines(), 1):
            text = line.strip()
            if not text.startswith('// drop-lint:'):
                continue
            if not (annotation := INLINE_IGNORE.fullmatch(text)):
                raise ValueError(f'{path}:{number}: invalid drop-lint annotation')
            for key in annotation[1].split(','):
                yield key, f'{path}:{number}', annotation[2]


class FindingIgnores:
    """Per-finding migration debt and audited exceptions, never wildcards."""

    def __init__(self, entries: Iterable[dict[str, str]], inline: Iterable[tuple[str, str, str]] = ()) -> None:
        self.ignores: dict[str, tuple[str, str]] = {}
        self.matched: Counter[str] = Counter()
        for entry in entries:
            site, body, reason = entry['site'], entry['body'], entry['reason'].strip()
            if not site or not re.fullmatch(r'[0-9a-f]{64}', body) or not reason:
                raise ValueError(f'invalid finding ignore: {entry}')
            self.add(finding_ignore_id(site, body), site, reason)
        for key, location, reason in inline:
            self.add(key, location, reason)

    def add(self, key: str, location: str, reason: str) -> None:
        if key in self.ignores:
            raise ValueError(f'duplicate finding ignore {key}: {location}; first at {self.ignores[key][0]}')
        self.ignores[key] = location, reason

    def match(self, finding: Finding, body: str) -> str | None:
        if finding.operation in EXPLICIT_DISCARDS:
            return None
        key = finding_ignore_id(finding_site(finding), body)
        if entry := self.ignores.get(key):
            self.matched[key] += 1
            return entry[1]
        return None

    def validate(self) -> None:
        invalid = [
            f'{self.matched[key]} matches: {location} ({key})'
            for key, (location, _) in self.ignores.items()
            if self.matched[key] != 1
        ]
        if invalid:
            raise ValueError('finding ignores must match exactly once:\n  ' + '\n  '.join(invalid))


@dataclass(frozen=True)
class DiscardException:
    function: re.Pattern[str]
    operation: str
    ty: re.Pattern[str]
    reason: str


@dataclass(frozen=True)
class TransferPolicy:
    """Ordinary-drop guards and audited consuming calls, matched by whole spelling."""

    guards: set[str]
    calls: tuple[re.Pattern[str], ...]
    # Some APIs accept both an owned input and a mutable borrow of owning storage.
    storage_calls: tuple[re.Pattern[str], ...] = ()
    aggregate_storage: dict[str, dict[str, list[str]]] = field(default_factory=dict)

    def accepts(self, callee: str, moves: list[tuple[str, str]]) -> bool:
        if len(moves) == 1 and any(pattern.fullmatch(callee) for pattern in self.calls):
            return True
        if len(moves) <= 2 and sum(BORROW.fullmatch(ty) is not None for _, ty in moves) <= 1:
            return any(pattern.fullmatch(callee) for pattern in self.storage_calls)
        return False


def discover_owners(lines: Iterable[str]) -> set[str]:
    """Find receivers of contextual destructors and non-empty heap cleanup hooks."""
    owners: set[str] = set()
    heap_owner = None
    in_heap_block = False
    for line in lines:
        if line.startswith('fn '):
            heap_owner = None
            in_heap_block = False
            if '::drop_with(_1: ' in line:
                owner = owner_name(line.split('::drop_with(_1: ', 1)[1])
                if owner:
                    owners.add(owner)
            elif '::py_dec_ref_ids(_1: &mut ' in line or line.startswith('fn py_dec_ref_ids_for_data(_1: &mut '):
                heap_owner = owner_name(line.split('(_1: &mut ', 1)[1])
        elif heap_owner:
            if line.startswith('}'):
                heap_owner = None
            elif BLOCK.fullmatch(line.strip()):
                in_heap_block = True
            elif in_heap_block and line.startswith('        ') and line.strip() != 'return;':
                # An empty hook is a single return; any work is evidence of ownership.
                owners.add(heap_owner)
                heap_owner = None
    if not owners:
        raise ValueError('no context-owned receivers found in MIR')
    return owners


def owner_name(signature_tail: str) -> str | None:
    receiver = split_type(signature_tail, ',', limit=1)[0]
    name = receiver.partition('<')[0]
    if name in ('Box', 'std::boxed::Box') and receiver.endswith('>'):
        name = receiver.partition('<')[2][:-1].partition('<')[0]
    if name not in CONTAINERS and TYPE_PATH.fullmatch(name):
        return name
    return None


@dataclass(frozen=True)
class Body:
    name: str
    parameters: tuple[str, ...]
    result: str
    receiver: str = ''
    trait: str = ''


IMPL_SPAN = re.compile(r'<impl at ([^:<>]+):(\d+):(\d+): (\d+):(\d+)>::(?:r#)?\w+$')


def impl_identity(name: str, sources: dict[Path, list[str]], mir_receiver: str = '') -> tuple[str, str]:
    """Read the impl header at rustc's source span, if its syntax is recognized."""
    match = IMPL_SPAN.search(name)
    if not match:
        return '', ''
    path = Path(match[1])
    if path not in sources:
        try:
            sources[path] = path.read_text(encoding='utf8').splitlines()
        except OSError:
            sources[path] = []
    start, column, end, end_column = map(int, match.groups()[1:])
    lines = sources[path]
    if not 0 < start <= end <= len(lines):
        return '', ''
    if start == end:
        header = lines[start - 1][column - 1 : end_column - 1]
    else:
        header = ' '.join((lines[start - 1][column - 1 :], *lines[start : end - 1], lines[end - 1][: end_column - 1]))
    # pyattrs emits an inherent impl for its methods at the attribute span.
    pyattrs = header in ('#[pyattrs]', '#[monty_macros::pyattrs]')
    if pyattrs and end < len(lines):
        header = lines[end].strip()
    if not header.startswith(('impl ', 'impl<')):
        return '', ''
    header = header.removeprefix('impl').strip()
    if header.startswith('<'):
        _, header = split_type(header[1:], '>', limit=1)
    head = split_type(header, ' where ', limit=1)[0].split('{', 1)[0].strip()
    parts = split_type(head, ' for ', limit=1)
    receiver = parts[-1].partition('<')[0].strip()
    trait = parts[0].partition('<')[0].strip() if len(parts) == 2 else ''
    if trait and re.fullmatch(r'\$\w+', receiver):
        receiver = re.sub(r'^&(?:mut )?', '', mir_receiver).partition('<')[0]
    if not TYPE_PATH.fullmatch(receiver) or (trait and not TYPE_PATH.fullmatch(trait)):
        return '', ''
    if pyattrs and trait != 'PyAttrs':
        return '', ''
    return receiver, '' if pyattrs else trait


def read_header(text: str, header: re.Match[str]) -> tuple[dict[str, str], str]:
    args, suffix = split_type(text[header.end() :], ')', limit=1)
    return dict(parse_local(arg) for arg in split_type(args, ',') if arg), suffix.removeprefix('-> ').removesuffix(' {')


def inventory_bodies(lines: Iterable[str]) -> dict[str, set[Body]]:
    """Index emitted callable bodies, retaining ambiguous signatures rather than picking one."""
    bodies: defaultdict[str, set[Body]] = defaultdict(set)
    sources: dict[Path, list[str]] = {}
    current = None
    for line in lines:
        if header := FUNCTION.match(line):
            locals_, result = read_header(line, header)
            name = header[1]
            current = Body(name, tuple(locals_.values()), result, *impl_identity(name, sources, locals_.get('_1', '')))
            method = name.rsplit('::', 1)[-1]
            if '<impl at ' not in name:
                bodies[name].add(current)
            if method.startswith('{closure#') and (
                closure := re.sub(r'^&(?:mut )?', '', locals_.get('_1', ''))
            ).startswith('{closure@'):
                bodies[closure].add(current)
            elif '<impl at ' in name and method.removeprefix('r#').isidentifier():
                bodies[f'<method>::{method}'].add(current)
                if current.trait:
                    bodies[f'<trait>::{method}'].add(current)
        elif current and line.startswith('    debug self => _1;'):
            bodies[f'<self>::{current.name.rsplit("::", 1)[-1]}'].add(current)
        elif line.startswith('}'):
            current = None
    return dict(bodies)


CALL_ONCE = re.compile(r'<impl .+ as (?:std::ops::)?FnOnce<.+>>::call_once')


def callback_invokers(lines: Iterable[str]) -> dict[str, set[tuple[Body, int]]]:
    """Find crate-local helpers that consume a callback on every normal return."""
    result: defaultdict[str, set[tuple[Body, int]]] = defaultdict(set)
    sources: dict[Path, list[str]] = {}
    active: tuple[Body, int, str] | None = None
    blocks: dict[str, list[str]] = {}
    block: list[str] | None = None
    locals_: dict[str, str] = {}
    for text in lines:
        if header := FUNCTION.match(text):
            active = None
            if not re.search(r': impl (?:for<[^>]+> )?FnOnce\(', text):
                continue
            locals_, output = read_header(text, header)
            callbacks = [
                (i, local)
                for i, (local, ty) in enumerate(locals_.items())
                if re.match(r'impl (?:for<[^>]+> )?FnOnce\(', ty)
            ]
            if len(callbacks) == 1:
                index, local = callbacks[0]
                name = header[1]
                active = Body(name, tuple(locals_.values()), output, *impl_identity(name, sources)), index, local
                blocks = {}
                block = None
        elif active:
            line = text.strip()
            if text.startswith('}'):
                body, index, local = active
                if consumes_callback(blocks, locals_, local):
                    result[body.name.rsplit('::', 1)[-1]].add((body, index))
                active = None
            elif line.startswith('let '):
                local_name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
                locals_[local_name] = ty
            elif header := BLOCK.fullmatch(line):
                block = None if header[2] else blocks.setdefault(header[1], [])
            elif block is not None and line and line != '}':
                block.append(line)
    return result


def consumes_callback(blocks: dict[str, list[str]], locals_: dict[str, str], parameter: str) -> bool:
    uses: defaultdict[str, list[tuple[str, str]]] = defaultdict(list)
    for label, block in blocks.items():
        if not block:
            return False
        for line in block:
            for local in MIR_LOCAL.findall(line):
                uses[local].append((label, line))
    local = parameter
    seen: set[str] = set()
    while local not in seen:
        seen.add(local)
        uses_ = uses[local][1:] if local != parameter else uses[local]
        if len(uses_) != 1:
            return False
        invoked, line = uses_[0]
        dest, _, rhs = line.partition(' = ')
        if rhs in (f'move {local};', f'copy {local};') and locals_.get(dest) == locals_[parameter]:
            if uses[dest][0] != (invoked, line):
                return False
            local = dest
            continue
        name = call_name(rhs)
        if CALL_ONCE.fullmatch(name):
            args = call_args(rhs, name)
            if len(args) == 2 and args[0] in (f'move {local}', f'copy {local}'):
                break
        return False
    else:
        return False

    # A normal path that can return before the invocation disproves the contract.
    pending = ['bb0']
    visited = {invoked}
    while pending:
        label = pending.pop()
        if label in visited:
            continue
        visited.add(label)
        if label not in blocks:
            return False
        line = blocks[label][-1]
        if line == 'return;':
            return False
        if (unwind := UNWIND_ONLY.fullmatch(line)) and locals_.get(unwind[1]) == '!':
            continue
        edges = normal_edges(line, {}, set())
        if edges is None:
            return False
        pending.extend(target for target, _ in edges)
    return True


FN_POINTER_CAST = re.compile(r'(_\d+) = (.+) as (.+) \((PointerCoercion\(.+\)|Transmute)\);')
INDIRECT_LOCAL = re.compile(r'(?:copy|move) (_\d+)')


def erase_lifetime_names(ty: str) -> str:
    normalized = re.sub(r"&'\w+ ", '&', re.sub(r"for<(?:'\w+(?:, )?)+> ", '', ty))
    return re.sub(r"'\w+", "'_", normalized)


def pointer_signature(ty: str) -> tuple[tuple[str, ...], str] | None:
    normalized = erase_lifetime_names(ty)
    if not normalized.startswith('fn('):
        return None
    parts = split_type(normalized[3:], ')', limit=1)
    if len(parts) != 2 or not parts[1].startswith('-> '):
        return None
    return tuple(split_type(parts[0], ',')), parts[1][3:]


def native_pointer_signatures(lines: Iterable[str], bodies: dict[str, set[Body]]) -> set[str]:
    """Check crate-local pointer targets at their coercions, including pyattrs tables.

    These signatures take the private ArgValues by value; no host Rust API
    can supply a pointer of such a type. Unknown coercions invalidate the
    signature, rather than letting an audited target stand in for all targets.
    """
    checked: set[str] = set()
    opaque: set[str] = set()
    locals_: dict[str, str] = {}
    for text in lines:
        if text and not text[0].isspace():
            locals_ = {}
            if (header := FUNCTION.match(text)) and 'ArgValues' in text:
                locals_, _ = read_header(text, header)
            continue
        line = text.strip()
        if line.startswith('let ') and ('closure@' in line or 'fn(' in line):
            name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
            locals_[name] = ty
        if 'ArgValues' not in line:
            continue
        if (cast := FN_POINTER_CAST.fullmatch(line)) is None:
            if re.search(r' as (?:for<[^>]+> )?fn\(', line):
                return set()
            continue
        _, operand, ty, kind = cast.groups()
        signature = pointer_signature(ty)
        if signature is None or sum(NATIVE_ARGS.fullmatch(arg) is not None for arg in signature[0]) != 1:
            continue
        # Also refuse coercions between pointers if the source is not an emitted item.
        if 'ClosureFnPointer(Safe)' in kind and (source := INDIRECT_LOCAL.fullmatch(operand)):
            closure = locals_.get(source[1], '')
            candidates = bodies.get(closure, set())
            targets = [
                (item.parameters[1:], item.result)
                for item in candidates
                if re.sub(r'^&(?:mut )?', '', item.parameters[0]) == closure
            ]
        elif 'ReifyFnPointer(Safe)' in kind:
            target = call_stem(operand)
            candidates = set(body_candidates(target, bodies))
            if '::' in target:
                for suffix in qualified_suffixes(target):
                    candidates.update(bodies.get(suffix, set()))
                candidates.update(bodies.get(target.rsplit('::', 1)[-1], set()))
            targets = [
                (item.parameters, item.result)
                for item in candidates
                if callee_names_body(target, item) or same_spelling(target, item.name)
            ]
        else:
            targets = []
        params, result = signature
        key = normalize_pointer(signature)
        if any(
            len(formal) == len(params)
            and all(tracks_parameter(erase_lifetime_names(a), b) for a, b in zip(formal, params, strict=True))
            and same_spelling(erase_lifetime_names(ret), result)
            for formal, ret in targets
        ):
            checked.add(key)
        else:
            opaque.add(key)
    return {key for key in checked if not any(same_spelling(key, unknown) for unknown in opaque)}


def normalize_pointer(signature: tuple[tuple[str, ...], str]) -> str:
    params, result = signature
    return '|'.join((*params, result))


def forwards_native_pointer(
    callee: str, rhs: str, locals_: dict[str, str], moves: list[tuple[str, str]], signatures: set[str]
) -> bool:
    if not signatures or len(moves) != 1 or not NATIVE_ARGS.fullmatch(moves[0][1]):
        return False
    pointer = INDIRECT_LOCAL.fullmatch(callee)
    signature = pointer_signature(locals_.get(pointer[1], '')) if pointer else None
    if signature is None or not any(same_spelling(normalize_pointer(signature), known) for known in signatures):
        return False
    args = call_args(rhs, callee)
    params, _ = signature
    return len(args) == len(params) and any(
        NATIVE_ARGS.fullmatch(param) and arg in (f'copy {moves[0][0]}', f'move {moves[0][0]}')
        for param, arg in zip(params, args, strict=True)
    )


def native_arg_owners(lines: Iterable[str], owned: set[str]) -> set[str]:
    """Discover derived argument structs from their aggregate construction in `from_args`."""
    discovered: set[str] = set()
    spellings = owner_spellings(owned)
    result = ''
    locals_: dict[str, str] = {}
    for text in lines:
        if text.startswith('fn '):
            result = ''
            if (header := FUNCTION.match(text)) and header[1].endswith('>::from_args'):
                locals_, output = read_header(text, header)
                if result_types := result_args(output):
                    result = result_types[0]
        elif result:
            line = text.strip()
            if text.startswith('}'):
                result = ''
            elif line.startswith('let '):
                name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
                locals_[name] = ty
            elif ' -> ' not in line and MOVE.search(line):
                place, _, rhs = line.partition(' = ')
                if (
                    rhs
                    and (destination := place_type(place, locals_))
                    and same_spelling(destination, result)
                    and is_aggregate(rhs, destination)
                    and any(may_own(ty, spellings) for _, ty in typed_operands(rhs, locals_))
                ):
                    discovered.add(destination)
                    result = ''
    return discovered


def enum_owners(lines: Iterable[str], owned: set[str]) -> set[str]:
    """Infer ownership from compiler-emitted tuple-variant constructors."""
    spellings = owner_spellings(owned)
    discovered: set[str] = set()
    candidate = ''
    result = ''
    declaration = ''
    for line in lines:
        if header := FUNCTION.match(line):
            candidate = declaration = ''
            scope, _, variant = header[1].rpartition('::')
            if variant[:1].isupper() and TYPE_PATH.fullmatch(scope):
                parameters, result = read_header(line, header)
                if same_spelling(scope, result.partition('<')[0]) and any(
                    may_own(ty, spellings) for ty in parameters.values()
                ):
                    candidate = header[1]
        elif candidate:
            if line.startswith('    let mut _0: '):
                declaration = line.strip().removeprefix('let mut _0: ').removesuffix(';')
            elif line.startswith(f'        _0 = {candidate}(') and line.rstrip().endswith(');'):
                if declaration and same_spelling(declaration, result) and (name := owner_name(declaration)):
                    discovered.add(name)
                candidate = ''
            elif line.startswith('}'):
                candidate = ''
    return discovered


def owner_spellings(owned: set[str]) -> set[str]:
    # rustc can elide leading module segments, but distinct qualified names
    # sharing only a basename need not be the same type (e.g. the two DateTimes).
    return owned | {
        suffix
        for name in owned
        if '::' in name
        for suffix in (*qualified_suffixes(name), f'::{name.rsplit("::", 1)[-1]}')
    }


GOTO = re.compile(r'goto -> (bb\d+);')
SWITCH = re.compile(r'switchInt\((?:copy|move) (.+)\) -> \[(.+)\];')
EDGE = re.compile(r'(\w+): (bb\d+)')
SCALAR = re.compile(r'(_\d+) = const (true|false|\d+(?:_\w+)?);')
LOCAL_ASSIGN = re.compile(r'(_\d+) = (.+);')
LOCAL_COPY = re.compile(r'(?:copy|move) (_\d+)')
LOCAL_ADDRESS = re.compile(r'&(?:raw (?:const|mut) |mut )\(*\*?(_\d+)\b')
DISCRIMINANT = re.compile(r'discriminant\((.+)\)')
TAG_WRITE = re.compile(r'(?:SetDiscriminant|discriminant)\((.+)\) = .+;')
SMALLVEC_INLINE_SIZE = re.compile(r'(?:smallvec::)?SmallVec::<\[(?:value::)?Value; (\d+)\]>::inline_size')
UNSIGNED_BINOP = re.compile(r'(AddWithOverflow|Le|Eq|Ne|Lt|Ge|Gt)\((.+), (.+)\)')
LEN_TEST = re.compile(r'tag:len_(eq|ne):(\d+):(tag:size:.+)')
UNSIGNED_CONST = re.compile(r'const (\d+)_usize')
INT_PROJECTION = re.compile(r'(?:copy|move) \((_\d+)\.([01]): (?:usize|bool)\)')
VALUE_CONSTRUCTION = re.compile(r'(?:value::)?Value::(\w+)(?:\(.+\))?')
MAX_EDGE_STATES = 12
LOCAL_DROP = re.compile(r'drop\((_\d+)\) -> .+')
FLOW_DROP = re.compile(r'drop\((.+)\) -> .+')
UNWIND_ONLY = re.compile(r'(_\d+) = (.+) -> (bb\d+|unwind (?:continue|unreachable|terminate\(cleanup\)));')
VALUE_TYPES = {'Value', 'value::Value'}
VALUE_INLINE_PAYLOADS = {
    'bool',
    'i64',
    'f64',
    'StringId',
    'InlineStr',
    'BytesId',
    'LongIntId',
    'Builtins',
    'ModuleFunctions',
    'NativeMethod',
    'FunctionId',
    'Marker',
    'Property',
}
VALUE_VARIANT = re.compile(r'(\w+)(?:\((\w+)\))?,')
VALUE_FILTER = re.compile(r'(?:std::option::)?Option::<(?:value::)?Value>::filter::<(\{closure@[^}]+\})>')
PREDICATE_NOT = re.compile(r'Not\((?:copy|move) (_\d+)\)')
SEQUENCE = r'(?:(?:std::vec::)?Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)'
SEQUENCE_NEW = re.compile(rf'{SEQUENCE}::<.+>::(?:new|with_capacity)')
STORAGE_READ = re.compile(
    rf'(?:{SEQUENCE}::<.+>|(?:args::)?KwargsValues|<(?:args::)?(?:ArgPosIter|KwargsValuesIter) as ExactSizeIterator>)'
    r'::(len|is_empty)|(?:std::option::)?Option::<.+>::(is_none|is_some)'
)
STORAGE_WRITE = re.compile(
    r'(?:(?:std::vec::)?Vec::<.+>::(pop)|(?:std::option::)?Option::<.+>::(take)'
    r'|std::mem::take::<(?:(?:std::vec::)?Vec|(?:std::option::)?Option)<.+>>|std::mem::replace::<.+>)'
)
LOCAL_LEND = re.compile(r'(_\d+) = &(mut )?(.+);')
DIRECT_DEREF = re.compile(r'\(\*_\d+\)|\(\(\*_\d+\)\.\d+: .+\)|\(\(\(\*_\d+\) as \w+\)\.\d+: .+\)')
FULL_DRAIN = re.compile(r'(?:std::vec::)?Vec::<.+>::drain::<(?:std::ops::)?RangeFull>')
VEC_APPEND = re.compile(r'(?:std::vec::)?Vec::<.+>::append')
VEC_REMOVE = re.compile(r'(?:std::vec::)?Vec::<.+>::(?:swap_remove|remove)')
HASH_INSERT = re.compile(r'(?:ahash::)?AHashMap::<.+>::insert')
SEQUENCE_RESERVE = re.compile(rf'{SEQUENCE}::<.+>::(?:try_)?reserve(?:_exact)?')
GUARDED_VEC = re.compile(r'heap_traits::DropGuard::<.+, (?:std::vec::)?Vec<.+>>::(new|as_parts_mut)')
GUARD_VEC_PART = re.compile(r'(?:move|copy) \((_\d+)\.0: &mut (?:std::vec::)?Vec<.+>\)')
TABLE_TAKE_ENTRIES = re.compile(r'(?:types::hash_table::)?PyHashTable::<.+>::take_entries')
LENGTH_PRESERVING_ITER = re.compile(
    r'<(?:(?:std::vec::)?Vec<.+>|(?:args::)?KwargsValues) as (?:std::iter::)?IntoIterator>::into_iter'
)
NATIVE_ITER_NEXT = re.compile(r'<(?:args::)?(?:ArgPosIter|KwargsValuesIter) as (?:std::iter::)?Iterator>::next')
PUSH_ONE = re.compile(rf'{SEQUENCE}::<.+>::(?:push|push_back|push_front)')
PAYLOAD_CONSTRUCTION = re.compile(r'(?:std::option::)?Option::<.+>::Some|(?:std::result::)?Result::<.+>::(?:Ok|Err)')
SHARED_VALUE_TAG = re.compile(r'discriminant\(\(\*(_\d+)\)\)')


@dataclass(frozen=True)
class RuntimeTags:
    argvalues_empty: str | None = None
    value_ref: str | None = None
    call_result_nonowners: frozenset[str] = frozenset()
    immediate_results: frozenset[str] = frozenset()
    borrowed_clones: frozenset[str] = frozenset()
    rejects_ref: frozenset[str] = frozenset()
    empty_defaults: frozenset[str] = frozenset()
    unit_enums: dict[str, dict[str, str]] = field(default_factory=dict)
    enum_universes: dict[str, frozenset[str]] = field(default_factory=dict)
    cleared_fields: dict[str, frozenset[str]] = field(default_factory=dict)
    immediate_successes: frozenset[str] = frozenset()
    products: dict[str, dict[str, tuple[int, str]]] = field(default_factory=dict)
    empty_execution_constructor: bool = False
    enum_payloads: dict[str, tuple[tuple[str, int], ...]] = field(default_factory=dict)
    raw_handoffs: bool = False
    inline_arrays: frozenset[str] = frozenset()
    inline_generators: frozenset[str] = frozenset()


BOX_COPY = re.compile(r'(_\d+) = no_retag copy (.+);')
BOX_DEREF = re.compile(r'_\d+ = copy \((_\d+)\.0: std::ptr::Unique<.+>\) as \*(?:const|mut) .+ \(BoxDerefTransmute\);')
# Box's Drop impl deallocates storage. MIR emits the payload drop separately.
BOX_DEALLOCATE = re.compile(r'<(?:std::boxed::)?Box<.+> as (?:std::ops::)?Drop>::drop')


def reachable_blocks(
    lines: Iterable[str],
    *,
    empty_drops: set[str] | None = None,
    empty_moves: dict[str, dict[int, set[str]]] | None = None,
    return_facts: set[tuple[str, str]] | None = None,
    entry: frozenset[tuple[str, str]] = frozenset(),
    tags: RuntimeTags = RuntimeTags(),
) -> set[str] | None:
    """Prove simple integer-switch edges unreachable on normal return paths."""
    blocks: dict[str, list[str]] = {}
    locals_: dict[str, str] = {}
    cleanup: set[str] = set()
    block: list[str] | None = None
    function = ''
    for line in lines:
        line = line.strip()
        if header := FUNCTION.match(line):
            function = header[1]
            locals_, _ = read_header(line, header)
        elif line.startswith('let '):
            name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
            locals_[name] = ty
        elif match := BLOCK.fullmatch(line):
            if match[2]:
                cleanup.add(match[1])
                block = None
            else:
                block = blocks.setdefault(match[1], [])
        elif block is not None and line and line != '}':
            block.append(line)
    if not blocks or 'bb0' not in blocks or any(not block for block in blocks.values()):
        return None

    for block in blocks.values():
        if (unwind := UNWIND_ONLY.fullmatch(block[-1])) and locals_.get(unwind[1]) == '!':
            if unwind[3] in cleanup:
                block[-1] = f'{unwind[1]} = {unwind[2]} -> [unwind {unwind[3]}];'
            elif unwind[3].startswith('unwind '):
                block[-1] = f'{unwind[1]} = {unwind[2]} -> [{unwind[3]}];'

    blocks = collapse_projected_reborrows(blocks, locals_)
    blocks, indexed = canonical_index_projections(blocks, locals_)
    blocks, heap_payload, capability_root = canonical_heap_payload(blocks, locals_)
    raw_sites = raw_heap_handoffs(function, blocks, locals_) if tags.raw_handoffs else {}
    shared_tags = value_tag_borrows(blocks, locals_)
    lend_effects, address_taken, projected, escaped_fields = storage_effects(blocks, locals_, tags, shared_tags)
    projected.update(indexed)
    live = live_at_entry(blocks, address_taken, observe_receiver=return_facts is not None)
    if live is None:
        return None

    # Keep branches separate until drop flags and discriminants have been
    # tested. Widen heavily joined blocks, retaining only common facts.
    inputs: dict[str, set[frozenset[tuple[str, str]]]] = {'bb0': {entry}}
    widened: set[str] = set()
    pending: deque[tuple[str, frozenset[tuple[str, str]]]] = deque([('bb0', entry)])
    drop_states: dict[str, dict[frozenset[tuple[str, str]], bool]] = defaultdict(dict)
    while pending:
        label, incoming = pending.popleft()
        if incoming not in inputs[label]:
            continue
        constants = dict(incoming)
        block = blocks[label]
        for line in block[:-1]:
            invalidate_index_projections(line, constants, indexed)
            if capability_root and line.startswith(f'{capability_root} = '):
                forget_place(constants, heap_payload)
            update_facts(line, constants, locals_, address_taken, tags, projected, shared_tags, escaped_fields)
        if empty_drops is not None and (dropped := FLOW_DROP.fullmatch(block[-1])):
            drop_states[label][incoming] = nonowning_place(dropped[1], constants, locals_, tags)
        invalidate_index_projections(block[-1], constants, indexed, terminator=True)
        edges = normal_edges(block[-1], constants, address_taken)
        if edges is None:
            return None
        if heap_payload and (
            block[-1].startswith(f'{capability_root} = ')
            or can_change_heap_payload(block[-1], lend_effects.get(label), heap_payload)
        ):
            for _, state in edges:
                forget_place(state, heap_payload)
        storage_return(
            block[-1], lend_effects.get(label), constants, edges, address_taken, tags, locals_, escaped_fields
        )
        for target, state in edges:
            if place := raw_sites.get(label):
                state[place] = 'yes'
            record_variant_moves(block[-1], state, address_taken, escaped_fields, locals_, tags)
            if target not in blocks:
                return None
            incoming_states = inputs.setdefault(target, set())
            facts = live_facts(state, live[target])
            if facts in incoming_states:
                continue
            if target in widened or len(incoming_states) >= MAX_EDGE_STATES:
                widened.add(target)
                facts = facts.intersection(*incoming_states)
                if incoming_states == {facts}:
                    continue
                incoming_states.clear()
            incoming_states.add(facts)
            pending.append((target, facts))
    if empty_drops is not None:
        empty_drops.update(
            label for label, drops in drop_states.items() if all(drops.get(state, False) for state in inputs[label])
        )
        empty_drops.update(exhausted_iterator_drops(blocks, address_taken))
        empty_drops.update(checked_option_overwrites(blocks, locals_))
    if empty_moves is not None:
        empty_moves.update(
            nonowning_operands(blocks, inputs, locals_, address_taken, tags, projected, shared_tags, escaped_fields)
        )
    if return_facts is not None:
        result: set[tuple[str, str]] | None = None
        for label, states in inputs.items():
            if blocks[label][-1] == 'return;':
                for state in states:
                    constants = dict(state)
                    for line in blocks[label][:-1]:
                        update_facts(
                            line, constants, locals_, address_taken, tags, projected, shared_tags, escaped_fields
                        )
                    if nonowning_place('_0', constants, locals_, tags):
                        constants['immediate:_0'] = 'yes'
                    result = set(constants.items()) if result is None else result.intersection(constants.items())
        if result:
            return_facts.update(result)
    return set(inputs)


def raw_heap_handoffs(function: str, blocks: dict[str, list[str]], locals_: dict[str, str]) -> dict[str, str]:
    """Verify the raw ID release or result handoff before ordinary wrapper drop."""
    ty = locals_.get('_1', '')
    if ty == 'TaskState' and re.fullmatch(r'scheduler::<impl at [^>]+>::drop_with', function):
        member = '((_1 as Blocked).0: heap::HeapId)'
        return task_state_handoffs(blocks, re.compile(rf'(_\d+) = copy {re.escape(member)};'), member)
    if ty == 'EitherStr' and re.fullmatch(r'value::<impl at [^>]+>::into_value', function):
        member = '((_1 as Heap).0: heap::HeapId)'
        return {
            label: f'moved:{member}'
            for label, lines in blocks.items()
            if len(lines) == 3
            and (source := re.fullmatch(rf'(_\d+) = copy {re.escape(member)};', lines[0]))
            and lines[1] == f'_0 = value::Value::Ref(copy {source[1]});'
            and returns_through_drop(lines[-1], blocks)
        }
    if ty != "HeapAllocation<'_, T>" or not re.fullmatch(r'heap::<impl at [^>]+>::(?:into_id|drop_with)', function):
        return {}
    # Taking the optional RAII reader does not invalidate the handoff of the ID.
    id_field = 'released:(_1.0: heap::HeapId)'
    result: dict[str, str] = {}
    for label, lines in blocks.items():
        if function.endswith('::into_id'):
            if (
                len(lines) == 2
                and (owner := LOCAL_LEND.fullmatch(lines[0]))
                and owner[3] == '_1'
                and not owner[2]
                and re.fullmatch(rf"_0 = HeapAllocation::<'_, T>::id\((?:move|copy) {owner[1]}\) -> .+", lines[1])
                and sum('_0' in MIR_LOCAL.findall(line) for body in blocks.values() for line in body) == 1
                and all(
                    '_1' not in MIR_LOCAL.findall(line)
                    or line == lines[0]
                    or FLOW_DROP.fullmatch(line) is not None
                    and line.startswith('drop(_1)')
                    or re.fullmatch(r"_\d+ = &mut \(_1\.2: std::option::Option<heap::HeapObjectRead<'_, T>>\);", line)
                    for body in blocks.values()
                    for line in body
                )
            ):
                result[label] = id_field
        elif len(lines) >= 3 and (field := re.fullmatch(r'(_\d+) = copy \(_1\.0: heap::HeapId\);', lines[-3])):
            if (
                wrapper := re.fullmatch(rf'(_\d+) = value::Value::Ref\((?:move|copy) {field[1]}\);', lines[-2])
            ) and re.fullmatch(
                rf'_\d+ = value::Value::drop_with::<C>\((?:move|copy) {wrapper[1]}, copy _2\) -> .+', lines[-1]
            ):
                result[label] = id_field
    return result


def returns_through_drop(jump: str, blocks: dict[str, list[str]]) -> bool:
    if not (edge := GOTO.fullmatch(jump)) or len(blocks.get(edge[1], [])) != 1:
        return False
    drop = re.fullmatch(r'drop\(_1\) -> \[return: (bb\d+), unwind [^\]]+\];', blocks[edge[1]][0])
    return drop is not None and blocks.get(drop[1]) == ['return;']


def task_state_handoffs(blocks: dict[str, list[str]], source: re.Pattern[str], member: str) -> dict[str, str]:
    return {
        edge[2]: f'moved:{member}'
        for lines in blocks.values()
        if len(lines) == 2
        and (copy := source.fullmatch(lines[0]))
        and (
            edge := re.fullmatch(
                r'(_\d+) = <C as ContainsHeap>::heap_mut\(copy _2\) -> \[return: (bb\d+), unwind: bb\d+\];', lines[1]
            )
        )
        and blocks.get(edge[2])
        and len(blocks[edge[2]]) == 1
        and sum(edge[2] in re.findall(r'\bbb\d+\b', block[-1]) for block in blocks.values()) == 1
        and re.fullmatch(rf'_0 = Heap::dec_ref\(copy {edge[1]}, copy {copy[1]}\) -> .+', blocks[edge[2]][0])
    }


def collapse_projected_reborrows(blocks: dict[str, list[str]], locals_: dict[str, str]) -> dict[str, list[str]]:
    """Give a projection its original place when the reference itself never escapes."""
    if any(ty.startswith(('*const ', '*mut ')) for ty in locals_.values()):
        return blocks
    counts: Counter[str] = Counter()
    projected: Counter[str] = Counter()
    definitions: defaultdict[str, list[str]] = defaultdict(list)
    deref = re.compile(r'\(\*(_\d+)\)')
    for block in blocks.values():
        for line in block:
            counts.update(MIR_LOCAL.findall(line))
            projected.update(deref.findall(line))
            if (lend := LOCAL_LEND.fullmatch(line)) and '[' not in lend[3] and place_path(lend[3]) is not None:
                definitions[lend[1]].append(lend[3])
    aliases = {
        local: places[0]
        for local, places in definitions.items()
        if len(places) == 1
        and projected[local]
        and counts[local] == projected[local] + 1
        and not any(source in definitions for source in MIR_LOCAL.findall(places[0]))
    }
    if not aliases:
        return blocks
    # One level is enough: retaining a nested borrow also retains the original
    # escape check on the ultimate base. Do not rewrite the defining borrow.
    return {
        label: [
            ''
            if (lend := LOCAL_LEND.fullmatch(line)) and lend[1] in aliases
            else deref.sub(lambda match: aliases.get(match[1], match[0]), line)
            for line in block
        ]
        for label, block in blocks.items()
    }


def has_exposing_raw_pointers(blocks: dict[str, list[str]], locals_: dict[str, str]) -> bool:
    raw = {local for local, ty in locals_.items() if ty.startswith(('*mut ', '*const '))}
    if not raw:
        return False
    definitions: Counter[str] = Counter()
    for block in blocks.values():
        for line in block:
            mentioned = set(MIR_LOCAL.findall(line)) & raw
            if not mentioned:
                continue
            if (fake := re.fullmatch(r'(_\d+) = &raw const \(fake\) .+;', line)) and mentioned == {fake[1]}:
                definitions[fake[1]] += 1
            elif not re.fullmatch(r'_\d+ = PtrMetadata\((?:move|copy) _\d+\);', line):
                return True
    return any(definitions[local] != 1 for local in raw)


VEC_INDEX = re.compile(r'<(?:std::vec::)?Vec<(.+)> as (?:std::ops::)?(Index|IndexMut)<usize>>::index(?:_mut)?')
INDEX_SUM = re.compile(r'AddWithOverflow\((copy _\d+|const \d+_usize), (copy _\d+|const \d+_usize)\);')
INDEX_SUM_VALUE = re.compile(r'(?:move|copy) \((_\d+)\.0: usize\);')


def canonical_index_projections(
    blocks: dict[str, list[str]], locals_: dict[str, str]
) -> tuple[dict[str, list[str]], dict[str, tuple[str, frozenset[str]]]]:
    """Name repeated Vec indices, without proving distinct indices disjoint."""
    if not any(' as Index' in block[-1] or ' as std::ops::Index' in block[-1] for block in blocks.values()):
        return blocks, {}
    if has_exposing_raw_pointers(blocks, locals_):
        return blocks, {}
    deref = re.compile(r'\(\*(_\d+)\)')
    uses: Counter[str] = Counter()
    projections: Counter[str] = Counter()
    definitions: defaultdict[str, list[str]] = defaultdict(list)
    for block in blocks.values():
        for line in block:
            uses.update(MIR_LOCAL.findall(line))
            projections.update(deref.findall(line))
            lhs, sep, rhs = line.partition(' = ')
            if sep and MIR_LOCAL.fullmatch(lhs):
                definitions[lhs].append(rhs)

    predecessors: defaultdict[str, list[str]] = defaultdict(list)
    successors: dict[str, tuple[str, ...]] = {}
    lent_scalars = {
        lend[3]
        for block in blocks.values()
        for line in block
        if (lend := LOCAL_LEND.fullmatch(line)) and lend[2] and MIR_LOCAL.fullmatch(lend[3])
    }
    for label, block in blocks.items():
        edges = normal_edges(block[-1], {}, set())
        if edges is None:
            return blocks, {}
        successors[label] = tuple(target for target, _ in edges)
        for target in successors[label]:
            predecessors[target].append(label)

    def index_stays_current(reference: str, call: str, key: str) -> bool:
        """A dereference uses the index captured at the call, not its later value."""
        deps = set(MIR_LOCAL.findall(key))
        if deps & lent_scalars:
            return False
        pending = [(label, False) for label in successors[call]]
        seen: set[tuple[str, bool]] = set()
        while pending:
            label, changed = pending.pop()
            if (label, changed) in seen or label not in blocks:
                continue
            seen.add((label, changed))
            for line in blocks[label]:
                if changed and f'(*{reference})' in line:
                    return False
                if line.partition(' = ')[0] in deps:
                    changed = True
            if label != call:
                pending.extend((target, changed) for target in successors[label])
        return True

    def index(operand: str, label: str) -> str:
        if not (local := LOCAL_COPY.fullmatch(operand)):
            return operand if UNSIGNED_CONST.fullmatch(operand) else ''
        found = definitions[local[1]]
        # Restrict symbolic arithmetic to the same two scalar operands. The
        # original locals and each scalar dependency kill facts when redefined.
        if len(found) == 1 and (projection := INDEX_SUM_VALUE.fullmatch(found[0])):
            sums = definitions[projection[1]]
            prev = predecessors[label]
            if (
                len(sums) == 1
                and len(prev) == 1
                and len(blocks[prev[0]]) >= 2
                and blocks[prev[0]][-2] == f'{projection[1]} = {sums[0]}'
                and blocks[prev[0]][-1].startswith(f'assert(!move ({projection[1]}.1: bool),')
                and blocks[label][-2] == f'{local[1]} = {found[0]}'
                and (total := INDEX_SUM.fullmatch(sums[0]))
            ):
                return ' + '.join(total.groups())
        return local[1] if locals_.get(local[1]) == 'usize' else ''

    groups: defaultdict[tuple[str, str, str], list[tuple[str, str, str]]] = defaultdict(list)
    for label, block in blocks.items():
        dest, _, rhs = block[-1].partition(' = ')
        callee = call_name(rhs)
        if not (method := VEC_INDEX.fullmatch(callee)) or not projections[dest] or uses[dest] != projections[dest] + 1:
            continue
        if len(definitions[dest]) != 1:
            continue
        args = call_args(rhs, callee)
        if len(args) != 2 or not (receiver := LOCAL_COPY.fullmatch(args[0])) or not (key := index(args[1], label)):
            continue
        base = receiver[1]
        source = ''
        receiver_defs = definitions[base]
        if (
            uses[base] == 2
            and len(receiver_defs) == 1
            and (borrow := re.fullmatch(r'&(mut )?\(\*(_\d+)\);', receiver_defs[0]))
        ):
            source = f'{base} = {receiver_defs[0]}'
            base = borrow[2]
        # Only the original vector reference; no heap or VM field aliasing.
        if (
            not definitions[base]
            and locals_.get(base) == f'&mut std::vec::Vec<{method[1]}>'
            and index_stays_current(dest, label, key)
        ):
            groups[base, key, method[1]].append((dest, label, source))
    dependencies: dict[str, tuple[str, frozenset[str]]] = {}
    aliases: dict[str, str] = {}
    calls: dict[str, str] = {}
    reborrows: set[str] = set()
    next_local = max(int(local[1:]) for local in locals_ if MIR_LOCAL.fullmatch(local)) + 1
    for (base, key, element), accesses in groups.items():
        if len(accesses) < 2:
            continue
        synthetic = f'_{next_local}'
        next_local += 1
        locals_[synthetic] = f'&mut {element}'
        dependencies[synthetic] = base, frozenset(MIR_LOCAL.findall(key))
        for alias, label, lend in accesses:
            target = re.search(r'\breturn: (bb\d+)\b', blocks[label][-1])
            if target:
                aliases[alias] = synthetic
                calls[label] = f'goto -> {target[1]};'
                if lend:
                    reborrows.add(lend)
    if not aliases:
        return blocks, {}
    return {
        label: [
            calls[label]
            if label in calls and i == len(block) - 1
            else ''
            if line in reborrows
            else deref.sub(lambda match: f'(*{aliases[match[1]]})' if match[1] in aliases else match[0], line)
            for i, line in enumerate(block)
        ]
        for label, block in blocks.items()
    }, dependencies


def invalidate_index_projections(
    line: str, facts: dict[str, str], indexed: dict[str, tuple[str, frozenset[str]]], *, terminator: bool = False
) -> None:
    if not indexed or not facts:
        return
    lhs, sep, _ = line.partition(' = ')
    used = set(MIR_LOCAL.findall(line))
    writes: set[str] = set(MIR_LOCAL.findall(lhs)) if sep else set()
    # A mutable borrow or write can affect another index into the same Vec.
    if (lend := LOCAL_LEND.fullmatch(line)) and lend[2]:
        writes.update(MIR_LOCAL.findall(lend[3]))
    if terminator and call_name(line.partition(' = ')[2]):
        writes.update(used)
    changed_bases = {indexed[root][0] for root in writes & indexed.keys()}
    if terminator and (dropped := FLOW_DROP.fullmatch(line)):
        # Check the overwritten value against its old facts first. The
        # assignment in the normal successor invalidates other index aliases.
        used.difference_update(MIR_LOCAL.findall(dropped[1]))
    for root, (base, deps) in indexed.items():
        if base in changed_bases or base in used or (sep and lhs in deps):
            forget_place(facts, root)


ASYNC_PAYLOAD = r'(?:asyncio::)?(?:TaskFuture|ExternalFuture|WaitFuture|GatherFuture)'
HEAP_PAYLOAD_GET = re.compile(rf"(?:heap::)?HeapRead(?:Mut)?::<'_, {ASYNC_PAYLOAD}>::get(?:_mut)?")
HEAP_CAPABILITY_DEREF = re.compile(
    rf'<(?:heap::)?Heap(?:ObjectRead|ReadMut)<[^,]+, {ASYNC_PAYLOAD}> as (?:std::ops::)?Deref>::deref'
)
HEAP_CAPABILITY_TYPE = re.compile(rf'&?(?:heap::)?Heap(?:ObjectRead|ReadMut|Read)<[^,]+, {ASYNC_PAYLOAD}>')


def canonical_heap_payload(
    blocks: dict[str, list[str]], locals_: dict[str, str]
) -> tuple[dict[str, list[str]], str, str]:
    """Unify direct projections into one stable async capability, not arbitrary heap IDs."""
    if not any(ASYNC_PAYLOAD_TYPE.fullmatch(ty.removeprefix('&mut ').removeprefix('&')) for ty in locals_.values()):
        return blocks, '', ''
    if any(ty.startswith(('*const ', '*mut ')) for ty in locals_.values()):
        return blocks, '', ''
    deref = re.compile(r'\(\*(_\d+)\)')
    counts: Counter[str] = Counter()
    projections: Counter[str] = Counter()
    definitions: defaultdict[str, list[str]] = defaultdict(list)
    for block in blocks.values():
        for line in block:
            counts.update(MIR_LOCAL.findall(line))
            projections.update(deref.findall(line))
            lhs, separator, rhs = line.partition(' = ')
            if separator and MIR_LOCAL.fullmatch(lhs):
                definitions[lhs].append(rhs)

    def capability(local: str, seen: frozenset[str]) -> str:
        if local in seen or len(definitions[local]) > 1 or not HEAP_CAPABILITY_TYPE.fullmatch(locals_.get(local, '')):
            return ''
        if definitions[local]:
            rhs = definitions[local][0]
            if borrow := re.fullmatch(r'&(_\d+);', rhs):
                return capability(borrow[1], seen | {local})
            callee = call_name(rhs)
            if HEAP_CAPABILITY_DEREF.fullmatch(callee):
                args = call_args(rhs, callee)
                if len(args) == 1 and (owner := LOCAL_COPY.fullmatch(args[0])):
                    return capability(owner[1], seen | {local})
                return ''
        return local

    payloads: dict[str, str] = {}
    for local, assignments in list(definitions.items()):
        if len(assignments) != 1:
            continue
        rhs = assignments[0]
        callee = call_name(rhs)
        if not HEAP_PAYLOAD_GET.fullmatch(callee):
            continue
        args = call_args(rhs, callee)
        if len(args) != 2 or not (owner := LOCAL_COPY.fullmatch(args[0])):
            return blocks, '', ''
        if not (root := capability(owner[1], frozenset())):
            return blocks, '', ''
        payloads[local] = root
    if len(payloads) < 2 or len(set(payloads.values())) != 1:
        return blocks, '', ''
    if any(counts[local] != projections[local] + 1 for local in payloads):
        return blocks, '', ''
    types = {locals_.get(local, '').removeprefix('&mut ').removeprefix('&') for local in payloads}
    if len(types) != 1 or not ASYNC_PAYLOAD_TYPE.fullmatch(next(iter(types))):
        return blocks, '', ''
    synthetic = f'_{max(int(local[1:]) for local in locals_) + 1}'
    locals_[synthetic] = f'&mut {next(iter(types))}'
    return (
        {
            label: [
                deref.sub(lambda match: f'(*{synthetic})' if match[1] in payloads else match[0], line) for line in block
            ]
            for label, block in blocks.items()
        },
        synthetic,
        next(iter(payloads.values())),
    )


ASYNC_PAYLOAD_TYPE = re.compile(ASYNC_PAYLOAD)


def can_change_heap_payload(line: str, effect: tuple[str, str] | None, payload: str) -> bool:
    if FLOW_DROP.fullmatch(line):
        return True
    if effect and effect[0] in ('take', 'replace', 'len', 'is_empty', 'is_none', 'is_some'):
        if (receiver := MIR_LOCAL.search(effect[1])) and receiver[0] == payload:
            return False
    callee = call_name(line.partition(' = ')[2])
    if not callee or HEAP_PAYLOAD_GET.fullmatch(callee) or HEAP_CAPABILITY_DEREF.fullmatch(callee):
        return False
    return not re.fullmatch(
        r"value::Value::clone_with_heap::<(?:heap::)?HeapReader<'_>>"
        r'|<RunError as Clone>::clone|<TaskId as std::default::Default>::default'
        r'|heap_traits::DropGuard::<.+>::(?:into_parts|into_inner)',
        callee,
    )


def enum_payload_layout(ty: str, tags: RuntimeTags) -> tuple[tuple[str, int], ...]:
    if ty in tags.enum_payloads:
        return tags.enum_payloads[ty]
    if tags.enum_payloads and option_arg(ty) is not None:
        return (('None', 0), ('Some', 1))
    if tags.enum_payloads and result_args(ty) is not None:
        return (('Ok', 1), ('Err', 1))
    return ()


def record_variant_moves(
    line: str,
    state: dict[str, str],
    address_taken: set[str],
    escaped_fields: dict[str, set[tuple[str, ...]]],
    locals_: dict[str, str],
    tags: RuntimeTags,
) -> None:
    if 'move (' not in line or not tags.enum_payloads:
        return
    destination = place_path(line.partition(' = ')[0])
    for operand, _ in typed_operands(line, locals_):
        if (
            f'move {operand}' in line
            and operand.startswith('(')
            and (path := place_path(operand))
            and '*' not in path
            and not any(part.startswith('[') for part in path)
            and (destination is None or not paths_overlap(path, destination))
            and not escaped(operand, address_taken, escaped_fields)
        ):
            state[f'moved:{operand}'] = 'yes'


@lru_cache(maxsize=8192)
def local_assignment(line: str) -> re.Match[str] | None:
    return LOCAL_ASSIGN.fullmatch(line)


def update_facts(
    line: str,
    constants: dict[str, str],
    locals_: dict[str, str],
    address_taken: set[str],
    tags: RuntimeTags,
    projected: set[str],
    shared_tags: dict[str, str],
    escaped_fields: dict[str, set[tuple[str, ...]]],
) -> None:
    if (lend := LOCAL_LEND.fullmatch(line)) and lend[2] and locals_.get(lend[3]) == 'usize':
        forget_place(constants, lend[3])
    if assign := local_assignment(line):
        destination = assign[1]
        old_immediate = inline_payload(assign[2], constants, locals_, tags)
        if assign[2].startswith(('copy ', 'move ')):
            old_immediate = nonowning_place(assign[2][5:], constants, locals_, tags)
        old_size = constants.get(f'tag:size:{assign[2][5:]}', '') if assign[2].startswith(('copy ', 'move ')) else ''
        fields = tuple_facts(destination, locals_.get(destination, ''), assign[2], constants, locals_, tags)
        forget_place(constants, destination)
        if (part := GUARD_VEC_PART.fullmatch(assign[2])) and constants.pop(f'tag:guard_parts:{part[1]}', None):
            if trackable_place(f'(*{destination})', address_taken, projected, escaped_fields):
                constants[f'tag:size:(*{destination})'] = '0'
        if not escaped(destination, address_taken, escaped_fields):
            constants.update(fields)
            if known_empty_product(locals_.get(destination, ''), assign[2], constants, locals_, tags):
                constants[f'immediate:{destination}'] = 'yes'
            if old_size:
                constants[f'tag:size:{destination}'] = old_size
            if option_arg(locals_.get(destination, '')) and OPTION_NONE.fullmatch(assign[2] + ';'):
                constants[f'tag:size:{destination}'] = '0'
            repeat = re.fullmatch(r'\[const (.+); [\w_]+\]', assign[2]) if tags.inline_arrays else None
            if old_immediate or immediate_value(assign[2], tags) or (repeat and repeat[1] in tags.inline_arrays):
                constants[f'immediate:{destination}'] = 'yes'
            if result_args(locals_.get(destination, '')) and immediate_success(assign[2], constants, locals_, tags):
                constants[f'ok_immediate:{destination}'] = 'yes'
            if variant_tag := unit_variant_tag(locals_.get(destination, ''), assign[2], tags.unit_enums):
                constants[f'tag:{destination}'] = variant_tag
            if scalar := SCALAR.fullmatch(line):
                constants[destination] = {'false': '0', 'true': '1'}.get(scalar[2], scalar[2].partition('_')[0])
            elif (source := LOCAL_COPY.fullmatch(assign[2])) and source[1] in constants:
                constants[destination] = constants[source[1]]
            elif (
                (borrowed := SHARED_VALUE_TAG.fullmatch(assign[2]))
                and (owner := shared_tags.get(borrowed[1]))
                and trackable_place(owner, address_taken, projected, escaped_fields)
            ):
                constants[destination] = f'tag:{owner}'
            elif (tag := DISCRIMINANT.fullmatch(assign[2])) and trackable_place(
                tag[1], address_taken, projected, escaped_fields
            ):
                if option_arg(place_type(tag[1], locals_)) and constants.get(f'tag:size:{tag[1]}') == '0':
                    constants[f'tag:{tag[1]}'] = '0'
                constants[destination] = f'tag:{tag[1]}'
                if iterator := constants.get(f'next:{tag[1]}'):
                    constants[f'next:{destination}'] = iterator
            elif binop := unsigned_binop(assign[2], constants):
                if len(binop) == 2:
                    constants[f'field0:{destination}'], constants[f'field1:{destination}'] = binop
                else:
                    constants[destination] = binop[0]
            elif test := length_test(assign[2], constants):
                constants[destination] = test
            elif projection := INT_PROJECTION.fullmatch(assign[2]):
                if (value := constants.get(f'field{projection[2]}:{projection[1]}')) is not None:
                    constants[destination] = value
    elif tag_write := TAG_WRITE.fullmatch(line):
        forget_place(constants, tag_write[1])
    elif ' = ' in line:
        place, _, rhs = line.partition(' = ')
        immediate = immediate_value(rhs.removesuffix(';'), tags) or (
            rhs.startswith(('copy ', 'move ')) and nonowning_place(rhs[5:-1], constants, locals_, tags)
        )
        forget_place(constants, place)
        if trackable_place(place, address_taken, projected, escaped_fields) and place_path(place) is not None:
            if immediate:
                constants[f'immediate:{place}'] = 'yes'
            if variant_tag := unit_variant_tag(place_type(place, locals_), rhs.removesuffix(';'), tags.unit_enums):
                constants[f'tag:{place}'] = variant_tag
    record_variant_moves(line, constants, address_taken, escaped_fields, locals_, tags)


def tuple_facts(
    destination: str, ty: str, rhs: str, before: dict[str, str], locals_: dict[str, str], tags: RuntimeTags
) -> dict[str, str]:
    if not before or not ty.startswith('(') or not rhs.startswith('(') or not rhs.endswith(')'):
        return {}
    types = split_type(ty[1:-1], ',')
    operands = split_type(rhs[1:-1], ',')
    if len(types) != len(operands):
        return {}
    result: dict[str, str] = {}
    for index, (field_ty, operand) in enumerate(zip(types, operands, strict=True)):
        if not operand.startswith(('copy ', 'move ')):
            continue
        source = operand[5:]
        field_place = f'({destination}.{index}: {field_ty})'
        if relation := before.get(f'next:{source}'):
            result[f'next:{field_place}'] = relation
        if tag := before.get(f'tag:{source}'):
            result[f'tag:{field_place}'] = tag
        if nonowning_place(source, before, locals_, tags):
            result[f'immediate:{field_place}'] = 'yes'
    return result


def inline_payload(rhs: str, constants: dict[str, str], locals_: dict[str, str], tags: RuntimeTags) -> bool:
    """A single-payload std enum variant owns no more than the value it wraps."""
    if not rhs.endswith(')') or not rhs.startswith(('Option::', 'std::option::', 'Result::', 'std::result::')):
        return False
    parts = split_type(rhs, '(', limit=1)
    if len(parts) != 2 or not PAYLOAD_CONSTRUCTION.fullmatch(parts[0]):
        return False
    operand = LOCAL_COPY.fullmatch(parts[1][:-1])
    return operand is not None and nonowning_place(operand[1], constants, locals_, tags)


def immediate_success(rhs: str, facts: dict[str, str], locals_: dict[str, str], tags: RuntimeTags) -> bool:
    if operand := LOCAL_COPY.fullmatch(rhs):
        return f'ok_immediate:{operand[1]}' in facts
    head, *args = split_type(rhs, '(', limit=1)
    if (
        len(args) != 1
        or not PAYLOAD_CONSTRUCTION.fullmatch(head)
        or not head.startswith(('Result::', 'std::result::Result::'))
    ):
        return False
    return head.endswith('::Err') or inline_payload(rhs, facts, locals_, tags)


def known_empty_product(ty: str, rhs: str, facts: dict[str, str], locals_: dict[str, str], tags: RuntimeTags) -> bool:
    if not (fields := tags.products.get(ty)) or not (head := AGGREGATE.match(rhs)) or not rhs.endswith(' }'):
        return False
    if not same_spelling(head[1], ty) or rhs[head.end() - 1] != '{':
        return False
    operands = dict(field.split(': ', 1) for field in split_type(rhs[head.end() : -2].strip(), ',') if ': ' in field)
    return all(
        (operand := LOCAL_COPY.fullmatch(operands.get(field, ''))) and nonowning_place(operand[1], facts, locals_, tags)
        for field in fields
    )


def nonowning_place(place: str, constants: dict[str, str], locals_: dict[str, str], tags: RuntimeTags) -> bool:
    if f'immediate:{place}' in constants or f'moved:{place}' in constants or constants.get(f'tag:size:{place}') == '0':
        return True
    if (match := re.fullmatch(r'\(\((_\d+) as Continue\)\.0: (?:value::)?Value\)', place)) and (
        f'continue_immediate:{match[1]}' in constants
    ):
        return True
    ty = place_type(place, locals_)
    if ty == "HeapAllocation<'_, T>" and f'released:({place}.0: heap::HeapId)' in constants:
        return True
    if (fields := tags.products.get(ty)) and all(
        nonowning_place(f'({place}.{index}: {field_ty})', constants, locals_, tags)
        for index, field_ty in fields.values()
    ):
        return True
    if (tag := constants.get(f'tag:{place}')) is None:
        return False
    if (layout := enum_payload_layout(ty, tags)) and enum_payloads_empty(place, tag, layout, constants, locals_, tags):
        return True
    return (
        (option_arg(ty) is not None and tag == '0')
        or (NATIVE_ARGS.fullmatch(ty) is not None and tag == tags.argvalues_empty)
        or (ty in VALUE_TYPES and excludes_tag(tag, tags.value_ref))
        or (ty in ('CallResult', 'bytecode::vm::call::CallResult') and tags_only(tag, tags.call_result_nonowners))
        or (
            ty in tags.unit_enums
            and tags_only(tag, frozenset(tags.unit_enums[ty].values()), tags.enum_universes.get(ty, frozenset()))
        )
    )


def enum_payloads_empty(
    place: str,
    tag: str,
    layout: tuple[tuple[str, int], ...],
    facts: dict[str, str],
    locals_: dict[str, str],
    tags: RuntimeTags,
) -> bool:
    empty_tags: set[str] = set()
    places = [
        key.split(':', 1)[1].removeprefix('size:') for key in facts if key.startswith(('tag:', 'immediate:', 'moved:'))
    ]
    for index, (variant, fields) in enumerate(layout):
        prefix = f'(({place} as {variant}).'
        empty_fields: set[int] = set()
        for member in places:
            if member.startswith(prefix) and (slot := re.fullmatch(r'(\d+): .+', member[len(prefix) :])):
                if f'moved:{member}' in facts or nonowning_place(member, facts, locals_, tags):
                    empty_fields.add(int(slot[1]))
        if set(range(fields)) <= empty_fields:
            empty_tags.add(str(index))
    return tags_only(tag, frozenset(empty_tags), frozenset(str(index) for index in range(len(layout))))


def nonowning_operands(
    blocks: dict[str, list[str]],
    inputs: dict[str, set[frozenset[tuple[str, str]]]],
    locals_: dict[str, str],
    address_taken: set[str],
    tags: RuntimeTags,
    projected: set[str],
    shared_tags: dict[str, str],
    escaped_fields: dict[str, set[tuple[str, ...]]],
) -> Iterator[tuple[str, dict[int, set[str]]]]:
    for label, states in inputs.items():
        first, *rest = states
        common = dict(first.intersection(*rest))
        if not common and not any(' = ' in line for line in blocks[label][:-1]):
            continue
        safe: dict[int, set[str]] = {}
        for index, line in enumerate(blocks[label]):
            if common and MOVE.search(line):
                empty = {
                    place
                    for place, ty in typed_operands(line, locals_)
                    if not ty.startswith('&') and nonowning_place(place, common, locals_, tags)
                }
                if empty:
                    safe[index] = empty
            update_facts(line, common, locals_, address_taken, tags, projected, shared_tags, escaped_fields)
        if safe:
            yield label, safe


def value_tag_borrows(blocks: dict[str, list[str]], locals_: dict[str, str]) -> dict[str, str]:
    """Bind discriminants read through a local shared reference to an owned Value."""
    reads: dict[str, str] = {}
    for block in blocks.values():
        lends: dict[str, str] = {}
        for line in block:
            if (assign := local_assignment(line)) and (test := SHARED_VALUE_TAG.fullmatch(assign[2])):
                if owner := lends.get(test[1]):
                    reads[test[1]] = owner
            for local in MIR_LOCAL.findall(line):
                lends.pop(local, None)
            if (
                (lend := LOCAL_LEND.fullmatch(line))
                and not lend[2]
                and place_path(lend[3]) is not None
                and locals_.get(lend[1], '').startswith('&')
            ):
                lends[lend[1]] = lend[3]
    # Each reference local must have exactly one definition, and no
    # uses other than discriminant reads and shared field borrows.
    definitions: Counter[str] = Counter()
    for block in blocks.values():
        for line in block:
            if assign := LOCAL_ASSIGN.fullmatch(line):
                definitions[assign[1]] += 1
                if (lend := LOCAL_LEND.fullmatch(line)) and reads.get(lend[1]) == lend[3] and not lend[2]:
                    continue
                if test := SHARED_VALUE_TAG.fullmatch(assign[2]):
                    line = line.replace(f'(*{test[1]})', '')
                elif re.fullmatch(r'&\(\(\(\*(_\d+)\) as \w+\)\.\d+: [^()]+\)', assign[2]):
                    line = re.sub(r'\(\*_\d+\)', '', line)
            for local in MIR_LOCAL.findall(line):
                reads.pop(local, None)
    return {local: owner for local, owner in reads.items() if definitions[local] == 1}


def storage_effects(
    blocks: dict[str, list[str]], locals_: dict[str, str], tags: RuntimeTags, shared_tags: dict[str, str]
) -> tuple[dict[str, tuple[str, str]], set[str], set[str], dict[str, set[tuple[str, ...]]]]:
    """Recognize single-use borrows passed directly into modeled readers and writers."""
    uses = Counter(local for block in blocks.values() for line in block for local in MIR_LOCAL.findall(line))
    lends = {
        lend[1]: line
        for block in blocks.values()
        for line in block
        if (lend := LOCAL_LEND.fullmatch(line)) and uses[lend[1]] == 2
    }
    modeled_lends: set[str] = set()
    effects: dict[str, tuple[str, str]] = {}
    addresses: set[str] = set()
    projected: set[str] = set()
    raw_pointers = has_exposing_raw_pointers(blocks, locals_)
    escaped_fields: defaultdict[str, set[tuple[str, ...]]] = defaultdict(set)
    if not raw_pointers:
        projected.update(local for local, ty in locals_.items() if BORROW.fullmatch(ty))
    for label, block in blocks.items():
        _, _, rhs = block[-1].partition(' = ')
        callee = call_name(rhs)
        read = STORAGE_READ.fullmatch(callee)
        write = STORAGE_WRITE.fullmatch(callee)
        element = VEC_INDEX.fullmatch(callee)
        takes_module_cache = (
            callee == 'std::mem::take::<ModuleCache>'
            and '<ModuleCache as std::default::Default>::default' in tags.empty_defaults
        )
        predicate = callee in tags.rejects_ref
        next_ = EXHAUSTING_NEXT.fullmatch(callee) or NATIVE_ITER_NEXT.fullmatch(callee)
        push = PUSH_ONE.fullmatch(callee)
        drain = FULL_DRAIN.fullmatch(callee)
        append = VEC_APPEND.fullmatch(callee)
        remove = VEC_REMOVE.fullmatch(callee)
        insert = HASH_INSERT.fullmatch(callee)
        reserve = SEQUENCE_RESERVE.fullmatch(callee)
        inline_size = SMALLVEC_INLINE_SIZE.fullmatch(callee)
        clear = (
            call_stem(callee) in tags.cleared_fields
            if '::clear_heap_values' in callee
            else callee in tags.cleared_fields
        )
        guard = GUARDED_VEC.fullmatch(callee)
        guard_destination = block[-1].partition(' = ')[0]
        guard_parts = (
            guard
            and guard[1] == 'as_parts_mut'
            and uses[guard_destination] == 3
            and all(
                line == block[-1]
                or not re.search(rf'\b{re.escape(guard_destination)}\b', line)
                or re.fullmatch(rf'_\d+ = move \({re.escape(guard_destination)}\.[01]: &mut .+\);', line)
                for rows in blocks.values()
                for line in rows
            )
        )
        take_entries = TABLE_TAKE_ENTRIES.fullmatch(callee)
        operands = (
            call_args(rhs, callee)
            if read
            or write
            or element
            or predicate
            or next_
            or push
            or drain
            or append
            or remove
            or insert
            or reserve
            or inline_size
            or clear
            or guard_parts
            or take_entries
            or takes_module_cache
            else ()
        )
        first = LOCAL_COPY.fullmatch(operands[0]) if operands else None
        receiver = LOCAL_COPY.fullmatch(operands[1]) if append and len(operands) == 2 else first
        replace = callee.startswith('std::mem::replace::<')
        direct_push = push and len(operands) == 2
        if first and first[1] in projected:
            if direct_push:
                effects[label] = 'push', f'(*{first[1]})'
            elif write and len(operands) == (2 if replace else 1):
                effects[label] = ('replace' if replace else 'pop' if write[1] else 'take'), f'(*{first[1]})'
            elif clear:
                effects[label] = 'clear', f'(*{first[1]})'
        for line in block:
            if projected:
                # Passing a reference value to an opaque callee may let the pointee escape.
                destination, _, rhs = line.partition(' = ')
                source = rhs if MIR_LOCAL.fullmatch(destination) else line
                used = MIR_LOCAL.findall(re.sub(r'\(\*_\d+\)', '', source))
                if line == block[-1] and first and (write or clear or direct_push) and used.count(first[1]) == 1:
                    used.remove(first[1])
                projected.difference_update(used)
        if receiver and (line := lends.get(receiver[1])):
            if (
                (lend := LOCAL_LEND.fullmatch(line))
                and (
                    clear
                    or len(operands)
                    == (3 if insert else 2 if replace or push or drain or append or remove or reserve or element else 1)
                )
                and (not drain or operands[1:2] in (('const RangeFull',), ('const std::ops::RangeFull',)))
                and (
                    not element
                    or (MIR_LOCAL.fullmatch(lend[3]) and locals_.get(lend[3]) == f'std::vec::Vec<{element[1]}>')
                )
                and (
                    (element and bool(lend[2]) == (element[2] == 'IndexMut'))
                    or ((read or predicate or inline_size) and not lend[2])
                    or (
                        (
                            write
                            or next_
                            or push
                            or drain
                            or append
                            or remove
                            or insert
                            or reserve
                            or clear
                            or guard_parts
                            or take_entries
                            or takes_module_cache
                        )
                        and lend[2]
                    )
                )
                and (place_path(lend[3]) is not None or DIRECT_DEREF.fullmatch(lend[3]))
                and ('[' not in lend[3] or line in block)
                and (not predicate or place_type(lend[3], locals_) in VALUE_TYPES)
            ):
                modeled_lends.add(line)
                if predicate:
                    operation = 'rejects_ref'
                elif next_:
                    operation = 'next'
                elif push:
                    operation = 'push'
                elif drain:
                    operation = 'drain'
                elif append:
                    operation = 'append_source'
                elif remove:
                    operation = 'remove'
                elif insert:
                    operation = 'insert'
                elif clear:
                    operation = 'clear'
                elif guard_parts:
                    operation = 'guard_parts'
                elif take_entries:
                    operation = 'take_entries'
                elif element:
                    operation = 'element'
                elif inline_size or reserve:
                    continue
                elif read:
                    operation = read[1] or read[2]
                else:
                    operation = 'replace' if replace else 'pop' if write and write[1] else 'take'
                effects[label] = operation, lend[3]
    for block in blocks.values():
        for line in block:
            if line in modeled_lends:
                continue
            lend = LOCAL_LEND.fullmatch(line)
            if lend and not lend[2] and shared_tags.get(lend[1]) == lend[3]:
                continue
            path = place_path(lend[3]) if lend and lend[2] and not raw_pointers else None
            if path and path[-1].isdigit():
                escaped_fields[path[0]].add(path)
            else:
                addresses.update(LOCAL_ADDRESS.findall(line))
    for label, (_, place) in list(effects.items()):
        if '*' in place and (root := MIR_LOCAL.search(place)) and root[0] not in projected:
            del effects[label]
            addresses.add(root[0])
        if effects.get(label, ('', ''))[0] == 'element':
            destination = blocks[label][-1].partition(' = ')[0]
            if destination not in projected:
                addresses.add(place)
                del effects[label]
    return effects, addresses, projected, escaped_fields


def storage_return(
    line: str,
    effect: tuple[str, str] | None,
    before: dict[str, str],
    edges: list[tuple[str, dict[str, str]]],
    address_taken: set[str],
    tags: RuntimeTags,
    locals_: dict[str, str],
    escaped_fields: dict[str, set[tuple[str, ...]]],
) -> None:
    if not edges:
        return
    destination, _, rhs = line.partition(' = ')
    if effect:
        operation, place = effect
        root = MIR_LOCAL.search(place)
        if not root or root[0] in MIR_LOCAL.findall(destination):
            return
        if operation == 'clear':
            callee = call_name(rhs)
            for field_ in tags.cleared_fields.get(callee) or tags.cleared_fields[call_stem(callee)]:
                field_ = field_.replace('(*_1)', place)
                if not escaped(field_, address_taken, escaped_fields):
                    forget_place(edges[0][1], field_)
                    edges[0][1][f'immediate:{field_}'] = 'yes'
            return
        if escaped(place, address_taken, escaped_fields):
            return
        key = f'tag:size:{place}'
        size = before.get(key, '')
        _, state = edges[0]
        safe_destination = MIR_LOCAL.fullmatch(destination) and not escaped(destination, address_taken, escaped_fields)
        if operation == 'element':
            # The element is non-owning when borrowed, but a later write through
            # an IndexMut result can change the container's contents.
            forget_place(state, place)
            if safe_destination and nonowning_place(place, before, locals_, tags):
                state[f'immediate:(*{destination})'] = 'yes'
        elif operation == 'guard_parts':
            forget_place(state, place)
            if safe_destination and before.get(f'tag:guard_empty:{place}'):
                state[f'tag:guard_parts:{destination}'] = 'yes'
        elif operation == 'take_entries':
            forget_place(state, place)
            state[key] = '0'
        elif operation == 'insert':
            forget_place(state, place)
            state[key] = '!0'
            if size == '0' and safe_destination:
                state[f'tag:{destination}'] = '0'
        elif operation == 'replace':
            args = call_args(rhs, call_name(rhs))
            source = LOCAL_COPY.fullmatch(args[1])
            forget_place(state, place)
            ty = place_type(place, locals_)
            if immediate_value(args[1], tags) or (source and nonowning_place(source[1], before, locals_, tags)):
                state[f'immediate:{place}'] = 'yes'
            if new_tag := unit_variant_tag(ty, args[1], tags.unit_enums):
                state[f'tag:{place}'] = new_tag
            if safe_destination:
                if nonowning_place(place, before, locals_, tags):
                    state[f'immediate:{destination}'] = 'yes'
                if old_tag := before.get(f'tag:{place}'):
                    state[f'tag:{destination}'] = old_tag
        elif operation in ('pop', 'take', 'next', 'push', 'drain', 'append_source', 'remove'):
            # Further next() calls on these standard or native iterators cannot
            # refill them. An earlier None still establishes exhaustion.
            exhaustion = (
                {k: v for k, v in state.items() if k.startswith('next:') and v == key} if operation == 'next' else {}
            )
            forget_place(state, place)
            state.update(exhaustion)
            if operation in ('take', 'drain', 'append_source'):
                state[key] = '0'
            elif operation == 'push':
                # Avoid spending the drop-flag path budget counting loop pushes.
                state[key] = str(int(size) + 1) if size.isdigit() and int(size) < 3 else '!0'
            elif size.isdigit():
                state[key] = str(max(0, int(size) - 1))
            if safe_destination:
                if operation in ('take', 'drain') and size.isdigit():
                    state[f'tag:size:{destination}'] = size
                if operation in ('pop', 'next') and (size.isdigit() or size == '!0'):
                    state[f'tag:{destination}'] = str(int(size != '0'))
                if operation in ('next', 'pop'):
                    state[f'next:{destination}'] = key
        elif safe_destination:
            if operation in ('is_none', 'is_some'):
                known_tag = before.get(f'tag:{place}')
                if size == '0':
                    known_tag = '0'
                polarity = int(operation == 'is_some')
                if known_tag in ('0', '1'):
                    state[destination] = str(int(known_tag == str(polarity)))
                else:
                    state[destination] = f'tag:option:{polarity}:{place}'
            elif operation == 'rejects_ref':
                state[destination] = f'tag:rejects_ref:{place}'
            elif operation == 'len':
                state[destination] = key
            elif size.isdigit() or size == '!0':
                state[destination] = str(int(size == '0'))
            else:
                state[destination] = f'tag:empty:{place}'
    elif rhs and MIR_LOCAL.fullmatch(destination) and not escaped(destination, address_taken, escaped_fields):
        callee = call_name(rhs)
        if (
            SEQUENCE_NEW.fullmatch(callee)
            or re.fullmatch(r'(?:ahash::)?AHashMap::<.+>::new', callee)
            or STANDARD_EMPTY_DEFAULT.fullmatch(callee)
            or callee in tags.empty_defaults
        ):
            edges[0][1][f'tag:size:{destination}'] = '0'
        elif (guard := GUARDED_VEC.fullmatch(callee)) and guard[1] == 'new':
            args = call_args(rhs, callee)
            if (
                len(args) == 2
                and (contents := LOCAL_COPY.fullmatch(args[0]))
                and before.get(f'tag:size:{contents[1]}') == '0'
            ):
                edges[0][1][f'tag:guard_empty:{destination}'] = 'yes'
        elif tags.empty_execution_constructor and callee == 'ExecutionState::new':
            args = call_args(rhs, callee)
            if (
                len(args) == 2
                and (globals_ := LOCAL_COPY.fullmatch(args[0]))
                and before.get(f'tag:size:{globals_[1]}') == '0'
            ):
                edges[0][1][f'immediate:{destination}'] = 'yes'
        elif callee in tags.immediate_successes:
            edges[0][1][f'ok_immediate:{destination}'] = 'yes'
        elif re.fullmatch(r'<(?:std::result::)?Result<.+> as (?:std::ops::)?Try>::branch', callee):
            args = call_args(rhs, callee)
            if len(args) == 1 and (source := LOCAL_COPY.fullmatch(args[0])) and f'ok_immediate:{source[1]}' in before:
                edges[0][1][f'continue_immediate:{destination}'] = 'yes'
        elif re.fullmatch(r'<(?:std::result::)?Result<.+> as (?:std::ops::)?FromResidual<.+>>::from_residual', callee):
            edges[0][1][f'ok_immediate:{destination}'] = 'yes'
        elif nonowning_sequence_call(rhs, callee, destination, before, locals_, tags):
            edges[0][1][f'immediate:{destination}'] = 'yes'
        elif LENGTH_PRESERVING_ITER.fullmatch(callee):
            args = call_args(rhs, callee)
            if len(args) == 1 and args[0].startswith(('copy ', 'move ')):
                if size := before.get(f'tag:size:{args[0][5:]}'):
                    edges[0][1][f'tag:size:{destination}'] = size
        elif callee in tags.borrowed_clones or (
            callee in tags.immediate_results and locals_.get(destination) in VALUE_TYPES
        ):
            edges[0][1][f'immediate:{destination}'] = 'yes'
    elif switch := SWITCH.fullmatch(line):
        test = before.get(switch[1], '')
        iterator = before.get(f'next:{switch[1]}')
        for _, state in edges:
            condition = state.get(test)
            if iterator is not None and condition == '0':
                state[iterator] = '0'
            if length := LEN_TEST.fullmatch(test):
                if condition in (('1', '!0') if length[1] == 'eq' else ('0', '!1')):
                    state[length[3]] = length[2]
            if test.startswith('tag:option:') and condition in ('0', '1', '!0', '!1'):
                _, _, polarity, place = test.split(':', 3)
                outcome = condition in ('1', '!0')
                state[f'tag:{place}'] = polarity if outcome else str(1 - int(polarity))
            if condition not in ('1', '!0'):
                continue
            if test.startswith('tag:empty:'):
                state[f'tag:size:{test.removeprefix("tag:empty:")}'] = '0'
            elif test.startswith('tag:rejects_ref:'):
                state[f'immediate:{test.removeprefix("tag:rejects_ref:")}'] = 'yes'


EXHAUSTING_NEXT = re.compile(
    r'<(?:(?:std::vec|std::collections::vec_deque|std::array)::(?:IntoIter|Drain)<.+>'
    r'|(?:std::iter::)?Rev<std::vec::(?:IntoIter|Drain)<.+>>) as (?:std::iter::)?Iterator>::next'
)


def nonowning_sequence_call(
    rhs: str, callee: str, destination: str, facts: dict[str, str], locals_: dict[str, str], tags: RuntimeTags
) -> bool:
    if not tags.inline_generators or not any(
        word in callee for word in ('::map::', '::take', '::collect::', '::into_boxed_slice', '::try_into')
    ):
        return False
    args = call_args(rhs, callee)
    if len(args) == 2 and re.fullmatch(
        r"<std::slice::Iter<'_, value::Value> as (?:std::iter::)?Iterator>::map::<.+>", callee
    ):
        return args[1] == 'value::Value::copy_immediate' and args[1] in tags.inline_generators
    if len(args) == 2 and (
        mapper := re.fullmatch(
            r'<std::ops::Range<usize> as (?:std::iter::)?Iterator>::map::<'
            r'(?:std::option::)?Option<value::Value>, (\{closure@[^}]+\})>',
            callee,
        )
    ):
        return mapper[1] in tags.inline_generators and args[1] == f'const ZeroSized: {mapper[1]}'
    if len(args) == 2 and (
        repeat := re.fullmatch(
            r'<(?:std::iter::)?RepeatWith<(\{closure@[^}]+\})> as (?:std::iter::)?Iterator>::take', callee
        )
    ):
        return (
            repeat[1] in tags.inline_generators
            and re.fullmatch(
                rf'const (?:std::iter::)?RepeatWith::<{re.escape(repeat[1])}> \{{\{{ repeater: ZeroSized: {re.escape(repeat[1])} \}}\}}',
                args[0],
            )
            is not None
        )
    if (
        len(args) != 1
        or not (source := LOCAL_COPY.fullmatch(args[0]))
        or not nonowning_place(source[1], facts, locals_, tags)
    ):
        return False
    return bool(
        re.fullmatch(
            r'<(?:std::iter::)?(?:Take|Map)<.+> as (?:std::iter::)?Iterator>::collect::<(?:std::vec::)?Vec<.+>>', callee
        )
        or re.fullmatch(r'(?:std::vec::)?Vec::<.+>::into_boxed_slice', callee)
        or sequence_try_into_array(callee, [(source[1], locals_.get(source[1], ''))], locals_.get(destination, ''))
    )


def checked_option_overwrites(blocks: dict[str, list[str]], locals_: dict[str, str]) -> Iterator[str]:
    """Prove a checked Option slot remains empty until it is overwritten."""
    calls: dict[str, tuple[str, str, bool, str]] = {}
    for label, block in blocks.items():
        if len(block) < 2:
            continue
        call = LOCAL_ASSIGN.fullmatch(block[-1])
        lend = LOCAL_LEND.fullmatch(block[-2])
        if not call or locals_.get(call[1]) != 'bool' or not lend or lend[2] or place_path(lend[3]) is None:
            continue
        if not (ty := option_arg(place_type(lend[3], locals_))):
            continue
        callee = call_name(call[2])
        if not (read := STORAGE_READ.fullmatch(callee)) or read[2] is None:
            continue
        if call_args(call[2], callee) != (f'move {lend[1]}',) or callee not in {
            f'Option::<{ty}>::{read[2]}',
            f'std::option::Option::<{ty}>::{read[2]}',
        }:
            continue
        if target := re.search(r'\breturn: (bb\d+)\b', call[2]):
            calls[label] = target[1], call[1], read[2] == 'is_none', lend[3]
    if not calls:
        return
    predecessors: defaultdict[str, set[str]] = defaultdict(set)
    successors: dict[str, tuple[str, ...]] = {}
    for label, block in blocks.items():
        edges = normal_edges(block[-1], {}, set())
        if edges is None:
            return
        successors[label] = tuple(target for target, _ in edges)
        for target in successors[label]:
            predecessors[target].add(label)
    for label, (branch, test, empty, place) in calls.items():
        if branch == 'bb0' or predecessors[branch] != {label} or len(blocks.get(branch, ())) != 1:
            continue
        switch = SWITCH.fullmatch(blocks[branch][0])
        if not switch or switch[1] != test:
            continue
        edges = normal_edges(blocks[branch][0], {test: str(int(empty))}, set())
        other = normal_edges(blocks[branch][0], {test: str(int(not empty))}, set())
        if not edges or len(edges) != 1 or not other or edges[0][0] == other[0][0]:
            continue
        previous, current = branch, edges[0][0]
        used = set(MIR_LOCAL.findall(place))
        seen = {'bb0', label, branch}
        while current in blocks and current not in seen and predecessors[current] == {previous}:
            seen.add(current)
            statements = blocks[current]
            if any(
                (assign := LOCAL_ASSIGN.fullmatch(line)) is None
                or assign[1] in used
                or ('move ' in assign[2] and used.intersection(MIR_LOCAL.findall(assign[2])))
                for line in statements[:-1]
            ):
                break
            if (drop := FLOW_DROP.fullmatch(statements[-1])) and drop[1] == place:
                yield current
                break
            if len(successors[current]) != 1 or not statements[-1].startswith(('goto ->', 'assert(')):
                break
            previous, current = current, successors[current][0]


def exhausted_iterator_drops(blocks: dict[str, list[str]], address_taken: set[str]) -> Iterator[str]:
    """Recognize a drop reached only by reading None from a standard owning iterator."""
    predecessors: defaultdict[str, set[str]] = defaultdict(set)
    for label, statements in blocks.items():
        choices = normal_edges(statements[-1], {}, address_taken)
        if choices is None:
            return
        for target, _ in choices:
            predecessors[target].add(label)
    for label, statements in blocks.items():
        if len(statements) != 2:
            continue
        assign = LOCAL_ASSIGN.fullmatch(statements[0])
        switch = SWITCH.fullmatch(statements[1])
        if not assign or not switch or assign[1] != switch[1] or not (tag := DISCRIMINANT.fullmatch(assign[2])):
            continue
        cases = EDGE.findall(switch[2])
        if not cases or cases[0][0] != '0':
            continue
        target = cases[0][1]
        if target == 'bb0' or any(other == target for _, other in cases[1:]) or predecessors[target] != {label}:
            continue
        if label == 'bb0' or len(predecessors[label]) != 1 or len(blocks[target]) != 1:
            continue
        dropped = LOCAL_DROP.fullmatch(blocks[target][0])
        previous = blocks[next(iter(predecessors[label]))]
        if not dropped or len(previous) < 2:
            continue
        result, _, rhs = previous[-1].partition(' = ')
        callee = call_name(rhs)
        borrow = LOCAL_ASSIGN.fullmatch(previous[-2])
        if (
            borrow
            and borrow[2] == f'&mut {dropped[1]}'
            and result == tag[1]
            and EXHAUSTING_NEXT.fullmatch(callee)
            and call_args(rhs, callee) in ((f'copy {borrow[1]}',), (f'move {borrow[1]}',))
        ):
            yield target


def live_at_entry(
    blocks: dict[str, list[str]], address_taken: set[str], *, observe_receiver: bool = False
) -> dict[str, set[str]] | None:
    """Keep only facts whose locals have a future MIR use before a direct redefinition."""
    inputs: dict[str, set[str]] = {}
    edges: dict[str, set[str]] = {}
    definitions: dict[str, set[str]] = {}
    users: defaultdict[str, set[str]] = defaultdict(set)
    for label, block in blocks.items():
        successors = normal_edges(block[-1], {}, address_taken)
        if successors is None or any(target not in blocks for target, _ in successors):
            return None
        edges[label] = {target for target, _ in successors}
        for target in edges[label]:
            users[target].add(label)
        used: set[str] = set()
        defined: set[str] = set()
        for line in block:
            if assign := LOCAL_ASSIGN.fullmatch(line):
                used.update(set(MIR_LOCAL.findall(assign[2])) - defined)
                defined.add(assign[1])
            else:
                used.update(set(MIR_LOCAL.findall(line)) - defined)
        if observe_receiver and block[-1] == 'return;':
            used.update({'_0', '_1'} - defined)
        inputs[label] = used
        definitions[label] = defined
    pending = deque(reversed(blocks))
    while pending:
        label = pending.popleft()
        downstream = {local for target in edges[label] for local in inputs[target]}
        new = inputs[label] | (downstream - definitions[label])
        if new != inputs[label]:
            inputs[label] = new
            pending.extend(users[label])
    return inputs


def live_facts(state: dict[str, str], live: set[str]) -> frozenset[tuple[str, str]]:
    tags = {state[key] for key in live if key in state and state[key].startswith('tag:')}
    return frozenset(
        (key, value)
        for key, value in state.items()
        if key in tags or ((root := MIR_LOCAL.search(key)) and root[0] in live)
    )


@lru_cache(maxsize=8192)
def place_path(place: str) -> tuple[str, ...] | None:
    """Separate static fields so updating one does not erase facts about siblings."""
    if MIR_LOCAL.fullmatch(place):
        return (place,)
    if re.fullmatch(r'\(\*_\d+\)', place) and (root := MIR_LOCAL.search(place)):
        return root[0], '*'
    if place.endswith(']') and len(parts := split_type(place, '[', limit=1)) == 2:
        index = parts[1][:-1]
        if re.fullmatch(r'_\d+|\d+ of \d+', index) and (base := place_path(parts[0])):
            return (*base, f'[{index}]')
    # Match from the first top-level `: `; the type can itself contain fields or colons.
    if place.startswith('(') and place.endswith(')'):
        parts = split_type(place[1:-1], ': ', limit=1)
        if len(parts) == 2 and (field := re.fullmatch(r'(.+)\.(\d+)', parts[0])) and (base := place_path(field[1])):
            return (*base, field[2])
        variant = split_type(place[1:-1], ' as ', limit=1)
        if len(variant) == 2 and variant[1].isidentifier():
            return place_path(variant[0])
    return None


def forget_place(constants: dict[str, str], place: str) -> None:
    if not constants or not (root := MIR_LOCAL.search(place)):
        return
    path = place_path(place) or (root[0],)

    def overlaps(fact: str) -> bool:
        match = MIR_LOCAL.search(fact)
        if not match or match[0] != path[0]:
            return '[' in fact and path[0] in re.findall(r'\[(_\d+)\]', fact)
        if len(path) == 1:
            return True
        separator = fact.rfind(':', 0, match.start())
        other = place_path(fact[separator + 1 :]) or (root[0],)
        # A write to a payload does not change the enclosing discriminant.
        if fact.startswith('tag:') and not fact.startswith(('tag:size:', 'tag:guard_')):
            if len(other) < len(path) and path[: len(other)] == other and place_path(fact[4:]) is not None:
                return False
        return paths_overlap(path, other)

    for key, value in list(constants.items()):
        if overlaps(key) or (value.startswith('tag:') and overlaps(value)):
            del constants[key]


def paths_overlap(left: tuple[str, ...], right: tuple[str, ...]) -> bool:
    return all(a == b or (a.startswith('[') and b.startswith('[')) for a, b in zip(left, right))


def escaped(place: str, roots: set[str], fields: dict[str, set[tuple[str, ...]]]) -> bool:
    if MIR_LOCAL.fullmatch(place):
        return place in roots or place in fields
    if (root := MIR_LOCAL.search(place)) is None or root[0] in roots:
        return True
    if root[0] not in fields:
        return False
    path = place_path(place) or (root[0],)
    return any(paths_overlap(path, other) for other in fields[root[0]])


def trackable_place(
    place: str, address_taken: set[str], projected: set[str], escaped_fields: dict[str, set[tuple[str, ...]]]
) -> bool:
    root = MIR_LOCAL.search(place)
    return (
        root is not None
        and not escaped(place, address_taken, escaped_fields)
        and (
            not any(char in place for char in '*[')
            or (root[0] in projected and (place_path(place) is not None or DIRECT_DEREF.fullmatch(place) is not None))
        )
    )


def immediate_value(rhs: str, tags: RuntimeTags) -> bool:
    if IMMEDIATE.fullmatch(rhs):
        return True
    # Enabled only with the complete inline-value enum inventory checked.
    variant = VALUE_CONSTRUCTION.fullmatch(rhs.removeprefix('const '))
    return tags.value_ref is not None and variant is not None and variant[1] != 'Ref'


def length_test(rhs: str, constants: dict[str, str]) -> str:
    op = UNSIGNED_BINOP.fullmatch(rhs)
    if not op or op[1] == 'AddWithOverflow':
        return ''
    reverse = {'Le': 'Ge', 'Lt': 'Gt', 'Ge': 'Le', 'Gt': 'Lt'}
    for expression, literal, compare in ((op[2], op[3], op[1]), (op[3], op[2], reverse.get(op[1], op[1]))):
        if (count := UNSIGNED_CONST.fullmatch(literal)) and (local := LOCAL_COPY.fullmatch(expression)):
            size = constants.get(local[1], '')
            if not size.startswith('tag:size:'):
                continue
            if (known := constants.get(size, '')).isdigit():
                return str(int(compare_unsigned(compare, int(known), int(count[1]))))
            if count[1] == '0':
                compare = {'Le': 'Eq', 'Gt': 'Ne'}.get(compare, compare)
            if compare in ('Eq', 'Ne'):
                return f'tag:len_{compare.lower()}:{count[1]}:{size}'
    return ''


def unsigned_binop(rhs: str, constants: dict[str, str]) -> tuple[str, ...]:
    if not (op := UNSIGNED_BINOP.fullmatch(rhs)):
        return ()
    values: list[int] = []
    for arg in op.groups()[1:]:
        if literal := UNSIGNED_CONST.fullmatch(arg):
            values.append(int(literal[1]))
        elif (source := LOCAL_COPY.fullmatch(arg)) and (value := constants.get(source[1], '')).isdigit():
            values.append(int(value))
        else:
            return ()
    a, b = values
    if op[1] == 'AddWithOverflow':
        # Only evaluate small unsigned counts, representable on every target.
        return (str(a + b), '0') if a + b < 1 << 7 else ()
    return (str(int(compare_unsigned(op[1], a, b))),)


def compare_unsigned(operation: str, left: int, right: int) -> bool:
    return {
        'Le': left <= right,
        'Eq': left == right,
        'Ne': left != right,
        'Lt': left < right,
        'Ge': left >= right,
        'Gt': left > right,
    }[operation]


@lru_cache(maxsize=8192)
def switch_cases(line: str) -> tuple[str, tuple[tuple[str, str], ...]] | None:
    if switch := SWITCH.fullmatch(line):
        return switch[1], tuple(EDGE.findall(switch[2]))
    return None


def normal_edges(
    line: str, constants: dict[str, str], address_taken: set[str]
) -> list[tuple[str, dict[str, str]]] | None:
    if jump := GOTO.fullmatch(line):
        return [(jump[1], constants)]
    if switch := switch_cases(line):
        key, cases = switch
        if not cases or cases[-1][0] != 'otherwise':
            return None
        if not MIR_LOCAL.fullmatch(key):
            return [(target, constants) for _, target in cases]
        if constants.get(key, '').startswith('tag:'):
            key = constants[key]
        known = constants.get(key, '')
        choices = dict(cases)
        default = choices.pop('otherwise')
        if known and not known.startswith('!'):
            values = known.split(',')
            if len(values) == 1:
                return [(choices.get(known, default), constants)]
            targets: defaultdict[str, set[str]] = defaultdict(set)
            for value in values:
                targets[choices.get(value, default)].add(value)
            return [(target, constants | {key: ','.join(sorted(values))}) for target, values in targets.items()]
        excluded: set[str] = set(known[1:].split(',')) if known else set()
        if key in address_taken:
            return [(target, constants) for target in {*choices.values(), default}]
        explicit: defaultdict[str, set[str]] = defaultdict(set)
        for case, target in choices.items():
            if case not in excluded:
                explicit[target].add(case)
        edges = [(target, constants | {key: ','.join(sorted(values))}) for target, values in explicit.items()] + [
            (default, constants | {key: '!' + ','.join(sorted(excluded | choices.keys()))})
        ]
        return edges
    if line in ('return;', 'unreachable;', 'resume;', 'abort;'):
        return []
    if ' -> [' in line:
        # Neither a call's result nor anything written through a pointer to a
        # local is known. Address-taken locals are excluded from the lattice.
        if (target := re.search(r'\[(?:return|success|real): (bb\d+)', line)) is not None:
            destination, _, rhs = line.partition(' = ')
            returned = constants.copy()
            if rhs and MIR_LOCAL.search(destination):
                forget_place(returned, destination)
                if MIR_LOCAL.fullmatch(destination) and destination not in address_taken:
                    if inline_size := SMALLVEC_INLINE_SIZE.fullmatch(call_name(rhs)):
                        returned[destination] = inline_size[1]
            return [(target[1], returned)]
        if re.search(r' -> \[unwind (?:continue|unreachable|terminate\(cleanup\)|bb\d+)\];$', line):
            return []
    return None


def tags_only(known: str | None, allowed: frozenset[str], universe: frozenset[str] = frozenset()) -> bool:
    if not known:
        return False
    if known.startswith('!'):
        return bool(universe) and universe.difference(known[1:].split(',')).issubset(allowed)
    return allowed.issuperset(known.split(','))


def excludes_tag(known: str | None, forbidden: str | None) -> bool:
    if known is None or forbidden is None:
        return False
    if known.startswith('!'):
        return forbidden in known[1:].split(',')
    return forbidden not in known.split(',')


def value_reference_tag(source: str) -> str | None:
    """Read the logical discriminant only if Ref is the sole owning variant."""
    enum = re.search(r'^pub\(crate\) enum Value \{\n(.*?)^}', source, re.MULTILINE | re.DOTALL)
    if not enum:
        return None
    count = 0
    ref_tag = None
    conditional = False
    for line in map(str.strip, enum[1].splitlines()):
        if not line or line.startswith(('//', '#[serde(')):
            continue
        if line.startswith('#[cfg('):
            conditional = True
            continue
        variant = VALUE_VARIANT.fullmatch(line)
        if variant is None or (conditional and variant.groups() != ('Dereferenced', None)):
            return None
        if variant.groups() == ('Ref', 'HeapId'):
            ref_tag = str(count)
        elif variant[2] is not None and variant[2] not in VALUE_INLINE_PAYLOADS:
            return None
        count += 1
    return ref_tag


def call_result_nonowner_tags(source: str) -> frozenset[str]:
    # Verify the declaration order, including the payload-free variants.
    declaration = re.search(r'^pub\(crate\) enum CallResult \{\n(.*?)^}', source, re.MULTILINE | re.DOTALL)
    if not declaration:
        return frozenset()
    first = [line for line in map(str.strip, declaration[1].splitlines()) if line and not line.startswith('//')]
    if first[:3] == ['Value(Value),', 'FramePushed,', 'CallerRestored,']:
        return frozenset(('1', '2'))
    return frozenset()


ENUM_DECLARATION = re.compile(r'^([ \t]*)(?:pub(?:\([^)]*\))? )?enum ([A-Z]\w*)(?:<[^{}\n]+>)? \{', re.MULTILINE)


def unit_enum_tags(
    root: Path,
    universes: dict[str, frozenset[str]] | None = None,
    payloads: dict[str, tuple[tuple[str, int], ...]] | None = None,
) -> dict[str, dict[str, str]]:
    """Read implicit discriminants of non-owning variants in unambiguous local enums."""
    detached = verified_detached_fields(root)
    candidates: defaultdict[str, list[tuple[str, dict[str, str], int, tuple[tuple[str, int], ...]]]] = defaultdict(list)
    for path in root.rglob('*.rs'):
        source = path.read_text(encoding='utf-8')
        module = path.relative_to(root).with_suffix('').parts
        if module[-1] in ('mod', 'lib'):
            module = module[:-1]
        for declaration in ENUM_DECLARATION.finditer(source):
            indent, name = declaration.groups()
            qualified = '::'.join((*module, name))
            end = re.search(rf'^{indent}\}}', source[declaration.end() :], re.MULTILINE)
            body = '' if end is None else source[declaration.end() : declaration.end() + end.start()]
            layout: list[tuple[str, int]] = []
            units, count = unit_variants(body, layout, detached.get(qualified, frozenset()))
            candidates[name].append((qualified, units, count, tuple(layout)))
    result: dict[str, dict[str, str]] = {}
    for name, definitions in candidates.items():
        if len(definitions) == 1:
            qualified, units, count, members = definitions[0]
            if count and payloads is not None:
                payloads.update(dict.fromkeys((name, qualified, *qualified_suffixes(qualified)), members))
            if units:
                universe = frozenset(str(i) for i in range(count))
                for spelling in (name, qualified, *qualified_suffixes(qualified)):
                    result[spelling] = units
                    if universes is not None:
                        universes[spelling] = universe
    return result


def unit_variants(
    body: str, layout: list[tuple[str, int]] | None = None, detached: frozenset[str] = frozenset()
) -> tuple[dict[str, str], int]:
    lines = [line.partition('//')[0].strip() for line in body.splitlines()]
    body = '\n'.join(line for line in lines if not (line.startswith('#[serde(') and line.endswith(')]')))
    if '#' in body:
        return {}, 0
    units: dict[str, str] = {}
    variants = [part for part in split_type(body, ',') if part]
    members: list[tuple[str, int]] = []
    for tag, variant in enumerate(variants):
        name = re.match(r'^([A-Z]\w*)\s*', variant)
        if not name:
            return {}, 0
        fields = variant[name.end() :]
        if not fields:
            units[name[1]] = str(tag)
            members.append((name[1], 0))
        else:
            close = {'(': ')', '{': '}'}.get(fields[0])
            if not close or len(parts := split_type(fields[1:], close, limit=1)) != 2 or parts[1]:
                return {}, 0
            if detached_variant_fields(parts[0], named=close == '}', detached=detached):
                units[name[1]] = str(tag)
            members.append((name[1], len([part for part in split_type(parts[0], ',') if part])))
    if layout is not None:
        layout.extend(members)
    return units, len(variants)


def detached_variant_fields(fields: str, *, named: bool, detached: frozenset[str] = frozenset()) -> bool:
    for part in split_type(fields, ','):
        if not part:
            continue
        if named:
            _, sep, part = part.partition(':')
            if not sep:
                return False
        if part.strip() not in detached and not re.fullmatch(
            r'(?:bool|[ui](?:8|16|32|64|size)|String|StringId|InlineStr|RunError|RunResult<\(\)>|Vec<CallId>)',
            part.strip(),
        ):
            return False
    return True


def unit_variant_tag(ty: str, rhs: str, unit_enums: dict[str, dict[str, str]]) -> str | None:
    constructor = rhs.removeprefix('const ').partition('(')[0].partition(' {')[0]
    prefix, _, variant = constructor.rpartition('::')
    if ty in unit_enums and same_spelling(prefix, ty):
        return unit_enums[ty].get(variant)
    return None


def argvalues_empty_tag() -> str | None:
    """The first variant's implicit logical discriminant is zero in Rust."""
    try:
        source = Path('crates/monty/src/args/mod.rs').read_text(encoding='utf-8')
    except OSError:
        return None
    return '0' if re.search(r'^pub\(crate\) enum ArgValues \{\s+Empty,', source, re.MULTILINE) else None


ITERATOR_MAP = re.compile(
    r'<(?P<iterator>std::vec::(?:IntoIter|Drain)<.+>|(?:args::)?ArgPosIter) as (?:std::iter::)?Iterator>'
    r'::map::<(?P<args>.+)>'
)
ITERATOR_COLLECT = re.compile(
    r'<(?P<iterator>(?:std::iter::)?Map<.+>) as (?:std::iter::)?Iterator>::collect::'
    r'<(?P<output>(?:std::vec::)?Vec<.+>|(?:smallvec::)?SmallVec<\[.+; \d+\]>)>'
)
ITERATOR_FOR_EACH = re.compile(
    r'<std::vec::(?:IntoIter|Drain)<.+> as (?:std::iter::)?Iterator>::for_each::<(\{closure@[^}]+\})>'
)


def collected_map_calls(body: list[str], start: int, bodies: dict[str, set[Body]], owned: set[str]) -> Iterator[int]:
    """Follow an owning iterator through a scanned mapper directly into Vec::collect."""
    if not any('Iterator>::map::<' in line or 'Iterator>::for_each::<' in line for line in body):
        return
    locals_: dict[str, str] = {}
    blocks: dict[str, list[tuple[int, str]]] = {}
    uses: Counter[str] = Counter()
    block = None
    for number, text in enumerate(body, start):
        line = text.strip()
        if header := FUNCTION.match(text):
            locals_, _ = read_header(text, header)
        elif line.startswith('let '):
            name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
            locals_[name] = ty
        elif label := BLOCK.fullmatch(line):
            block = None if label[2] else blocks.setdefault(label[1], [])
        elif block is not None and line and line != '}':
            block.append((number, line))
            uses.update(MIR_LOCAL.findall(line))
    for block in blocks.values():
        if not block:
            continue
        number, line = block[-1]
        place, _, rhs = line.partition(' = ')
        callee = call_name(rhs)
        if each := ITERATOR_FOR_EACH.fullmatch(callee):
            operands = call_args(rhs, callee)
            if len(operands) == 2 and (arg := LOCAL_COPY.fullmatch(operands[0])):
                iterator = locals_.get(arg[1], '')
                payload = split_type(iterator.partition('<')[2][:-1], ',')[-1]
                closure = each[1]
                # `for_each` exhausts the iterator, and the concrete closure is scanned.
                if may_own(payload, owned) and mapper_takes(bodies, closure, payload, '()'):
                    if operands[1] == f'const ZeroSized: {closure}' or (
                        (f := LOCAL_COPY.fullmatch(operands[1])) and locals_.get(f[1]) == closure
                    ):
                        yield number
            continue
        if (mapped := ITERATOR_MAP.fullmatch(callee)) is None or uses[place] != 2:
            continue
        target = re.search(r' -> \[return: (bb\d+)[,\]]', rhs)
        following = blocks.get(target[1], ()) if target else ()
        if not following:
            continue
        _, _, collector = following[-1][1].partition(' = ')
        collect = call_name(collector)
        if (conversion := ITERATOR_COLLECT.fullmatch(collect)) is None or call_args(collector, collect) != (
            f'move {place}',
        ):
            continue
        args = split_type(mapped['args'], ',', limit=1)
        if len(args) != 2:
            continue
        element, mapper = args
        output = conversion['output']
        if not same_spelling(conversion['iterator'], f'std::iter::Map<{mapped["iterator"]}, {mapper}>') or not (
            same_spelling(output, f'std::vec::Vec<{element}>')
            or (
                (small := re.fullmatch(r'(?:smallvec::)?SmallVec<\[(.+); \d+\]>', output))
                and same_spelling(small[1], element)
            )
        ):
            continue
        operands = call_args(rhs, callee)
        arg = LOCAL_COPY.fullmatch(operands[0]) if len(operands) == 2 else None
        if arg is None or not same_spelling(locals_.get(arg[1], ''), mapped['iterator']):
            continue
        iterator = mapped['iterator']
        payload = (
            'value::Value'
            if iterator in ('ArgPosIter', 'args::ArgPosIter')
            else split_type(iterator.partition('<')[2][:-1], ',')[-1]
        )
        if not may_own(payload, owned):
            continue
        if re.fullmatch(r'\{closure@[^}]+\}', mapper):
            if borrow_only_mapper(operands[1], mapper, block, locals_) and mapper_takes(
                bodies, mapper, payload, element
            ):
                yield number
        elif (
            re.fullmatch(r'(?:std::option::)?Option::<.+>::Some', operands[1])
            and mapper.endswith(f' {{{operands[1]}}}')
            and (inner := option_arg(element)) is not None
            and same_spelling(inner, payload)
        ):
            yield number


def borrow_only_mapper(operand: str, mapper: str, block: list[tuple[int, str]], locals_: dict[str, str]) -> bool:
    if operand == f'const ZeroSized: {mapper}':
        return True
    local = LOCAL_COPY.fullmatch(operand)
    if not local or locals_.get(local[1]) != mapper:
        return False
    prefix = f'{local[1]} = {mapper} {{ '
    writes = [line for _, line in block[:-1] if line.startswith(f'{local[1]} = ')]
    if len(writes) != 1 or not writes[0].startswith(prefix) or not writes[0].endswith(' };'):
        return False
    for capture in split_type(writes[0][len(prefix) : -3], ','):
        _, _, value = capture.partition(': ')
        if not (source := LOCAL_COPY.fullmatch(value)) or not locals_.get(source[1], '').startswith('&'):
            return False
    return True


def mapper_takes(bodies: dict[str, set[Body]], mapper: str, payload: str, element: str) -> bool:
    candidates = bodies.get(mapper, set())
    return bool(candidates) and all(
        len(candidate.parameters) == 2
        and candidate.parameters[0].removeprefix('&mut ') == mapper
        and tracks_parameter(candidate.parameters[1], payload)
        and same_spelling(candidate.result, element)
        for candidate in candidates
    )


def invoked_captures(
    body: list[str],
    start: int,
    invokers: dict[str, set[tuple[Body, int]]],
    bodies: dict[str, set[Body]],
) -> Iterator[int]:
    if not any(' = {closure@' in line for line in body):
        return
    locals_: dict[str, str] = {}
    previous = ''
    for n, text in enumerate(body, start):
        line = text.strip()
        if header := FUNCTION.match(text):
            locals_, _ = read_header(text, header)
        elif line.startswith('let '):
            local, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
            locals_[local] = ty
        elif (assign := LOCAL_ASSIGN.fullmatch(previous)) and (capture := BORROWING_CLOSURE.fullmatch(assign[2])):
            closure = capture[1]
            candidates = bodies.get(closure, set())
            if candidates and all(candidate.parameters[0] == closure for candidate in candidates):
                _, _, rhs = line.partition(' = ')
                call = call_name(rhs)
                if call and forwards_capture(call, rhs, assign[1], capture[2], locals_, invokers, bodies):
                    yield n - 1
        previous = line


def forwards_capture(
    call: str,
    rhs: str,
    closure: str,
    captures: str,
    locals_: dict[str, str],
    invokers: dict[str, set[tuple[Body, int]]],
    bodies: dict[str, set[Body]],
) -> bool:
    args = call_args(rhs, call)
    if args.count(f'move {closure}') != 1:
        return False
    index = args.index(f'move {closure}')
    if re.fullmatch(r'(?:std::option::)?Option::<.+>::(?:map|unwrap_or_else)::<.+>', call) and index == 1:
        # This adapter may drop the callback unused. Only allow the
        # known Rust Drop guard in an owned capture.
        for field in split_type(captures, ','):
            _, sep, operand = field.partition(': ')
            if not sep or not operand.startswith(('move ', 'copy ')):
                return False
            ty = place_type(operand[5:], locals_)
            if not ty.startswith(('&', 'heap_traits::DropGuard<')):
                return False
        return True
    stem = call_stem(call)
    _, _, method = stem.rpartition('::')
    verified = invokers.get(method, set())
    if not verified:
        return False
    types = [place_type(arg.removeprefix('copy ').removeprefix('move '), locals_) for arg in args]
    candidates = [
        candidate
        for candidate in body_candidates(stem, bodies)
        if len(candidate.parameters) == len(args)
        and callee_names_body(stem, candidate)
        and all(
            i == index or not actual or same_shape(formal, actual)
            for i, (formal, actual) in enumerate(zip(candidate.parameters, types, strict=True))
        )
    ]
    return len(candidates) == 1 and (candidates[0], index) in verified


def mir_lines(
    lines: Iterable[str],
    *,
    bodies: dict[str, set[Body]] | None,
    owned: set[str],
    tags: RuntimeTags,
    safe_moves: dict[int, set[str]],
    safe_collected_maps: set[int],
    safe_captures: set[int],
    callback_bodies: dict[str, set[tuple[Body, int]]],
) -> Iterator[tuple[int, str]]:
    if bodies is None:
        yield from enumerate(lines, 1)
        return
    body: list[str] = []
    start = 0
    for number, line in enumerate(lines, 1):
        if line.startswith('fn '):
            start = number
        if not start:
            yield number, line
            continue
        body.append(line)
        if line.startswith('}'):
            safe_collected_maps.update(collected_map_calls(body, start, bodies, owned))
            safe_captures.update(invoked_captures(body, start, callback_bodies, bodies))
            empty_drops: set[str] = set()
            empty_moves: dict[str, dict[int, set[str]]] = {}
            reachable = reachable_blocks(body, empty_drops=empty_drops, empty_moves=empty_moves, tags=tags)
            keep = True
            label = ''
            statement = 0
            for index, text in enumerate(body, start):
                if match := BLOCK.fullmatch(text.strip()):
                    label = match[1]
                    statement = 0
                    keep = reachable is None or label in reachable or match[2] is not None
                elif label and text.strip() not in ('', '}'):
                    if empty := empty_moves.get(label, {}).get(statement):
                        safe_moves[index] = empty
                    statement += 1
                if reachable is not None and label in empty_drops and FLOW_DROP.fullmatch(text.strip()):
                    continue
                if keep or text.startswith('}'):
                    yield index, text
            body.clear()
            start = 0
    if body:
        yield from enumerate(body, start)


def proven_value_predicates(lines: Iterable[str], ref_tag: str) -> tuple[set[str], set[str]]:
    """Find closure predicates that keep refs, and named predicates that reject refs."""
    verdicts: dict[str, bool | None] = {}
    sources: dict[Path, list[str]] = {}
    predicate = input_ = ''
    blocks: dict[str, list[str]] = {}
    block: list[str] | None = None
    for line in lines:
        if header := FUNCTION.match(line):
            predicate = ''
            if line.rstrip().endswith(' -> bool {'):
                locals_, _ = read_header(line, header)
                closure = locals_.get('_1', '')
                if closure.startswith('{closure@') and locals_.get('_2') in ('&value::Value', '&Value'):
                    predicate, input_ = closure, '_2'
                elif len(locals_) == 1 and closure in ('&value::Value', '&Value'):
                    if header[1].isidentifier():
                        predicate, input_ = header[1], '_1'
                    elif header[1].startswith('value::<impl at ') and impl_identity(header[1], sources) == (
                        'Value',
                        '',
                    ):
                        predicate, input_ = f'value::Value::{header[1].rsplit("::", 1)[-1]}', '_1'
                blocks = {}
                block = None
        elif predicate:
            if line.startswith('}'):
                keep = predicate_on_ref(blocks, ref_tag, input_)
                verdicts[predicate] = keep if verdicts.get(predicate, keep) == keep else None
                predicate = ''
            elif match := BLOCK.fullmatch(line.strip()):
                block = blocks.setdefault(match[1], [])
            elif block is not None and line.strip() not in ('', '}'):
                block.append(line.strip())
    return (
        {predicate for predicate, keep in verdicts.items() if predicate.startswith('{closure@') and keep is True},
        {predicate for predicate, keep in verdicts.items() if not predicate.startswith('{closure@') and keep is False},
    )


def immediate_value_results(lines: Iterable[str], tags: RuntimeTags) -> frozenset[str]:
    """Recognize direct inline Value returns without making a callee-effect assumption."""
    results: dict[str, bool] = {}
    name = ''
    assigned = False
    for line in lines:
        if header := FUNCTION.match(line):
            name = ''
            assigned = False
            if header[1].isidentifier() and line.rstrip().endswith((' -> value::Value {', ' -> Value {')):
                name = header[1]
        elif name:
            if line.startswith('}'):
                results[name] = results.get(name, True) and assigned
                name = ''
            elif line.startswith('        ') and '_0' in MIR_LOCAL.findall(line):
                assign = LOCAL_ASSIGN.fullmatch(line.strip())
                if not assign or assign[1] != '_0' or not immediate_value(assign[2], tags):
                    results[name] = False
                    name = ''
                else:
                    assigned = True
    return frozenset(name for name, safe in results.items() if safe)


def immediate_success_results(
    lines: Iterable[str], tags: RuntimeTags, bodies: dict[str, set[Body]], owned: set[str]
) -> frozenset[str]:
    """Check Value-returning bodies; only resolve spellings with no conflicting body."""
    safe: set[str] = set()
    ambiguous: set[str] = set()
    body: list[str] = []
    spellings: set[str] = set()
    for row in lines:
        if header := FUNCTION.match(row):
            _, result = read_header(row.rstrip(), header)
            result_types = result_args(result)
            body = (
                [row] if result_types and result_types[0] in VALUE_TYPES and not may_own(result_types[1], owned) else []
            )
        elif body and row.startswith('}'):
            header = FUNCTION.match(body[0])
            assert header is not None
            facts: set[tuple[str, str]] = set()
            reachable_blocks(body, return_facts=facts, tags=tags)
            if ('ok_immediate:_0', 'yes') in facts:
                safe.add(header[1])
            else:
                ambiguous.add(header[1])
            body = []
        elif body:
            body.append(row)
        if ' -> ' in row and ' = ' in row:
            callee = call_name(row.strip().partition(' = ')[2])
            if callee and not callee.startswith(('<', 'std::', 'core::')):
                spellings.add(callee)
    safe.difference_update(ambiguous)
    return frozenset(
        callee
        for callee in spellings
        if (stem := call_stem(callee))
        and (candidates := {body for body in body_candidates(stem, bodies) if callee_names_body(stem, body)})
        and all(body.name in safe for body in candidates)
    )


def inline_sequence_generators(lines: Iterable[str], tags: RuntimeTags) -> frozenset[str]:
    """Verify the output of the borrowed mapper and capture-free sequence callbacks."""
    body: list[str] = []
    results: set[str] = set()
    definitions: Counter[str] = Counter()
    name = ''
    for line in lines:
        if line.startswith('fn '):
            body = []
            if re.fullmatch(
                r'fn value::<impl at [^>]+>::copy_immediate\(_1: &value::Value\) -> value::Value \{\n', line
            ):
                name = 'value::Value::copy_immediate'
                body.append(line)
            elif '::{closure#' in line and (
                closure := re.search(
                    r'\(_1: (?:&mut )?(\{closure@[^}]+\})(?:, _2: usize)?\) -> (?:std::option::)?Option<.+> \{', line
                )
            ):
                name = closure[1]
                body.append(line)
        elif body and line.startswith('}'):
            definitions[name] += 1
            facts: set[tuple[str, str]] = set()
            if name.startswith('{'):
                rows = [row.strip() for row in body if row.startswith('        ')]
                if len(rows) == 2 and rows[1] == 'return;' and OPTION_NONE.fullmatch(rows[0].removeprefix('_0 = ')):
                    results.add(name)
            elif tags.value_ref is not None:
                reachable_blocks(body, return_facts=facts, tags=tags)
                if ('immediate:_0', 'yes') in facts:
                    results.add(name)
            body = []
        elif body:
            body.append(line)
    return frozenset(name for name in results if definitions[name] == 1)


def verified_detached_fields(root: Path) -> dict[str, frozenset[str]]:
    detached: dict[str, frozenset[str]] = {}
    if declaration_matches(
        'types/re_pattern.rs',
        """
        pub(crate) struct RePattern { pattern: String, flags: u16, compiled: Regex,
        compiled_match: OnceCell<Regex>, compiled_fullmatch: OnceCell<Regex>, delegate_size_limit: Option<usize>, }
    """,
        root=root,
    ):
        detached['modules::re::ResolvedPattern'] = frozenset({'Rc<RePattern>'})
    if declaration_matches(
        'types/dir_scan.rs',
        """
        pub(crate) struct GlobSetup { base: String, parts: Vec<String>, require_dir: bool, last_part: String,
        case_sensitive: Option<bool>, recurse_symlinks: bool, }
    """,
        root=root,
    ):
        detached['types::dir_scan::ScanEffect'] = frozenset({'GlobSetup'})
    return detached


def declaration_matches(relative: str, text: str, *, root: Path = Path('crates/monty/src')) -> bool:
    path = root / relative
    if not path.is_file():
        return False
    source = path.read_text(encoding='utf-8')
    source = ' '.join(line.partition('//')[0].strip() for line in source.splitlines())
    return ' '.join(text.split()) in ' '.join(source.split())


def inline_array_constants(lines: Iterable[str]) -> frozenset[str]:
    """Resolve the native binder's repeated None from its emitted const body."""
    header = re.compile(
        r'(bind_native::<impl at [^>]+>::new::\{constant#\d+\}): std::option::Option<value::Value> = \{'
    )
    rows = iter(lines)
    for line in rows:
        if line.startswith('bind_native::') and (match := header.fullmatch(line.strip())):
            body = list(itertools.takewhile(lambda row: row.strip() != '}', rows))
            code = [row.strip() for row in body if row.startswith('        ')]
            if code == ['_0 = std::option::Option::<value::Value>::None;', 'return;']:
                return frozenset({match[1], f'args::bind_native::Bound::<N>::new::{match[1].rsplit("::", 1)[-1]}'})
    return frozenset()


def verified_products() -> dict[str, dict[str, tuple[int, str]]]:
    """Only use complete owner layouts while their source declarations match."""
    result: dict[str, dict[str, tuple[int, str]]] = {}
    if declaration_matches(
        'bytecode/vm/execution_state.rs',
        """
        pub(crate) struct ExecutionState { pub(crate) globals: Vec<Value>, pub(crate) cwd: Arc<str>,
        pub(crate) random: SessionRandom, pub(crate) modules: ModuleCache, }
    """,
    ):
        fields = {
            'globals': (0, 'std::vec::Vec<value::Value>'),
            'modules': (3, 'bytecode::vm::module_cache::ModuleCache'),
        }
        result.update(dict.fromkeys(('ExecutionState', 'bytecode::vm::execution_state::ExecutionState'), fields))
    if declaration_matches('types/set.rs', 'pub(crate) struct Set(SetStorage);') and declaration_matches(
        'types/set.rs', 'pub(crate) struct SetStorage { table: PyHashTable<SetEntry>, }'
    ):
        result.update(
            {
                'types::set::Set': {'0': (0, 'types::set::SetStorage')},
                'types::set::SetStorage': {'table': (0, 'types::hash_table::PyHashTable<types::set::SetEntry>')},
            }
        )
    return result


def empty_execution_constructor(lines: Iterable[str], tags: RuntimeTags) -> bool:
    """Prove the constructor's result empty when given an empty globals vector."""
    header = re.compile(
        r'^fn execution_state::<impl at [^>]+>::new\(_1: std::vec::Vec<value::Value>, _2: Arc<str>\) -> ExecutionState \{$'
    )
    body: list[str] = []
    for row in lines:
        if not body:
            if row.startswith('fn execution_state::') and header.match(row):
                body.append(row)
        elif row.startswith('}'):
            facts: set[tuple[str, str]] = set()
            reachable_blocks(body, entry=frozenset({('tag:size:_1', '0')}), return_facts=facts, tags=tags)
            return ('immediate:_0', 'yes') in facts
        else:
            body.append(row)
    return False


def cleared_receiver_places(
    lines: Iterable[str], ref_tag: str | None, *, empty_defaults: frozenset[str] = frozenset()
) -> dict[str, frozenset[str]]:
    """Summarize cleared places at every normal return of the release helpers."""
    targets = {
        re.compile(
            r"^fn types::dict::<impl at .+>::release\(_1: &mut DictIter<'_, '_>, _2: &mut VM<'_>\) -> \(\) \{$"
        ): "DictIter::<'_, '_>::release",
        re.compile(
            r'^fn value::<impl at .+>::dec_ref_forget\(_1: &mut value::Value\) -> \(\) \{$'
        ): 'value::Value::dec_ref_forget',
        re.compile(
            r'^fn execution_state::<impl at [^>]+>::clear_heap_values\(_1: &mut ExecutionState, '
            r'_2: &mut impl ContainsHeap\) -> \(\) \{$'
        ): 'ExecutionState::clear_heap_values',
    }
    results: dict[str, frozenset[str]] = {}
    body: list[str] = []
    callee = ''
    for row in lines:
        if not body:
            if row.startswith(('fn types::dict::<impl at ', 'fn value::<impl at ', 'fn execution_state::<impl at ')):
                for signature, name in targets.items():
                    if signature.match(row):
                        callee = name
                        body.append(row)
                        break
        elif row.startswith('}'):
            facts: set[tuple[str, str]] = set()
            reachable_blocks(
                body, return_facts=facts, tags=RuntimeTags(value_ref=ref_tag, empty_defaults=empty_defaults)
            )
            fields = frozenset(
                key.removeprefix(prefix)
                for key, fact in facts
                for prefix, value in (('immediate:', 'yes'), ('tag:size:', '0'))
                if fact == value
                and key.startswith(prefix)
                and DIRECT_DEREF.fullmatch(key.removeprefix(prefix))
                and (root := MIR_LOCAL.search(key.removeprefix(prefix))) is not None
                and root[0] == '_1'
            )
            results[callee] = results.get(callee, fields) & fields
            body.clear()
        else:
            body.append(row)
    return {callee: fields for callee, fields in results.items() if fields}


def datetime_clone_is_borrowed(lines: Iterable[str]) -> bool:
    """Verify that ordinary DateTime clones copy, rather than acquire, the timezone ID."""
    active = False
    borrows: dict[str, str] = {}
    cloned: dict[str, str] = {}
    fields = (
        'jiff::civil::DateTime',
        'std::option::Option<i32>',
        'std::option::Option<std::string::String>',
        'std::option::Option<heap::HeapId>',
    )
    for text in lines:
        if not active:
            if '::clone(_1: &types::datetime::DateTime) -> types::datetime::DateTime {' not in text:
                continue
            active = True
        elif text.startswith('}'):
            return set(cloned.values()) == set(fields)
        elif text.startswith('        '):
            line = text.strip()
            if (lend := LOCAL_LEND.fullmatch(line)) and not lend[2]:
                if ty := next((ty for i, ty in enumerate(fields) if lend[3] == f'((*_1).{i}: {ty})'), None):
                    borrows[lend[1]] = ty
                    continue
            dst, _, rhs = line.partition(' = ')
            callee = call_name(rhs)
            if clone := re.fullmatch(r'<(.+) as Clone>::clone', callee):
                args = call_args(rhs, callee)
                if (
                    len(args) == 1
                    and (source := LOCAL_COPY.fullmatch(args[0]))
                    and (ty := borrows.get(source[1]))
                    and same_spelling(clone[1], ty)
                ):
                    cloned[dst] = ty
                    continue
            if (
                dst == '_0'
                and rhs.startswith('types::datetime::DateTime {')
                and set(MIR_LOCAL.findall(rhs)) == cloned.keys()
            ):
                continue
            if line in ('return;', 'resume;') or FLOW_DROP.fullmatch(line):
                continue
            return False
    return False


def predicate_on_ref(blocks: dict[str, list[str]], ref_tag: str, input_: str) -> bool | None:
    """Evaluate a pure, closed predicate on the owning variant; reject unknown MIR."""
    label = 'bb0'
    seen: set[str] = set()
    constants: dict[str, str] = {}
    while (block := blocks.get(label)) and label not in seen:
        seen.add(label)
        for line in block[:-1]:
            if not (assign := LOCAL_ASSIGN.fullmatch(line)) or assign[1] == input_:
                return None
            destination, rhs = assign.groups()
            if rhs == f'discriminant((*{input_}))':
                constants[destination] = ref_tag
            elif rhs in ('const false', 'const true'):
                constants[destination] = str(int(rhs == 'const true'))
            elif (source := LOCAL_COPY.fullmatch(rhs)) and source[1] in constants:
                constants[destination] = constants[source[1]]
            elif (negated := PREDICATE_NOT.fullmatch(rhs)) and constants.get(negated[1]) in ('0', '1'):
                constants[destination] = str(int(constants[negated[1]] == '0'))
            else:
                return None
        terminator = block[-1]
        if terminator == 'return;':
            return {'1': True, '0': False}.get(constants.get('_0', ''))
        if not (GOTO.fullmatch(terminator) or SWITCH.fullmatch(terminator)):
            return None
        edges = normal_edges(terminator, constants, set())
        if not edges or len(edges) != 1:
            return None
        label, constants = edges[0]
    return None


def filter_keeps_owners(line: str, safe_predicates: set[str]) -> bool:
    _, _, invocation = line.partition(' = ')
    callee = call_name(invocation)
    if (match := VALUE_FILTER.fullmatch(callee)) and match[1] in safe_predicates:
        operands = call_args(invocation, callee)
        return len(operands) == 2 and operands[1] == f'const ZeroSized: {match[1]}'
    return False


THEN_SOME = re.compile(r'(?:(?:__)?core|std)::bool::<impl bool>::then_some::<.+>')
CALL_RESULT_VALUE = re.compile(r'(?:bytecode::vm::call::)?CallResult::Value\((?:copy|move) (_\d+)\)')
BB_TARGET = re.compile(r'\bbb\d+\b')


def proven_then_some(lines: Iterable[str], rejects_ref: set[str], tags: RuntimeTags) -> set[int]:
    """Check inline payloads and a direct `!predicate(&value), value` pair."""
    result: set[int] = set()
    blocks: dict[str, list[tuple[int, str]]] = {}
    block: list[tuple[int, str]] | None = None
    found = False
    for number, text in enumerate(lines, 1):
        if text.startswith('fn '):
            blocks = {}
            block = None
            found = False
        elif text.startswith('}'):
            if found:
                result.update(safe_then_some_sites(blocks, rejects_ref, tags))
            block = None
        elif match := BLOCK.fullmatch(text.strip()):
            block = blocks.setdefault(match[1], [])
        elif block is not None and (line := text.strip()) and line != '}':
            block.append((number, line))
            found |= '::then_some::<' in line
    return result


def safe_then_some_sites(
    blocks: dict[str, list[tuple[int, str]]], rejects_ref: set[str], tags: RuntimeTags
) -> Iterator[int]:
    parents: defaultdict[str, set[str]] = defaultdict(set)
    borrowed = {local for block in blocks.values() for _, line in block for local in LOCAL_ADDRESS.findall(line)}
    for label, block in blocks.items():
        if block:
            for target in BB_TARGET.findall(block[-1][1]):
                parents[target].add(label)
    for label, block in blocks.items():
        if len(block) < 2:
            continue
        number, line = block[-1]
        _, _, rhs = line.partition(' = ')
        callee = call_name(rhs)
        if not THEN_SOME.fullmatch(callee):
            continue
        operands = call_args(rhs, callee)
        if len(operands) != 2 or not (payload := LOCAL_COPY.fullmatch(operands[1])):
            continue
        if payload[1] in borrowed:
            continue
        assigns = [LOCAL_ASSIGN.fullmatch(statement) for _, statement in block[:-1]]
        last = assigns[-1]
        if not last or last[1] != payload[1]:
            continue
        if callee.endswith(('::<value::Value>', '::<Value>')) and immediate_value(last[2], tags):
            yield number
        elif callee.endswith(('::<CallResult>', '::<bytecode::vm::call::CallResult>')):
            if (
                (wrap := CALL_RESULT_VALUE.fullmatch(last[2]))
                and len(assigns) >= 2
                and (inner := assigns[-2])
                and inner[1] == wrap[1]
                and inner[1] not in borrowed
                and immediate_value(inner[2], tags)
            ):
                yield number
        elif (
            callee.endswith(('::<value::Value>', '::<Value>'))
            and label != 'bb0'
            and len(parents[label]) == 1
            and (condition := LOCAL_COPY.fullmatch(operands[0]))
            and condition[1] not in borrowed
            and (moved := LOCAL_COPY.fullmatch(last[2]))
            and moved[1] not in borrowed
            and guarded_then_some(block, blocks[next(iter(parents[label]))], label, condition[1], moved[1], rejects_ref)
        ):
            yield number


def guarded_then_some(
    block: list[tuple[int, str]],
    previous: list[tuple[int, str]],
    label: str,
    condition: str,
    payload: str,
    rejects_ref: set[str],
) -> bool:
    if len(previous) < 2 or len(block) < 3:
        return False
    branch = LOCAL_ASSIGN.fullmatch(block[0][1])
    if not branch or branch[1] != condition or not (negated := PREDICATE_NOT.fullmatch(branch[2])):
        return False
    for _, line in block[1:-2]:
        if not (flag := SCALAR.fullmatch(line)) or flag[1] in (condition, payload):
            return False
    result, _, rhs = previous[-1][1].partition(' = ')
    callee = call_name(rhs)
    if result != negated[1] or callee not in rejects_ref or f' -> [return: {label},' not in rhs:
        return False
    args = call_args(rhs, callee)
    lend = LOCAL_ASSIGN.fullmatch(previous[-2][1])
    return bool(lend and lend[2] == f'&{payload}' and args in ((f'copy {lend[1]}',), (f'move {lend[1]}',)))


def check_mir(
    lines: Iterable[str],
    owned: set[str],
    *,
    include_unwind: bool = False,
    transfers: TransferPolicy | None = None,
    explicit_only: bool = False,
    bodies: dict[str, set[Body]] | None = None,
    tags: RuntimeTags = RuntimeTags(),
    safe_predicates: set[str] | None = None,
    safe_then_some: set[int] | None = None,
    callback_bodies: dict[str, set[tuple[Body, int]]] | None = None,
    native_pointers: set[str] | None = None,
) -> Iterator[Finding]:
    """Find drops of types that may own a reference requiring contextual cleanup."""
    locals_: dict[str, str] = {}
    missing: set[str] = set(owned) if transfers is not None else set()
    owned = owner_spellings(owned)
    function = block = ''
    # Only trust a direct construction in this block, with no intervening use of the local.
    immediates: set[str] = set()
    borrowing_closures: dict[str, str] = {}
    box_projections: dict[str, tuple[int, str]] = {}
    saw_body = False
    safe_moves: dict[int, set[str]] = {}
    safe_collected_maps: set[int] = set()
    safe_captures: set[int] = set()
    for number, text in mir_lines(
        lines,
        bodies=None if include_unwind else bodies,
        owned=owned,
        tags=tags,
        safe_moves=safe_moves,
        safe_collected_maps=safe_collected_maps,
        safe_captures=safe_captures,
        callback_bodies=callback_bodies or {},
    ):
        empty = safe_moves.pop(number, ())
        collected_map = number in safe_collected_maps
        safe_collected_maps.discard(number)
        invoked_capture = number in safe_captures
        safe_captures.discard(number)
        if header := FUNCTION.match(text):
            # Splitting at top-level ')' avoids cutting off function-pointer arguments.
            locals_, _ = read_header(text, header)
            for ty in locals_.values():
                observe_types(ty, missing)
            function = header[1]
            block = ''
        elif text.startswith('fn '):
            raise ValueError(f'line {number}: unrecognized function header')
        elif text.startswith('}'):
            function = block = ''
        elif function:
            line = text.strip()
            if line.startswith('let '):
                name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
                locals_[name] = ty
                observe_types(ty, missing)
            elif match := BLOCK.fullmatch(line):
                saw_body = True
                block = match[1] if include_unwind or match[2] is None else ''
                immediates.clear()
                borrowing_closures.clear()
                box_projections.clear()
            elif block:
                projection = BOX_DEREF.fullmatch(line)
                # rustc extracts Box's internal pointer through a temporary
                # `no_retag copy` of the box. This copies no ownership.
                if projection and box_projections.pop(projection[1], None):
                    continue
                if box_projections and (scalar := SCALAR.fullmatch(line)) and scalar[1] not in box_projections:
                    # MIR may update a drop flag before accessing the pointer.
                    continue
                for entry_number, entry_line in box_projections.values():
                    for operation, place, ty in check_statement(
                        entry_line, locals_, owned, transfers, explicit_only, immediates, bodies
                    ):
                        yield Finding(entry_number, function, block, operation, place, ty)
                box_projections.clear()
                if (
                    (alias := BOX_COPY.fullmatch(line))
                    and (box_type := locals_.get(alias[1], '')).startswith('std::boxed::Box<')
                    and same_spelling(box_type, place_type(alias[2], locals_))
                ):
                    box_projections[alias[1]] = (number, line)
                    continue
                for operation, place, ty in check_statement(
                    line,
                    locals_,
                    owned,
                    transfers,
                    explicit_only,
                    immediates,
                    bodies,
                    borrowing_closures,
                    native_pointers,
                ):
                    if operation == 'Option::filter' and safe_predicates and filter_keeps_owners(line, safe_predicates):
                        continue
                    if operation == 'bool::then_some' and safe_then_some and number in safe_then_some:
                        continue
                    if place in empty and operation.startswith(('unmodeled ownership ', 'unmodeled call ')):
                        continue
                    if collected_map and operation.startswith('unmodeled call '):
                        continue
                    if invoked_capture and operation == 'unmodeled ownership transfer':
                        continue
                    yield Finding(number, function, block, operation, place, ty)
                if line.startswith('(') or line.startswith('SetDiscriminant('):
                    immediates.clear()
                elif immediates:
                    immediates.difference_update(MIR_LOCAL.findall(line))
                if (match := IMMEDIATE_ASSIGN.fullmatch(line)) and IMMEDIATE.fullmatch(match[2]):
                    immediates.add(match[1])
                if borrowing_closures:
                    for used in MIR_LOCAL.findall(line):
                        borrowing_closures.pop(used, None)
                if (assign := local_assignment(line)) and (closure := BORROWING_CLOSURE.fullmatch(assign[2])):
                    operands = list(typed_operands(closure[2], locals_))
                    if len(operands) == len(split_type(closure[2], ',')) and all(
                        ty.startswith('&') for _, ty in operands
                    ):
                        borrowing_closures[assign[1]] = closure[1]
    if not saw_body:
        raise ValueError('no MIR function bodies found')
    if missing:
        raise ValueError(f'configured owner types not found in MIR: {", ".join(sorted(missing))}')


def observe_types(ty: str, missing: set[str]) -> None:
    if missing:
        for token in TYPE_TOKEN.findall(ty):
            missing.discard(token)
            missing.discard(token.rsplit('::', 1)[-1])


def check_statement(
    line: str,
    locals_: dict[str, str],
    owned: set[str],
    transfers: TransferPolicy | None,
    explicit_only: bool,
    immediates: set[str],
    bodies: dict[str, set[Body]] | None,
    borrowing_closures: dict[str, str] | None = None,
    native_pointers: set[str] | None = None,
) -> Iterator[tuple[str, str, str]]:
    if candidate := dropped_place(line, locals_):
        operation, _, ty = candidate
        guards = transfers.guards if transfers is not None and operation == 'std::mem::forget' else None
        if may_own(ty, owned, guards=guards):
            yield candidate
        return
    fallback = eager_option_default(line, locals_)
    if fallback:
        _, place, ty = fallback
        if place not in immediates and may_own(ty, owned):
            yield fallback
            return
    if explicit_only or transfers is None or not MOVE.search(line):
        return
    assignment = split_type(line, ' = ', limit=1)
    callee = call_name(assignment[1]) if len(assignment) == 2 else ''
    moves = list(tracked_operands(line, locals_, owned, transfers.guards, include_borrows=' -> ' in line))
    if fallback and fallback[1] in immediates:
        moves = [(place, ty) for place, ty in moves if place != fallback[1]]
    if not moves:
        return
    if len(assignment) == 2:
        place, rhs = assignment
        destination = place_type(place, locals_)
        if callee:
            if (
                transfers.accepts(callee, moves)
                or MEM_TRANSFER.fullmatch(callee)
                or SEQUENCE_PUSH.fullmatch(callee)
                or SEQUENCE_EXTEND.fullmatch(callee)
                or (BORROWED_MAP_EXTEND.fullmatch(callee) and all(BORROW.fullmatch(ty) for _, ty in moves))
                or (
                    re.fullmatch(
                        r'<std::vec::Vec<.+> as Extend<.+>>::extend::<impl IntoIterator<Item = Value>>', callee
                    )
                    and all(BORROW.fullmatch(ty) for _, ty in moves)
                )
                or (
                    (SEQUENCE_BORROW.fullmatch(callee) or BOX_DEALLOCATE.fullmatch(callee))
                    and all(BORROW.fullmatch(ty) for _, ty in moves)
                )
                or binds_native_args(callee, rhs, locals_)
                or forwards_namedtuple(callee, moves, destination)
                or sequence_try_into_array(callee, moves, destination)
                or propagates_result(callee, moves, destination, owned)
                or forwards_payload(callee, moves, destination, owned)
                or (native_pointers and forwards_native_pointer(callee, rhs, locals_, moves, native_pointers))
                or (fallback is not None and fallback[1] in immediates and ARGS_MAP_OR.fullmatch(callee))
                or (
                    re.fullmatch(
                        r'<std::array::IntoIter<.+> as (?:std::iter::)?Iterator>::chain::<std::vec::Vec<.+>>', callee
                    )
                    and may_own(destination, owned)
                )
                or (
                    re.fullmatch(
                        r'<std::iter::Map<std::vec::IntoIter<u32>, \{closure@[^}]+\}> as (?:std::iter::)?Iterator>'
                        r'::chain::<std::iter::Once<value::Value>>',
                        callee,
                    )
                    and may_own(destination, owned)
                )
                or (OPTION_REPLACE.fullmatch(callee) and may_own(destination, owned))
                or (bodies and follows_mapper(callee, rhs, destination, moves, owned, bodies, borrowing_closures))
                or (bodies and follows_pytrait_slot(callee, rhs, moves, bodies))
                or (bodies and follows_body(callee, rhs, destination, moves, locals_, bodies, owned, transfers.guards))
            ):
                return
            operation = f'unmodeled call {callee}'
        elif may_own(destination, owned, guards=transfers.guards) and (
            is_aggregate(rhs, destination) or rhs in {f'{op} {moves[0][0]};' for op in ('move', 'copy')}
        ):
            return
        else:
            stored = aggregate_storage_operands(rhs, destination, transfers.aggregate_storage)
            moves = [(operand, ty) for operand, ty in moves if operand not in stored]
            operation = 'unmodeled ownership transfer'
    else:
        operation = 'unmodeled ownership use'
    for operand, ty in moves:
        yield operation, operand, ty


def tracked_operands(
    line: str, locals_: dict[str, str], owned: set[str], guards: set[str], *, include_borrows: bool
) -> Iterator[tuple[str, str]]:
    """Recognize consuming operands, including rustc's `copy` of a last-use value."""
    for place, ty in typed_operands(line, locals_):
        borrowed = BORROW.fullmatch(ty) if include_borrows else None
        if may_own(borrowed[1] if borrowed else ty, owned, guards=guards):
            yield place, ty


def typed_operands(line: str, locals_: dict[str, str]) -> Iterator[tuple[str, str]]:
    for match in MOVE.finditer(line):
        operand = line[match.end() :]
        if operand.startswith('('):
            place = f'({split_type(operand[1:], ")", limit=1)[0]})'
        elif local := MIR_LOCAL.match(operand):
            place = local[0]
        else:
            continue
        tail = operand[len(place) :]
        while tail.startswith('['):
            parts = split_type(tail[1:], ']', limit=1)
            if len(parts) != 2:
                break
            index, tail = parts
            place += f'[{index}]'
        yield place, place_type(place, locals_)


def is_aggregate(rhs: str, destination: str) -> bool:
    if rhs.startswith('('):
        return destination.startswith('(') and rhs.endswith(');')
    if rhs.startswith('['):
        return destination.startswith('[') and rhs.endswith('];')
    if match := AGGREGATE.match(rhs):
        head = match[1].partition('<')[0].removesuffix('::')
        base = destination.partition('<')[0].rsplit('::', 1)[-1]
        parts = head.split('::')
        return base in parts[-2:]
    return False


def aggregate_storage_operands(rhs: str, destination: str, policy: dict[str, dict[str, list[str]]]) -> set[str]:
    """Accept only the named slots whose enclosing storage owns the cleanup."""
    target = destination.partition('<')[0]
    if not (constructors := policy.get(target)) or not (aggregate := AGGREGATE.match(rhs)):
        return set()
    head = re.sub(r'::<[^<>]+>', '', aggregate[1])
    base, _, variant = head.partition(f'{target.rsplit("::", 1)[-1]}::')
    if variant:
        base += target.rsplit('::', 1)[-1]
    else:
        base = head
    if not same_spelling(base, target) or not (slots := constructors.get(variant or '__struct__')):
        return set()
    tail = rhs[aggregate.end() :]
    if rhs[aggregate.end() - 1] == '{' and tail.endswith('};'):
        fields = [field.partition(': ') for field in split_type(tail[:-2].strip(), ',')]
        if any(not separator for _, separator, _ in fields):
            return set()
        operands = [(field, value) for field, _, value in fields]
    elif rhs[aggregate.end() - 1] == '(' and tail.endswith(');'):
        operands = [(str(index), value) for index, value in enumerate(split_type(tail[:-2], ','))]
    else:
        return set()
    counts = Counter(value[5:] for _, value in operands if value.startswith(('copy ', 'move ')))
    return {value[5:] for slot, value in operands if slot in slots and counts[value[5:]] == 1}


@lru_cache(maxsize=8192)
def call_name(rhs: str) -> str:
    invocation, arrow, _ = rhs.rpartition(' -> ')
    if arrow and invocation.endswith(')'):
        parts = split_type(invocation, '(', limit=1)
        if len(parts) == 2:
            return parts[0]
    return ''


PYTRAIT_CALL = re.compile(r"<.+ as (?:types::py_trait::)?PyTrait<'_>>::(\w+)")
INTO_CALL = re.compile(r'<(.+) as (?:std::convert::)?Into<(.+)>>::into')


def forwards_namedtuple(callee: str, moves: list[tuple[str, str]], destination: str) -> bool:
    """The identity name conversion and concrete tuple fields move into the returned owner."""
    constructor = re.fullmatch(r'(?:namedtuple::)?(NamedTuple|NamedTupleClass)::(new|with_class)::<EitherStr>', callee)
    if not constructor or not same_spelling(constructor[1], destination):
        return False
    expected = ['EitherStr', 'Vec<EitherStr>', 'Vec<Value>']
    if constructor[1] == 'NamedTupleClass':
        if constructor[2] != 'new':
            return False
        expected.append('Value')
    return len(moves) == len(expected) and all(
        same_shape(formal, actual) for formal, (_, actual) in zip(expected, moves, strict=True)
    )


def follows_pytrait_slot(callee: str, rhs: str, moves: list[tuple[str, str]], bodies: dict[str, set[Body]]) -> bool:
    """Send fixed owner operands to the scanned crate-local PyTrait methods.

    Every override has the trait's concrete argument types, and the default
    and overrides are scanned independently. This does not cover Self, an
    associated type, or any borrowed storage passed to the method.
    """
    if not (match := PYTRAIT_CALL.fullmatch(callee)):
        return False
    declarations = bodies.get(f'PyTrait::{match[1]}', set())
    if len(declarations) != 1:
        return False
    parameters = next(iter(declarations)).parameters
    operands = [arg.removeprefix('move ').removeprefix('copy ') for arg in call_args(rhs, callee)]
    if len(parameters) != len(operands):
        return False
    return all(
        operand in operands[1:]
        and ty in ('value::Value', 'ArgValues', 'args::ArgValues')
        and same_spelling(ty, parameters[operands.index(operand, 1)])
        for operand, ty in moves
    )


def follows_body(
    callee: str,
    rhs: str,
    destination: str,
    moves: list[tuple[str, str]],
    locals_: dict[str, str],
    bodies: dict[str, set[Body]],
    owned: set[str],
    guards: set[str],
) -> bool:
    """Forward a concrete parameter to its scanned body, not to an assumed cleanup effect."""
    # End-of-name turbofish identifies a specialization of the same body.
    # Do not substitute generic parameters for tracked operands: a generic
    # body whose parameter is not tracked cannot account for that ownership.
    stem = call_stem(callee)
    if conversion := INTO_CALL.fullmatch(stem):
        if conversion[1] == conversion[2]:
            return len(moves) == 1 and moves[0][1] == destination
        # The standard Into blanket impl delegates to the matching From impl.
        stem = f'<{conversion[2]} as From<{conversion[1]}>>::from'
    candidates = body_candidates(stem, bodies)
    if not candidates:
        return False
    operands = [arg.removeprefix('move ').removeprefix('copy ') for arg in call_args(rhs, callee)]
    types = [place_type(operand, locals_) for operand in operands]
    places = {place for place, _ in moves}
    tracked = {i for i, operand in enumerate(operands) if operand in places}
    if not tracked or not places.issubset(operands):
        return False
    matches = 0
    for body in candidates:
        if len(body.parameters) != len(types) or not same_shape(body.result, destination):
            continue
        if any(
            not (tracks_parameter(expected, actual) if i in tracked else same_shape(expected, actual))
            for i, (expected, actual) in enumerate(zip(body.parameters, types, strict=True))
            if actual
        ):
            continue
        if any(
            not types[i] or not may_own(body.parameters[i].removeprefix('&mut '), owned, guards=guards) for i in tracked
        ):
            continue
        if not callee_names_body(stem, body):
            continue
        matches += 1
    return matches == 1


def body_candidates(stem: str, bodies: dict[str, set[Body]]) -> set[Body]:
    if candidates := bodies.get(stem, set()):
        return candidates
    scope, _, method = stem.rpartition('::')
    if scope and method.removeprefix('r#').isidentifier():
        if '<impl at ' in scope or '<impl ' in scope:
            return bodies.get(f'<method>::{method}', set())
        if not scope.startswith('<'):
            return bodies.get(f'<method>::{method}', set()) | bodies.get(f'<self>::{method}', set())
        if scope.endswith('>') and len(split_type(scope[1:-1], ' as ', limit=1)) == 2:
            return bodies.get(f'<trait>::{method}', set())
    return set()


def call_stem(callee: str) -> str:
    parts = split_type(callee, '::<', limit=1)
    if len(parts) == 2:
        before, arguments = parts
        if before and arguments.endswith('>') and len(split_type(arguments, '>', limit=1)) == 2:
            _, tail = split_type(arguments, '>', limit=1)
            if not tail:
                return before
    # A generic receiver can precede the method's turbofish.
    head, separator, tail = callee.rpartition('::<')
    if separator and head and tail.endswith('>') and split_type(tail, '>', limit=1)[-1] == '':
        return head
    return callee


def tracks_parameter(formal: str, actual: str) -> bool:
    if same_spelling(formal, actual):
        return True
    if formal.startswith('[') and actual.startswith('[') and formal.endswith(']') and actual.endswith(']'):
        t = split_type(formal[1:-1], ';')
        u = split_type(actual[1:-1], ';')
        # A const length parameter still leaves the element ownership visible.
        if len(t) == len(u) == 2 and re.fullmatch(r'[A-Z]', t[1]) and u[1].isdigit():
            return tracks_parameter(t[0], u[0])
    return False


def same_shape(formal: str, actual: str) -> bool:
    if same_spelling(formal, actual):
        return True
    if re.fullmatch(r'[A-Z]', formal) or formal.startswith('impl '):
        return bool(actual)
    for borrow in ('&mut ', '&'):
        if formal.startswith(borrow):
            return actual.startswith(borrow) and same_shape(formal[len(borrow) :], actual[len(borrow) :])
    formal_name, _, formal_args = formal.partition('<')
    actual_name, _, actual_args = actual.partition('<')
    if formal_args.endswith('>') and actual_args.endswith('>') and same_spelling(formal_name, actual_name):
        left = split_type(formal_args[:-1], ',')
        right = split_type(actual_args[:-1], ',')
        return len(left) == len(right) and all(same_shape(a, b) for a, b in zip(left, right, strict=True))
    return False


def callee_names_body(callee: str, body: Body) -> bool:
    if callee == body.name:
        return True
    scope, _, method = callee.rpartition('::')
    if scope.startswith('<') and scope.endswith('>') and ' as ' in scope:
        trait_parts = split_type(scope[1:-1], ' as ', limit=1)
        if len(trait_parts) != 2 or not body.trait:
            return False
        target, trait = trait_parts
        target = target.partition('<')[0]
        return same_spelling(target, body.receiver) and same_spelling(trait.partition('<')[0], body.trait)
    if '<impl ' in scope:
        # These include the printer's lexical module prefix and the impl receiver.
        module, _, receiver = scope.partition('::<impl ')
        receiver = receiver.removesuffix('>')
        return (
            bool(receiver)
            and not body.trait
            and body.name.startswith(f'{module}::<impl at ')
            and (
                same_spelling(receiver.partition('<')[0], body.receiver)
                if body.receiver
                else bool(body.parameters) and same_spelling(receiver, re.sub(r'^&(?:mut )?', '', body.parameters[0]))
            )
        )
    if body.receiver:
        return not body.trait and same_spelling(scope.partition('<')[0].removesuffix('::'), body.receiver)
    return method == 'from_args' and returns_receiver(scope, body.result)


def returns_receiver(scope: str, result: str) -> bool:
    """Check a constructor's named return type against the called type."""
    if result_types := result_args(result):
        result = result_types[0]
    return bool(TYPE_PATH.fullmatch(scope)) and same_spelling(scope, result)


def same_spelling(left: str, right: str) -> bool:
    """Compare MIR's shortest qualified paths without equating qualified names by basename."""
    if left == right:
        return True
    if TYPE_TOKEN.split(left) != TYPE_TOKEN.split(right):
        return False
    return all(
        a == b or a.endswith(f'::{b}') or b.endswith(f'::{a}')
        for a, b in zip(TYPE_TOKEN.findall(left), TYPE_TOKEN.findall(right), strict=True)
    )


def binds_native_args(callee: str, rhs: str, locals_: dict[str, str]) -> bool:
    """Resolve unqualified binder calls by the native signature, not just the name."""
    if callee != 'invalid_receiver' and not NATIVE_BIND.fullmatch(callee):
        return False
    args = call_args(rhs, callee)
    types = [place_type(arg.removeprefix('move ').removeprefix('copy '), locals_) for arg in args]
    if callee == 'invalid_receiver':
        return (
            len(types) == 3
            and types[0] in ('StaticStrings', 'intern::StaticStrings', 'intern::static_strings::StaticStrings')
            and NATIVE_ARGS.fullmatch(types[1]) is not None
            and types[2] in ("&mut VM<'_>", "&mut bytecode::vm::VM<'_>")
        )
    return (
        len(types) == 4
        and re.fullmatch(r'&(?:(?:args::)?bind_native::)?ParamSpec', types[0]) is not None
        and re.fullmatch(r'&mut (?:(?:args::)?bind_native::)?Bound<(?:\d+|N)>', types[1]) is not None
        and NATIVE_ARGS.fullmatch(types[2]) is not None
        and types[3] in ("&mut VM<'_>", "&mut bytecode::vm::VM<'_>")
    )


def call_args(rhs: str, callee: str) -> tuple[str, ...]:
    invocation = rhs.rpartition(' -> ')[0]
    return split_type(invocation[len(callee) + 1 : -1], ',')


def propagates_result(callee: str, moves: list[tuple[str, str]], destination: str, owned: set[str]) -> bool:
    """Accept `?` on standard Result with no conversion of an owned Err payload."""
    if len(moves) != 1:
        return False
    source = result_args(moves[0][1])
    if source is None:
        return False
    if RESULT_TRY.fullmatch(callee):
        return may_own(destination, owned)
    if RESULT_RESIDUAL.fullmatch(callee):
        result = result_args(destination)
        return (
            result is not None
            and source[0] in ('!', 'Infallible', 'std::convert::Infallible')
            and source[1] == result[1]
        )
    return False


def sequence_try_into_array(callee: str, moves: list[tuple[str, str]], destination: str) -> bool:
    """The standard length-checked conversions return the original sequence on mismatch."""
    if len(moves) != 1 or (result := result_args(destination)) is None:
        return False
    source = moves[0][1]
    array, error = result
    if not same_shape(source, error):
        return False
    vec = re.fullmatch(
        r'<(\[.+; (?:N|\d+)\]) as (?:std::convert::)?TryFrom<((?:std::vec::)?Vec<.+>)>>::try_from', callee
    )
    if vec:
        return same_shape(vec[1], array) and same_shape(vec[2], source)
    boxed = re.fullmatch(
        r'<((?:std::boxed::)?Box<\[.+\]>) as (?:std::convert::)?TryInto<((?:std::boxed::)?Box<\[.+; \d+\]>)>>::try_into',
        callee,
    )
    return bool(boxed and same_shape(boxed[1], source) and same_shape(boxed[2], array))


def forwards_payload(callee: str, moves: list[tuple[str, str]], destination: str, owned: set[str]) -> bool:
    """Recognize methods that return the tracked payload unchanged on normal paths."""
    if len(moves) != 1:
        return False
    ty = moves[0][1]
    if (
        EXHAUSTING_NEXT.fullmatch(callee)
        or any(pattern.fullmatch(callee) for pattern in SEQUENCE_FORWARD)
        or (PAYLOAD_MAP.fullmatch(callee) and PAYLOAD_MAPPER.search(callee))
    ):
        return may_own(destination, owned)
    if match := OPTION_FORWARD.fullmatch(callee):
        name, _, args = ty.partition('<')
        if name not in ('Option', 'std::option::Option') or not args.endswith('>'):
            return False
        if match[1] == 'ok_or_else':
            result = result_args(destination)
            return result is not None and may_own(result[0], owned)
        return may_own(destination, owned)
    if match := RESULT_FORWARD.fullmatch(callee):
        source = result_args(ty)
        if source is None or may_own(source[1], owned):
            return False
        if match[1] == 'map_err':
            result = result_args(destination)
            return result is not None and may_own(result[0], owned)
        return may_own(destination, owned)
    return False


def follows_mapper(
    callee: str,
    rhs: str,
    destination: str,
    moves: list[tuple[str, str]],
    owned: set[str],
    bodies: dict[str, set[Body]],
    borrowing_closures: dict[str, str] | None,
) -> bool:
    """The adapter forwards its payload to the scanned mapper or preserves Err."""
    if len(moves) != 1 or not (adapter := PAYLOAD_ADAPTER.fullmatch(callee)):
        return False
    operands = call_args(rhs, callee)
    if len(operands) != 2 or operands[0].removeprefix('copy ').removeprefix('move ') != moves[0][0]:
        return False
    if callee.startswith(('Option::', 'std::option::Option::')):
        if adapter[1] == 'unwrap_or_else':
            return False
        payload = option_arg(moves[0][1])
        output = option_arg(destination)
    else:
        source = result_args(moves[0][1])
        if source is None:
            return False
        if adapter[1] == 'unwrap_or_else':
            if not same_spelling(source[0], destination):
                return False
            payload, output = source[1], destination
        else:
            target = result_args(destination)
            if target is None or not same_spelling(source[1], target[1]):
                return False
            payload, output = source[0], target[0]
    if not payload or not output or not may_own(payload, owned):
        return False
    if adapter[1] == 'and_then':
        output = destination
    prefix = 'const ZeroSized: '
    closure = ''
    if operands[1].startswith(prefix):
        closure = operands[1][len(prefix) :]
    elif borrowing_closures and (local := LOCAL_COPY.fullmatch(operands[1])):
        closure = borrowing_closures.get(local[1], '')
    if closure:
        candidates = bodies.get(closure, set())
        return bool(candidates) and all(
            len(body.parameters) == 2
            and body.parameters[0] == closure
            and tracks_parameter(body.parameters[1], payload)
            and may_own(body.parameters[1], owned)
            and same_shape(body.result, output)
            for body in candidates
        )
    item = operands[1]
    if not callee.endswith(f' {{{item}}}>'):
        return False
    if re.fullmatch(r'(?:std::boxed::)?Box::<.+>::new', item):
        return may_own(output, owned) and output in (f'Box<{payload}>', f'std::boxed::Box<{payload}>')
    stem = call_stem(item)
    candidates = bodies.get(stem, set()) | bodies.get(f'<method>::{stem.rsplit("::", 1)[-1]}', set())
    return (
        sum(
            len(body.parameters) == 1
            and tracks_parameter(body.parameters[0], payload)
            and may_own(body.parameters[0], owned)
            and same_spelling(body.result, output)
            and callee_names_body(stem, body)
            for body in candidates
        )
        == 1
    )


def option_arg(ty: str) -> str | None:
    name, _, args = ty.partition('<')
    return args[:-1] if name in ('Option', 'std::option::Option') and args.endswith('>') else None


def result_args(ty: str) -> tuple[str, str] | None:
    name, _, args = ty.partition('<')
    if name in ('Result', 'std::result::Result') and args.endswith('>'):
        success, error = split_type(args[:-1], ',')
        return success, error
    return None


def eager_option_default(line: str, locals_: dict[str, str]) -> tuple[str, str, str] | None:
    """`Some` drops the eager fallback, independently of how it uses the payload."""
    if '::unwrap_or(' not in line and '::map_or::<' not in line:
        return None
    _, _, rhs = line.partition(' = ')
    callee = call_name(rhs)
    if not (head := OPTION_EAGER.match(callee)):
        return None
    payload, suffix = split_type(callee[head.end() :], '>', limit=1)
    if suffix == '::unwrap_or':
        method, default_type = 'unwrap_or', payload
    elif suffix.startswith('::map_or::<'):
        method = 'map_or'
        default_type = split_type(suffix.removeprefix('::map_or::<'), ',', limit=1)[0]
    else:
        return None
    _, fallback, *_ = call_args(rhs, callee)
    place = fallback.removeprefix('move ').removeprefix('copy ')
    return f'Option::{method}', place, place_type(place, locals_) or default_type


def dropped_place(line: str, locals_: dict[str, str]) -> tuple[str, str, str] | None:
    if match := DROP.match(line):
        return 'drop', match[1], place_type(match[1], locals_)
    if match := DISCARD.match(line):
        callee = match[1]
        params, suffix = split_type(line[match.end() :], '>', limit=1)
        ty = params
        if callee.endswith('Result'):
            # `ok` discards only Err; `err` discards only Ok.
            method = suffix[2:].partition('(')[0] if suffix.startswith('::') else ''
            if method not in ('ok', 'err'):
                return None
            callee = f'Result::{method}'
            ty = split_type(params, ',')[1 if method == 'ok' else 0]
            suffix = suffix[len(method) + 2 :]
        elif callee.endswith('Option'):
            if suffix.startswith('::filter::<'):
                callee = 'Option::filter'
                _, suffix = split_type(suffix.removeprefix('::filter::<'), '>', limit=1)
            elif suffix.startswith('::insert('):
                callee = 'Option::insert'
                suffix = suffix.removeprefix('::insert')
            else:
                return None
        elif callee.endswith(('Vec', 'VecDeque')):
            method = SEQUENCE_DISCARD.match(suffix)
            if method is None:
                return None
            callee = f'{callee.rsplit("::", 1)[-1]}::{method[1]}'
            ty = split_type(params, ',', limit=1)[0]
            suffix = suffix[method.end() :]
            if suffix.startswith('::<'):
                _, suffix = split_type(suffix.removeprefix('::<'), '>', limit=1)
        if call := CALL.match(suffix):
            if callee.endswith('::then_some'):
                callee = 'bool::then_some'
                operand = split_type(call[1], ',', limit=1)[1]
            elif callee.startswith(('Option::', 'Vec::', 'VecDeque::')):
                operand = split_type(call[1], ',', limit=1)[0]
            else:
                operand = call[1]
            return callee, operand.removeprefix('move ').removeprefix('copy '), ty
    return None


def place_type(place: str, locals_: dict[str, str]) -> str:
    """Resolve a local, typed projection, or dereferenced borrow."""
    if place.endswith(']') and len(parts := split_type(place, '[', limit=1)) == 2:
        base = place_type(parts[0], locals_)
        if base.startswith('[') and base.endswith(']'):
            element = split_type(base[1:-1], ';', limit=1)[0]
            return f'[{element}]' if '..' in parts[1] else element
    if place.startswith('(') and place.endswith(')'):
        inner = place[1:-1]
        if len(parts := split_type(inner, ': ', limit=1)) == 2:
            return parts[1]
        if inner.startswith('*'):
            ty = place_type(inner[1:], locals_)
            if ty.startswith('&'):
                return re.sub(r"^&(?:'\w+ )?(?:mut )?", '', ty)
    return locals_.get(place, '')


def qualified_suffixes(name: str) -> Iterator[str]:
    """Yield progressively shorter qualified spellings of a nominal type."""
    _, _, suffix = name.partition('::')
    while '::' in suffix:
        yield suffix
        _, _, suffix = suffix.partition('::')


def may_own(ty: str, owned: set[str], *, guards: set[str] | None = None) -> bool:
    # `rsplit('::')` on a qualified generic below must not turn a borrow
    # or a raw pointer into an owning type.
    if ty.startswith(('&', '*')):
        return False
    if ty in owned or (guards is not None and ty in guards):
        return True
    if path := TYPE_PATH.fullmatch(ty):
        if path[1] == ty:
            return f'::{ty}' in owned
        return (
            path[1] in owned
            or any(suffix in owned for suffix in qualified_suffixes(ty))
            or (guards is not None and path[1] in guards)
        )
    if ty.startswith('(') and ty.endswith(')'):
        return any(may_own(item, owned, guards=guards) for item in split_type(ty[1:-1], ','))
    if ty.startswith('[') and ty.endswith(']'):
        return may_own(split_type(ty[1:-1], ';', limit=1)[0], owned, guards=guards)
    name, opener, args = ty.partition('<')
    if opener and args.endswith('>') and (name in owned or name.rsplit('::', 1)[-1] in owned):
        return True
    guard = guards is not None and name in guards
    if opener and args.endswith('>') and (name in CONTAINERS or guard):
        parameters = split_type(args[:-1], ',')
        return (guard and all(arg.startswith("'") for arg in parameters)) or any(
            may_own(arg, owned, guards=guards) for arg in parameters
        )
    return False


def parse_local(text: str) -> tuple[str, str]:
    if (match := LOCAL.fullmatch(text)) is None:
        raise ValueError(f'unrecognized MIR local: {text}')
    return match[1], match[2]


MIR_QUOTED = re.compile(r""""(?:[^"\\]|\\.)*"|'(?:[^'\\\n]|\\(?:x[\da-fA-F]{2}|u\{[\da-fA-F]+\}|.))' """, re.VERBOSE)


@lru_cache(maxsize=16384)
def split_type(text: str, sep: str, *, limit: int = -1) -> tuple[str, ...]:
    """Split MIR syntax outside nested groups, returning cacheable immutable parts."""
    if sep not in text:
        return (text.strip(),)
    closers = {'(': ')', '[': ']', '{': '}', '<': '>'}
    stack: list[str] = []
    parts: list[str] = []
    start = literal_end = 0
    for index, char in enumerate(text):
        if index < literal_end:
            continue
        if char in ('"', "'") and (literal := MIR_QUOTED.match(text, index)):
            literal_end = literal.end()
            continue
        if char == '>' and index and text[index - 1] == '-':
            continue
        if not stack and text.startswith(sep, index):
            parts.append(text[start:index].strip())
            start = index + len(sep)
            if len(parts) == limit:
                break
        elif stack and char == stack[-1]:
            stack.pop()
        elif char in closers:
            stack.append(closers[char])
    parts.append(text[start:].strip())
    return tuple(parts)


def explicit_discards(
    findings: Iterable[Finding], exceptions: list[DiscardException], *, explicit_only: bool = True
) -> Iterator[Finding]:
    """Require each audited exception to match exactly one discard site."""
    matched: set[DiscardException] = set()
    for finding in findings:
        if finding.operation not in EXPLICIT_DISCARDS:
            if not explicit_only:
                yield finding
            continue
        matches = [
            exception
            for exception in exceptions
            if exception.operation == finding.operation
            and exception.function.fullmatch(finding.function)
            and exception.ty.fullmatch(finding.ty)
        ]
        if not matches:
            yield finding
        elif len(matches) > 1 or matches[0] in matched:
            raise ValueError(f'ambiguous discard exception for {finding.function}:{finding.line}')
        else:
            matched.add(matches[0])
    for exception in exceptions:
        if exception not in matched:
            raise ValueError(f'unused discard exception for {exception.function.pattern}: {exception.reason}')


SERDE_VISITOR = re.compile(
    r'.*::_::(?P<span><impl at [^>]+>)::deserialize(?:::(?P=span)::visit_enum)*'
    r'::(?P=span)::visit_(?:enum|map|seq)'
)
SERDE_ACCESS = re.compile(
    r'<(?:__A|<__A as EnumAccess<\'_>>::Variant) as (?:SeqAccess|MapAccess|EnumAccess|VariantAccess)<\'_>>::'
    r'(?:next_element|next_key|next_value|variant|unit_variant|newtype_variant|tuple_variant|struct_variant)(?:::<.+>)?'
)
SERDE_ERROR = re.compile(
    r'<<__A as (?:SeqAccess|MapAccess|EnumAccess)<\'_>>::Error as (?:[\w:]+::)?de::Error>::'
    r'(?:missing_field|duplicate_field|invalid_length)(?:::<.+>)?'
)
SERDE_MISSING_FIELD = re.compile(r'heap::_::_serde::__private\d+::de::missing_field::<.+>')
OPTION_PREDICATE = re.compile(r'(?:std::option::)?Option::<.+>::is_(?:some|none)')
OPTION_NONE = re.compile(r'(?:std::option::)?Option::<.+>::None;')
SERDE_MAP_CONSTRUCTOR = re.compile(r'(?:std::result::)?Result::<.+>::map::<.+, fn\(.+\) -> .+ \{[\w:]+::[A-Z]\w*\}>')
STANDARD_EMPTY_DEFAULT = re.compile(
    r'<(?:(?:std::vec::)?Vec|(?:std::option::)?Option|(?:std::collections::)?BTreeMap)<.+>'
    r' as std::default::Default>::default'
)


@dataclass(frozen=True)
class SnapshotFactories:
    empty_defaults: frozenset[str] = frozenset()
    unwraps: frozenset[tuple[str, str, str]] = frozenset()

    def empty_default(self, callee: str) -> bool:
        return STANDARD_EMPTY_DEFAULT.fullmatch(callee) is not None or callee in self.empty_defaults

    def unwrap(self, callee: str) -> bool:
        head = re.match(r'(?:std::option::)?Option::<', callee)
        if not head:
            return False
        payload, suffix = split_type(callee[head.end() :], '>', limit=1)
        if not suffix.startswith('::map::<') or not suffix.endswith('>'):
            return False
        parts = split_type(suffix[len('::map::<') : -1], ',', limit=1)
        return len(parts) == 2 and (parts[1], payload, parts[0]) in self.unwraps


def snapshot_factories(lines: Iterable[str]) -> SnapshotFactories:
    """Verify the empty defaults and field projections used by generated visitors."""
    defaults: dict[str, bool] = {}
    unwraps: dict[tuple[str, str, str], bool] = {}
    default = ''
    wrapper: tuple[str, str, str] | None = None
    code: list[str] = []
    for line in lines:
        if header := FUNCTION.match(line):
            default = ''
            wrapper = None
            name = header[1]
            if name.endswith('>::default') or '::visit_' in name and '::{closure#' in name:
                args, result = read_header(line, header)
                if not args and result in ('ModuleCache', *EMPTY_DEFAULT_VARIANTS):
                    default = result
                elif (
                    SERDE_VISITOR.fullmatch(name.rpartition('::')[0])
                    and (closure := args.get('_1', '')).startswith('{closure@')
                    and '::__DeserializeWith<' in (payload := args.get('_2', ''))
                ):
                    wrapper = closure, payload, result
                code = []
        elif default or wrapper:
            if line.startswith('}'):
                if default:
                    keep = empty_snapshot_default(default, code)
                    defaults[default] = defaults.get(default, True) and keep
                if wrapper:
                    keep = (
                        len(code) == 3
                        and code[0] == 'bb0: {'
                        and code[-1] == 'return;'
                        and (field := re.fullmatch(r'_0 = (?:move|copy) \(_2\.0: (.+)\);', code[1])) is not None
                        and same_spelling(field[1], wrapper[2])
                    )
                    unwraps[wrapper] = unwraps.get(wrapper, True) and keep
                default = ''
                wrapper = None
            elif BLOCK.fullmatch(line.strip()) or line.startswith('        '):
                code.append(line.strip())
    return SnapshotFactories(
        frozenset(f'<{ty} as std::default::Default>::default' for ty, verified in defaults.items() if verified),
        frozenset(wrapper for wrapper, verified in unwraps.items() if verified),
    )


EMPTY_DEFAULT_VARIANTS = {
    'GeneratorRole': 'Plain',
    'FrameResult': 'Value',
    'SleepDestination': 'Value',
    'MissingNames': 'Raise',
}


def empty_snapshot_default(ty: str, code: list[str]) -> bool:
    if ty == 'ModuleCache':
        return (
            len(code) == 5
            and code[0] == 'bb0: {'
            and code[1].startswith('_1 = ')
            and re.fullmatch(
                r'<(?:std::collections::)?BTreeMap<.+> as std::default::Default>::default',
                call_name(code[1][5:]),
            )
            is not None
            and code[1].endswith('() -> [return: bb1, unwind continue];')
            and code[2:] == ['bb1: {', '_0 = ModuleCache(move _1);', 'return;']
        )
    variant = EMPTY_DEFAULT_VARIANTS[ty]
    return code == ['bb0: {', f'_0 = {ty}::{variant};', 'return;']


def detached_snapshot_visitors(
    lines: Iterable[str], owned: set[str], factories: SnapshotFactories = SnapshotFactories()
) -> set[int]:
    """Recognize generated visitors that only assemble values from detached serde input.

    They receive no VM or live heap. The calls must be standard serde access and
    error plumbing or a pure constructor. Report customization and uncertain
    MIR as ordinary findings rather than assuming all deserialization is inert.
    """
    detached: set[int] = set()
    start = 0
    saw_origin = False
    for number, text in enumerate(lines, 1):
        if header := FUNCTION.match(text):
            start = 0
            saw_origin = False
            if SERDE_VISITOR.fullmatch(header[1]):
                args, _ = read_header(text, header)
                visitor = args.get('_1', '')
                if (
                    len(args) == 2
                    and args.get('_2') == '__A'
                    and '::_serde::Deserialize<' in visitor
                    and '::__Visitor<' in visitor
                ):
                    start = number
        elif start:
            line = text.strip()
            if text.startswith('}'):
                if saw_origin:
                    detached.update(range(start, number))
                start = 0
            elif ' -> ' in line:
                if line.startswith(('drop(', 'goto -> ', 'switchInt(', 'assert(')):
                    continue
                _, _, rhs = line.partition(' = ')
                callee = call_name(rhs)
                if SERDE_ACCESS.fullmatch(callee) or factories.empty_default(callee):
                    saw_origin = True
                elif not (
                    SERDE_ERROR.fullmatch(callee)
                    or SERDE_MISSING_FIELD.fullmatch(callee)
                    or OPTION_PREDICATE.fullmatch(callee)
                    or RESULT_TRY.fullmatch(callee)
                    or RESULT_RESIDUAL.fullmatch(callee)
                    or SERDE_MAP_CONSTRUCTOR.fullmatch(callee)
                    or factories.unwrap(callee)
                    or (default := re.fullmatch(r'<(.+) as std::default::Default>::default', callee))
                    and not may_own(default[1], owned)
                ):
                    start = 0
    return detached


def detached_value_origins(
    lines: Iterable[str], visitors: set[int], owned: set[str], factories: SnapshotFactories = SnapshotFactories()
) -> dict[int, set[str]]:
    """Trace live-heap-independent data from serde access through generated MIR.

    The emitted enum types also represent live values elsewhere. Only mark
    places reached from a decoding source or assembled entirely from marked
    parts. A missing origin on any incoming path retains the finding.
    """
    origins: dict[int, set[str]] = {}
    blocks: dict[str, list[tuple[int, str]]] = {}
    active = False
    label = ''
    locals_: dict[str, str] = {}
    for number, text in enumerate(lines, 1):
        if header := FUNCTION.match(text):
            active = number in visitors
            if active:
                locals_, _ = read_header(text, header)
                blocks = {}
                label = ''
        elif active:
            line = text.strip()
            if text.startswith('}'):
                active = False
                origins.update(visitor_origins(blocks, locals_, owned, factories))
            elif line.startswith('let '):
                name, ty = parse_local(line.removeprefix('let ').removeprefix('mut ').removesuffix(';'))
                locals_[name] = ty
            elif match := BLOCK.fullmatch(line):
                label = '' if match[2] else match[1]
                if label:
                    blocks[label] = []
            elif label and line and line != '}':
                blocks[label].append((number, line))
    return origins


def visitor_origins(
    blocks: dict[str, list[tuple[int, str]]], locals_: dict[str, str], owned: set[str], factories: SnapshotFactories
) -> dict[int, set[str]]:
    # Do not trust a location written via an alias, even in generated code.
    address_taken = {
        local for statements in blocks.values() for _, line in statements for local in LOCAL_ADDRESS.findall(line)
    }
    if 'bb0' not in blocks:
        return {}
    inputs: dict[str, set[str]] = {'bb0': set()}
    origins: dict[int, set[str]] = {}
    pending = deque(['bb0'])
    while pending:
        label = pending.popleft()
        present = inputs[label].copy()
        statements = blocks[label]
        if not statements:
            return {}
        for number, line in statements:
            if present and (DROP.match(line) or MOVE.search(line)):
                origins[number] = present.copy()
            else:
                origins.pop(number, None)
            place, _, rhs = line.partition(' = ')
            if rhs and (root := MIR_LOCAL.search(place)):
                detached = detached_assignment(rhs, place_type(place, locals_), present, locals_, owned, factories)
                if MIR_LOCAL.fullmatch(place) and detached and place not in address_taken:
                    present.add(place)
                elif not detached:
                    present.discard(root[0])
        edges = normal_edges(statements[-1][1], {}, address_taken)
        if edges is None:
            return {}
        for target, _ in edges:
            if target not in blocks:
                return {}
            current = inputs.get(target)
            merged = present.copy() if current is None else current & present
            if merged != current:
                inputs[target] = merged
                pending.append(target)
    return origins


def detached_assignment(
    rhs: str,
    destination: str,
    present: set[str],
    locals_: dict[str, str],
    owned: set[str],
    factories: SnapshotFactories,
) -> bool:
    if callee := call_name(rhs):
        if SERDE_ACCESS.fullmatch(callee) or SERDE_MISSING_FIELD.fullmatch(callee) or factories.empty_default(callee):
            return True
        if SERDE_ERROR.fullmatch(callee) or OPTION_PREDICATE.fullmatch(callee):
            return not may_own(destination, owned)
        if not (
            RESULT_TRY.fullmatch(callee)
            or RESULT_RESIDUAL.fullmatch(callee)
            or SERDE_MAP_CONSTRUCTOR.fullmatch(callee)
            or factories.unwrap(callee)
        ):
            return False
    elif not (
        rhs.startswith(('copy ', 'move ', 'const ', 'discriminant('))
        or OPTION_NONE.fullmatch(rhs)
        or is_aggregate(rhs, destination)
    ):
        return False
    return all(detached_place(place, present) for place, _ in typed_operands(rhs, locals_))


def detached_place(place: str, present: set[str]) -> bool:
    root = MIR_LOCAL.search(place)
    # A projected field of detached storage is detached; a dereference may
    # address completely different storage and needs a separate alias proof.
    return root is not None and root[0] in present and '*' not in place


def main() -> int:
    parser = argparse.ArgumentParser(description='Report potential context-free drops in stable rustc’s textual MIR.')
    parser.add_argument('mir', type=Path, help='MIR emitted by rustc --emit=mir')
    parser.add_argument('--owned-type', action='append', help='MIR type name (repeatable; default: value::Value)')
    parser.add_argument('--function', type=re.compile, help='only report in functions matching this regex')
    parser.add_argument('--include-unwind', action='store_true', help='report drops in panic cleanup blocks too')
    parser.add_argument(
        '--explicit-discards', action='store_true', help='enforce explicit discards and audit exceptions'
    )
    parser.add_argument(
        '--discover-owners', action='store_true', help='also check contextual destructor and heap cleanup receivers'
    )
    parser.add_argument('--transfer-policy', type=Path, help='reject unmodeled transfers using this TOML policy')
    parser.add_argument('--detached-report', type=Path, help='report unresolved detached-snapshot origins separately')
    parser.add_argument('--ignored-report', type=Path, help='enforce exact finding ignores and report their matches')
    args = parser.parse_args()
    if args.explicit_discards and args.function:
        parser.error('--explicit-discards cannot be combined with --function')
    if args.detached_report:
        if not args.discover_owners or args.explicit_discards or not args.transfer_policy:
            parser.error('--detached-report requires the whole-crate scan with its transfer policy')
        if args.detached_report.resolve() == args.mir.resolve():
            parser.error('--detached-report must not overwrite the MIR input')
    if args.ignored_report:
        if (
            not args.discover_owners
            or not args.transfer_policy
            or any((args.explicit_discards, args.function, args.owned_type, args.include_unwind))
        ):
            parser.error('--ignored-report requires the unfiltered whole-crate scan with its transfer policy')
        if args.ignored_report.resolve() in {
            path.resolve() for path in (args.mir, args.transfer_policy, args.detached_report) if path is not None
        }:
            parser.error('--ignored-report must not overwrite another input or report')
    status = 0
    try:
        owned = set(args.owned_type or ['value::Value'])
        transfers = None
        discovery_non_owners: set[str] = set()
        aggregate_owners: set[str] = set()
        exceptions: list[DiscardException] = []
        ignores = None
        if args.transfer_policy is not None:
            with args.transfer_policy.open('rb') as file:
                policy = tomllib.load(file)
            owned = set(args.owned_type or policy['owned'])
            if args.ignored_report:
                ignores = FindingIgnores(
                    policy.get('finding_ignores', ()), inline_finding_ignores(Path('crates/monty/src'))
                )
            discovery_non_owners = set(policy.get('discovery_non_owners', ()))
            aggregate_owners = set(policy.get('advisory_aggregate_owners', ()))
            transfers = TransferPolicy(
                set(policy['guards']),
                tuple(re.compile(call) for call in policy['calls']),
                tuple(re.compile(call) for call in policy.get('storage_calls', ())),
                policy.get('aggregate_storage', {}) if args.discover_owners else {},
            )
            if args.discover_owners or args.explicit_discards:
                for entry in policy.get('discard_exceptions', ()):
                    if entry['operation'] not in EXPLICIT_DISCARDS or not entry['reason'].strip():
                        raise ValueError(f'invalid discard exception: {entry}')
                    exceptions.append(
                        DiscardException(
                            re.compile(entry['function']),
                            entry['operation'],
                            re.compile(entry['type']),
                            entry['reason'],
                        )
                    )
        with args.mir.open(encoding='utf-8') as mir:
            if args.discover_owners:
                discovered = discover_owners(mir)
                if stale := discovery_non_owners - discovered:
                    raise ValueError(f'non-owner exclusions not found in discovery: {", ".join(sorted(stale))}')
                owned.update(discovered - discovery_non_owners)
                if not args.explicit_discards:
                    owned.update(aggregate_owners)
                mir.seek(0)
                owned.update(enum_owners(mir, owned) - discovery_non_owners)
                mir.seek(0)
            bodies = None
            tags = RuntimeTags()
            safe_predicates: set[str] = set()
            rejects_ref: set[str] = set()
            safe_then_some: set[int] = set()
            value_source = Path('crates/monty/src/value.rs')
            ref_tag = value_reference_tag(value_source.read_text(encoding='utf-8')) if value_source.is_file() else None
            if ref_tag is not None:
                safe_predicates, rejects_ref = proven_value_predicates(mir, ref_tag)
                mir.seek(0)
                safe_then_some = proven_then_some(mir, rejects_ref, RuntimeTags(value_ref=ref_tag))
                mir.seek(0)
            detached: set[int] = set()
            callback_bodies = None
            native_pointers = None
            factories = SnapshotFactories()
            if args.discover_owners and transfers and not args.explicit_discards:
                bodies = inventory_bodies(mir)
                mir.seek(0)
                callback_bodies = callback_invokers(mir)
                mir.seek(0)
                native_pointers = native_pointer_signatures(mir, bodies)
                mir.seek(0)
                owned |= native_arg_owners(mir, owned) - discovery_non_owners
                mir.seek(0)
                call_source = Path('crates/monty/src/bytecode/vm/call.rs')
                call_tags: frozenset[str] = (
                    call_result_nonowner_tags(call_source.read_text(encoding='utf-8'))
                    if call_source.is_file()
                    else frozenset()
                )
                immediates = immediate_value_results(mir, RuntimeTags(value_ref=ref_tag))
                mir.seek(0)
                borrowed_clones: frozenset[str] = (
                    frozenset({'<types::datetime::DateTime as Clone>::clone'})
                    if datetime_clone_is_borrowed(mir)
                    else frozenset()
                )
                mir.seek(0)
                factories = snapshot_factories(mir)
                mir.seek(0)
                universes: dict[str, frozenset[str]] = {}
                payloads: dict[str, tuple[tuple[str, int], ...]] = {}
                cleared_fields = cleared_receiver_places(mir, ref_tag, empty_defaults=factories.empty_defaults)
                mir.seek(0)
                tags = RuntimeTags(
                    argvalues_empty_tag(),
                    ref_tag,
                    call_tags,
                    immediates,
                    borrowed_clones,
                    frozenset(rejects_ref),
                    factories.empty_defaults,
                    unit_enum_tags(Path('crates/monty/src'), universes, payloads),
                    universes,
                    cleared_fields,
                )
                tags = replace(
                    tags,
                    products=verified_products(),
                    enum_payloads=payloads,
                    raw_handoffs=declaration_matches(
                        'heap/mod.rs',
                        """
                        pub struct HeapAllocation<'a, T> { id: HeapId, ptr: HeapPtr<'a>,
                        read: Option<HeapObjectRead<'a, T>>, }
                    """,
                    )
                    and declaration_matches('heap/mod.rs', 'pub fn id(&self) -> HeapId { self.id }'),
                    inline_arrays=inline_array_constants(mir),
                )
                mir.seek(0)
                tags = replace(tags, empty_execution_constructor=empty_execution_constructor(mir, tags))
                mir.seek(0)
                tags = replace(tags, inline_generators=inline_sequence_generators(mir, tags))
                mir.seek(0)
                tags = replace(tags, immediate_successes=immediate_success_results(mir, tags, bodies, owned))
                mir.seek(0)
                detached = detached_snapshot_visitors(mir, owner_spellings(owned), factories)
                mir.seek(0)
            detached_origins: dict[int, set[str]] = {}
            if detached and not args.include_unwind:
                detached_origins = detached_value_origins(mir, detached, owner_spellings(owned), factories)
                mir.seek(0)
            findings = check_mir(
                mir,
                owned,
                include_unwind=args.include_unwind,
                transfers=transfers,
                explicit_only=args.explicit_discards,
                bodies=bodies,
                tags=tags,
                safe_predicates=safe_predicates,
                safe_then_some=safe_then_some,
                callback_bodies=callback_bodies,
                native_pointers=native_pointers,
            )
            if args.explicit_discards or exceptions:
                findings = explicit_discards(findings, exceptions, explicit_only=args.explicit_discards)
            fingerprints: dict[int, str] = {}
            if ignores is not None:
                candidates = list(findings)
                findings = iter(candidates)
                mir.seek(0)
                fingerprints = finding_body_fingerprints(mir, {finding.line for finding in candidates})
            with (
                args.detached_report.open('w', encoding='utf-8') if args.detached_report else nullcontext() as report,
                args.ignored_report.open('w', encoding='utf-8') if args.ignored_report else nullcontext() as ignored,
            ):
                for finding in findings:
                    if args.function is not None and not args.function.search(finding.function):
                        continue
                    qualifier = '' if finding.operation.startswith('unmodeled') else 'possible context-free '
                    text = (
                        f'{args.mir}:{finding.line}: {finding.function} ({finding.block}): '
                        f'{qualifier}{finding.operation} of {finding.place}: {finding.ty}'
                    )
                    snapshot = finding.line in detached and finding.operation not in EXPLICIT_DISCARDS
                    if snapshot and detached_place(finding.place, detached_origins.get(finding.line, set())):
                        continue
                    if ignores is not None:
                        body = fingerprints[finding.line]
                        if reason := ignores.match(finding, body):
                            print(f'{text} [{reason}]', file=ignored)
                            continue
                        key = finding_ignore_id(finding_site(finding), body)
                        text += f' [body: {body}; drop-lint: {key}]'
                    print(text, file=report if snapshot else None)
                    status = 1
                if ignores is not None:
                    ignores.validate()
    except (ValueError, OSError, KeyError, re.error) as err:
        parser.exit(2, f'{args.mir}: {err}\n')
    return status


if __name__ == '__main__':
    raise SystemExit(main())
