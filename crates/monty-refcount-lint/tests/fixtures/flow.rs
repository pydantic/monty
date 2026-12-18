pub struct Ticket(pub usize);

pub fn loop_carries_owner(make: fn() -> Ticket, again: fn() -> bool) {
    let mut slot = None;
    while again() {
        slot = Some(make());
    }
    std::hint::black_box(&slot);
}

pub fn loop_releases_owner(make: fn() -> Ticket, again: fn() -> bool) {
    while again() {
        release(make());
    }
}

pub fn release(ticket: Ticket) {
    std::hint::black_box(ticket.0);
}

pub fn loan_is_not_a_transfer(ticket: Ticket, look: fn(&Ticket)) {
    look(&ticket);
}

pub fn opaque_move_is_reported_once(ticket: Ticket, unknown: fn(Ticket)) {
    unknown(ticket);
}

pub fn opaque_mutation_keeps_the_owner(mut ticket: Ticket, change: fn(&mut Ticket)) {
    change(&mut ticket);
}

pub fn opaque_mutation_then_release(mut ticket: Ticket, change: fn(&mut Ticket)) {
    change(&mut ticket);
    release(ticket);
}

pub fn literal_is_not_an_operand(ticket: Ticket) {
    let literal = ("move _1", true);
    std::hint::black_box(&literal);
}

pub fn projected_read_is_not_a_move(ticket: Ticket) {
    let slot = Some(ticket);
    if let Some(ref ticket) = slot {
        std::hint::black_box(ticket.0);
    }
}

pub fn return_projected_owner(ticket: Ticket) -> Option<Ticket> {
    let slot = Some(ticket);
    if let Some(ref ticket) = slot {
        std::hint::black_box(ticket.0);
    }
    slot
}

pub fn stale_tag(mut slot: Option<Ticket>, ticket: Ticket) -> Option<Ticket> {
    let was_empty = slot.is_none();
    let old = slot.take();
    slot = Some(ticket);
    if !was_empty {
        release(slot.take().unwrap());
    }
    old
}

pub fn reborrowed_field(pair: &mut (Option<Ticket>, Option<Ticket>)) {
    let slot = &mut pair.0;
    if let Some(ticket) = slot.take() {
        release(ticket);
    }
}

pub fn reborrowed_field_abandoned(pair: &mut (Option<Ticket>, Option<Ticket>)) {
    let slot = &mut pair.0;
    let _old = slot.take();
}

pub fn changed_index(slots: &mut [Option<Ticket>], mut index: usize) {
    let old = slots[index].take();
    index = 0;
    slots[index] = old;
}

pub fn same_index(slots: &mut [Option<Ticket>], index: usize) {
    let old = slots[index].take();
    slots[index] = old;
}

pub fn wide_join(input: u8, ticket: Ticket) {
    let bucket = match input {
        1 => 11,
        2 => 12,
        3 => 13,
        4 => 14,
        5 => 15,
        6 => 16,
        7 => 17,
        8 => 18,
        9 => 19,
        10 => 20,
        11 => 21,
        12 => 22,
        13 => 23,
        _ => 24,
    };
    if bucket == 24 {
        release(ticket);
    }
}

pub fn known_control_flow(ticket: Ticket, fail: fn() -> !) {
    let ticket = (ticket, String::new());
    fail();
}
