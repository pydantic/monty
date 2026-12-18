use std::{fs, process::Command};

use monty_refcount_lint::{Mir, ScanMode, scan};
use tempfile::tempdir;

#[test]
fn derives_receiver_effects_from_local_bodies() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("iterators.rs");
    let output = dir.path().join("iterators.mir");
    fs::write(
        &source,
        r"
pub struct Ticket(usize);
impl Drop for Ticket {
    fn drop(&mut self) {}
}
impl Ticket {
    pub fn drop_with(self) { std::hint::black_box(self.0); }
}

pub struct Mapped(std::vec::IntoIter<Ticket>);
impl Iterator for Mapped {
    type Item = (Ticket,);
    fn next(&mut self) -> Option<Self::Item> { self.0.next().map(|item| (item,)) }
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
    fn next(&mut self) -> Option<Self::Item> { self.0.next() }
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
    for (item,) in iter { item.drop_with(); }
    iter = replacement;
    if let Some((item,)) = old_result {
        item.drop_with();
        for (item,) in iter { item.drop_with(); }
    }
}

pub fn drain_mapped(iter: Mapped) {
    for (item,) in iter { item.drop_with(); }
}
pub fn drain_wrapped(iter: Wrapped) {
    for item in iter { item.drop_with(); }
}
pub fn drain_both(first: Vec<Ticket>, second: Vec<Ticket>) {
    for item in (Both { second: second.into_iter(), first: first.into_iter() }) { item.drop_with(); }
}
pub fn drain_holds_ticket(iter: HoldsTicket) {
    for item in iter { item.drop_with(); }
}
pub fn drain_filters(iter: Filters) {
    for item in iter { item.drop_with(); }
}
pub fn drain_refills(iter: Refills) {
    for item in iter { item.drop_with(); }
}
pub fn stop_early(mut iter: Mapped) {
    if let Some((item,)) = iter.next() { item.drop_with(); }
}

pub struct Slot(Option<Ticket>);
impl Slot {
    pub fn remove(&mut self) -> Option<Ticket> { self.0.take() }
}
pub fn cleanup_taken(mut slot: Slot) {
    if let Some(item) = slot.remove() { item.drop_with(); }
}
pub fn abandon_taken(mut slot: Slot) {
    let _old_owner = slot.remove();
}

pub struct Buffer(Vec<Ticket>);
impl Buffer {
    pub fn evacuate(&mut self) -> Vec<Ticket> { std::mem::take(&mut self.0) }
}
pub fn cleanup_buffer(mut buffer: Buffer) {
    for item in buffer.evacuate() { item.drop_with(); }
}

pub struct NonEmptyDefault(Ticket);
impl Default for NonEmptyDefault {
    fn default() -> Self { Self(Ticket(0)) }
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
            if let Some(item) = item { item.drop_with(); }
            if let Some(item) = remaining { item.drop_with(); }
        }
        Err(item) => {
            let Pair(remaining, _empty) = pair;
            if let Some(item) = item { item.drop_with(); }
            if let Some(item) = remaining { item.drop_with(); }
        }
    }
}
pub fn keep_the_other_field(mut pair: Pair, first: bool) {
    match pair.release(first) {
        Ok(item) => {
            let Pair(_empty, _retained) = pair;
            if let Some(item) = item { item.drop_with(); }
        }
        Err(item) => {
            let Pair(_retained, _empty) = pair;
            if let Some(item) = item { item.drop_with(); }
        }
    }
}
",
    )
    .unwrap();
    let status = Command::new("rustc")
        .args(["--edition=2024", "--crate-type=lib", "--emit=mir", "-o"])
        .arg(&output)
        .arg(&source)
        .status()
        .unwrap();
    assert!(status.success());
    let text = fs::read_to_string(output).unwrap();
    let mir = Mir::parse(&text).unwrap();
    let findings = scan(
        &mir,
        "owned = ['Ticket', 'Mapped', 'Wrapped', 'Both', 'HoldsTicket', 'Filters', 'Refills', 'Slot', 'Buffer', 'NonEmptyDefault', 'Pair']",
        ScanMode::WholeCrate,
        false,
    )
    .unwrap();
    for (name, expected) in [
        ("drain_mapped", 0),
        ("drain_wrapped", 0),
        ("drain_both", 0),
        ("drain_holds_ticket", 1),
        ("drain_filters", 1),
        ("drain_refills", 1),
        ("stop_early", 1),
        ("replace_before_testing", 1),
        ("cleanup_taken", 0),
        ("abandon_taken", 1),
        ("cleanup_buffer", 0),
        ("take_nonempty_default", 1),
        ("release_one", 0),
        ("keep_the_other_field", 2),
    ] {
        let drops: Vec<_> = findings
            .iter()
            .filter(|finding| finding.function == name && finding.operation == "drop")
            .collect();
        assert_eq!(drops.len(), expected, "{name}: {drops:?}");
    }
}
