use self::exceptions::OwnedException;

mod exceptions {
    #[derive(Debug)]
    pub struct OwnedException(pub usize);
}

impl OwnedException {
    fn drop_with(self, _ctx: &mut ()) {
        let _ = std::mem::ManuallyDrop::new(self);
    }
}

impl Drop for OwnedException {
    fn drop(&mut self) {
        panic!("context-free exception drop");
    }
}

struct DropGuard<'a> {
    ctx: &'a mut (),
    err: Option<OwnedException>,
}

impl Drop for DropGuard<'_> {
    fn drop(&mut self) {
        if let Some(err) = self.err.take() {
            err.drop_with(self.ctx);
        }
    }
}

pub fn propagate(result: Result<(), OwnedException>) -> Result<(), OwnedException> {
    result?;
    Ok(())
}

pub mod heap {
    pub struct HeapOwner(pub usize);

    impl HeapOwner {
        pub fn py_dec_ref_ids(&mut self, stack: &mut Vec<usize>) {
            stack.push(self.0);
        }
    }
}

pub mod host {
    pub struct HeapOwner(pub usize);
}

pub struct LeafHeapItem;

impl LeafHeapItem {
    pub fn py_dec_ref_ids(&mut self, _stack: &mut Vec<usize>) {}
}

pub fn discard_heap_owner(values: &mut std::collections::VecDeque<heap::HeapOwner>) {
    values.clear();
}

pub fn discard_non_heap_owner(values: &mut std::collections::VecDeque<host::HeapOwner>) {
    values.clear();
}

pub fn discard_leaf_heap_item(values: &mut std::collections::VecDeque<LeafHeapItem>) {
    values.clear();
}

pub enum Wrapped {
    Owner(OwnedException),
    Empty,
}

pub fn discard_wrapped(wrapped: Wrapped) {
    drop(wrapped);
}

pub struct Detached;

impl From<OwnedException> for Detached {
    fn from(error: OwnedException) -> Self {
        error.drop_with(&mut ());
        Self
    }
}

pub fn convert(error: OwnedException) -> Detached {
    error.into()
}

pub struct Discarded;

impl From<OwnedException> for Discarded {
    fn from(error: OwnedException) -> Self {
        drop(error);
        Self
    }
}

pub fn convert_and_discard(error: OwnedException) -> Discarded {
    error.into()
}

pub fn translate(result: Result<(), OwnedException>) -> Result<(), Detached> {
    result?;
    Ok(())
}

pub fn guard(err: OwnedException, ctx: &mut (), result: Result<(), OwnedException>) -> Result<(), OwnedException> {
    let _guard = DropGuard { ctx, err: Some(err) };
    result?;
    Ok(())
}

pub fn map(result: Result<OwnedException, OwnedException>) -> Result<OwnedException, OwnedException> {
    result.map(std::convert::identity)
}

pub fn map_into_identity(result: Result<OwnedException, OwnedException>) -> Result<OwnedException, OwnedException> {
    result.map(Into::into)
}

pub fn map_into_option(result: Result<OwnedException, ()>) -> Result<Option<OwnedException>, ()> {
    result.map(Some)
}

fn call_now(callback: impl FnOnce()) {
    callback();
}

fn call_if(callback: impl FnOnce(), flag: bool) {
    if flag {
        callback();
    }
}

pub fn capture_called(owner: OwnedException) {
    call_now(move || drop(owner));
}

pub fn capture_maybe_called(owner: OwnedException, flag: bool) {
    call_if(move || drop(owner), flag);
}

pub fn map_collect(owners: Vec<OwnedException>) -> Vec<Option<OwnedException>> {
    owners.into_iter().map(|owner| Some(owner)).collect()
}

pub fn map_take(owners: Vec<OwnedException>) -> Vec<Option<OwnedException>> {
    owners.into_iter().map(|owner| Some(owner)).take(1).collect()
}

pub fn append_owner(mut owners: Vec<OwnedException>, value: OwnedException) -> Vec<OwnedException> {
    owners.push(value);
    owners
}

pub fn append_then_discard(mut owners: Vec<OwnedException>, value: OwnedException) {
    owners.push(value);
    drop(owners);
}

pub fn discard_inside(owner: OwnedException) {
    drop(owner);
}

pub fn pass_to_discard(owner: OwnedException) {
    discard_inside(owner);
}

pub fn discard_generic_input<T>(value: T) {
    drop(value);
}

pub fn pass_to_generic(owner: OwnedException) {
    discard_generic_input(owner);
}

