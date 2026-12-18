//! Cleanup obligations in local storage on normal MIR paths.

mod layout;

use std::collections::{BTreeMap, HashSet};

use self::layout::{Layout, Place, Slots};
use crate::{
    Block, BodyView, EdgeKind, OperandKind, Statement, StatementKind,
    callees::borrowing_closure,
    flow::{NormalGraph, local_mentions},
    ownership::switch_place,
    ownership_proofs::released_heap_field,
    scan::is_aggregate,
    snapshot::Origins,
    syntax::{aggregate_fields, fields},
    tags::{OPTION_NONE, RuntimeTags},
    types::{Locals, Owners, Sum, place_type, signature},
};

#[derive(Clone, Copy)]
enum Source {
    Unknown,
    Move(Slots),
}

enum Event<'a> {
    Transfer(Slots),
    Write(Slots, usize, Vec<(Slots, Source)>),
    Expose(Slots),
    Drop(Slots, usize),
    Return(usize),
    Flag(&'a str, Option<bool>),
}

enum Switch<'a> {
    Variant(Vec<(Slots, usize)>),
    Bool(&'a str, [usize; 2]),
}

/// The extra key carries boolean facts on all reaching paths. Each field keeps the facts
/// on just the paths where it is live, so unrelated drop flags need not be enumerated.
type State<'a> = BTreeMap<usize, BTreeMap<&'a str, bool>>;
const REACHED: usize = usize::MAX;

/// Report normal-path losses after the move paths converge. The caller checks transfers and
/// projected MIR drops independently; the returned roots need no second drop diagnostic.
pub(super) fn check<'a>(
    view: BodyView<'_, 'a>,
    locals: &Locals<'a>,
    owners: &Owners,
    tags: &RuntimeTags<'_>,
    origins: Option<&Origins<'a>>,
    mut emit: impl FnMut(u32, usize, &str, &str, &str, Option<&str>),
) -> HashSet<&'a str> {
    let layout = Layout::new(locals, owners);
    if layout.roots.is_empty() {
        return HashSet::new();
    }
    let blocks = view.blocks();
    let Some(graph) = NormalGraph::new(view) else {
        if let Some(block) = view.normal_blocks().next()
            && let Some(row) = view.mir.rows(block).last()
        {
            let p = layout.roots.keys().min().unwrap();
            emit(
                block.number,
                row.line,
                "unmodeled obligation control flow",
                p,
                locals[p],
                None,
            );
        }
        return HashSet::new();
    };
    let borrowed: HashSet<_> = view
        .normal_statements()
        .filter_map(|s| match s.kind {
            StatementKind::Assign { value, .. } if value.starts_with("&mut ") || value.starts_with("&raw ") => {
                Some(value)
            }
            _ => None,
        })
        .flat_map(local_mentions)
        .collect();
    let (events, switches): (Vec<_>, Vec<_>) = blocks
        .iter()
        .map(|block| {
            if block.cleanup {
                (Vec::new(), None)
            } else {
                (
                    block_events(view, block, locals, &layout, &borrowed, origins, tags),
                    block_switch(view, block, locals, &layout, &borrowed, tags),
                )
            }
        })
        .unzip();
    let mut entry = State::from([(REACHED, BTreeMap::new())]);
    let (args, _) = signature(view.body).expect("function with indexed locals");
    for p in fields(args, ",").filter_map(|a| a.split_once(": ").and_then(|(p, _)| layout.get(p))) {
        expose(&mut entry, p.slots);
    }
    let inputs = graph.forward(
        entry,
        |i, s| apply(&events[i], s, |_, _, _| ()),
        |i, n, s| match switches[i].as_ref()? {
            Switch::Variant(arms) => {
                let mut out = None;
                for (slots, edge) in arms {
                    if *edge != n {
                        for id in slots.ids() {
                            if s.contains_key(&id) {
                                out.get_or_insert_with(|| s.clone()).remove(&id);
                            }
                        }
                    }
                }
                out
            }
            Switch::Bool(p, edges) => Some(
                s.iter()
                    .filter(|(_, flags)| flags.get(p).is_none_or(|b| edges[usize::from(*b)] == n))
                    .map(|(&p, f)| (p, f.clone()))
                    .collect(),
            ),
        },
        |old, out| {
            let mut changed = false;
            for (&p, flags) in out {
                if let Some(before) = old.get_mut(&p) {
                    let len = before.len();
                    before.retain(|f, b| flags.get(f) == Some(b));
                    changed |= len != before.len();
                } else {
                    old.insert(p, flags.clone());
                    changed = true;
                }
            }
            changed
        },
    );
    for ((block, events), input) in blocks.iter().zip(events).zip(inputs) {
        if let Some(mut input) = input {
            let mut reported = BTreeMap::new();
            apply(&events, &mut input, |line, op, id| {
                let slot = &layout.slots[id];
                if slot.root != "_0" || op != "return" {
                    let site = (line, if op == "return" { "abandon" } else { op }, slot.root);
                    reported
                        .entry(site)
                        .and_modify(|unknown| {
                            if *unknown != slot.unknown {
                                *unknown = None;
                            }
                        })
                        .or_insert(slot.unknown);
                }
            });
            for ((line, op, root), unknown) in reported {
                let p = if op == "drop" {
                    view.mir.rows(block).last().and_then(Statement::dropped).unwrap_or(root)
                } else {
                    root
                };
                emit(block.number, line, op, p, &place_type(p, locals), unknown);
            }
        }
    }
    layout.roots.into_keys().collect()
}

