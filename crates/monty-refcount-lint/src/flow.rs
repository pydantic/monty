use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
};

use super::{Block, BodyView, EdgeKind, Mir, Statement, StatementKind, types::is_local};

/// Normal control-flow edges, retaining repeated switch targets. Unknown edges preclude a proof.
#[derive(Default)]
pub(super) struct NormalGraph<'m, 'a> {
    layout: &'m [Block],
    blocks: HashMap<u32, (usize, &'m [Statement<'a>])>,
    pub(super) predecessors: HashMap<u32, Vec<u32>>,
    pub(super) successors: HashMap<u32, Vec<u32>>,
}

impl<'m, 'a> NormalGraph<'m, 'a> {
    pub(super) fn new(view: BodyView<'m, 'a>) -> Option<Self> {
        let mut graph = Self {
            layout: view.blocks(),
            ..Self::default()
        };
        for (index, block) in view.blocks().iter().enumerate().filter(|(_, block)| !block.cleanup) {
            let rows = view.mir.rows(block);
            let targets = normal_targets(view.mir, &rows.last()?.kind)?;
            for target in &targets {
                graph.predecessors.entry(*target).or_default().push(block.number);
            }
            graph.successors.insert(block.number, targets);
            if graph.blocks.insert(block.number, (index, rows)).is_some() {
                return None;
            }
        }
        (graph.blocks.contains_key(&0)
            && graph
                .predecessors
                .keys()
                .all(|target| graph.blocks.contains_key(target)))
        .then_some(graph)
    }

    pub(super) fn rows(&self, label: u32) -> Option<&'m [Statement<'a>]> {
        Some(self.blocks.get(&label)?.1)
    }

    pub(super) fn index(&self, label: u32) -> Option<usize> {
        Some(self.blocks.get(&label)?.0)
    }

    pub(super) fn blocks(&self) -> impl Iterator<Item = (u32, &'m [Statement<'a>])> {
        self.blocks.iter().map(|(&label, &(_, rows))| (label, rows))
    }

    /// Entry states on reachable normal paths. `join` returns whether a successor needs revisiting.
    pub(super) fn forward<S: Clone>(
        &self,
        entry: S,
        mut step: impl FnMut(usize, &mut S),
        edge: impl Fn(usize, usize, &S) -> Option<S>,
        join: impl Fn(&mut S, &S) -> bool,
    ) -> Vec<Option<S>> {
        let start = self.blocks[&0].0;
        let mut inputs = vec![None; self.layout.len()];
        inputs[start] = Some(entry);
        let mut pending = VecDeque::from([start]);
        let mut queued = vec![false; self.layout.len()];
        while let Some(i) = pending.pop_front() {
            queued[i] = false;
            let mut outgoing = inputs[i].clone().expect("queued input");
            step(i, &mut outgoing);
            for (n, target) in self.successors[&self.layout[i].number].iter().enumerate() {
                let refined = edge(i, n, &outgoing);
                let outgoing = refined.as_ref().unwrap_or(&outgoing);
                let j = self.blocks[target].0;
                let changed = if let Some(input) = &mut inputs[j] {
                    join(input, outgoing)
                } else {
                    inputs[j] = Some(outgoing.clone());
                    true
                };
                if changed && !queued[j] {
                    queued[j] = true;
                    pending.push_back(j);
                }
            }
        }
        inputs
    }

    pub(super) fn only_predecessor(&self, label: u32) -> Option<u32> {
        let (first, rest) = self.predecessors.get(&label)?.split_first()?;
        rest.iter().all(|other| other == first).then_some(*first)
    }
}

pub(super) fn live_at_entry<'a>(
    graph: &NormalGraph<'_, 'a>,
    blocks: &[Block],
    observe_return: bool,
) -> Option<Vec<HashSet<&'a str>>> {
    let mut live = vec![HashSet::new(); blocks.len()];
    let mut definitions = vec![HashSet::new(); blocks.len()];
    let mut pending = VecDeque::new();
    for (index, block) in blocks.iter().enumerate().rev().filter(|(_, block)| !block.cleanup) {
        let statements = graph.rows(block.number)?;
        let tail = statements.last()?;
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
        for label in graph.predecessors.get(&blocks[index].number).into_iter().flatten() {
            let predecessor = graph.index(*label)?;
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

/// Normal CFG successors, or `None` if the terminator shape is unsupported.
pub(super) fn normal_targets(mir: &Mir<'_>, terminator: &StatementKind<'_>) -> Option<Vec<u32>> {
    let (operation, edges) = match terminator {
        StatementKind::Exit => return Some(Vec::new()),
        StatementKind::Terminator { operation, edges, .. } => (*operation, mir.edges.get(edges.clone())?),
        _ => return None,
    };
    if operation.starts_with("switchInt(") && operation.ends_with(')') {
        let (default, cases) = edges.split_last()?;
        if default.kind == EdgeKind::Otherwise && cases.iter().all(|edge| matches!(edge.kind, EdgeKind::Case(_))) {
            edges.iter().map(|edge| edge.target).collect()
        } else {
            None
        }
    } else {
        let mut normal = edges.iter().filter(|edge| {
            !matches!(
                edge.kind,
                EdgeKind::Unwind | EdgeKind::UnwindExit(_) | EdgeKind::Imaginary
            )
        });
        match (normal.next(), normal.next()) {
            (Some(edge), None)
                if matches!(
                    edge.kind,
                    EdgeKind::Jump | EdgeKind::Return | EdgeKind::Success | EdgeKind::Real
                ) =>
            {
                Some(vec![edge.target?])
            }
            (None, None)
                if edges
                    .iter()
                    .any(|edge| matches!(edge.kind, EdgeKind::Unwind | EdgeKind::UnwindExit(_))) =>
            {
                Some(Vec::new())
            }
            _ => None,
        }
    }
}