pub struct NativeArgs(pub OwnedException);

impl NativeArgs {
    pub fn from_args(owner: OwnedException) -> Result<Self, ()> {
        Ok(Self(owner))
    }
}

pub fn discard_native_args(owner: OwnedException) {
    drop(NativeArgs::from_args(owner));
}

pub fn filter(error: Option<OwnedException>, keep: bool) -> Option<OwnedException> {
    error.filter(|_| keep)
}

pub fn eager_conditional(error: OwnedException, keep: bool) -> Option<OwnedException> {
    keep.then_some(error)
}

pub fn unwrap_option(owner: Option<OwnedException>) -> OwnedException {
    owner.unwrap_or_else(|| OwnedException(0))
}

pub fn eager_option_default(owner: Option<OwnedException>, fallback: OwnedException) -> OwnedException {
    owner.unwrap_or(fallback)
}

pub fn eager_option_map(fallback: OwnedException, keep: Option<bool>) -> OwnedException {
    keep.map_or(fallback, |v| OwnedException(usize::from(v)))
}

pub fn replace_owner(slot: &mut Option<OwnedException>, replacement: OwnedException) -> Option<OwnedException> {
    slot.replace(replacement)
}

pub fn discard_replaced_owner(slot: &mut Option<OwnedException>, replacement: OwnedException) {
    let _ = slot.replace(replacement);
}

pub mod value {
    pub enum Value {
        None,
        Ref(super::OwnedException),
    }

    fn is_fixture_none(value: &Value) -> bool {
        matches!(value, Value::None)
    }

    fn inline_value(flag: bool) -> Value {
        if flag { Value::None } else { Value::None }
    }

    fn maybe_ref(owner: super::OwnedException, flag: bool) -> Value {
        if flag { Value::Ref(owner) } else { Value::None }
    }

    pub fn drop_inline_result(flag: bool) {
        let _value = inline_value(flag);
    }

    pub fn drop_maybe_ref_result(owner: super::OwnedException, flag: bool) {
        let _value = maybe_ref(owner, flag);
    }

    fn inline_success(flag: bool) -> Result<Value, bool> {
        if flag { Ok(Value::None) } else { Err(false) }
    }

    fn owning_success(value: Value) -> Result<Value, bool> {
        Ok(value)
    }

    pub fn drop_inline_success(flag: bool) -> Result<(), bool> {
        let _value = inline_success(flag)?;
        Ok(())
    }

    pub fn drop_owning_success(value: Value) -> Result<(), bool> {
        let _value = owning_success(value)?;
        Ok(())
    }

    pub fn drop_only_none(value: Value) -> Option<Value> {
        if is_fixture_none(&value) { None } else { Some(value) }
    }

    pub fn drop_after_replace(mut value: Value, new: Value) -> Option<Value> {
        if is_fixture_none(&value) {
            value = new;
            let _value = value;
            None
        } else {
            Some(value)
        }
    }

    pub fn present(value: Value) -> Option<Value> {
        (!is_fixture_none(&value)).then_some(value)
    }

    pub fn present_if_other(other: &Value, value: Value) -> Option<Value> {
        (!is_fixture_none(other)).then_some(value)
    }

    pub fn filter_only_none(owner: Option<Value>) -> Option<Value> {
        owner.filter(|value| !matches!(value, Value::None))
    }

    pub fn filter_ref(owner: Option<Value>) -> Option<Value> {
        owner.filter(|value| matches!(value, Value::None))
    }

    pub fn filter_maybe_ref(owner: Option<Value>, keep: bool) -> Option<Value> {
        owner.filter(|value| keep || matches!(value, Value::None))
    }

    pub fn filter_with_call(owner: Option<Value>) -> Option<Value> {
        owner.filter(|value| opaque_predicate() && !matches!(value, Value::None))
    }

    fn opaque_predicate() -> bool {
        true
    }

    pub fn immediate_fallback(owner: Option<Value>) -> Value {
        owner.unwrap_or(Value::None)
    }

    pub fn immediate_mapped_default(source: Option<super::OwnedException>) -> Value {
        source.map_or(Value::None, Value::Ref)
    }

    pub fn overwritten_fallback(owner: Option<Value>, mut replacement: Value) -> Value {
        let mut fallback = Value::None;
        std::mem::swap(&mut fallback, &mut replacement);
        owner.unwrap_or(fallback)
    }
}

pub fn owning_fallback(owner: Option<OwnedException>, fallback: OwnedException) -> OwnedException {
    owner.unwrap_or_else(|| fallback)
}

