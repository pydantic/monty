use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
};

use super::{Block, Body, Edge, EdgeKind, Mir, Statement, StatementKind};

const MAX_EDGE_STATES: usize = 12;

type State<'a> = BTreeMap<&'a str, Fact<'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Fact<'a> {
    Equal(&'a str),
    Excludes(Vec<&'a str>),
}

#[derive(Default)]
struct Inputs<'a> {
    states: Vec<State<'a>>,
    widened: bool,
}

impl<'a> Inputs<'a> {
    /// Widen only after exhausting the budget for distinct incoming states.
    fn admit(&mut self, mut state: State<'a>) -> Option<State<'a>> {
        if self.states.contains(&state) {
            return None;
        }
        if self.widened || self.states.len() >= MAX_EDGE_STATES {
            self.widened = true;
            state.retain(|key, fact| self.states.iter().all(|previous| previous.get(key) == Some(fact)));
            if self.states.len() == 1 && self.states[0] == state {
                return None;
            }
            self.states.clear();
        }
        self.states.push(state.clone());
        Some(state)
    }
}

/// Find the normal-flow blocks reachable when tracking direct local scalar
/// writes and switches. Results conservatively include both branches when a
/// scalar is unknown, and `None` means the body could not be modeled at all.
/// This does not prove any ownership facts and is not used to waive findings.
#[must_use]
pub fn scalar_reachability(mir: &Mir<'_>, body: &Body<'_>) -> Option<Vec<u32>> {
    let (blocks, inputs) = analyze(mir, body)?;
    Some(
        blocks
            .iter()
            .zip(inputs)
            .filter_map(|(block, incoming)| (!incoming.states.is_empty()).then_some(block.number))
            .collect(),
    )
}

fn analyze<'a, 'm>(mir: &'m Mir<'a>, body: &Body<'a>) -> Option<(&'m [Block], Vec<Inputs<'a>>)> {
    let blocks = mir.blocks.get(body.blocks.clone())?;
    let offsets: HashMap<_, _> = blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| !block.cleanup)
        .map(|(index, block)| (block.number, index))
        .collect();
    if offsets.len() != blocks.iter().filter(|block| !block.cleanup).count() {
        return None;
    }
    let live = live_at_entry(mir, blocks, &offsets, false)?;
    let mut inputs: Vec<Inputs<'_>> = (0..blocks.len()).map(|_| Inputs::default()).collect();
    let entry = *offsets.get(&0)?;
    let mut pending = VecDeque::from([(entry, inputs[entry].admit(State::new())?)]);
    while let Some((index, mut state)) = pending.pop_front() {
        if !inputs[index].states.contains(&state) {
            continue;
        }
        let (terminator, statements) = mir.statements[blocks[index].statements.clone()].split_last()?;
        for statement in statements {
            transfer(&statement.kind, &mut state)?;
        }
        successors(&terminator.kind, &mir.edges, state, |target, mut facts| {
            let next = *offsets.get(&target)?;
            facts.retain(|local, _| live[next].contains(local));
            if let Some(facts) = inputs[next].admit(facts) {
                pending.push_back((next, facts));
            }
            Some(())
        })?;
    }
    Some((blocks, inputs))
}

pub(super) fn live_at_entry<'a>(
    mir: &Mir<'a>,
    blocks: &[Block],
    offsets: &HashMap<u32, usize>,
    observe_return: bool,
) -> Option<Vec<HashSet<&'a str>>> {
    let mut live = vec![HashSet::new(); blocks.len()];
    let mut definitions = vec![HashSet::new(); blocks.len()];
    let mut predecessors = vec![Vec::new(); blocks.len()];
    let mut pending = VecDeque::new();
    for (index, block) in blocks.iter().enumerate().rev().filter(|(_, block)| !block.cleanup) {
        let statements = &mir.statements[block.statements.clone()];
        let tail = statements.last()?;
        successors(&tail.kind, &mir.edges, State::new(), |target, _| {
            predecessors[*offsets.get(&target)?].push(index);
            Some(())
        })?;
        block_uses(statements, &mut live[index], &mut definitions[index]);
        if observe_return && tail.text == "return;" {
            live[index].extend(
                ["_0", "_1"]
                    .into_iter()
                    .filter(|local| !definitions[index].contains(local)),
            );
        }
        pending.push_back(index);
    }
    while let Some(index) = pending.pop_front() {
        let (before, from) = live.split_at_mut(index);
        let (target, after) = from.split_first_mut()?;
        for &predecessor in &predecessors[index] {
            let incoming = match predecessor.cmp(&index) {
                Ordering::Less => &mut before[predecessor],
                Ordering::Greater => &mut after[predecessor - index - 1],
                Ordering::Equal => continue,
            };
            let size = incoming.len();
            incoming.extend(target.difference(&definitions[predecessor]).copied());
            if incoming.len() != size {
                pending.push_back(predecessor);
            }
        }
    }
    Some(live)
}

fn block_uses<'a>(statements: &[Statement<'a>], used: &mut HashSet<&'a str>, defined: &mut HashSet<&'a str>) {
    for statement in statements {
        if let StatementKind::Assign { place, value } = statement.kind
            && is_local(place)
        {
            used.extend(local_mentions(value).filter(|local| !defined.contains(local)));
            defined.insert(place);
        } else {
            used.extend(local_mentions(statement.text).filter(|local| !defined.contains(local)));
        }
    }
}

