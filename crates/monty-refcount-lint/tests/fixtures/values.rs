use value::{HeapId, Value};

mod value;

pub fn keep_ref(input: Option<Value>) -> Option<Value> {
    let v = input?;
    match v {
        Value::Ref(id) => {
            std::hint::black_box(id);
            Some(v)
        }
        _ => None,
    }
}

pub fn lose_ref(input: Option<Value>) -> Option<Value> {
    let v = input?;
    match v {
        Value::Ref(id) => {
            std::hint::black_box(id);
            None
        }
        _ => None,
    }
}

pub fn both_paths_are_immediate(mut value: Value, choose: bool) -> Value {
    let old = value;
    value = if choose { Value::None } else { Value::Undefined };
    std::hint::black_box(&value);
    old
}

pub fn one_path_can_own(mut value: Value, choose: bool, id: HeapId) -> Value {
    let old = value;
    value = if choose { Value::None } else { Value::Ref(id) };
    std::hint::black_box(&value);
    old
}