pub fn option_to_result(owner: Option<OwnedException>) -> Result<OwnedException, ()> {
    owner.ok_or_else(|| ())
}

pub fn and_then_borrowed(map: Option<OwnedException>, n: &mut usize) -> Option<OwnedException> {
    map.and_then(|owner| {
        *n += 1;
        Some(owner)
    })
}

pub fn and_then_owned(map: Option<OwnedException>, owner: OwnedException) -> Option<OwnedException> {
    map.and_then(|_| Some(owner))
}

pub fn map_detached_error(result: Result<OwnedException, ()>) -> Result<OwnedException, bool> {
    result.map_err(|()| false)
}

pub fn map_owned_error(result: Result<OwnedException, OwnedException>) -> Result<OwnedException, bool> {
    result.map_err(|_| false)
}

pub fn unwrap_result(result: Result<OwnedException, ()>) -> OwnedException {
    result.expect("expected success")
}

pub fn opaque(error: OwnedException, f: fn(OwnedException)) {
    f(error);
}

pub fn opaque_borrow(error: &mut OwnedException, f: fn(&mut OwnedException)) {
    f(error);
}

pub fn keep_error(result: Result<(), OwnedException>) -> Option<OwnedException> {
    result.err()
}

pub fn keep_ok(result: Result<OwnedException, ()>) -> Option<OwnedException> {
    result.ok()
}

pub fn ignored(result: Result<(), OwnedException>) {
    let _ = result;
}

pub fn early_return(
    err: OwnedException,
    ctx: &mut (),
    result: Result<(), OwnedException>,
) -> Result<(), OwnedException> {
    result?;
    err.drop_with(ctx);
    Ok(())
}

pub fn replace_then_discard(slot: &mut OwnedException, replacement: OwnedException) {
    drop(std::mem::replace(slot, replacement));
}

pub fn swap_slots(left: &mut OwnedException, right: &mut OwnedException) {
    std::mem::swap(left, right);
}

pub fn swap_into_empty(mut incoming: Option<OwnedException>) -> Option<OwnedException> {
    let mut empty = None;
    std::mem::swap(&mut incoming, &mut empty);
    incoming
}

pub fn overwrite_after_replace(slot: &mut Option<OwnedException>, new: OwnedException) -> Option<OwnedException> {
    let old = slot.replace(new);
    *slot = None;
    old
}

pub fn fill_empty(new: OwnedException) -> Option<OwnedException> {
    let mut slot = None;
    let _ = slot.replace(new);
    slot
}

impl Default for OwnedException {
    fn default() -> Self {
        Self(1)
    }
}

pub fn leave_default(mut item: OwnedException) -> OwnedException {
    std::mem::take(&mut item)
}

pub fn take_all(mut items: Vec<OwnedException>) -> Vec<OwnedException> {
    std::mem::take(&mut items)
}

pub fn leave_rest(mut items: Vec<OwnedException>) -> Option<OwnedException> {
    items.pop()
}

pub struct GenericOwner<'a>(&'a mut bool);

impl GenericOwner<'_> {
    pub fn drop_with(self, _ctx: &mut ()) {
        let mut owner = std::mem::ManuallyDrop::new(self);
        *owner.0 = false;
    }
}

impl Drop for GenericOwner<'_> {
    fn drop(&mut self) {}
}

pub struct Ticket(pub usize);

pub fn ticket_or_return(make: fn() -> Ticket, early: bool) -> Option<Ticket> {
    let ticket = make();
    if early { None } else { Some(ticket) }
}

pub fn forget_ticket_map(_: std::collections::BTreeMap<u32, Ticket>) {}

pub fn phantom_ticket(_: std::marker::PhantomData<Ticket>) {}

pub fn first_ticket(value: Result<(Ticket, Ticket), ()>) -> Option<Ticket> {
    match value {
        Ok((first, _)) => Some(first),
        Err(()) => None,
    }
}

pub fn both_tickets(value: Result<(Ticket, Ticket), ()>) -> Option<(Ticket, Ticket)> {
    match value {
        Ok((first, second)) => Some((second, first)),
        Err(()) => None,
    }
}

pub fn transfer_ticket(ticket: Ticket) -> Ticket {
    ticket
}

pub fn abandon_argument(ticket: Ticket) -> usize {
    ticket.0
}

pub fn discard_generic(owner: GenericOwner<'_>) {
    drop(owner);
}

pub fn discard_vec_items(values: &mut Vec<OwnedException>) {
    values.truncate(1);
    values.retain(|_| false);
    values.retain_mut(|_| false);
    values.clear();
}

