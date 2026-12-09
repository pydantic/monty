# Pydantic public API test triage

**Next test-only change:** enable the ten `test_json_serialization` rows below (296 → 306 cases).
**Next compatibility change:** accept dict key and value views as inputs to the four builtin container adapters.
Eight upstream rows pass on stock 2.13.4 and 2.14.4 and fail on Monty.
**Next cohort to investigate:** named tuples, for their validation errors and the difference between Python and JSON dumps.
These are separate decisions: the most useful failing test need not be the easiest test to enable.

## Scope and evidence

This is a triage of [Pydantic v2.14.4's `tests/`][upstream] against Monty's [native 2.13 subset][subset],
with the [296-case inventory](nodeids.txt) at Monty `c9e1f7324` as the baseline.
The unit of admission is one pristine pytest **node ID**, including its parameter row.
The ten lifecycle-check items are runner tests, not Pydantic cases.

The question for each case is: *what public behaviour does its complete assertion require?*
In scope are adapter construction and repr, `validate_python`, `validate_json`, `dump_python`, `dump_json`,
and Pydantic exceptions produced or inspected through public methods.
`VERSION` and `__version__` are a separate, optional module check.
Out of scope are `pydantic-core/tests`, direct low-level validator/serializer APIs, and assertions about schema construction.
An unrelated import at the top of a file is a vendoring problem; an unsupported operation **in the test** is not.

To locate candidates, a static scan of the pinned archive examined `test_*.py` directly under `tests/`, `tests/types/`
and `tests/types/unions/`: 114 files and 2,938 `test_*` function definitions, including methods.
649 definitions in 77 files mention `TypeAdapter`, `validate_python`, `validate_json`, `dump_python`, `dump_json` or
`from_exception_data` as a Python name or attribute in the definition, including its decorators.
All 70 definitions represented in the current inventory are among them.
**649 is not a count of eligible tests:** it includes mixed assertions, unsupported hints, and calls on other objects;
it misses indirect calls through helpers and tests of module attributes alone.
The decisions below distinguish executed rows from source review. This is not a pass rate for the whole release.

| Evidence      | Meaning                                                                                                  |
| ------------- | -------------------------------------------------------------------------------------------------------- |
| Enabled       | In `nodeids.txt`; `make test-pydantic` checks the same IDs on stock Pydantic and Monty.                  |
| Verified      | Passed on both in a scratch run with pristine reference selection; not yet enabled.                      |
| Failed        | Passed on the stock reference; a Monty probe failed. The failure named is the first observed blocker.    |
| Source review | The assertion or parameter declaration identifies a requirement. No Monty pass or failure count claimed. |

## What the 296 cases already test

| Cohort                                         | Rows | What the inventory covers                                                                                                           |
| ---------------------------------------------- | ---: | ----------------------------------------------------------------------------------------------------------------------------------- |
| `test_type_adapter.py`                         |   14 | Seven type-hint rows, three repr rows, two JSON input types and two JSON error tests.                                               |
| `test_datetime.py`                             |   44 | Python duration inputs, duration conversions and overflow on Python and JSON paths.                                                 |
| `types/`: scalar, literal and optional         |  127 | Includes 58 bool rows, strict int call arguments, large JSON integers and decimal precision.                                        |
| `types/`: date, datetime, time and timedelta   |   51 | Conversions and parsing errors, independently of the module-scoped duration fixture.                                                |
| `types/`: dict, list, tuple, set and frozenset |   56 | Coercion, strict validation, item errors, and JSON dict keys.                                                                       |
| `types/unions/test_union.py`                   |    2 | `test_union_compound_types` checks branch error locations; `test_smart_union_compounded_types_edge_case` checks the selected value. |
| `test_errors.py`                               |    2 | Both `hide_input` rows of `test_raise_validation_error_hide_input`.                                                                 |

Another scalar spelling is less valuable than checking an untested output mode, the selected result type, or the
location and input of a nested error.
A gap in this table is not necessarily a gap in Monty's own [interpreter cases][local-tests].

## Ready to add: exact JSON bytes

**Verified:** ten rows of [`tests/test_json.py::test_json_serialization`][json-tests].
The function constructs `TypeAdapter(ser_type)`, calls the upstream zero-argument factory, and compares `dump_json`
with a byte literal. Keep that factory in Monty; do not supply a value produced by the reference interpreter.

| Retain             | Rows | What a failure would distinguish                                                                      |
| ------------------ | ---: | ----------------------------------------------------------------------------------------------------- |
| `datetime`         |    3 | Naive timestamp, UTC `Z` suffix, and midnight with a time component.                                  |
| `time`             |    1 | A quoted ISO time rather than a Python repr or timestamp.                                             |
| `timedelta`        |    2 | Fractional seconds (`P12DT34.000056S`) and the sign of a negative duration (`-PT1S`).                 |
| `set`, `frozenset` |    2 | The release's integer inputs serialize as `[1,2,3]`. This is not a general assertion about set order. |
| `bytes`, `Decimal` |    2 | UTF-8 bytes become a JSON string; `Decimal('12.34')` becomes `"12.34"`, not a JSON number.            |

The same table also contains models, enums, IP addresses and other unsupported hints.
Keep only the ten identified rows with their pristine IDs, not all rows from that function.
`test_json_ensure_ascii` is **not** an eleventh: its second assertion requires `BaseModel.model_dump_json()`.

**Verified, optional:** `tests/test_version.py::test_version_attribute_is_present` and `::test_version_attribute_is_a_string`
would take 306 to 308, but neither exercises an adapter.
Do not assert that Monty's version string equals the reference distribution's version.

## Known validation mismatch: dict views

**Failed:** Monty rejects these views before validating their items.
The unchanged release rows pass on CPython 3.14 with both stock 2.14.4 and stock 2.13.4 (Monty's target).
In the table, each suffix is a separate ID under `tests/types/`.

| Selector                                       | `dict.keys()` row  | `dict.values()` row |
| ---------------------------------------------- | ------------------ | ------------------- |
| `test_list.py::test_list_validation`           | `value2-expected2` | `value3-expected3`  |
| `test_tuple.py::test_tuple_validation`         | `value2-expected2` | `value3-expected3`  |
| `test_set.py::test_set_validation`             | `value4-expected4` | `value5-expected5`  |
| `test_frozenset.py::test_frozenset_validation` | `value4-expected4` | `value5-expected5`  |

Start here because the types, views, and assertions already run in Monty; collection is not the blocker.
The relevant dispatch is `PyInput::validate_sequence` in [python_input.rs][python-input].
Acceptance means restoring all eight original rows **and** keeping the existing rejection of a dict as a sequence
and the strict-container cases green.
Wrapping the input in `list(...)` in a test would remove the behaviour in question.
These eight would bring the suite to 314 **after** the ten serialization rows, excluding version checks.

### Other omitted rows in the audited container and byte tables

The earlier 246-row audit of `tests/types/` yielded 227 passes, all now enabled.
The eight view failures above are part of its 19 remaining rows. The other eleven are:

| Rows | Selectors                                                                                                   | Decision                                                                                                                                                                                   |
| ---: | ----------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
|    6 | `test_list_success`, `test_list_validation`, `test_tuple_success`, `test_tuple_validation` (`IsOneOf` rows) | Reference passed; not run in Monty. Restore the actual `dirty_equals` matcher if these order-insensitive rows justify the dependency. Do not sort the result or choose one expected order. |
|    3 | `test_list_success`, `test_tuple_success`, `test_tuple_variable_len_success` (`<genexpr>` rows)             | Reference passed; not run in Monty. Require both the original `thread_unsafe` mark and acceptance of iterator input. Passing the mark alone does not test the adapter.                     |
|    2 | `test_bytes_validation[value4-xx]`, `test_constrained_bytes_strict_default`                                 | The first row needs `bytearray` during import and was omitted; the second failed in its body with `NameError` for `bytearray`. Revisit with real mutable byte input, not `bytes(...)`.     |

Outside that audit, `test_type_adapter.py::test_validate_json_input_types[[1, 2, 3]_bytearray]` is a third
`bytearray` candidate (source review). Its `str` and `bytes` siblings already pass.

## Structured values: high priority after the view fix

### Named tuples: value type, error path, and output mode

[`tests/types/test_namedtuple.py`][nt-tests] has public adapter tests that do not need `BaseModel`.
Ten selected functions passed on CPython with 2.14.4; seven of the same functions also passed with 2.13.4.
These are **reference runs only**, not ten prospective Monty passes.
Monty supports a `collections.namedtuple` class as a hint; these functions construct classes with `typing.NamedTuple`.
The declaration is the first prerequisite, not proof that argument validation or serialization will then match.
Start with these seven whose expectations agree across both Pydantic versions:

| Selector                                                                         | Observable result                                                                                                                                               |
| -------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `test_namedtuple_serialization`                                                  | `dump_python()` produces a **plain tuple**; JSON mode produces a list; `dump_json()` produces exact bytes. Tuple equality alone would miss a wrong result type. |
| `test_namedtuple_instances_revalidated`, `test_namedtuple_other_class_converted` | An existing instance's field is validated; an instance of another named-tuple class produces the requested class.                                               |
| `test_namedtuple_defaults`, `test_namedtuple_strict_ignored`                     | Missing positional and keyword arguments take the declared default. Strict mode is checked on tuple, list, dict, instance and JSON inputs.                      |
| `test_recursive_namedtuple`, `test_namedtuple_as_dict_key_serialization`         | Follow up with recursive field resolution, nested error locations, and the exact JSON key for a named tuple.                                                    |

**Version differences: do not target these three 2.14.4 error assertions for 2.13 compatibility.**
Running the pristine functions from the same archive against stock 2.13.4 produced these first differences:

- `test_namedtuple_missing_errors`: for `[1]`, 2.13.4 reports `missing_argument` at `('y',)`;
    the pinned test expects `missing` at `(1,)`.
- `test_namedtuple_invalid_input_type`: for a Python string, 2.13.4 reports `arguments_type`;
    the pinned test expects `named_tuple_type` with the class name in `ctx`.
- `test_namedtuple_inheritance_with_annotations`: 2.13.4 reports `unexpected_keyword_argument` for the extra field;
    the pinned test expects `extra_forbidden`.

Defer `test_namedtuple_mapping_input` until custom mapping input works as well.
Tests of `Field` aliases, custom serializers, include/exclude and warning policy are not substitutes for these cases.

### Stdlib dataclasses: separate language blockers from adapter bugs

Two rows from [`tests/test_dataclasses.py`][dc-tests] **failed before their adapter assertions**:

- `test_dataclass_slots[stdlib]`: `@dataclass(slots=True)` raises `NotImplementedError`.
    Retry this first: the body then validates a dict and reads the two constructed fields.
- `test_unparametrized_generic_dataclass[stdlib]`: `TypeVar('T')` raises `TypeError` in Monty.
    After the declaration works, the assertion checks values of different types and the exact missing-field error.
    It does not establish support for a *parameterized* generic dataclass.

Do not turn these green by omitting `slots=True`, removing `Generic[T]`, or replacing the Pydantic decorator in a
sibling `[pydantic]` row with the stdlib decorator.
`test_ta_repr[SimpleDataclass-SimpleDataclass]` is already enabled; it tests repr, not field construction.
For default factories, `__post_init__`, recursive inputs and input mutation, keep the existing
[dataclass regression cases][dc-local] independently of these upstream blockers.

### Mappings and errors raised while constructing an adapter

Four additional reference passes **failed in Monty before reaching the intended check**:

- `tests/types/test_mapping.py::test_mapping_parameterized` imports `collections.abc.Mapping`.
    Its assertion checks an invalid nested value. Monty's `typing.Mapping` support is not a reason to rewrite the import.
- `tests/types/test_iterable.py::test_iterable_arbitrary_type` needs `collections.abc.Iterable` to declare a custom type.
    The expected result is a public `PydanticSchemaGenerationError`, **not** support for validating `Iterable[T]`.
- `tests/types/test_mapping.py::test_mapping_subclass_without_core_schema` and
    `tests/types/test_sequence.py::test_sequence_subclass_without_core_schema` fail declaring the parameterized builtin
    subclasses (metaclass conflict). Despite their names these tests only assert the public exception from `TypeAdapter`.

Prioritise `test_mapping_parameterized` if the ABC import becomes available.
None of the four justifies adding a core-schema API.

### Serialization through `TypeAdapter(Any)`: a version difference, not a Monty regression

`tests/types/test_counter.py::test_counter_serialization_any` passes on stock 2.14.4.
Its unmodified body fails on **both Monty and stock 2.13.4**: the result of `dump_python(Counter({'a': 1}))` compares
equal to the input, but fails `isinstance(result, Counter)`.
The two JSON-mode assertions come after that failure; do not count them as passes or split them off.
Revisit if the compatibility target changes. This result says nothing about `TypeAdapter(Counter[str])`.
The related `test_ordered_dict_serialization_any` and `test_frozendict_serialization_any` also need input types
unavailable in Monty; they are not evidence against `TypeAdapter(Any)` today.

## Disposition of the remaining API families

These are **source-review decisions**, not a list of predicted passes.
The prerequisite is the first reason not to admit the test as written; it need not be the only reason.

**Validation.** Keep the two enabled compound-union cases.
In `types/unions/test_union.py`, `test_default_union_types` also asserts `json_schema()`;
`test_smart_union_fields_set_count_consistent_between_json_and_python` requires models, config and a model validator.
In `types/test_int.py::test_int_strict_argument`, all six plain-int rows run, but the other twelve require `Strict`
metadata. Likewise `test_strict_date` uses `Field(strict=True)` and `test_strict_bool` uses `StrictBool`.
Replacing those declarations with call-time `strict=True` would test a different API.

**Adapter construction and typing.** Seven builtin/union rows of `test_type_adapter.py::test_types` run.
Restore its named-tuple row with its class declaration; the others need a model, `TypedDict` or a generic alias.
`test_type_alias` needs string-hint resolution and reads a bound method.
`test_correct_frame_used_parametrized` and `test_global_namespace_variables` depend on caller/module namespaces,
a module factory or build-count instrumentation. Forward references inside dataclass fields are not equivalent.
`types/test_literal.py::test_literal_field[typing_extensions.Literal]` has an enabled `typing.Literal` sibling;
revisit the other row only with its original import.

**Errors.** Both `from_exception_data` rows of `test_errors.py::test_raise_validation_error_hide_input` run.
`test_validate_python_with_incorrect_configuration` and its JSON counterpart in `test_type_adapter.py` check an error
code for `by_alias=False, by_name=False`; Monty does not implement those options.
Pickling, custom core exceptions and `BaseModel()` errors are not further `ValidationError` tests for this subset.

**Dump options.** `test_json_ensure_ascii` mixes an implemented option with a model assertion.
`test_serialize.py::test_serialization_fallback` and `test_namedtuple_serialization_include_exclude` test options Monty
rejects. Keep local coverage for `mode`, `indent`, `ensure_ascii` and `exclude_none`.
The `test_config_datetime`, `test_config_date` and `test_config_time` tables require serializer configuration;
`types/test_str.py::test_str_validation` uses string constraints. Omitting these changes the expected behaviour.
`test_main.py::test_serialization_depth_exceeded_error_leaf_value` reads a private recursion limit and also asserts
low-level serialization behaviour. Keep [public adapter depth regressions][depth-local] instead of splitting the test.

**Module metadata.** `test_version.py::test_standard_version` requires `packaging.version`.
`test_version_info` and `test_version_short` need version-module functions; the latter patches module state.
These are separate from the two verified checks of `pydantic.__version__`.

Leave whole feature groups out until Monty's public contract changes: `BaseModel`/`RootModel`, Pydantic dataclasses,
`Field` constraints, `TypedDict`, discriminated unions, custom validators/serializers, partial validation,
`validate_strings`, networks, schema generation, and checks of `.core_schema` or `.serializer`.
Choosing an input that happens not to trigger a constraint is not a test of a constrained type.
Likewise, accepting a `deque` as input to `list[T]` is not support for `TypeAdapter(deque[T])`.

## What still deserves coverage without an eligible upstream ID

- **Result identity and branch selection:** compare competing dataclass union members with explicit fields versus
    defaults; assert the winning type, not just equal field values. Exercise both Python and JSON input.
- **Strict Python versus JSON:** exercise string object keys under `dict[int, int]` and textual temporal values under
    `strict=True`. Python and JSON deliberately do not accept exactly the same inputs.
- **Repeated JSON fields with side effects:** a last-value-wins assertion cannot tell whether an overwritten nested
    dataclass ran `__post_init__`. Keep a separate call-count regression and respect the [documented divergence][subset].
- **Error rendering and serialization:** keep nested locations, error order, `include_input`/`include_context`/`include_url`,
    `error_count()` and `.json()` checks in the [local error suite][errors-local]. Check `dump_python`, JSON-mode output
    and `dump_json` separately in the [local dump suite][dump-local]; converting all three to JSON loses type information.

These are topics for Monty's own differential cases when a complete high-level upstream test does not fit.
They are neither missing upstream IDs nor a reason to increase the upstream pass count.

## Admission and re-triage

1. Start from the [pinned pristine file][upstream] and collect the exact node IDs with stock pytest 9.0.3,
    CPython 3.14 and Pydantic 2.14.4. On a release update, find the tests by behaviour as well as by old node ID.
1. Follow the [vendor workflow](README.md#extending-the-suite). Keep assertions, input expressions, factory bodies,
    and outcome expectations. Record the reason for removing siblings and what would allow their restoration.
1. Run `make test-pydantic`. Require the same complete set of passed IDs and the separate lifecycle check;
    no skips, xfails, passing subsets of assertions, or case selection by inventory inside Monty.
1. If the reference and Monty disagree, record whether collection, the sandbox language, or the Pydantic operation
    failed first. Compare against stock 2.13 before changing behaviour solely to match a 2.14.4 expectation.
    Update this triage and the inventory together when a cohort is admitted.

[dc-local]: ../../../monty/test_cases/pydantic__dataclass.py
[dc-tests]: https://github.com/pydantic/pydantic/blob/1642a816171707dd8c58da6fff8061a59348402c/tests/test_dataclasses.py
[depth-local]: ../../../monty/test_cases/pydantic__dump_depth.py
[dump-local]: ../../../monty/test_cases/pydantic__dump.py
[errors-local]: ../../../monty/test_cases/pydantic__errors.py
[json-tests]: https://github.com/pydantic/pydantic/blob/1642a816171707dd8c58da6fff8061a59348402c/tests/test_json.py
[local-tests]: ../../../monty/test_cases/
[nt-tests]: https://github.com/pydantic/pydantic/blob/1642a816171707dd8c58da6fff8061a59348402c/tests/types/test_namedtuple.py
[python-input]: ../../../monty/src/modules/pydantic/python_input.rs
[subset]: ../../../../docs/limitations/pydantic.md
[upstream]: https://github.com/pydantic/pydantic/tree/1642a816171707dd8c58da6fff8061a59348402c/tests
