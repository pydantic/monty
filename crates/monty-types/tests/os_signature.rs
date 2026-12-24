//! Which OS calls `OsFunctionKind` says reach a host's `os` handler, since the bindings'
//! handler types are tested against it.

use monty_types::{GET_TYPE_HINTS_CALL, IMPORT_CALL, IMPORT_STUBS_CALL, OsDelivery, OsFunctionKind};

#[test]
fn only_host_module_calls_and_system_sleeps_bypass_the_os_handler() {
    let binding: Vec<_> = OsFunctionKind::all()
        .filter(|kind| kind.delivery() == OsDelivery::Binding)
        .map(OsFunctionKind::name)
        .collect();
    assert_eq!(
        binding,
        [IMPORT_CALL, IMPORT_STUBS_CALL, IMPORT_STUBS_CALL, GET_TYPE_HINTS_CALL]
    );

    let slept: Vec<_> = OsFunctionKind::all()
        .filter(|kind| kind.delivery() == OsDelivery::SystemSleep)
        .collect();
    assert_eq!(slept, [OsFunctionKind::SystemSleep, OsFunctionKind::AsyncSystemSleep]);

    let mut handled: Vec<_> = OsFunctionKind::all()
        .filter(|kind| kind.delivery() == OsDelivery::OsHandler)
        .map(OsFunctionKind::name)
        .collect();
    let count = handled.len();
    handled.sort_unstable();
    handled.dedup();
    assert_eq!(handled.len(), count, "handler-delivered names must be unique");
}
