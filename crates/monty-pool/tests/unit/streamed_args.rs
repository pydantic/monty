use super::{ChargeError, StreamedArgs};

const MIB: usize = 1024 * 1024;

/// A frame's bytes stay charged while any of its calls is unanswered: answering
/// the small call of an uneven pair must not refund half of the large one.
#[test]
fn a_frame_stays_charged_until_its_last_call_is_answered() {
    let mut args = StreamedArgs::new(256 * MIB);
    assert_eq!(args.charge(100 * MIB, &[0, 1]), Ok(()));
    args.release(1);
    assert_eq!(args.held, 100 * MIB);
    assert_eq!(args.charge(100 * MIB, &[2, 3]), Ok(()));
    args.release(3);
    assert_eq!(args.held, 200 * MIB);
    // the two large calls are still held, so a third frame does not fit
    assert_eq!(args.charge(100 * MIB, &[4, 5]), Err(ChargeError::OverLimit));
    assert_eq!(args.held, 200 * MIB);
    args.release(0);
    assert_eq!(args.held, 100 * MIB);
    args.release(2);
    assert_eq!(args.held, 0);
    assert!(args.by_call.is_empty());
    assert!(args.frames.is_empty());
}

/// Two calls sharing an ID would be released by one result.
#[test]
fn a_call_id_repeated_within_a_frame_is_refused() {
    let mut args = StreamedArgs::new(256 * MIB);
    assert_eq!(args.charge(100 * MIB, &[6, 7, 7]), Err(ChargeError::DuplicateCall(7)));
    assert_eq!(args.held, 0);
    // the refused frame left nothing behind, so its IDs are free again
    assert_eq!(args.charge(MIB, &[6, 7]), Ok(()));
    assert_eq!(args.held, MIB);
}

/// An ID is in flight until its result is sent; only then may a frame name it again.
#[test]
fn a_call_id_reused_while_in_flight_is_refused() {
    let mut args = StreamedArgs::new(256 * MIB);
    assert_eq!(args.charge(100 * MIB, &[7]), Ok(()));
    assert_eq!(args.charge(100 * MIB, &[8, 7]), Err(ChargeError::DuplicateCall(7)));
    assert_eq!(args.held, 100 * MIB);
    // 8 was not kept from the refused frame
    assert_eq!(args.charge(MIB, &[8]), Ok(()));
    args.release(7);
    assert_eq!(args.held, MIB);
    assert_eq!(args.charge(MIB, &[7]), Ok(()));
    assert_eq!(args.held, 2 * MIB);
}

/// A frame past the limit is refused whole and leaves its IDs unclaimed.
#[test]
fn an_over_limit_frame_leaves_the_budget_unchanged() {
    let mut args = StreamedArgs::new(MIB);
    assert_eq!(args.charge(MIB, &[1]), Ok(()));
    assert_eq!(args.charge(1, &[2, 3]), Err(ChargeError::OverLimit));
    assert_eq!(args.charge(usize::MAX, &[2]), Err(ChargeError::OverLimit));
    assert_eq!(args.held, MIB);
    args.release(1);
    assert_eq!(args.charge(MIB, &[2, 3]), Ok(()));
}

/// A new feed forgets the last one's calls: their IDs and bytes are free again,
/// and a late result for one of them releases nothing.
#[test]
fn clear_forgets_in_flight_calls() {
    let mut args = StreamedArgs::new(MIB);
    assert_eq!(args.charge(MIB, &[1, 2]), Ok(()));
    args.clear();
    assert_eq!(args.held, 0);
    assert_eq!(args.charge(MIB, &[1]), Ok(()));
    args.release(2);
    assert_eq!(args.held, MIB);
    args.release(1);
    args.release(1);
    assert_eq!(args.held, 0);
}

/// A call the host answered with a future charges nothing, but its ID is taken
/// until the future is settled or the answer turns out not to have run.
#[test]
fn a_deferred_call_keeps_its_id_from_streamed_calls() {
    let mut args = StreamedArgs::new(MIB);
    args.defer(1);
    assert!(args.holds(1));
    assert_eq!(args.held, 0);
    assert_eq!(args.charge(MIB, &[2, 1]), Err(ChargeError::DuplicateCall(1)));
    assert!(!args.holds(2));
    args.release(1);
    assert!(!args.holds(1));
    assert_eq!(args.charge(MIB, &[1]), Ok(()));
    args.defer(3);
    args.undefer(3);
    assert!(!args.holds(3));
    args.defer(4);
    args.clear();
    assert!(!args.holds(4));
}

/// Settling a deferred call never touches a streamed call's charge, and a
/// streamed call's ID cannot be deferred over.
#[test]
fn a_deferred_calls_result_releases_no_streamed_charge() {
    let mut args = StreamedArgs::new(MIB);
    assert_eq!(args.charge(MIB, &[1]), Ok(()));
    args.defer(2);
    args.release(2);
    assert_eq!(args.held, MIB);
    args.defer(1);
    assert!(args.deferred.is_empty());
    args.release(1);
    assert_eq!(args.held, 0);
}
