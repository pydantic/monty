pub struct Ticket(String);
impl Ticket {
    pub fn drop_with(self) {
        drop(self.0);
    }
}

pub struct Inner {
    count: usize,
    entries: Vec<Ticket>,
}
impl Inner {
    pub fn new(mut entries: Vec<Ticket>, count: usize) -> Self {
        Inner {
            entries: std::mem::take(&mut entries),
            count,
        }
    }
}
pub struct Wrapper(Inner);
pub struct Extra(Inner, Ticket);

pub fn empty(entries: Vec<Ticket>, count: usize) {
    let mut wrapper = Wrapper(Inner::new(entries, count));
    for entry in std::mem::take(&mut wrapper.0.entries) {
        entry.drop_with();
    }
    std::hint::black_box(wrapper.0.count);
}

pub fn empty_parameter(mut wrapper: Wrapper) {
    for entry in std::mem::take(&mut wrapper.0.entries) {
        entry.drop_with();
    }
}

pub fn abandoned(entries: Vec<Ticket>, count: usize) {
    let mut wrapper = Wrapper(Inner::new(entries, count));
    let _entries = std::mem::take(&mut wrapper.0.entries);
}

pub fn retained(entries: Vec<Ticket>, count: usize, ticket: Ticket) {
    let mut wrapper = Extra(Inner::new(entries, count), ticket);
    for entry in std::mem::take(&mut wrapper.0.entries) {
        entry.drop_with();
    }
    std::hint::black_box(&wrapper.1);
}

pub fn refilled(entries: Vec<Ticket>, count: usize, more: Vec<Ticket>) {
    let mut wrapper = Wrapper(Inner::new(entries, count));
    for entry in std::mem::take(&mut wrapper.0.entries) {
        entry.drop_with();
    }
    wrapper.0.entries = more;
}

pub mod other {
    pub struct Wrapper(pub super::Inner, pub super::Ticket);
    pub fn same_name(mut wrapper: Wrapper) {
        for entry in std::mem::take(&mut wrapper.0.entries) {
            entry.drop_with();
        }
    }
}
