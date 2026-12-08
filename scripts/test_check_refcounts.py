"""End-to-end checks against the installed stable rustc's MIR output."""

import re
import subprocess
import sys
import unittest
from collections import Counter
from dataclasses import replace
from pathlib import Path
from tempfile import TemporaryDirectory

from check_refcounts import (
    DiscardException,
    Finding,
    FindingIgnores,
    RuntimeTags,
    TransferPolicy,
    aggregate_storage_operands,
    binds_native_args,
    borrow_only_mapper,
    callback_invokers,
    canonical_index_projections,
    check_mir,
    cleared_receiver_places,
    detached_snapshot_visitors,
    detached_value_origins,
    discover_owners,
    enum_owners,
    explicit_discards,
    finding_body_fingerprints,
    finding_ignore_id,
    finding_site,
    forwards_namedtuple,
    forwards_native_pointer,
    immediate_success_results,
    immediate_value_results,
    impl_identity,
    inline_finding_ignores,
    inline_sequence_generators,
    inventory_bodies,
    native_arg_owners,
    native_pointer_signatures,
    proven_then_some,
    proven_value_predicates,
    reachable_blocks,
    same_spelling,
    sequence_try_into_array,
    snapshot_factories,
    split_type,
    unit_enum_tags,
    unit_variants,
    value_reference_tag,
)

FIXTURE = Path(__file__).with_name('fixtures') / 'refcount_mir.rs'


