pub struct Owner(pub String);

pub fn release(owner: Owner) {
    std::hint::black_box(owner.0);
}

pub mod state {
    use super::Owner;

    pub struct Saved<'a> {
        pub accepted: Owner,
        pub unchecked: Owner,
        pub borrowed: &'a (),
    }

    pub struct Wrapper<'a>(pub Owner, pub &'a ());
    pub struct Borrowed<'a>(pub &'a Owner);
    pub struct Record(pub Vec<Owner>);
    pub struct Outer(pub Record);
}

pub fn save<'a>(accepted: Owner, unchecked: Owner, borrowed: &'a ()) -> state::Saved<'a> {
    state::Saved {
        accepted,
        unchecked,
        borrowed,
    }
}

pub fn wrap(owner: Owner, borrowed: &()) -> state::Wrapper<'_> {
    state::Wrapper(owner, borrowed)
}

pub fn borrow(owner: &Owner) -> state::Borrowed<'_> {
    state::Borrowed(owner)
}

pub fn outer(items: Vec<Owner>) -> state::Outer {
    let record = state::Record(items);
    state::Outer(record)
}

pub fn drop_nested(owner: state::Outer, borrowed: state::Borrowed<'_>) {
    std::hint::black_box(borrowed);
}

pub fn relay_concrete(first: Owner, second: Owner, opaque: fn(Owner), third: Owner) {
    drop_inside(first);
    opaque(second);
    drop_generic(third);
}

fn drop_inside(_: Owner) {}
fn drop_generic<T>(_: T) {}

pub struct Parcel<T>(pub T);
impl<T> Parcel<T> {
    pub fn pack(value: T) -> Self {
        Self(value)
    }
}

pub fn direct(value: Owner) -> Parcel<Owner> {
    Parcel::pack(value)
}

pub fn mapped(value: Result<Owner, ()>) -> Result<Parcel<Owner>, ()> {
    value.map(Parcel::pack)
}

pub fn identity_into(value: Owner) -> Parcel<Owner> {
    Parcel::pack(value.into())
}

pub fn forget_mapper(value: Result<Owner, ()>) -> Result<Parcel<Owner>, ()> {
    value.map(|v| {
        drop(v);
        Parcel::pack(Owner(String::new()))
    })
}

pub mod heap {
    pub struct Guard<T>(pub T);
}

pub fn call_guard(guard: heap::Guard<Owner>) {
    handler(guard);
}

fn handler<T>(_: T) {}

pub struct PyHashTable<T>(Vec<T>);
impl<T> PyHashTable<T> {
    pub fn take_entries(&mut self) -> Vec<T> {
        std::mem::take(&mut self.0)
    }
    pub fn pop_last(&mut self) -> Option<T> {
        self.0.pop()
    }
}

pub fn table_take(mut table: PyHashTable<Owner>) {
    let _entries = table.take_entries();
}

pub fn table_pop(mut table: PyHashTable<Owner>) {
    let _entry = table.pop_last();
}

pub fn table_take_and_release(mut table: PyHashTable<Owner>) {
    for entry in table.take_entries() {
        release(entry);
    }
}

pub fn box_owner(value: Owner) -> Box<Owner> {
    Box::new(value)
}

pub fn replace_owner(slot: &mut Owner, value: Owner) -> Owner {
    std::mem::replace(slot, value)
}

pub fn replace_and_discard(slot: &mut Owner, value: Owner) {
    let _old = std::mem::replace(slot, value);
}
