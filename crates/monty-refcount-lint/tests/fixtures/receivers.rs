pub struct Ticket(usize);
impl Drop for Ticket {
    fn drop(&mut self) {}
}
impl Ticket {
    pub fn drop_with(self) {
        std::hint::black_box(self.0);
    }
}

pub struct Mapped(std::vec::IntoIter<Ticket>);
impl Iterator for Mapped {
    type Item = (Ticket,);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|item| (item,))
    }
}

pub struct Wrapped(Mapped);
impl Iterator for Wrapped {
    type Item = Ticket;
    fn next(&mut self) -> Option<Self::Item> {
        match self.0.next() {
            Some((item,)) => Some(item),
            None => None,
        }
    }
}

pub struct Both {
    first: std::vec::IntoIter<Ticket>,
    second: std::vec::IntoIter<Ticket>,
}
impl Iterator for Both {
    type Item = Ticket;
    fn next(&mut self) -> Option<Self::Item> {
        if let Some(item) = self.first.next() {
            return Some(item);
        }
        self.second.next()
    }
}

pub struct HoldsTicket(std::vec::IntoIter<Ticket>, #[expect(dead_code)] Ticket);
impl Iterator for HoldsTicket {
    type Item = Ticket;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
}

pub struct Filters(std::vec::IntoIter<Ticket>);
impl Iterator for Filters {
    type Item = Ticket;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().filter(|item| item.0 != 0)
    }
}

pub struct Refills(std::vec::IntoIter<Ticket>);
impl Iterator for Refills {
    type Item = Ticket;
    fn next(&mut self) -> Option<Self::Item> {
        let result = self.0.next();
        self.0 = vec![Ticket(0)].into_iter();
        result
    }
}

pub fn replace_before_testing(mut iter: Mapped, replacement: Mapped) {
    let old_result = iter.next();
    for (item,) in iter {
        item.drop_with();
    }
    iter = replacement;
    if let Some((item,)) = old_result {
        item.drop_with();
        for (item,) in iter {
            item.drop_with();
        }
    }
}

pub fn drain_mapped(iter: Mapped) {
    for (item,) in iter {
        item.drop_with();
    }
}
pub fn drain_wrapped(iter: Wrapped) {
    for item in iter {
        item.drop_with();
    }
}
pub fn drain_both(first: Vec<Ticket>, second: Vec<Ticket>) {
    for item in (Both {
        second: second.into_iter(),
        first: first.into_iter(),
    }) {
        item.drop_with();
    }
}
pub fn drain_holds_ticket(iter: HoldsTicket) {
    for item in iter {
        item.drop_with();
    }
}
pub fn drain_filters(iter: Filters) {
    for item in iter {
        item.drop_with();
    }
}
pub fn drain_refills(iter: Refills) {
    for item in iter {
        item.drop_with();
    }
}
pub fn stop_early(mut iter: Mapped) {
    if let Some((item,)) = iter.next() {
        item.drop_with();
    }
}

pub struct Slot(Option<Ticket>);
impl Slot {
    pub fn remove(&mut self) -> Option<Ticket> {
        self.0.take()
    }
}
pub fn cleanup_taken(mut slot: Slot) {
    if let Some(item) = slot.remove() {
        item.drop_with();
    }
}
pub fn abandon_taken(mut slot: Slot) {
    let _old_owner = slot.remove();
}

pub struct Buffer(Vec<Ticket>);
impl Buffer {
    pub fn evacuate(&mut self) -> Vec<Ticket> {
        std::mem::take(&mut self.0)
    }
}
pub fn cleanup_buffer(mut buffer: Buffer) {
    for item in buffer.evacuate() {
        item.drop_with();
    }
}

pub struct NonEmptyDefault(Ticket);
impl Default for NonEmptyDefault {
    fn default() -> Self {
        Self(Ticket(0))
    }
}
pub fn take_nonempty_default(mut slot: NonEmptyDefault) {
    std::mem::take(&mut slot).0.drop_with();
}

pub struct Pair(Option<Ticket>, Option<Ticket>);
impl Pair {
    pub fn release(&mut self, first: bool) -> Result<Option<Ticket>, Option<Ticket>> {
        if first { Ok(self.0.take()) } else { Err(self.1.take()) }
    }
}
pub fn release_one(mut pair: Pair, first: bool) {
    match pair.release(first) {
        Ok(item) => {
            let Pair(_empty, remaining) = pair;
            if let Some(item) = item {
                item.drop_with();
            }
            if let Some(item) = remaining {
                item.drop_with();
            }
        }
        Err(item) => {
            let Pair(remaining, _empty) = pair;
            if let Some(item) = item {
                item.drop_with();
            }
            if let Some(item) = remaining {
                item.drop_with();
            }
        }
    }
}
pub fn keep_the_other_field(mut pair: Pair, first: bool) {
    match pair.release(first) {
        Ok(item) => {
            let Pair(_empty, _retained) = pair;
            if let Some(item) = item {
                item.drop_with();
            }
        }
        Err(item) => {
            let Pair(_retained, _empty) = pair;
            if let Some(item) = item {
                item.drop_with();
            }
        }
    }
}

pub fn transfer_into_sibling(mut pair: Pair) {
    if let Some(old) = pair.1.take() {
        old.drop_with();
    }
    pair.1 = pair.0.take();
}

pub fn replace_both(mut pair: Pair, first: bool) {
    let item = match pair.release(first) {
        Ok(item) | Err(item) => item,
    };
    if let Some(item) = item {
        item.drop_with();
    }
    if let Some(item) = pair.0.take() {
        item.drop_with();
    }
    if let Some(item) = pair.1.take() {
        item.drop_with();
    }
}
