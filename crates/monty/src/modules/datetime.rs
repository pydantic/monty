//! Implementation of the `datetime` module.
//!
//! This module exposes a minimal phase-1 surface:
//! - `date`
//! - `datetime`
//! - `time`
//! - `timedelta`
//! - `timezone`
//!
//! Behavior for constructors, arithmetic, and classmethods is implemented by the
//! corresponding runtime types.

use crate::{
    bytecode::VM,
    symbols::StaticStrings,
    types::{Module, Type},
    value::Value,
};

/// Creates the `datetime` module.
///
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Datetime, vm.symbols);

    module.set_attr(StaticStrings::Date, Value::from(Type::Date), vm);
    module.set_attr(StaticStrings::Datetime, Value::from(Type::DateTime), vm);
    module.set_attr(StaticStrings::Time, Value::from(Type::Time), vm);
    module.set_attr(StaticStrings::Timedelta, Value::from(Type::TimeDelta), vm);
    module.set_attr(StaticStrings::Timezone, Value::from(Type::TimeZone), vm);

    module
}