pub fn pop_owner(values: &mut Vec<OwnedException>) -> Option<OwnedException> {
    values.pop()
}

pub fn discard_popped_owner(values: &mut Vec<OwnedException>) {
    let _ = values.pop();
}

pub fn discard_drained_owners(values: &mut Vec<OwnedException>) {
    drop(values.drain(..));
}

pub fn iterate_owners(values: Vec<OwnedException>) -> std::vec::IntoIter<OwnedException> {
    values.into_iter()
}

pub fn next_owner(values: &mut std::vec::IntoIter<OwnedException>) -> Option<OwnedException> {
    values.next()
}

pub fn discard_next_owner(values: &mut std::vec::IntoIter<OwnedException>) {
    let _ = values.next_back();
}

pub fn discard_deque_items(values: &mut std::collections::VecDeque<OwnedException>) {
    values.truncate(1);
    values.retain(|_| false);
    values.retain_mut(|_| false);
    values.clear();
}

pub fn discard_deque(values: std::collections::VecDeque<OwnedException>) {
    drop(values);
}

pub fn discard_deque_drain(values: &mut std::collections::VecDeque<OwnedException>) {
    drop(values.drain(..));
}

pub fn pop_deque_owner(values: &mut std::collections::VecDeque<OwnedException>) -> Option<OwnedException> {
    values.pop_front()
}

pub fn iterate_deque_owners(values: Vec<OwnedException>) -> std::collections::vec_deque::IntoIter<OwnedException> {
    std::collections::VecDeque::from(values).into_iter()
}

pub fn discard_next_deque_owner(values: &mut std::collections::vec_deque::IntoIter<OwnedException>) {
    let _ = values.next();
}

pub fn overwrite_option(slot: &mut Option<OwnedException>, replacement: OwnedException) {
    let _ = slot.insert(replacement);
}

pub fn overwrite(slot: &mut OwnedException, replacement: OwnedException) {
    *slot = replacement;
}

pub fn overwrite_index(slot: &mut [OwnedException; 1], index: usize, replacement: OwnedException) {
    slot[index] = replacement;
}

pub fn partial_move(pair: (OwnedException, OwnedException)) -> OwnedException {
    pair.0
}

pub struct Raised {
    pub detail: String,
    pub exception: OwnedException,
}

pub fn partial_raised(raised: Raised) -> String {
    raised.detail
}

pub fn untracked_storage(exception: OwnedException) -> Raised {
    Raised {
        detail: String::new(),
        exception,
    }
}

pub fn nested(values: Vec<Option<OwnedException>>) {
    drop(values);
}

pub fn take_option(mut slot: Option<OwnedException>) -> Option<OwnedException> {
    slot.take()
}

pub fn discard_taken_option(slot: &mut Option<OwnedException>) {
    let _ = slot.take();
}

pub fn take_either(
    mut left: Option<OwnedException>,
    mut right: Option<OwnedException>,
    first: bool,
) -> Option<OwnedException> {
    let slot = if first { &mut left } else { &mut right };
    slot.take()
}

pub fn box_owner(value: OwnedException) -> Box<OwnedException> {
    Box::new(value)
}

pub fn discard_boxed_owner(value: OwnedException) {
    let _ = Box::new(value);
}

pub fn discard_error(result: Result<(), OwnedException>) {
    result.ok();
}

pub fn discard_ok(result: Result<OwnedException, ()>) {
    result.err();
}

pub fn forget(err: OwnedException) {
    std::mem::forget(err);
}

pub fn forget_guard(err: OwnedException, ctx: &mut ()) {
    std::mem::forget(DropGuard { ctx, err: Some(err) });
}

pub fn panic_cleanup(err: OwnedException, ctx: &mut (), f: fn()) {
    f();
    err.drop_with(ctx);
}

pub fn panic_on_wrapped_error(result: Result<&str, Wrapped>) -> &str {
    match result {
        Ok(text) => text,
        Err(_) => unreachable!("expected a string"),
    }
}

pub fn discard_wrapped_error(result: Result<&str, Wrapped>) -> &str {
    match result {
        Ok(text) => text,
        Err(_) => "",
    }
}

pub struct Opaque;

pub fn discard_opaque_success(result: Result<Opaque, Wrapped>) {
    match result {
        Ok(_) => (),
        Err(_) => unreachable!("expected a successful result"),
    }
}

pub fn translate_and_discard(result: Result<(), OwnedException>) -> Result<(), Discarded> {
    result?;
    Ok(())
}