pub(super) fn local_mentions(text: &str) -> impl Iterator<Item = &str> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = text.as_bytes();
    text.match_indices('_').filter_map(move |(start, _)| {
        if start > 0 && word(bytes[start - 1]) {
            return None;
        }
        let digits = bytes[start + 1..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let end = start + 1 + digits;
        (digits != 0 && !bytes.get(end).is_some_and(|&byte| word(byte))).then(|| &text[start..end])
    })
}

fn transfer<'a>(kind: &StatementKind<'a>, state: &mut State<'a>) -> Option<()> {
    match kind {
        StatementKind::Assign { place, value } if is_local(place) => {
            let fact = scalar(value)
                .map(Fact::Equal)
                .or_else(|| scalar_place(value).and_then(|source| state.get(source).cloned()));
            if let Some(fact) = fact {
                state.insert(place, fact);
            } else {
                state.remove(place);
            }
            Some(())
        }
        StatementKind::Assign { .. } | StatementKind::Other => {
            // A projected write or unmodeled statement can reach a borrowed local.
            state.clear();
            Some(())
        }
        StatementKind::Terminator { .. } | StatementKind::Exit => None,
    }
}

pub(super) fn normal_targets(mir: &Mir<'_>, terminator: &StatementKind<'_>) -> Option<Vec<u32>> {
    let mut targets = Vec::new();
    successors(terminator, &mir.edges, State::new(), |target, _| {
        targets.push(target);
        Some(())
    })?;
    Some(targets)
}

fn successors<'a>(
    kind: &StatementKind<'a>,
    edges: &[Edge<'a>],
    mut state: State<'a>,
    mut enqueue: impl FnMut(u32, State<'a>) -> Option<()>,
) -> Option<()> {
    let (operation, edges) = match kind {
        StatementKind::Exit => return Some(()),
        StatementKind::Terminator {
            operation,
            edges: index,
            ..
        } => (*operation, edges.get(index.clone())?),
        _ => return None,
    };
    if let Some(discriminant) = operation
        .strip_prefix("switchInt(")
        .and_then(|place| place.strip_suffix(')'))
    {
        switch_successors(edges, scalar_place(discriminant), state, enqueue)
    } else {
        if operation != "goto" {
            // Calls, drops, and other opaque terminators may write through a borrow.
            state.clear();
        }
        let mut normal = edges.iter().filter(|edge| {
            !matches!(
                edge.kind,
                EdgeKind::Unwind | EdgeKind::UnwindExit(_) | EdgeKind::Imaginary
            )
        });
        if let Some(edge) = normal.next() {
            if normal.next().is_some()
                || !matches!(
                    edge.kind,
                    EdgeKind::Jump | EdgeKind::Return | EdgeKind::Success | EdgeKind::Real
                )
            {
                return None;
            }
            enqueue(edge.target?, state)?;
        } else if !edges
            .iter()
            .any(|edge| matches!(edge.kind, EdgeKind::Unwind | EdgeKind::UnwindExit(_)))
        {
            return None;
        }
        Some(())
    }
}

fn switch_successors<'a>(
    edges: &[Edge<'a>],
    local: Option<&'a str>,
    mut state: State<'a>,
    mut enqueue: impl FnMut(u32, State<'a>) -> Option<()>,
) -> Option<()> {
    let (default, cases) = edges.split_last()?;
    if default.kind != EdgeKind::Otherwise
        || cases
            .iter()
            .any(|edge| !matches!(edge.kind, EdgeKind::Case(_)) || edge.target.is_none())
    {
        return None;
    }
    let default = default.target?;
    let Some(local) = local else {
        for edge in cases {
            enqueue(edge.target?, state.clone())?;
        }
        return enqueue(default, state);
    };
    let known = state.get(local);
    if let Some(Fact::Equal(value)) = known {
        let target = cases
            .iter()
            .find(|edge| edge.kind == EdgeKind::Case(value))
            .and_then(|edge| edge.target);
        return enqueue(target.unwrap_or(default), state);
    }
    let mut excluded = match known {
        Some(Fact::Excludes(values)) => values.clone(),
        _ => Vec::new(),
    };
    for edge in cases {
        let EdgeKind::Case(case) = edge.kind else {
            return None;
        };
        if let Err(index) = excluded.binary_search(&case) {
            excluded.insert(index, case);
            let mut branch = state.clone();
            branch.insert(local, Fact::Equal(case));
            enqueue(edge.target?, branch)?;
        }
    }
    state.insert(local, Fact::Excludes(excluded));
    enqueue(default, state)
}

fn scalar(value: &str) -> Option<&str> {
    match value.strip_prefix("const ")? {
        "true" => Some("1"),
        "false" => Some("0"),
        value => {
            let (digits, _) = value.split_once('_')?;
            (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits)
        }
    }
}

fn scalar_place(operand: &str) -> Option<&str> {
    let local = operand
        .strip_prefix("copy ")
        .or_else(|| operand.strip_prefix("move "))?;
    is_local(local).then_some(local)
}

fn is_local(place: &str) -> bool {
    place
        .strip_prefix('_')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
}
