use std::thread;

use insta::assert_snapshot;
use monty::MontyRun;
use monty_types::{CompileOptions, ExcType, MontyException, MontyObject, PrintWriter, ResourceLimits, ResourceTracker};

#[cfg(target_pointer_width = "64")]
#[test]
fn json_indent_accepts_unsigned_long_ints() {
    let code = "\
from pydantic import TypeAdapter
adapter = TypeAdapter(int)
(adapter.dump_json(42, indent=9223372036854775808), adapter.dump_json(42, indent=2**63))
";
    let result = run(code).unwrap();
    assert_eq!(result, MontyObject::tuple(vec![MontyObject::bytes(b"42".to_vec()); 2]));
}

#[cfg(target_pointer_width = "64")]
#[test]
fn unsigned_error_context_keeps_its_full_value() {
    let code = "\
from pydantic import ValidationError
values = []
for n in [9223372036854775808, 2**63]:
    exc = ValidationError.from_exception_data('T', [
        {'type': 'too_short', 'ctx': {'field_type': 'List', 'min_length': n, 'actual_length': 1}},
    ])
    values.append(exc.errors()[0]['ctx']['min_length'] == n)
values
";
    assert_eq!(run(code).unwrap(), MontyObject::list(vec![MontyObject::bool(true); 2]));
}

#[cfg(feature = "ref-count-return")]
#[test]
fn dump_option_errors_release_common_arguments() {
    for call in [
        "dump_python(1, mode=0, include=[])",
        "dump_json(1, indent='bad', include=[])",
        "dump_json(1, ensure_ascii=1, include=[])",
    ] {
        let code = format!(
            "from pydantic import TypeAdapter\ntry:\n    TypeAdapter(int).{call}\nexcept TypeError:\n    pass\nelse:\n    assert False, 'expected TypeError'"
        );
        let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let output = run.run_ref_counts(vec![]).unwrap();
        assert!(output.unreachable.is_empty(), "{call}: {:?}", output.unreachable);
    }
}

#[test]
fn json_integer_width_limit() {
    let code = "from pydantic import TypeAdapter\nTypeAdapter(int).dump_json(1 << (128 * 1024))";
    let error = run(code).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::PydanticSerializationError);
    assert_snapshot!(error.message().unwrap(), @"Error serializing to JSON: integer exceeds 131072-bit limit");
}

#[test]
fn pydantic_native_walks_are_bounded() {
    let code = "\
from dataclasses import dataclass
from pydantic import TypeAdapter, ValidationError

hint = int
for _ in range(1000):
    hint = list[hint]
try:
    TypeAdapter(hint)
    assert False, 'expected schema depth limit'
except RecursionError:
    pass

@dataclass
class Node:
    child: 'Node | None'

adapter = TypeAdapter(Node)
value = None
for _ in range(1000):
    value = {'child': value}
try:
    adapter.validate_python(value)
    assert False, 'expected validation depth limit'
except RecursionError:
    pass

value = 1
for _ in range(2000):
    value = [value]
try:
    TypeAdapter(int).validate_python(value)
    assert False, 'expected ValidationError'
except ValidationError as exc:
    snapshot = exc.errors()[0]['input']
    assert isinstance(snapshot, list), 'the snapshot should keep the outer containers'
    while isinstance(snapshot, list):
        snapshot = snapshot[0]
    assert snapshot == '...'
TypeAdapter(int).validate_python('42')
";
    let value = thread::Builder::new()
        // WebAssembly workers have a 1 MiB stack.
        .stack_size(1024 * 1024)
        .spawn(move || {
            let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
            let tracker = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(4_000));
            runner.run(vec![], tracker, PrintWriter::Disabled).unwrap()
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(value, MontyObject::int(42));
}

fn run(code: &str) -> Result<MontyObject, MontyException> {
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default())
        .unwrap()
        .run(vec![], ResourceTracker::default(), PrintWriter::Disabled)
}
