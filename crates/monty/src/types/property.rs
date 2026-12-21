//! Python property descriptor for computed attributes.
//!
//! Properties are descriptors whose value is computed when accessed.
//! When a Property is retrieved via `py_getattr`, its getter is invoked
//! rather than returning the Property itself.

use monty_types::OsFunctionCall;

use crate::{
    bytecode::{CallResult, VM},
    exception_private::RunResult,
};

/// Property descriptor for computed attributes (mirrors Python's descriptor
/// protocol — accessing the property invokes its getter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Property {
    Os(ZeroArgOsProperty),
    SysModules,
    SysLazyModules,
}

/// Discriminant for zero-arg OS-backed [`Property`]s. Kept `Copy` so
/// `Property` stays `Copy + Hash`; the matching [`OsFunctionCall`] (which
/// is not `Copy`) is built on access in [`Property::get`].
#[monty_macros::explicit_discriminants(checksum = 0xcd53_19ec_d5ae_58c2)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum ZeroArgOsProperty {
    /// `os.environ` — returns the host environment as a dict.
    GetEnviron = 0,
}

impl Property {
    /// The dotted name the property is reached by; its hash key in dicts and sets.
    pub fn name(self) -> &'static str {
        match self {
            Self::Os(ZeroArgOsProperty::GetEnviron) => "os.environ",
            Self::SysModules => "sys.modules",
            Self::SysLazyModules => "sys.lazy_modules",
        }
    }

    /// Invokes the getter, returning the `CallResult` the VM should act on.
    pub fn get(self, vm: &mut VM<'_>) -> RunResult<CallResult> {
        match self {
            Self::Os(ZeroArgOsProperty::GetEnviron) => Ok(CallResult::OsCall(OsFunctionCall::GetEnviron)),
            Self::SysModules => vm.sys_modules().map(CallResult::Value),
            Self::SysLazyModules => vm.sys_lazy_modules().map(CallResult::Value),
        }
    }
}