fn block_switch<'a>(
    view: BodyView<'_, 'a>,
    block: &Block,
    locals: &Locals<'a>,
    layout: &Layout<'a>,
    borrowed: &HashSet<&str>,
    tags: &RuntimeTags<'_>,
) -> Option<Switch<'a>> {
    let (tail, rest) = view.mir.rows(block).split_last()?;
    let StatementKind::Terminator {
        operation, ref edges, ..
    } = tail.kind
    else {
        return None;
    };
    let flag = switch_place(operation).filter(|p| !borrowed.contains(p))?;
    let edges = &view.mir.edges[edges.clone()];
    let otherwise = edges.iter().position(|edge| edge.kind == EdgeKind::Otherwise)?;
    let edge_for = |case: &str| {
        edges
            .iter()
            .position(|edge| edge.kind == EdgeKind::Case(case))
            .unwrap_or(otherwise)
    };
    if locals.get(flag) == Some(&"bool") {
        Some(Switch::Bool(flag, [edge_for("0"), edge_for("1")]))
    } else {
        let StatementKind::Assign { place, value } = rest.last()?.kind else {
            return None;
        };
        let tested = value.strip_prefix("discriminant(")?.strip_suffix(')')?;
        if flag != place || local_mentions(tested).any(|p| borrowed.contains(p)) {
            return None;
        }
        let node = layout.get(tested)?;
        if Sum::parse(node.ty).is_some() {
            Some(Switch::Variant(
                (0..2)
                    .map(|n| (node.field(n).unwrap().slots, edge_for(&n.to_string())))
                    .collect(),
            ))
        } else {
            Some(Switch::Variant(vec![(
                node.slots,
                edge_for(&tags.owning_tag(node.ty)?.to_string()),
            )]))
        }
    }
}

fn block_events<'a>(
    view: BodyView<'_, 'a>,
    block: &Block,
    locals: &Locals<'a>,
    layout: &Layout<'a>,
    borrowed: &HashSet<&str>,
    origins: Option<&Origins<'_>>,
    tags: &RuntimeTags<'_>,
) -> Vec<Event<'a>> {
    let mut events = Vec::new();
    for row in view.mir.rows(block) {
        let mut rhs = None;
        let dest = if let Some(call) = view.mir.call(row) {
            if let StatementKind::Terminator { ref edges, .. } = row.kind
                && !view.mir.edges[edges.clone()].iter().any(|e| e.kind == EdgeKind::Return)
            {
                continue;
            }
            events.extend(
                view.mir
                    .arguments(call)
                    .iter()
                    .filter(|op| matches!(op.kind, OperandKind::Move | OperandKind::Copy))
                    .filter_map(|op| layout.get(op.text))
                    .map(|p| Event::Transfer(p.slots)),
            );
            call.destination
        } else if let StatementKind::Assign { place, value } = row.kind {
            if value.starts_with("&mut ") || value.starts_with("&raw ") {
                events.extend(
                    local_mentions(value)
                        .filter_map(|p| layout.get(p))
                        .map(|p| Event::Expose(p.slots)),
                );
            }
            rhs = Some(value);
            place
        } else {
            if let Some(p) = row.dropped()
                && let Some(node) = layout.get(p)
            {
                events.push(if layout.roots.contains_key(p) || node.unknown {
                    Event::Drop(node.slots, row.line)
                } else {
                    Event::Transfer(node.slots)
                });
            } else if let Some(p) = row
                .text
                .strip_prefix("StorageDead(")
                .and_then(|v| v.strip_suffix(");"))
                .and_then(|p| layout.get(p))
            {
                events.push(Event::Write(p.slots, row.line, Vec::new()));
            } else if row.text == "return;" {
                events.push(Event::Return(row.line));
            }
            continue;
        };
        if locals.get(dest) == Some(&"bool") && !borrowed.contains(dest) {
            events.push(Event::Flag(
                dest,
                match rhs {
                    Some("const true") => Some(true),
                    Some("const false") => Some(false),
                    _ => None,
                },
            ));
        }
        let node = layout.get(dest);
        let target = node.filter(|_| !origins.is_some_and(|o| o.detached_writes.contains(&row.line)));
        let sources = if let Some(rhs) = rhs {
            assignment(rhs, target, &place_type(dest, locals), layout, tags, &mut events)
        } else {
            target.map(|p| (p.slots, Source::Unknown)).into_iter().collect()
        };
        if let Some(node) = node {
            events.push(Event::Write(node.slots, row.line, sources));
            if local_mentions(dest).next().is_some_and(|p| borrowed.contains(p)) {
                events.push(Event::Expose(node.slots));
            }
        } else if !dest.starts_with('_')
            && let Some(p) = local_mentions(dest).next().and_then(|p| layout.get(p))
        {
            events.push(Event::Write(p.slots, row.line, vec![(p.slots, Source::Unknown)]));
        }
    }
    if let Some(field) = released_heap_field(view.mir, view.mir.rows(block))
        && let Some(root) = local_mentions(field).next()
        && let Some(node) = layout.get(root)
        && tags.is_sole_heap_field(node.ty, root, field)
    {
        events.push(Event::Transfer(node.slots));
    }
    events
}