class RefcountLintTests(unittest.TestCase):
    maxDiff = None

    def test_finding_ignores_require_one_unchanged_body_and_site(self) -> None:
        function = 'unit::<impl at crates/monty/src/unit.rs:2:1: 2:10>::drop_early'
        source = f"""fn {function}(_1: OwnedException) -> () {{
    bb0: {{
        drop(_1) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        return;
    }}
}}
"""
        finding = Finding(3, function, 'bb0', 'drop', '_1', 'OwnedException')
        body = finding_body_fingerprints(source.splitlines(keepends=True), {3})[3]
        row = {'site': finding_site(finding), 'body': body, 'reason': 'TODO: triage'}
        ignores = FindingIgnores([row])
        shifted = source.replace(':2:1: 2:10', ':20:1: 20:10')
        shifted_body = finding_body_fingerprints(shifted.splitlines(keepends=True), {3})[3]
        self.assertEqual(
            ignores.match(replace(finding, function=function.replace(':2:1: 2:10', ':20:1: 20:10')), shifted_body),
            row['reason'],
        )
        self.assertIsNone(ignores.match(replace(finding, place='_2'), body))
        changed = source.replace('        return;', '        _0 = const ();\n        return;')
        changed_body = finding_body_fingerprints(changed.splitlines(keepends=True), {3})[3]
        self.assertIsNone(ignores.match(finding, changed_body))
        ignores.validate()
        ignores.match(finding, body)
        with self.assertRaisesRegex(ValueError, '2 matches'):
            ignores.validate()
        with self.assertRaisesRegex(ValueError, '0 matches'):
            FindingIgnores([row]).validate()
        with self.assertRaisesRegex(ValueError, 'duplicate finding ignore'):
            FindingIgnores([row, row])
        explicit = replace(finding, operation='std::mem::forget')
        policy = FindingIgnores([{**row, 'site': finding_site(explicit)}])
        self.assertIsNone(policy.match(explicit, body))

    def test_fingerprints_distinguish_const_evaluation_copies(self) -> None:
        source = 'fn make(_1: OwnedException) -> OwnedException {\n    bb0: {\n        _0 = move _1;\n    }\n}\n'
        mir = source + '\n// MIR FOR CTFE\n' + source
        fingerprints = finding_body_fingerprints(mir.splitlines(keepends=True), {3, 10})
        self.assertNotEqual(fingerprints[3], fingerprints[10])

    def test_inline_finding_ignores_share_a_reason_but_not_a_match(self) -> None:
        with TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / 'example.rs'
            path.write_text('    // drop-lint: ignore 1111111111111111,2222222222222222 — audited\n', encoding='utf-8')
            entries = list(inline_finding_ignores(root))
            self.assertEqual(entries, [(key, f'{path}:1', 'audited') for key in ('1' * 16, '2' * 16)])
            with self.assertRaisesRegex(ValueError, 'duplicate finding ignore'):
                FindingIgnores([], (*entries, entries[0]))
            path.write_text('// drop-lint: ignore 1111111111111111\n', encoding='utf-8')
            with self.assertRaisesRegex(ValueError, 'invalid drop-lint annotation'):
                list(inline_finding_ignores(root))

    def test_whole_crate_gate_fails_on_new_and_stale_findings(self) -> None:
        definition = """fn Owner::drop_with(_1: Owner, _2: &mut Context) -> () {
    bb0: {
        return;
    }
}
"""
        misuse = """fn discard(_1: Owner) -> () {
    bb0: {
        drop(_1) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
"""
        source = definition + misuse
        body = finding_body_fingerprints(source.splitlines(keepends=True), {8})[8]
        with TemporaryDirectory() as directory:
            root = Path(directory)
            mir = root / 'case.mir'
            report = root / 'ignored.txt'
            policy = root / 'policy.toml'
            source_dir = root / 'crates/monty/src'
            source_dir.mkdir(parents=True)
            site = 'discard (bb0): drop of _1: Owner'
            key = finding_ignore_id(site, body)
            base_policy = 'owned = ["Owner"]\nguards = []\ncalls = []\n'
            command = [
                sys.executable,
                str(Path(__file__).resolve().with_name('check_refcounts.py')),
                str(mir),
                '--transfer-policy',
                str(policy),
                '--discover-owners',
                '--ignored-report',
                str(report),
            ]
            for inline in (False, True):
                reason = 'The test drop is audited.' if inline else 'TODO: triage'
                annotation = f'// drop-lint: ignore {key} — {reason}\n' if inline else ''
                (source_dir / 'discard.rs').write_text(annotation, encoding='utf-8')
                row = f'\n[[finding_ignores]]\nsite = "{site}"\nbody = "{body}"\nreason = "{reason}"\n'
                policy.write_text(base_policy if inline else base_policy + row, encoding='utf-8')
                for content, expected in (
                    (source, 0),
                    (source + misuse.replace('discard', 'new_drop', 1), 1),
                    (definition, 2),
                ):
                    mir.write_text(content, encoding='utf-8')
                    result = subprocess.run(command, cwd=root, capture_output=True, text=True, check=False)
                    self.assertEqual(result.returncode, expected, result.stderr)
                    if expected < 2:
                        self.assertIn(reason, report.read_text(encoding='utf-8'))
                    if expected == 1:
                        self.assertIn('new_drop', result.stdout)
                    elif expected == 2:
                        label = 'crates/monty/src/discard.rs:1' if inline else 'discard (bb0)'
                        self.assertIn(f'0 matches: {label}', result.stderr)

    def test_emitted_mir(self) -> None:
        with TemporaryDirectory() as directory:
            mir = Path(directory) / 'fixture.mir'
            subprocess.run(
                [
                    'rustc',
                    '--edition=2024',
                    '--crate-type=lib',
                    '-Copt-level=0',
                    '-Cpanic=unwind',
                    '-Dwarnings',
                    f'--emit=mir={mir}',
                    str(FIXTURE),
                ],
                check=True,
            )
            with mir.open(encoding='utf-8') as lines:
                owners = discover_owners(lines)
                self.assertEqual(owners, {'GenericOwner', 'heap::HeapOwner', 'OwnedException'})
                lines.seek(0)
                self.assertEqual(
                    [(f.function, f.operation) for f in check_mir(lines, owners - {'OwnedException'})],
                    [('discard_heap_owner', 'VecDeque::clear'), ('discard_generic', 'std::mem::drop')],
                )
                lines.seek(0)
                self.assertEqual(
                    [(f.function, f.operation) for f in check_mir(lines, {'GenericOwner'})],
                    [('discard_generic', 'std::mem::drop')],
                )
                lines.seek(0)
                predicates, rejects = proven_value_predicates(lines, '1')
                lines.seek(0)
                safe_then_some = proven_then_some(lines, rejects, RuntimeTags(value_ref='1'))
                lines.seek(0)
                self.assertEqual(
                    [
                        (f.function, f.operation)
                        for f in explicit_discards(
                            check_mir(
                                lines, {'value::Value'}, safe_predicates=predicates, safe_then_some=safe_then_some
                            ),
                            [],
                        )
                    ],
                    [
                        ('present_if_other', 'bool::then_some'),
                        ('filter_ref', 'Option::filter'),
                        ('filter_maybe_ref', 'Option::filter'),
                        ('filter_with_call', 'Option::filter'),
                        ('overwritten_fallback', 'Option::unwrap_or'),
                    ],
                )
                lines.seek(0)
                normal = Counter((f.function, f.operation) for f in check_mir(lines, {'OwnedException'}))
                lines.seek(0)
                all_paths = Counter(
                    (f.function, f.operation) for f in check_mir(lines, {'OwnedException'}, include_unwind=True)
                )
                lines.seek(0)
                policy = TransferPolicy(
                    {'DropGuard'},
                    tuple(
                        re.compile(pattern)
                        for pattern in (
                            r'(?:std::mem::)?ManuallyDrop::<OwnedException>::new',
                            r'(?:std::option::)?Option::<OwnedException>::take',
                            r'<impl OwnedException>::drop_with',
                        )
                    ),
                )

                def tally(findings: list[Finding]) -> Counter[tuple[str, str]]:
                    return Counter(
                        (
                            re.sub(r'<impl at [^>]+>::from_args', '<impl>::from_args', f.function),
                            'unmodeled call' if f.operation.startswith('unmodeled call ') else f.operation,
                        )
                        for f in findings
                    )

                strict = tally(list(check_mir(lines, {'OwnedException'}, transfers=policy)))
                lines.seek(0)
                bodies = inventory_bodies(lines)
                lines.seek(0)
                arg_owners = native_arg_owners(lines, owners)
                self.assertEqual(arg_owners, {'NativeArgs'})
                lines.seek(0)
                variants = enum_owners(lines, owners)
                self.assertEqual(variants, {'Wrapped', 'value::Value'})
                lines.seek(0)
                tags = RuntimeTags(value_ref='1', rejects_ref=frozenset(rejects))
                immediates = immediate_value_results(lines, tags)
                self.assertIn('inline_value', immediates)
                self.assertNotIn('maybe_ref', immediates)
                tags = replace(tags, immediate_results=immediates)
                lines.seek(0)
                successes = immediate_success_results(lines, tags, bodies, owners | variants)
                self.assertIn('inline_success', successes)
                self.assertNotIn('owning_success', successes)
                tags = replace(tags, immediate_successes=successes)
                lines.seek(0)
                invokers = callback_invokers(lines)
                self.assertIn('call_now', invokers)
                self.assertNotIn('call_if', invokers)
                lines.seek(0)
                audited = tally(
                    list(
                        check_mir(
                            lines,
                            owners | arg_owners | variants,
                            transfers=policy,
                            bodies=bodies,
                            tags=tags,
                            callback_bodies=invokers,
                        )
                    )
                )

        conversion_drop = next(key for key in normal if '::from' in key[0])
        self.assertEqual(
            dict(normal),
            {
                conversion_drop: 1,
                ('ignored', 'drop'): 1,
                ('append_then_discard', 'std::mem::drop'): 1,
                ('discard_inside', 'std::mem::drop'): 1,
                ('filter', 'Option::filter'): 1,
                ('eager_conditional', 'bool::then_some'): 1,
                ('eager_option_default', 'Option::unwrap_or'): 1,
                ('eager_option_map', 'Option::map_or'): 1,
                ('discard_replaced_owner', 'drop'): 1,
                ('map_owned_error::{closure#0}', 'drop'): 1,
                ('and_then_owned::{closure#0}', 'drop'): 1,
                ('maybe_ref', 'drop'): 1,
                ('capture_called::{closure#0}', 'std::mem::drop'): 1,
                ('capture_maybe_called::{closure#0}', 'std::mem::drop'): 1,
                ('early_return', 'drop'): 1,
                ('overwrite', 'drop'): 1,
                ('overwrite_option', 'Option::insert'): 1,
                ('discard_vec_items', 'Vec::truncate'): 1,
                ('discard_vec_items', 'Vec::retain'): 1,
                ('discard_vec_items', 'Vec::retain_mut'): 1,
                ('discard_vec_items', 'Vec::clear'): 1,
                ('discard_popped_owner', 'drop'): 1,
                ('discard_drained_owners', 'std::mem::drop'): 1,
                ('discard_next_owner', 'drop'): 1,
                ('discard_deque_items', 'VecDeque::truncate'): 1,
                ('discard_deque_items', 'VecDeque::retain'): 1,
                ('discard_deque_items', 'VecDeque::retain_mut'): 1,
                ('discard_deque_items', 'VecDeque::clear'): 1,
                ('discard_deque', 'std::mem::drop'): 1,
                ('discard_deque_drain', 'std::mem::drop'): 1,
                ('discard_next_deque_owner', 'drop'): 1,
                ('overwrite_index', 'drop'): 1,
                ('partial_move', 'drop'): 1,
                ('partial_raised', 'drop'): 1,
                ('nested', 'std::mem::drop'): 1,
                ('replace_then_discard', 'std::mem::drop'): 1,
                ('discard_error', 'Result::ok'): 1,
                ('discard_ok', 'Result::err'): 1,
                ('forget', 'std::mem::forget'): 1,
            },
        )
        self.assertEqual(
            dict(all_paths - normal),
            {
                ('early_return', 'drop'): 1,
                ('append_owner', 'drop'): 1,
                ('append_then_discard', 'drop'): 1,
                ('overwrite_index', 'drop'): 1,
                ('untracked_storage', 'drop'): 1,
                ('panic_cleanup', 'drop'): 1,
                ('and_then_borrowed::{closure#0}', 'drop'): 1,
            },
        )
        expected_strict = normal + Counter(
            {
                ('map', 'unmodeled call'): 1,
                ('map_collect', 'unmodeled call'): 1,
                ('map_take', 'unmodeled call'): 1,
                ('capture_called', 'unmodeled ownership transfer'): 1,
                ('capture_maybe_called', 'unmodeled ownership transfer'): 1,
                ('and_then_borrowed', 'unmodeled call'): 1,
                ('and_then_owned', 'unmodeled call'): 1,
                ('and_then_owned', 'unmodeled ownership transfer'): 1,
                ('drop_maybe_ref_result', 'unmodeled call'): 1,
                ('maybe_ref', 'unmodeled ownership transfer'): 1,
                ('pass_to_discard', 'unmodeled call'): 1,
                ('pass_to_generic', 'unmodeled call'): 1,
                ('discard_native_args', 'unmodeled call'): 1,
                ('<impl>::from_args', 'unmodeled ownership transfer'): 1,
                ('NativeArgs', 'unmodeled ownership transfer'): 2,
                ('immediate_mapped_default', 'unmodeled call'): 1,
                ('Value::Ref', 'unmodeled ownership transfer'): 2,
                ('Wrapped::Owner', 'unmodeled ownership transfer'): 2,
                ('map_owned_error', 'unmodeled call'): 1,
                ('owning_fallback', 'unmodeled ownership transfer'): 1,
                ('translate', 'unmodeled call'): 1,
                ('convert', 'unmodeled call'): 1,
                ('convert_and_discard', 'unmodeled call'): 1,
                ('opaque', 'unmodeled call'): 1,
                ('opaque_borrow', 'unmodeled call'): 1,
                ('untracked_storage', 'unmodeled ownership transfer'): 1,
                ('forget_guard', 'std::mem::forget'): 1,
            }
        )
        self.assertEqual(dict(strict), dict(expected_strict))
        self.assertEqual(audited['pass_to_discard', 'unmodeled call'], 0)
        self.assertEqual(audited['discard_inside', 'std::mem::drop'], 1)
        self.assertEqual(audited['discard_native_args', 'unmodeled call'], 0)
        self.assertEqual(audited['discard_native_args', 'std::mem::drop'], 1)
        self.assertEqual(audited['opaque', 'unmodeled call'], 1)
        self.assertEqual(audited['pass_to_generic', 'unmodeled call'], 1)
        self.assertEqual(audited['convert', 'unmodeled call'], 0)
        self.assertEqual(audited['convert_and_discard', 'unmodeled call'], 0)
        self.assertEqual(audited[conversion_drop], 1)
        self.assertEqual(audited['Wrapped::Owner', 'unmodeled ownership transfer'], 0)
        self.assertEqual(audited['discard_wrapped', 'std::mem::drop'], 1)
        self.assertEqual(audited['map_collect', 'unmodeled call'], 0)
        self.assertEqual(audited['map_take', 'unmodeled call'], 1)
        self.assertEqual(audited['capture_called', 'unmodeled ownership transfer'], 0)
        self.assertEqual(audited['capture_maybe_called', 'unmodeled ownership transfer'], 1)
        self.assertEqual(audited['and_then_borrowed', 'unmodeled call'], 0)
        self.assertEqual(audited['and_then_owned', 'unmodeled call'], 1)
        self.assertEqual(audited['and_then_owned::{closure#0}', 'drop'], 1)
        self.assertEqual(audited['drop_inline_result', 'drop'], 0)
        self.assertEqual(audited['drop_maybe_ref_result', 'drop'], 1)
        self.assertEqual(audited['drop_inline_success', 'drop'], 0)
        self.assertEqual(audited['drop_owning_success', 'drop'], 1)
        self.assertEqual(audited['drop_only_none', 'drop'], 0)
        self.assertEqual(audited['drop_after_replace', 'drop'], 2)

    def test_exhaustive_mapper_probe_does_not_accept_owned_captures(self) -> None:
        mapper = '{closure@fixture.rs:1:1: 1:5}'
        block = [(1, f'_2 = {mapper} {{ capture: copy _1 }};'), (2, 'collect(move _2)')]
        self.assertTrue(borrow_only_mapper('move _2', mapper, block, {'_1': '&Owner', '_2': mapper}))
        self.assertFalse(borrow_only_mapper('move _2', mapper, block, {'_1': 'Owner', '_2': mapper}))

    def test_release_summary_requires_the_receiver_cleared_on_every_return(self) -> None:
        mir = """fn value::<impl at value.rs:1:1: 1:5>::dec_ref_forget(_1: &mut value::Value) -> () {
    bb0: {
        (*_1) = value::Value::None;
        return;
    }
}"""
        self.assertEqual(cleared_receiver_places(mir.splitlines(), '1'), {'value::Value::dec_ref_forget': {'(*_1)'}})
        unknown = mir.replace('value::Value::None', 'move _2')
        self.assertEqual(cleared_receiver_places(unknown.splitlines(), '1'), {})

    def test_storage_handoff_is_limited_to_the_audited_slots(self) -> None:
        policy = {'vm::Frame': {'__struct__': ['namespace']}, 'os::Effect': {'Scan': ['0']}}
        ctor = "Frame::<'_> { namespace: move _7, scratch: move _8 };"
        self.assertEqual(aggregate_storage_operands(ctor, "vm::Frame<'_>", policy), {'_7'})
        self.assertEqual(aggregate_storage_operands(ctor, "other::Frame<'_>", policy), set())
        self.assertEqual(aggregate_storage_operands(ctor.replace('_8', '_7'), "vm::Frame<'_>", policy), set())
        self.assertEqual(aggregate_storage_operands('Effect::Scan(move _1);', 'os::Effect', policy), {'_1'})
        self.assertEqual(aggregate_storage_operands('Effect::Open(move _1);', 'os::Effect', policy), set())

    def test_namedtuple_contract_only_accepts_identity_name_conversion(self) -> None:
        callee = 'namedtuple::NamedTuple::new::<EitherStr>'
        destination = 'types::namedtuple::NamedTuple'
        moves = [
            ('_1', 'value::EitherStr'),
            ('_2', 'std::vec::Vec<value::EitherStr>'),
            ('_3', 'std::vec::Vec<value::Value>'),
        ]
        self.assertTrue(forwards_namedtuple(callee, moves, destination))
        self.assertFalse(forwards_namedtuple(callee.replace('<EitherStr>', '<OtherName>'), moves, destination))
        self.assertFalse(forwards_namedtuple(callee, moves[:-1], destination))

    def test_body_type_matches_require_compatible_paths(self) -> None:
        self.assertTrue(same_spelling('&mut Vec<a::b::Owner>', '&mut Vec<b::Owner>'))
        self.assertFalse(same_spelling('&mut Vec<a::Owner>', '&mut Vec<b::Owner>'))
        self.assertFalse(same_spelling('&mut Vec<a::Owner>', '&Vec<a::Owner>'))

    def test_explicit_discard_exceptions_must_match_once(self) -> None:
        exception = DiscardException(re.compile('audited'), 'std::mem::forget', re.compile('Owner'), 'owns an ID')
        audited = Finding(10, 'audited', 'bb0', 'std::mem::forget', '_2', 'Owner')
        other = Finding(20, 'other', 'bb0', 'std::mem::forget', '_1', 'Owner')
        implicit = Finding(30, 'audited', 'bb1', 'drop', '_2', 'Owner')
        self.assertEqual(list(explicit_discards([audited, other, implicit], [exception])), [other])
        with self.assertRaisesRegex(ValueError, 'ambiguous discard exception'):
            list(explicit_discards([audited, audited], [exception]))
        with self.assertRaisesRegex(ValueError, 'unused discard exception'):
            list(explicit_discards([implicit], [exception]))

    def test_binder_contract_needs_native_arguments_and_storage(self) -> None:
        callee = 'bind::<2>'
        rhs = 'bind::<2>(copy _1, copy _2, move _3, copy _4) -> [return: bb1, unwind continue];'
        locals_ = {
            '_1': '&bind_native::ParamSpec',
            '_2': '&mut args::bind_native::Bound<2>',
            '_3': 'args::ArgValues',
            '_4': "&mut bytecode::vm::VM<'_>",
        }
        self.assertTrue(binds_native_args(callee, rhs, locals_))
        self.assertFalse(binds_native_args(callee, rhs, locals_ | {'_2': '&mut Vec<OwnedException>'}))

    def test_storage_contract_limits_the_number_and_kind_of_operands(self) -> None:
        policy = TransferPolicy(set(), (), (re.compile('replace_slot'),))
        borrow = ('_1', '&mut Option<OwnedException>')
        owner = ('_2', 'OwnedException')
        self.assertTrue(policy.accepts('replace_slot', [borrow, owner]))
        self.assertFalse(policy.accepts('replace_slot', [borrow, borrow]))
        self.assertFalse(policy.accepts('replace_slot', [borrow, owner, owner]))
        self.assertFalse(policy.accepts('other::replace_slot', [borrow, owner]))

    def test_reachability_preserves_discriminants_across_flag_join(self) -> None:
        mir = """
    bb0: {
        _2 = discriminant(_1);
        switchInt(move _2) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        _3 = const false;
        goto -> bb3;
    }
    bb2: {
        _3 = const true;
        goto -> bb3;
    }
    bb3: {
        switchInt(copy _3) -> [0: bb4, otherwise: bb5];
    }
    bb4: {
        return;
    }
    bb5: {
        _4 = discriminant(_1);
        switchInt(move _4) -> [0: bb6, otherwise: bb4];
    }
    bb6: {
        return;
    }"""
        self.assertEqual(reachable_blocks(mir.splitlines()), {f'bb{i}' for i in range(6)})
        with_mutation = mir.replace('_3 = const true;', '_1 = State::Empty;\n        _3 = const true;')
        self.assertIn('bb6', reachable_blocks(with_mutation.splitlines()) or ())

    def test_pyattrs_span_names_the_generated_inherent_impl(self) -> None:
        source = {Path('example.rs'): ['#[pyattrs]', "impl<'h> PyAttrs<'h> for PyExample<'h> {"]}
        self.assertEqual(impl_identity('example::<impl at example.rs:1:1: 1:11>::call', source), ('PyExample', ''))
        source[Path('example.rs')][1] = 'impl SomeOtherTrait for PyExample {'
        self.assertEqual(impl_identity('example::<impl at example.rs:1:1: 1:11>::call', source), ('', ''))

    def test_value_variant_proof_requires_a_single_owning_variant(self) -> None:
        source = 'pub(crate) enum Value {\n    None,\n    Ref(HeapId),\n}\n'
        self.assertEqual(value_reference_tag(source), '1')
        self.assertIsNone(value_reference_tag(source.replace('None,', 'Other(HeapId),')))

        mir = """fn drop_value(_1: value::Value) -> () {
    bb0: {
        _2 = discriminant(_1);
        switchInt(move _2) -> [1: bb1, otherwise: bb2];
    }
    bb1: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb2: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}"""
        safe: set[str] = set()
        self.assertIsNotNone(reachable_blocks(mir.splitlines(), empty_drops=safe, tags=RuntimeTags(value_ref='1')))
        self.assertEqual(safe, {'bb2'})

    def test_projected_discriminant_proof_is_invalidated_by_a_write(self) -> None:
        place = '((_1 as Ok).0: bytecode::vm::call::CallResult)'
        mir = f"""fn drop_call_result(_1: Result<CallResult, RunError>) -> () {{
    bb0: {{
        _2 = discriminant({place});
        switchInt(move _2) -> [1: bb1, 2: bb1, otherwise: bb2];
    }}
    bb1: {{
        drop({place}) -> [return: bb3, unwind continue];
    }}
    bb2: {{
        drop({place}) -> [return: bb3, unwind continue];
    }}
    bb3: {{
        return;
    }}
}}"""
        tags = RuntimeTags(call_result_nonowners=frozenset(('1', '2')))
        safe: set[str] = set()
        self.assertIsNotNone(reachable_blocks(mir.splitlines(), empty_drops=safe, tags=tags))
        self.assertEqual(safe, {'bb1'})

        overwritten = mir.replace('bb1: {', f'bb1: {{\n        {place} = CallResult::Value(move _3);')
        safe.clear()
        self.assertIsNotNone(reachable_blocks(overwritten.splitlines(), empty_drops=safe, tags=tags))
        self.assertEqual(safe, set())

    def test_smallvec_inline_capacity_prunes_only_proven_arithmetic(self) -> None:
        mir = """fn inline_capacity(_1: &SmallVec<[Value; 2]>, _9: usize) -> () {
    bb0: {
        _2 = const 1_usize;
        _3 = AddWithOverflow(copy _2, const 1_usize);
        _4 = copy (_3.0: usize);
        _5 = SmallVec::<[Value; 2]>::inline_size(copy _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        _6 = Le(copy _4, copy _5);
        switchInt(move _6) -> [0: bb2, otherwise: bb3];
    }
    bb2: {
        return;
    }
    bb3: {
        return;
    }
}"""
        self.assertEqual(reachable_blocks(mir.splitlines()), {'bb0', 'bb1', 'bb3'})
        unknown = mir.replace('copy _2, const 1_usize', 'copy _9, const 1_usize')
        self.assertEqual(reachable_blocks(unknown.splitlines()), {'bb0', 'bb1', 'bb2', 'bb3'})

    def test_push_updates_length_without_assuming_nonowning_elements(self) -> None:
        mir = """fn push_and_pop(_1: Value) -> () {
    let _2: Vec<Value>;
    let _3: &mut Vec<Value>;
    let _4: Option<Value>;
    let _6: &mut Vec<Value>;
    bb0: {
        _2 = Vec::<Value>::new() -> [return: bb1, unwind continue];
    }
    bb1: {
        _3 = &mut _2;
        _5 = Vec::<Value>::push(move _3, move _1) -> [return: bb2, unwind continue];
    }
    bb2: {
        _6 = &mut _2;
        _4 = Vec::<Value>::pop(move _6) -> [return: bb3, unwind continue];
    }
    bb3: {
        drop(_2) -> [return: bb4, unwind continue];
    }
    bb4: {
        drop(_4) -> [return: bb5, unwind continue];
    }
    bb5: {
        return;
    }
}"""
        safe: set[str] = set()
        reachable_blocks(mir.splitlines(), empty_drops=safe)
        self.assertEqual(safe, {'bb3'})
        safe.clear()
        reachable_blocks(mir.replace('Vec::<Value>::pop', 'opaque_pop').splitlines(), empty_drops=safe)
        self.assertEqual(safe, set())
        removed = mir.replace('Option<Value>', 'Value').replace('pop(move _6)', 'remove(move _6, const 0_usize)')
        reachable_blocks(removed.splitlines(), empty_drops=safe)
        self.assertEqual(safe, {'bb3'})

    def test_full_drain_facts_survive_a_disjoint_field_borrow(self) -> None:
        mir = """fn drain(_1: &mut Pair) -> () {
    let _2: &mut std::vec::Vec<Value>;
    let _3: std::vec::Drain<'_, Value>;
    bb0: {
        _2 = &mut ((*_1).0: std::vec::Vec<Value>);
        _3 = std::vec::Vec::<Value>::drain::<RangeFull>(move _2, const RangeFull) -> [return: bb1, unwind continue];
    }
    bb1: {
        _4 = release(move _3) -> [return: bb2, unwind continue];
    }
    bb2: {
        _5 = &mut ((*_1).1: std::vec::Vec<Value>);
        _6 = opaque(move _5) -> [return: bb3, unwind continue];
    }
    bb3: {
        drop(((*_1).0: std::vec::Vec<Value>)) -> [return: bb4, unwind continue];
    }
    bb4: {
        return;
    }
}"""
        safe: set[str] = set()
        reachable_blocks(mir.splitlines(), empty_drops=safe)
        self.assertEqual(safe, {'bb3'})
        safe.clear()
        aliased = mir.replace('_5 = &mut ((*_1).1:', '_5 = &mut ((*_1).0:')
        reachable_blocks(aliased.splitlines(), empty_drops=safe)
        self.assertEqual(safe, set())
        not_full = mir.replace(
            'drain::<RangeFull>(move _2, const RangeFull)', 'drain::<RangeFrom<usize>>(move _2, copy _7)'
        )
        reachable_blocks(not_full.splitlines(), empty_drops=safe)
        self.assertEqual(safe, set())

    def test_owning_iterator_keeps_the_length_of_the_moved_vec(self) -> None:
        mir = """fn exhaust(_1: Vec<Value>) -> () {
    let _2: &Vec<Value>;
    let _3: usize;
    let _4: std::vec::IntoIter<Value>;
    let _5: &mut std::vec::IntoIter<Value>;
    let _6: Option<Value>;
    bb0: {
        _2 = &_1;
        _3 = Vec::<Value>::len(move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        switchInt(move _3) -> [1: bb2, otherwise: bb5];
    }
    bb2: {
        _4 = <Vec<Value> as IntoIterator>::into_iter(move _1) -> [return: bb3, unwind continue];
    }
    bb3: {
        _5 = &mut _4;
        _6 = <std::vec::IntoIter<Value> as Iterator>::next(move _5) -> [return: bb4, unwind continue];
    }
    bb4: {
        drop(_4) -> [return: bb5, unwind continue];
    }
    bb5: {
        return;
    }
}"""
        safe: set[str] = set()
        reachable_blocks(mir.splitlines(), empty_drops=safe)
        self.assertEqual(safe, {'bb4'})
        safe.clear()
        reachable_blocks(mir.replace('[1: bb2', '[2: bb2').splitlines(), empty_drops=safe)
        self.assertEqual(safe, set())

    def test_native_pointer_requires_an_emitted_target_for_every_cast(self) -> None:
        mir = """fn target(_1: ArgValues) -> () {
    bb0: {
        _0 = std::mem::drop::<ArgValues>(move _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        return;
    }
}
fn make() -> fn(ArgValues) {
    bb0: {
        _0 = target as fn(ArgValues) -> () (PointerCoercion(ReifyFnPointer(Safe), Implicit));
        return;
    }
}"""
        lines = mir.splitlines()
        bodies = inventory_bodies(lines)
        signatures = native_pointer_signatures(lines, bodies)
        self.assertEqual(signatures, {'ArgValues|()'})
        locals_ = {'_1': 'fn(ArgValues) -> ()', '_2': 'ArgValues'}
        moves = [('_2', 'ArgValues')]
        self.assertTrue(
            forwards_native_pointer(
                'copy _1', 'copy _1(move _2) -> [return: bb1, unwind continue];', locals_, moves, signatures
            )
        )
        opaque = mir.replace('fn make()', 'fn opaque_make()').replace('_0 = target as', '_0 = unknown as')
        self.assertEqual(native_pointer_signatures((mir + '\n' + opaque).splitlines(), bodies), set())

    def test_take_proves_empty_only_until_refilled(self) -> None:
        mir = """fn take(_1: Option<OwnedException>, _2: OwnedException) -> () {
    bb0: {
        _3 = &mut _1;
        _4 = Option::<OwnedException>::take(move _3) -> [return: bb1, unwind continue];
    }
    bb1: {
        drop(_1) -> [return: bb2, unwind continue];
    }
    bb2: {
        return;
    }
}"""
        safe: set[str] = set()
        self.assertIsNotNone(reachable_blocks(mir.splitlines(), empty_drops=safe))
        self.assertEqual(safe, {'bb1'})

        refilled = mir.replace('bb1: {', 'bb1: {\n        _1 = Option::<OwnedException>::Some(move _2);')
        safe.clear()
        self.assertIsNotNone(reachable_blocks(refilled.splitlines(), empty_drops=safe))
        self.assertEqual(safe, set())

        aliased = mir.replace('bb1: {', 'bb1: {\n        _5 = &raw mut _1;')
        self.assertIsNotNone(reachable_blocks(aliased.splitlines(), empty_drops=safe))
        self.assertEqual(safe, set())

    def test_projected_take_requires_an_unescaped_receiver(self) -> None:
        place = '((*_1).0: std::option::Option<OwnedException>)'
        mir = f"""fn take(_1: &mut Slots) -> () {{
    bb0: {{
        _3 = &mut {place};
        _4 = Option::<OwnedException>::take(move _3) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        drop({place}) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        return;
    }}
}}"""
        safe: set[str] = set()
        self.assertIsNotNone(reachable_blocks(mir.splitlines(), empty_drops=safe))
        self.assertEqual(safe, {'bb1'})

        escaped = mir.replace('bb1: {', 'bb1: {\n        _5 = &mut (*_1);\n        _6 = move _5;')
        safe.clear()
        self.assertIsNotNone(reachable_blocks(escaped.splitlines(), empty_drops=safe))
        self.assertEqual(safe, set())

    def test_projected_switch_and_diverging_call_keep_the_normal_paths(self) -> None:
        mir = """fn projected_switch(_1: (bool, usize)) -> () {
    let _2: !;

    bb0: {
        switchInt(copy (_1.0: bool)) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        _2 = panic_fmt(const "invalid") -> bb3;
    }
    bb2: {
        return;
    }
    bb3 (cleanup): {
        resume;
    }
}"""
        self.assertEqual(reachable_blocks(mir.splitlines()), {'bb0', 'bb1', 'bb2'})
        self.assertIsNone(reachable_blocks(mir.replace('let _2: !;', 'let _2: ();').splitlines()))
        diverges = mir.replace('panic_fmt(const "invalid") -> bb3;', 'panic_fmt(const "invalid") -> unwind continue;')
        self.assertEqual(reachable_blocks(diverges.splitlines()), {'bb0', 'bb1', 'bb2'})
        self.assertIsNone(reachable_blocks(diverges.replace('let _2: !;', 'let _2: ();').splitlines()))

    def test_is_empty_keeps_the_nonempty_drop_reportable(self) -> None:
        mir = """fn branch(_1: Vec<OwnedException>) -> () {
    bb0: {
        _2 = &_1;
        _3 = Vec::<OwnedException>::is_empty(move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        switchInt(move _3) -> [1: bb2, otherwise: bb3];
    }
    bb2: {
        drop(_1) -> [return: bb4, unwind continue];
    }
    bb3: {
        drop(_1) -> [return: bb4, unwind continue];
    }
    bb4: {
        return;
    }
}"""
        safe: set[str] = set()
        self.assertEqual(reachable_blocks(mir.splitlines(), empty_drops=safe), {f'bb{i}' for i in range(5)})
        self.assertEqual(safe, {'bb2'})

    def test_unit_enum_discriminants_require_implicit_unconditional_tags(self) -> None:
        self.assertEqual(
            unit_variants('Owned((Value, usize)), Empty, Other { id: HeapId }, Failed(RunError),'),
            ({'Empty': '1', 'Failed': '3'}, 4),
        )
        self.assertEqual(unit_variants('Owned(Value) = number(), Empty,'), ({}, 0))
        self.assertEqual(unit_variants('Owned(Value), #[cfg(feature = "other")] Extra, Empty,'), ({}, 0))
        with TemporaryDirectory() as directory:
            root = Path(directory)
            source = 'pub(crate) enum Slot {\n    Empty,\n    Owned(Value),\n}\n'
            (root / 'slot.rs').write_text(source, encoding='utf-8')
            self.assertEqual(unit_enum_tags(root), {'Slot': {'Empty': '0'}, 'slot::Slot': {'Empty': '0'}})
            (root / 'other.rs').write_text(source, encoding='utf-8')
            self.assertEqual(unit_enum_tags(root), {})

    def test_replace_preserves_the_old_tag_and_checks_the_new_value(self) -> None:
        mir = """fn replace(_1: &mut Slots, _2: Slots) -> () {
    let _3: isize;
    let _4: Slots;
    let _5: Slots;
    let _6: isize;
    bb0: {
        _3 = discriminant((*_1));
        switchInt(move _3) -> [1: bb1, otherwise: bb6];
    }
    bb1: {
        _4 = Slots::Empty;
        _5 = std::mem::replace::<Slots>(copy _1, move _4) -> [return: bb2, unwind continue];
    }
    bb2: {
        _6 = discriminant(_5);
        switchInt(move _6) -> [1: bb3, otherwise: bb4];
    }
    bb3: {
        drop((*_1)) -> [return: bb6, unwind continue];
    }
    bb4: {
        return;
    }
    bb6: {
        return;
    }
}"""
        tags = RuntimeTags(unit_enums={'Slots': {'Empty': '0'}})
        safe: set[str] = set()
        self.assertEqual(
            reachable_blocks(mir.splitlines(), empty_drops=safe, tags=tags), {'bb0', 'bb1', 'bb2', 'bb3', 'bb6'}
        )
        self.assertEqual(safe, {'bb3'})
        refilled = mir.replace('Slots::Empty;', 'move _2;')
        safe.clear()
        reachable_blocks(refilled.splitlines(), empty_drops=safe, tags=tags)
        self.assertEqual(safe, set())
        escaped = mir.replace('bb1: {', 'bb1: {\n        _7 = &mut (*_1);')
        self.assertEqual(reachable_blocks(escaped.splitlines(), tags=tags), {'bb0', 'bb1', 'bb2', 'bb3', 'bb4', 'bb6'})

    def test_native_iterator_length_or_none_proves_exhaustion(self) -> None:
        mir = """fn exhaust(_1: args::ArgPosIter) -> () {
    let _5: std::option::Option<value::Value>;
    bb0: {
        _2 = &_1;
        _3 = <ArgPosIter as ExactSizeIterator>::len(move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        _4 = Ne(copy _3, const 1_usize);
        switchInt(move _4) -> [0: bb2, otherwise: bb5];
    }
    bb2: {
        _6 = &mut _1;
        _5 = <ArgPosIter as Iterator>::next(move _6) -> [return: bb3, unwind continue];
    }
    bb3: {
        drop(_1) -> [return: bb4, unwind continue];
    }
    bb4: {
        return;
    }
    bb5: {
        drop(_1) -> [return: bb4, unwind continue];
    }
}"""
        safe: set[str] = set()
        reachable_blocks(mir.splitlines(), empty_drops=safe)
        self.assertEqual(safe, {'bb3'})
        more_items = mir.replace('const 1_usize', 'const 2_usize')
        safe.clear()
        reachable_blocks(more_items.splitlines(), empty_drops=safe)
        self.assertEqual(safe, set())
        probe = """fn probe(_1: args::ArgPosIter) -> () {
    let _3: std::option::Option<value::Value>;
    bb0: {
        _2 = &mut _1;
        _3 = <ArgPosIter as Iterator>::next(move _2) -> [return: bb1, unwind continue];
    }
    bb1: {
        _4 = discriminant(_3);
        switchInt(move _4) -> [0: bb2, otherwise: bb3];
    }
    bb2: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}"""
        reachable_blocks(probe.splitlines(), empty_drops=safe)
        self.assertEqual(safe, {'bb2'})
        safe.clear()
        reachable_blocks(probe.replace('otherwise: bb3', 'otherwise: bb2').splitlines(), empty_drops=safe)
        self.assertEqual(safe, set())

    def test_split_preserves_delimiters_inside_literals_and_types(self) -> None:
        operands = r"""copy _1, const ',', const "\"),", copy _2, const '\u{7b}' """
        self.assertEqual(
            split_type(operands, ','), ('copy _1', "const ','", r'const "\"),"', 'copy _2', r"const '\u{7b}'")
        )
        self.assertEqual(split_type("&'a str, Result<Vec<Owner>, ()>", ','), ("&'a str", 'Result<Vec<Owner>, ()>'))
        self.assertEqual(split_type(' Value ', ','), ('Value',))
        self.assertEqual(split_type('a, b, c', ',', limit=1), ('a', 'b, c'))
        self.assertEqual(split_type('a, b, c', ','), ('a', 'b', 'c'))

    def test_value_discriminant_read_through_a_shared_borrow(self) -> None:
        mir = """fn borrowed(_1: value::Value) -> () {
    let _2: &value::Value;
    let _3: isize;
    bb0: {
        _2 = &_1;
        _3 = discriminant((*_2));
        switchInt(move _3) -> [1: bb1, otherwise: bb2];
    }
    bb1: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb2: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}"""
        tags = RuntimeTags(value_ref='1')
        safe: set[str] = set()
        reachable_blocks(mir.splitlines(), empty_drops=safe, tags=tags)
        self.assertEqual(safe, {'bb2'})
        safe.clear()
        escaped = mir.replace('_3 = discriminant', '_5 = copy _2;\n        _3 = discriminant')
        reachable_blocks(escaped.splitlines(), empty_drops=safe, tags=tags)
        self.assertEqual(safe, set())

    def test_empty_moves_need_a_proof_on_every_path(self) -> None:
        mir = """fn transfers(_1: bool, _2: Vec<OwnedException>) -> () {
    let _3: Vec<OwnedException>;
    bb0: {
        _3 = Vec::<OwnedException>::new() -> [return: bb1, unwind continue];
    }
    bb1: {
        switchInt(copy _1) -> [0: bb2, otherwise: bb3];
    }
    bb2: {
        goto -> bb4;
    }
    bb3: {
        goto -> bb4;
    }
    bb4: {
        _0 = opaque_sink(move _3) -> [return: bb5, unwind continue];
    }
    bb5: {
        return;
    }
}"""
        policy = TransferPolicy(set(), ())

        def calls(body: str) -> list[str]:
            return [
                finding.place
                for finding in check_mir(body.splitlines(), {'OwnedException'}, transfers=policy, bodies={})
                if finding.operation == 'unmodeled call opaque_sink'
            ]

        self.assertEqual(calls(mir), [])
        refilled = mir.replace('bb3: {', 'bb3: {\n        _3 = move _2;')
        self.assertEqual(calls(refilled), ['_3'])
        escaped = mir.replace('bb3: {', 'bb3: {\n        _4 = &raw mut _3;')
        self.assertEqual(calls(escaped), ['_3'])
        self.assertEqual(calls(mir.replace('move _3) ->', 'move _2) ->')), ['_2'])

    def test_sequence_length_conversion_preserves_owners_in_either_arm(self) -> None:
        callee = '<[Owner; 2] as TryFrom<std::vec::Vec<Owner>>>::try_from'
        moves = [('_1', 'std::vec::Vec<Owner>')]
        self.assertTrue(sequence_try_into_array(callee, moves, 'Result<[Owner; 2], std::vec::Vec<Owner>>'))
        self.assertFalse(sequence_try_into_array(callee, moves, 'Result<[Owner; 2], ()>'))
        self.assertFalse(sequence_try_into_array(callee.replace(' as TryFrom', ' as OtherTryFrom'), moves, '()'))

    def test_snapshot_wrapper_requires_direct_payload_projection(self) -> None:
        span = '<impl at source.rs:1:1: 1:20>'
        closure = '{closure@source.rs:1:1: 1:20}'
        wrapper = "<snapshot::Visitor<'_> as serde::de::Visitor<'_>>::visit_seq::__DeserializeWith<'_>"
        mir = f"""fn snapshot::_::{span}::deserialize::{span}::visit_seq::{{closure#0}}(_1: {closure}, _2: {wrapper}) -> Vec<Location> {{
    bb0: {{
        _0 = move (_2.0: Vec<snapshot::Location>);
        return;
    }}
}}"""
        callee = f'Option::<{wrapper}>::map::<Vec<Location>, {closure}>'
        self.assertTrue(snapshot_factories(mir.splitlines()).unwrap(callee))
        changed = mir.replace('_2.0:', '_2.1:')
        self.assertFalse(snapshot_factories(changed.splitlines()).unwrap(callee))

    def test_generated_snapshot_empty_default_checks_body(self) -> None:
        mir = """fn module_cache::<impl at cache.rs:1:1: 1:2>::default() -> ModuleCache {
    bb0: {
        _1 = <BTreeMap<String, CachedModule> as std::default::Default>::default() -> [return: bb1, unwind continue];
    }
    bb1: {
        _0 = ModuleCache(move _1);
        return;
    }
}"""
        callee = '<ModuleCache as std::default::Default>::default'
        self.assertTrue(snapshot_factories(mir.splitlines()).empty_default(callee))
        changed = mir.replace(
            '<BTreeMap<String, CachedModule> as std::default::Default>::default', 'load_cached_modules'
        )
        self.assertFalse(snapshot_factories(changed.splitlines()).empty_default(callee))

        enum_default = """fn generator::<impl at generator.rs:1:1: 1:2>::default() -> GeneratorRole {
    bb0: {
        _0 = GeneratorRole::Plain;
        return;
    }
}"""
        callee = '<GeneratorRole as std::default::Default>::default'
        self.assertTrue(snapshot_factories(enum_default.splitlines()).empty_default(callee))
        changed_enum = enum_default.replace('GeneratorRole::Plain', 'GeneratorRole::WithOwner(move _1)')
        self.assertFalse(snapshot_factories(changed_enum.splitlines()).empty_default(callee))

    def test_only_generated_visitors_with_detached_calls_are_triaged(self) -> None:
        span = '<impl at example.rs:9:1: 9:30>'
        header = (
            f'fn snapshot::_::{span}::deserialize::{span}::visit_seq('
            "_1: snapshot::_::<impl heap::_::_serde::Deserialize<'de> for Snapshot>::deserialize::__Visitor<'_>,"
            ' _2: __A) -> Result<Snapshot, Error> {'
        )
        access = "        _3 = <__A as SeqAccess<'_>>::next_element::<OwnedException>(copy _2) -> [return: bb1];"
        opaque = '        _0 = runtime_consumer(move _3) -> [return: bb2];'
        body = [header, '    bb0: {', access, '    }', '    bb1: {', '        return;', '    }', '}']
        customized = [*body[:5], opaque, *body[6:]]
        self.assertEqual(detached_snapshot_visitors(body + customized, {'OwnedException'}), set(range(1, 8)))
        self.assertFalse(detached_snapshot_visitors([header.replace('snapshot::_::', 'snapshot::'), *body[1:]], set()))
        nested = header.replace('::deserialize::', f'::deserialize::{span}::visit_enum::{span}::visit_enum::', 1)
        self.assertEqual(detached_snapshot_visitors([nested, *body[1:]], {'OwnedException'}), set(range(1, 8)))
        wrong_span = nested.replace(
            f'visit_enum::{span}::visit_seq', 'visit_enum::<impl at other.rs:1:1: 2:1>::visit_seq'
        )
        self.assertFalse(detached_snapshot_visitors([wrong_span, *body[1:]], {'OwnedException'}))

    def test_detached_origins_do_not_follow_an_unproven_input(self) -> None:
        mir = """fn decode(_1: &Visitor, _2: __A, _3: OwnedException) -> () {
    let _4: OwnedException;
    let _5: OwnedException;
    bb0: {
        _4 = <__A as SeqAccess<'_>>::next_element::<OwnedException>(copy _2) -> [return: bb1];
    }
    bb1: {
        _5 = move _4;
        drop(_5) -> [return: bb2, unwind continue];
    }
    bb2: {
        drop(_3) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}"""
        origins = detached_value_origins(mir.splitlines(), {1}, {'OwnedException'})
        self.assertIn('_5', origins.get(9, set()))
        self.assertNotIn('_3', origins.get(12, set()))
        aliased = mir.replace('_5 = move _4;', '_5 = move _4;\n        _6 = &mut _5;')
        self.assertNotIn('_5', detached_value_origins(aliased.splitlines(), {1}, {'OwnedException'}).get(10, set()))

    def test_detached_optional_fields_remain_detached_at_a_join(self) -> None:
        mir = """fn decode(_1: bool, _2: __A, _3: OwnedException) -> () {
    let _4: OwnedException;
    let _5: std::option::Option<OwnedException>;
    bb0: {
        switchInt(copy _1) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        _5 = std::option::Option::<OwnedException>::None;
        goto -> bb4;
    }
    bb2: {
        _4 = <__A as SeqAccess<'_>>::next_element::<OwnedException>(copy _2) -> [return: bb3];
    }
    bb3: {
        _5 = std::option::Option::<OwnedException>::Some(move _4);
        goto -> bb4;
    }
    bb4: {
        drop(_5) -> [return: bb5, unwind continue];
    }
    bb5: {
        return;
    }
}"""
        owners = {'OwnedException'}
        self.assertIn('_5', detached_value_origins(mir.splitlines(), {1}, owners).get(19, set()))
        live_input = mir.replace('Some(move _4)', 'Some(move _3)')
        self.assertNotIn('_5', detached_value_origins(live_input.splitlines(), {1}, owners).get(19, set()))

    def test_known_empty_drop_requires_every_incoming_state(self) -> None:
        mir = """fn drop_option(_1: Option<OwnedException>) -> () {
    bb0: {
        _2 = discriminant(_1);
        switchInt(move _2) -> [0: bb1, otherwise: bb2];
    }
    bb1: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb2: {
        drop(_1) -> [return: bb3, unwind continue];
    }
    bb3: {
        return;
    }
}"""
        safe: set[str] = set()
        self.assertIsNotNone(reachable_blocks(mir.splitlines(), empty_drops=safe))
        self.assertEqual(safe, {'bb1'})

    def test_heap_payload_facts_require_same_capability_and_no_intervening_effect(self) -> None:
        body = """
        fn check(_1: &HeapReadMut<'_, ExternalFuture>, _2: &mut HeapReader<'_>, _3: &HeapReadMut<'_, ExternalFuture>) -> () {
            let mut _0: ();
            let _4: &HeapRead<'_, ExternalFuture>;
            let _5: &ExternalFuture;
            let _6: isize;
            let _7: isize;
            let _8: &mut ExternalFuture;
            let _9: ();
            bb0: {
                _4 = <HeapReadMut<'_, ExternalFuture> as Deref>::deref(copy _1) -> [return: bb1, unwind continue];
            }
            bb1: {
                _5 = HeapRead::<'_, ExternalFuture>::get(copy _4, copy _2) -> [return: bb2, unwind continue];
            }
            bb2: {
                _6 = discriminant(((*_5).1: ExternalFutureState));
                switchInt(move _6) -> [0: bb3, otherwise: bb7];
            }
            bb3: {
                _7 = discriminant(((((*_5).1: ExternalFutureState) as Pending).0: std::option::Option<Awaiter>));
                switchInt(move _7) -> [0: bb4, otherwise: bb7];
            }
            bb4: {
                goto -> bb5;
            }
            bb5: {
                _8 = HeapReadMut::<'_, ExternalFuture>::get_mut(copy _1, copy _2) -> [return: bb6, unwind continue];
            }
            bb6: {
                drop(((*_8).1: ExternalFutureState)) -> [return: bb7, unwind continue];
            }
            bb7: {
                return;
            }
        }
        """
        tags = RuntimeTags(enum_payloads={'ExternalFutureState': (('Pending', 1), ('Resolved', 1), ('Failed', 1))})
        for source, expected in (
            (body, ('bb6',)),
            (body.replace('get_mut(copy _1', 'get_mut(copy _3'), ()),
            (body.replace('goto -> bb5;', '_9 = unknown(copy _2) -> [return: bb5, unwind continue];'), ()),
        ):
            drops: set[str] = set()
            self.assertIsNotNone(reachable_blocks(source.splitlines(), empty_drops=drops, tags=tags))
            self.assertEqual(tuple(sorted(drops)), expected)

    def test_index_projection_requires_an_unchanged_index_until_use(self) -> None:
        locals_ = {'_1': '&mut std::vec::Vec<value::Value>', '_2': 'usize'}
        blocks = {
            'bb0': [
                '_3 = <std::vec::Vec<value::Value> as IndexMut<usize>>::index_mut(copy _1, copy _2)'
                ' -> [return: bb1, unwind continue];',
            ],
            'bb1': ['(*_3) = const Value::None;', 'goto -> bb2;'],
            'bb2': [
                '_4 = <std::vec::Vec<value::Value> as IndexMut<usize>>::index_mut(copy _1, copy _2)'
                ' -> [return: bb3, unwind continue];',
            ],
            'bb3': ['drop((*_4)) -> [return: bb4, unwind continue];'],
            'bb4': ['return;'],
        }
        rewritten, dependencies = canonical_index_projections(blocks, locals_.copy())
        self.assertEqual(dependencies, {'_3': ('_1', frozenset({'_2'}))})
        self.assertEqual(rewritten['bb3'], ['drop((*_3)) -> [return: bb4, unwind continue];'])
        changed = {**blocks, 'bb1': ['_2 = const 1_usize;', *blocks['bb1']]}
        self.assertEqual(canonical_index_projections(changed, locals_.copy()), (changed, {}))

    def test_index_borrows_nonowning_element_from_verified_collection(self) -> None:
        closure = '{closure@fixture.rs:9:10: 9:13}'
        generator = f"""fn fill::{{closure#0}}(_1: {closure}, _2: usize) -> std::option::Option<value::Value> {{
    bb0: {{
        _0 = std::option::Option::<value::Value>::None;
        return;
    }}
}}
"""
        body = f"""fn fill(_1: std::ops::Range<usize>, _2: std::option::Option<value::Value>) -> () {{
    let _3: std::iter::Map<std::ops::Range<usize>, {closure}>;
    let mut _4: std::vec::Vec<std::option::Option<value::Value>>;
    let _5: &mut std::vec::Vec<std::option::Option<value::Value>>;
    let _6: &mut std::option::Option<value::Value>;
    bb0: {{
        _3 = <std::ops::Range<usize> as std::iter::Iterator>::map::<std::option::Option<value::Value>, {closure}>(move _1, const ZeroSized: {closure}) -> [return: bb1, unwind continue];
    }}
    bb1: {{
        _4 = <std::iter::Map<std::ops::Range<usize>, {closure}> as std::iter::Iterator>::collect::<std::vec::Vec<std::option::Option<value::Value>>>(move _3) -> [return: bb2, unwind continue];
    }}
    bb2: {{
        _5 = &mut _4;
        _6 = <std::vec::Vec<std::option::Option<value::Value>> as IndexMut<usize>>::index_mut(move _5, const 0_usize) -> [return: bb3, unwind continue];
    }}
    bb3: {{
        drop((*_6)) -> [return: bb4, unwind continue];
    }}
    bb4: {{
        (*_6) = move _2;
        drop(_4) -> [return: bb5, unwind continue];
    }}
    bb5: {{
        return;
    }}
}}
"""
        cases: tuple[tuple[str, set[str]], ...] = (
            (generator, {'bb3'}),
            (generator.replace('::None;', '::Some(move _7);'), set()),
        )
        for code, expected in cases:
            tags = RuntimeTags(
                inline_generators=inline_sequence_generators(code.splitlines(keepends=True), RuntimeTags())
            )
            drops: set[str] = set()
            self.assertIsNotNone(reachable_blocks(body.splitlines(), empty_drops=drops, tags=tags))
            self.assertEqual(drops, expected)

    def test_checked_option_overwrite_requires_an_unchanged_slot(self) -> None:
        body = """fn set(_1: &mut [Option<OwnedException>; 2], _2: usize) -> () {
    let _3: &Option<OwnedException>;
    let _4: bool;
    let _5: ();
    bb0: {
        _5 = unknown(copy _1) -> [return: bb1, unwind continue];
    }
    bb1: {
        _3 = &(*_1)[_2];
        _4 = Option::<OwnedException>::is_none(move _3) -> [return: bb2, unwind continue];
    }
    bb2: {
        switchInt(move _4) -> [0: bb5, otherwise: bb3];
    }
    bb3: {
        goto -> bb4;
    }
    bb4: {
        drop((*_1)[_2]) -> [return: bb5, unwind continue];
    }
    bb5: {
        return;
    }
}
"""
        cases: tuple[tuple[str, set[str]], ...] = (
            (body, {'bb4'}),
            (body.replace('goto -> bb4;', '_2 = const 1_usize;\n        goto -> bb4;'), set()),
            (body.replace('goto -> bb4;', '_5 = unknown(copy _1) -> [return: bb4, unwind continue];'), set()),
            (body.replace('0: bb5', '0: bb4'), set()),
        )
        for mir, expected in cases:
            drops: set[str] = set()
            self.assertIsNotNone(reachable_blocks(mir.splitlines(), empty_drops=drops))
            self.assertEqual(drops, expected)

    def test_partial_enum_move_does_not_clear_sibling_fields(self) -> None:
        body = """
        fn check(_1: Owner) -> () {
            let mut _0: ();
            let _2: isize;
            let _3: value::Value;
            let _4: value::Value;
            bb0: {
                _2 = discriminant(_1);
                switchInt(move _2) -> [0: bb1, otherwise: bb3];
            }
            bb1: {
                _3 = move ((_1 as Pair).0: value::Value);
                _4 = move ((_1 as Pair).1: value::Value);
                drop(_1) -> [return: bb2, unwind continue];
            }
            bb2: {
                return;
            }
            bb3: {
                unreachable;
            }
        }
        """
        tags = RuntimeTags(enum_payloads={'Owner': (('Pair', 2),)})
        for source, expected in (
            (body, ('bb1',)),
            (body.replace('_4 = move', '_4 = copy'), ()),
            (body.replace('drop(_1)', '((_1 as Pair).1: value::Value) = move _4;\n                drop(_1)'), ()),
        ):
            drops: set[str] = set()
            self.assertIsNotNone(reachable_blocks(source.splitlines(), empty_drops=drops, tags=tags))
            self.assertEqual(tuple(sorted(drops)), expected)

    def test_raw_id_handoff_survives_taking_the_reader(self) -> None:
        body = """
        fn heap::<impl at crates/monty/src/heap/mod.rs:1:1: 2:1>::into_id(_1: HeapAllocation<'_, T>) -> HeapId {
            let mut _0: heap::HeapId;
            let _2: &HeapAllocation<'_, T>;
            let _3: &mut std::option::Option<heap::HeapObjectRead<'_, T>>;
            let _4: std::option::Option<heap::HeapObjectRead<'_, T>>;
            bb0: {
                _2 = &_1;
                _0 = HeapAllocation::<'_, T>::id(move _2) -> [return: bb1, unwind continue];
            }
            bb1: {
                _3 = &mut (_1.2: std::option::Option<heap::HeapObjectRead<'_, T>>);
                _4 = std::option::Option::<HeapObjectRead<'_, T>>::take(move _3) -> [return: bb2, unwind continue];
            }
            bb2: {
                drop(_1) -> [return: bb3, unwind continue];
            }
            bb3: {
                return;
            }
        }
        """
        for source, expected in (
            (body, ('bb2',)),
            (body.replace('::id(move _2)', '::unknown(move _2)'), ()),
            (body.replace('return;', '_0 = const OTHER_ID;\n                return;'), ()),
        ):
            drops: set[str] = set()
            self.assertIsNotNone(
                reachable_blocks(source.splitlines(), empty_drops=drops, tags=RuntimeTags(raw_handoffs=True))
            )
            self.assertEqual(tuple(sorted(drops)), expected)

    def test_rejects_missing_bodies(self) -> None:
        with self.assertRaisesRegex(ValueError, 'no MIR function bodies'):
            list(check_mir(['// no MIR emitted\n'], {'OwnedException'}))

    def test_rejects_missing_owner_in_transfer_mode(self) -> None:
        lines = ['fn unrelated() -> () {', '    bb0: {', '        return;', '    }', '}']
        with self.assertRaisesRegex(ValueError, 'configured owner types not found in MIR: OwnedException'):
            list(check_mir(lines, {'OwnedException'}, transfers=TransferPolicy(set(), ())))
