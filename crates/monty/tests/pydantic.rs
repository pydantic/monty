use insta::assert_snapshot;
use monty::MontyRun;
use monty_types::{CompileOptions, ExcType, MontyException, MontyObject, PrintWriter, ResourceTracker};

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

#[test]
fn json_integer_width_limit() {
    let code = "from pydantic import TypeAdapter\nTypeAdapter(int).dump_json(1 << (128 * 1024))";
    let error = run(code).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::PydanticSerializationError);
    assert_snapshot!(error.message().unwrap(), @"Error serializing to JSON: integer exceeds 131072-bit limit");
}

fn run(code: &str) -> Result<MontyObject, MontyException> {
    MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default())
        .unwrap()
        .run(vec![], ResourceTracker::default(), PrintWriter::Disabled)
}
