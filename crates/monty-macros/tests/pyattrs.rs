//! Compile generated adapters against a small runtime and exercise their calls.
use std::marker::PhantomData;

use monty_macros::pyattrs;

use crate::{
    args::ArgValues,
    bytecode::VM,
    exception_private::RunResult,
    intern::StaticStrings,
    py_attrs::{PyAttrs, PyAttrs as NativeAttrs},
    types::TypeRef,
    value::Value,
};

mod types {
    #[derive(Clone, Copy)]
    pub struct TypeRef(pub &'static str);
}
mod args {
    pub struct ArgValues;
}
mod value {
    #[derive(Debug, PartialEq)]
    pub enum Value {
        Int(i64),
        Big(&'static str),
        Float(f64),
    }
}
mod exception_private {
    pub type RunResult<T> = Result<T, &'static str>;
}
mod intern {
    #[derive(Clone, Copy, PartialEq)]
    pub enum StaticStrings {
        Count,
        Disabled,
        FromNumber,
        Min,
    }
}
mod bytecode {
    use super::*;
    pub struct VM<'h>(pub PhantomData<&'h ()>);
    #[derive(Debug, PartialEq)]
    pub struct CallResult(pub Value);
    impl From<Value> for CallResult {
        fn from(value: Value) -> Self {
            Self(value)
        }
    }
}
mod py_attrs {
    use super::*;
    pub trait PyAttrs<'h> {
        type Receiver;
        const TABLE: AttrTable;
    }
    pub struct AttrTable {
        pub entries: &'static [(StaticStrings, AttrDef)],
        pub lookup: fn(StaticStrings) -> Option<AttrDef>,
    }
    #[derive(Clone, Copy)]
    pub enum AttrDef {
        Method(for<'h> fn(&Value, ArgValues, &mut VM<'h>) -> RunResult<bytecode::CallResult>),
        ClassMethod(for<'h> fn(TypeRef, ArgValues, &mut VM<'h>) -> RunResult<bytecode::CallResult>),
        Value(fn(&mut VM<'_>) -> Value),
    }
    pub fn invalid_receiver(_: StaticStrings, _: ArgValues, _: &mut VM<'_>) -> RunResult<bytecode::CallResult> {
        Err("invalid receiver")
    }
}

type Arguments = ArgValues;
type AttributeResult = RunResult<Value>;

enum PyIntRead<'h> {
    Small(i64),
    Big(&'h str),
}
impl PyIntRead<'_> {
    fn from_value(value: &Value, _: &VM<'_>) -> Option<Self> {
        match value {
            Value::Int(n) => Some(Self::Small(*n)),
            Value::Big(s) => Some(Self::Big(s)),
            Value::Float(_) => None,
        }
    }
}
struct IntegerMethods;
#[pyattrs]
impl<'h> NativeAttrs<'h> for IntegerMethods {
    type Receiver = PyIntRead<'h>;

    #[pymethod(Count)]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "callable adapters require a fallible handler signature"
    )]
    fn representation(integer: &PyIntRead<'_>, _: Arguments, _: &mut VM<'_>) -> AttributeResult {
        Ok(Value::Int(match integer {
            PyIntRead::Small(value) => *value,
            PyIntRead::Big(digits) => i64::try_from(digits.len()).unwrap(),
        }))
    }
}
struct FloatMethods;
#[pyattrs]
impl PyAttrs<'_> for FloatMethods {
    type Receiver = f64;

    #[pymethod(Count)]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "callable adapters require a fallible handler signature"
    )]
    fn count(_: f64, _: ArgValues, _: &mut VM<'_>) -> RunResult<bytecode::CallResult> {
        Ok(bytecode::CallResult(Value::Int(7)))
    }
    #[cfg(not(test))]
    #[pyvalue(Disabled)]
    fn disabled(_: &mut VM<'_>) -> Value {
        Value::Int(0)
    }
    #[cfg(test)]
    #[pyclassmethod(FromNumber)]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "callable adapters require a fallible handler signature"
    )]
    fn make(_: StaticStrings, class: TypeRef, _: ArgValues, _: &mut VM<'_>) -> RunResult<bytecode::CallResult> {
        Ok(bytecode::CallResult(Value::Int(i64::try_from(class.0.len()).unwrap())))
    }
    #[pyvalue(Min)]
    fn minimum(_: &mut VM<'_>) -> Value {
        Value::Int(-1)
    }
}

#[test]
fn explicit_names_and_both_integer_representations() {
    let mut vm = VM(PhantomData);
    let Some(py_attrs::AttrDef::Method(call)) = (IntegerMethods::TABLE.lookup)(StaticStrings::Count) else {
        panic!("method missing")
    };
    assert_eq!(call(&Value::Int(42), ArgValues, &mut vm).unwrap().0, Value::Int(42));
    assert_eq!(
        call(&Value::Big("18446744073709551616"), ArgValues, &mut vm).unwrap().0,
        Value::Int(20)
    );
    assert_eq!(call(&Value::Float(0.0), ArgValues, &mut vm), Err("invalid receiver"));
}

#[test]
fn call_results_class_receivers_and_values() {
    let mut vm = VM(PhantomData);
    assert!((FloatMethods::TABLE.lookup)(StaticStrings::Disabled).is_none());
    let Some(py_attrs::AttrDef::Method(call)) = (FloatMethods::TABLE.lookup)(StaticStrings::Count) else {
        panic!("method missing")
    };
    assert_eq!(call(&Value::Float(1.0), ArgValues, &mut vm).unwrap().0, Value::Int(7));
    let Some(py_attrs::AttrDef::ClassMethod(call)) = (FloatMethods::TABLE.lookup)(StaticStrings::FromNumber) else {
        panic!("classmethod missing")
    };
    assert_eq!(call(TypeRef("float"), ArgValues, &mut vm).unwrap().0, Value::Int(5));
    let Some(py_attrs::AttrDef::Value(get)) = (FloatMethods::TABLE.lookup)(StaticStrings::Min) else {
        panic!("value missing")
    };
    assert_eq!(get(&mut vm), Value::Int(-1));
}
