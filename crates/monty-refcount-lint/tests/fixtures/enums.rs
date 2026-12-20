pub struct Ticket(String);
impl Ticket {
    pub fn drop_with(self) {
        drop(self.0);
    }
}

pub mod monty_heap {
    #[derive(Clone, Copy)]
    pub struct HeapId(pub u32);
}
use monty_heap::HeapId;
pub fn id(value: u32) -> HeapId {
    HeapId(value)
}

pub struct Plain {
    label: String,
    field: u32,
}
pub struct Raw {
    label: String,
    field: HeapId,
}
#[cfg(any())]
pub struct MaybeUnion {
    field: u32,
}
pub union MaybeUnion {
    field: u32,
    id: HeapId,
}
pub struct Packet {
    label: String,
    metadata: MaybeUnion,
}

pub enum PlainAction {
    Owns(Ticket),
    Metadata(Plain),
}
pub enum RawAction {
    Owns(Ticket),
    Metadata(Raw),
}
pub enum UnionAction {
    Owns(Ticket),
    Metadata(Packet),
}

pub fn make_plain(label: String, field: u32) -> PlainAction {
    let meta = Plain {
        label: label.clone(),
        field,
    };
    PlainAction::Metadata(meta)
}
pub fn make_raw(label: String, field: HeapId) -> RawAction {
    let meta = Raw {
        label: label.clone(),
        field,
    };
    RawAction::Metadata(meta)
}
pub fn make_union(label: String, field: u32) -> UnionAction {
    let meta = MaybeUnion { field };
    UnionAction::Metadata(Packet {
        label: label.clone(),
        metadata: meta,
    })
}

pub fn release_plain(action: PlainAction) {
    if let PlainAction::Owns(ticket) = action {
        ticket.drop_with();
    }
}
pub fn release_raw(action: RawAction) {
    if let RawAction::Owns(ticket) = action {
        ticket.drop_with();
    }
}
pub fn release_union(action: UnionAction) {
    if let UnionAction::Owns(ticket) = action {
        ticket.drop_with();
    }
}

pub enum Choice {
    Held(Ticket),
    Empty,
}
pub fn ignore_empty(choice: Choice) -> Option<Ticket> {
    match choice {
        Choice::Held(ticket) => Some(ticket),
        Choice::Empty => None,
    }
}
pub fn ignore_held(choice: Choice) {
    if let Choice::Held(_) = choice {}
}

pub trait ContainsHeap {
    fn dec_ref(&mut self, id: HeapId);
}

pub enum Lease {
    Empty,
    Held { count: i64, id: HeapId },
}
impl Lease {
    pub fn drop_with<C: ContainsHeap>(self, heap: &mut C) {
        if let Self::Held { id, .. } = self {
            heap.dec_ref(id);
        }
    }
}

pub enum LeakyLease {
    Empty,
    Held { count: i64, id: HeapId },
}
impl LeakyLease {
    pub fn drop_with<C: ContainsHeap>(self, heap: &mut C) {
        if let Self::Held { id: _, .. } = self {
            heap.dec_ref(id(0));
        }
    }
}

pub struct RawLease(HeapId);
impl RawLease {
    pub fn drop_with<C: ContainsHeap>(self, heap: &mut C) {
        heap.dec_ref(self.0);
    }
}
