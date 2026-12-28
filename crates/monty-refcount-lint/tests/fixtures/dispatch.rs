pub struct Owner(pub String);

pub trait DropWithContext<C> {
    fn drop_with(self, ctx: &mut C);
}

impl DropWithContext<()> for Owner {
    fn drop_with(self, _: &mut ()) {
        std::mem::forget(self);
    }
}

pub struct Bag<T>(pub T);
pub struct LooseBag<T>(pub T);

impl<T: DropWithContext<C>, C> DropWithContext<C> for Bag<T> {
    fn drop_with(self, ctx: &mut C) {
        self.0.drop_with(ctx);
    }
}

impl<T: DropWithContext<C>, C> DropWithContext<C> for LooseBag<T> {
    fn drop_with(self, _: &mut C) {
        drop(self.0);
    }
}

pub fn release(bag: Bag<Owner>) {
    bag.drop_with(&mut ());
}
pub fn release_again(bag: Bag<Owner>) {
    bag.drop_with(&mut ());
}
pub fn discard_in_impl(bag: LooseBag<Owner>) {
    bag.drop_with(&mut ());
}
pub fn abandoned(_: Bag<Owner>) {}

trait Slot: Sized {
    fn put(slot: &mut Option<Self>, item: Self) -> Option<Self> {
        slot.replace(item)
    }
    fn forget(slot: &mut Option<Self>, item: Self) {
        *slot = Some(item);
    }
}
impl Slot for Owner {}
impl Slot for u8 {}

pub fn replace_slot(slot: &mut Option<Owner>, item: Owner) -> Option<Owner> {
    Owner::put(slot, item)
}
pub fn overwrite_slot(slot: &mut Option<Owner>, item: Owner) {
    Owner::forget(slot, item);
}
pub fn overwrite_slot_again(slot: &mut Option<Owner>, item: Owner) {
    Owner::forget(slot, item);
}
pub fn overwrite_byte(slot: &mut Option<u8>, item: u8) {
    u8::forget(slot, item);
}

pub fn consume_result<T>(result: Result<T, u8>) -> Option<T> {
    result.ok()
}
pub fn result_argument(result: Result<Owner, u8>) -> Option<Owner> {
    consume_result(result)
}
pub fn factory<T>(make: fn() -> T) {
    let _value = make();
}
pub fn owner_factory(make: fn() -> Owner) {
    factory(make);
}

pub fn generic_slice<T>(slice: &mut [(T, T)]) {
    slice.reverse();
}
pub fn reorder(slice: &mut [(Owner, Owner)]) {
    generic_slice(slice);
}

trait Decoder: Sized {
    fn read(item: Owner) -> Self;
    fn entry(item: Owner) -> Self {
        Self::read(item)
    }
}

impl Decoder for u32 {
    fn read(item: Owner) -> Self {
        drop(item);
        0
    }
}
impl<T: Decoder> Decoder for Option<T> {
    fn read(item: Owner) -> Self {
        Some(T::read(item))
    }
}

pub fn dispatch(item: Owner) -> u32 {
    u32::entry(item)
}
pub fn dispatch_wrapped(item: Owner) -> Option<u32> {
    <Option<u32>>::entry(item)
}

trait Reader {
    fn read(&mut self, item: Owner);
    fn direct(&mut self, item: Owner) {
        self.read(item);
    }
    fn borrowed(&mut self, item: Owner) {
        let reader = &mut *self;
        reader.read(item);
    }
}

pub struct Concrete;
impl Reader for Concrete {
    fn read(&mut self, item: Owner) {
        item.drop_with(&mut ());
    }
}

pub fn read_direct(reader: &mut Concrete, item: Owner) {
    reader.direct(item);
}
pub fn read_borrowed(reader: &mut Concrete, item: Owner) {
    reader.borrowed(item);
}
fn read_opaque(reader: &mut dyn Reader, item: Owner) {
    reader.read(item);
}

pub mod left {
    pub struct Item;
}
pub mod right {
    pub struct Item;
}

pub trait Sink<T> {
    fn consume(item: Owner, arg: &T);
}
pub struct Pair<T>(T);
impl<T> Sink<T> for Pair<T> {
    fn consume(item: Owner, _: &T) {
        drop(item);
    }
}
pub fn specialized_sink(item: Owner, arg: &left::Item) {
    Pair::<left::Item>::consume(item, arg);
}

pub fn relay<T>(item: Owner, _: &T, _: &T) -> Option<T> {
    drop(item);
    None
}
pub fn consistent(item: Owner, a: &left::Item, b: &left::Item) -> Option<left::Item> {
    relay(item, a, b)
}
pub fn unrelated(item: Owner, a: &right::Item, b: &right::Item) -> Option<right::Item> {
    relay(item, a, b)
}
