use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
};

use super::{Block, EdgeKind, Mir, Statement, StatementKind, types::is_local};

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
        for target in normal_targets(mir, &tail.kind)? {
            predecessors[*offsets.get(&target)?].push(index);
        }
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