fn assignment(
    rhs: &str,
    node: Option<&Place<'_>>,
    ty: &str,
    layout: &Layout<'_>,
    tags: &RuntimeTags<'_>,
    events: &mut Vec<Event<'_>>,
) -> Vec<(Slots, Source)> {
    let operand = |v: &str| {
        layout
            .get(v.strip_prefix("move ").or_else(|| v.strip_prefix("copy "))?)
            .map(|p| p.slots)
    };
    let mut writes = Vec::new();
    let mut field = |target: Option<&Place<'_>>, v: &str| {
        let source = operand(v);
        if let Some(node) = target {
            if !empty(node.ty, v, tags) {
                writes.push((node.slots, source.map_or(Source::Unknown, Source::Move)));
            }
        } else if let Some(s) = source {
            events.push(Event::Transfer(s));
        }
    };
    if operand(rhs).is_some() {
        field(node, rhs);
        return writes;
    }
    if let Some((_, captures)) = borrowing_closure(rhs) {
        for v in fields(captures, ",").filter_map(|f| f.split_once(": ").map(|(_, v)| v)) {
            field(None, v);
        }
    } else if is_aggregate(rhs, ty)
        && let Some(items) = aggregate_fields(rhs)
    {
        if let Some(n) = node
            && let Some(arm) = rhs
                .split_once('(')
                .and_then(|(head, _)| head.rsplit_once("::"))
                .and_then(|(_, v)| n.arm(v))
            && let [(_, v)] = items.as_slice()
        {
            field(Some(arm), v);
            return writes;
        }
        if let Some(n) = node
            && rhs.starts_with('(')
        {
            for (i, (_, v)) in items.iter().enumerate() {
                field(n.field(i), v);
            }
            return writes;
        }
        for (_, v) in items {
            field(None, v);
        }
    }
    if let Some(node) = node
        && !empty(ty, rhs, tags)
    {
        writes.push((node.slots, Source::Unknown));
    }
    writes
}

fn empty(ty: &str, value: &str, tags: &RuntimeTags<'_>) -> bool {
    matches!(ty, "Value" | "value::Value") && tags.immediate_value(value)
        || matches!(Sum::parse(ty), Some(Sum::Option(_))) && OPTION_NONE.is_match(value)
}

fn expose(state: &mut State<'_>, slots: Slots) {
    for id in slots.ids() {
        state.insert(id, state[&REACHED].clone());
    }
}

fn apply<'a>(events: &[Event<'a>], state: &mut State<'a>, mut loss: impl FnMut(usize, &'static str, usize)) {
    if state.is_empty() {
        return;
    }
    for event in events {
        match event {
            Event::Transfer(p) => {
                for id in p.ids() {
                    state.remove(&id);
                }
            }
            Event::Expose(p) => expose(state, *p),
            Event::Drop(p, line) => {
                for id in p.ids() {
                    if state.remove(&id).is_some() {
                        loss(*line, "drop", id);
                    }
                }
            }
            Event::Write(dest, line, sources) => {
                let mut next = Vec::new();
                for &(out, source) in sources {
                    match source {
                        Source::Unknown => next.extend(out.ids().map(|id| (id, state[&REACHED].clone()))),
                        Source::Move(src) => {
                            let mut live = false;
                            for (i, id) in src.ids().enumerate() {
                                if let Some(flags) = state.remove(&id) {
                                    live = true;
                                    if src.len == out.len {
                                        next.push((out.start + i, flags));
                                    }
                                }
                            }
                            if live && src.len != out.len {
                                next.extend(out.ids().map(|id| (id, state[&REACHED].clone())));
                            }
                        }
                    }
                }
                for id in dest.ids() {
                    if state.remove(&id).is_some() {
                        loss(*line, "abandon", id);
                    }
                }
                state.extend(next);
            }
            Event::Return(line) => {
                for &id in state.keys().filter(|&&id| id != REACHED) {
                    loss(*line, "return", id);
                }
            }
            Event::Flag(f, b) => {
                for flags in state.values_mut() {
                    if let Some(b) = b {
                        flags.insert(f, *b);
                    } else {
                        flags.remove(f);
                    }
                }
            }
        }
    }
}
