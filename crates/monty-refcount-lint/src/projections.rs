use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::{Captures, Regex};

use super::{
    Body, Call, EdgeKind, Mir, Operand, OperandKind, Statement, StatementKind,
    flow::{local_mentions, normal_targets},
    places::{Facts, forget_place, place_path},
    storage::{Effect, has_exposing_raw_pointers, local_lend},
    types::{Locals, is_local, regex},
};

static DEREF: LazyLock<Regex> = LazyLock::new(|| regex(r"\(\*(_\d+)\)"));
static VEC_INDEX: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<(?:std::vec::)?Vec<(.+)> as (?:std::ops::)?(?:Index|IndexMut)<usize>>::index(?:_mut)?\z")
});
static INDEX_SUM: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\AAddWithOverflow\((copy _\d+|const \d+_usize), (copy _\d+|const \d+_usize)\);\z"));
static INDEX_SUM_VALUE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:move|copy) \((_\d+)\.0: usize\);\z"));
static INDEX_CONST: LazyLock<Regex> = LazyLock::new(|| regex(r"\A\d+_usize\z"));
static DIRECT_BORROW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A&(?:mut )?\(\*(_\d+)\);\z"));
static ASYNC_TYPE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:asyncio::)?(?:TaskFuture|ExternalFuture|WaitFuture|GatherFuture)\z"));
static HEAP_GET: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:heap::)?HeapRead(?:Mut)?::<'_, (?:asyncio::)?(?:TaskFuture|ExternalFuture|WaitFuture|GatherFuture)>::get(?:_mut)?\z",
    )
});
static HEAP_DEREF: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<(?:heap::)?Heap(?:ObjectRead|ReadMut)<[^,]+, (?:asyncio::)?(?:TaskFuture|ExternalFuture|WaitFuture|GatherFuture)> as (?:std::ops::)?Deref>::deref\z",
    )
});
static HEAP_TYPE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A&?(?:heap::)?Heap(?:ObjectRead|ReadMut|Read)<[^,]+, (?:asyncio::)?(?:TaskFuture|ExternalFuture|WaitFuture|GatherFuture)>\z",
    )
});
static NON_MUTATING: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:value::Value::clone_with_heap::<(?:heap::)?HeapReader<'_>>|<RunError as Clone>::clone|<TaskId as std::default::Default>::default|heap_traits::DropGuard::<.+>::(?:into_parts|into_inner))\z",
    )
});

type Dependencies = HashMap<String, (String, HashSet<String>)>;
type Blocks = Vec<(u32, Vec<(usize, String)>)>;

#[derive(Default)]
pub(super) struct Projections {
    pub(super) indexed: Dependencies,
    pub(super) payload: Option<(String, String)>,
}

pub(super) struct Normalized {
    pub(super) text: String,
    pub(super) prefix: usize,
    pub(super) projections: Projections,
}

/// Reconstruct the analyzed MIR body only when alias normalization changes it.
pub(super) fn normalize(mir: &Mir<'_>, body: &Body<'_>, locals: &Locals<'_>) -> Option<Normalized> {
    let blocks: Vec<_> = mir.blocks[body.blocks.clone()]
        .iter()
        .filter(|block| !block.cleanup)
        .collect();
    let (uses, projected) = counts(
        blocks
            .iter()
            .flat_map(|block| &mir.statements[block.statements.clone()])
            .map(|statement| statement.text),
    );
    let mut replacements = HashMap::new();
    let mut synthetic = Vec::new();
    let mut projections = Projections::default();
    if !has_raw_local(locals) {
        collapse_projected_reborrows(mir, body, &uses, &projected, &mut replacements);
    }
    let indexes = blocks.iter().any(|block| {
        mir.statements[block.statements.clone()]
            .last()
            .is_some_and(|tail| tail.text.contains(" as Index") || tail.text.contains(" as std::ops::Index"))
    }) && !has_exposing_raw_pointers(mir, &blocks, locals);
    let payloads = !has_raw_local(locals) && locals.values().any(|ty| ASYNC_TYPE.is_match(unborrow(ty)));
    if replacements.is_empty() && !indexes && !payloads {
        return None;
    }
    let mut lines: Blocks = blocks
        .iter()
        .map(|block| {
            (
                block.number,
                mir.statements[block.statements.clone()]
                    .iter()
                    .map(|line| {
                        (
                            line.line,
                            replacements
                                .get(&line.line)
                                .cloned()
                                .unwrap_or_else(|| line.text.to_owned()),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    if indexes {
        canonical_index_projections(mir, body, locals, &mut lines, &mut synthetic, &mut projections);
    }
    if payloads {
        canonical_heap_payload(mir, body, locals, &mut lines, &mut synthetic, &mut projections);
    }
    if replacements.is_empty() && synthetic.is_empty() {
        return None;
    }
    let mut source = vec![String::new(); body.lines.len()];
    let offset = body.lines.start;
    body.header.clone_into(&mut source[0]);
    for local in &mir.locals[body.locals.clone()] {
        source[local.line - offset] = format!("    let mut {}: {};", local.name, local.ty);
    }
    for block in &mir.blocks[body.blocks.clone()] {
        source[block.lines.start - offset] = if block.cleanup {
            format!("    bb{} (cleanup): {{", block.number)
        } else {
            format!("    bb{}: {{", block.number)
        };
        "    }".clone_into(&mut source[block.lines.end - 1 - offset]);
        if block.cleanup {
            for statement in &mir.statements[block.statements.clone()] {
                source[statement.line - offset] = format!("        {}", statement.text);
            }
        }
    }
    for (_, statements) in lines {
        for (line, text) in statements {
            if !text.is_empty() {
                source[line - offset] = format!("        {text}");
            }
        }
    }
    "}".clone_into(source.last_mut()?);
    let prefix = synthetic.len();
    source.splice(
        1..1,
        synthetic
            .into_iter()
            .map(|(local, ty)| format!("    let mut {local}: {ty};")),
    );
    Some(Normalized {
        text: source.join("\n"),
        prefix,
        projections,
    })
}

fn collapse_projected_reborrows(
    mir: &Mir<'_>,
    body: &Body<'_>,
    counts: &HashMap<&str, usize>,
    projected: &HashMap<&str, usize>,
    replacements: &mut HashMap<usize, String>,
) {
    let statements = || {
        mir.blocks[body.blocks.clone()]
            .iter()
            .filter(|block| !block.cleanup)
            .flat_map(|block| &mir.statements[block.statements.clone()])
    };
    let mut definitions: HashMap<_, Vec<_>> = HashMap::new();
    for row in statements() {
        if let Some((local, _, place)) = local_lend(row.text)
            && !place.contains('[')
            && place_path(place).is_some()
        {
            definitions.entry(local).or_default().push(place);
        }
    }
    let aliases: HashMap<_, _> = definitions
        .iter()
        .filter_map(|(&local, places)| {
            let [place] = places.as_slice() else {
                return None;
            };
            (projected
                .get(local)
                .is_some_and(|count| counts.get(local) == Some(&(count + 1)))
                && !local_mentions(place).any(|source| definitions.contains_key(source)))
            .then_some((local, *place))
        })
        .collect();
    if aliases.is_empty() {
        return;
    }
    for row in statements() {
        if local_lend(row.text).is_some_and(|(local, _, _)| aliases.contains_key(local)) {
            replacements.insert(row.line, String::new());
        } else if let Cow::Owned(line) = DEREF.replace_all(row.text, |captures: &Captures<'_>| {
            aliases.get(&captures[1]).copied().unwrap_or(&captures[0]).to_owned()
        }) {
            replacements.insert(row.line, line);
        }
    }
}

fn canonical_index_projections(
    mir: &Mir<'_>,
    body: &Body<'_>,
    locals: &Locals<'_>,
    blocks: &mut Blocks,
    synthetic: &mut Vec<(String, String)>,
    info: &mut Projections,
) {
    let statements = || {
        blocks
            .iter()
            .flat_map(|(_, block)| block.iter().map(|(_, row)| row.as_str()))
    };
    let (uses, projected) = counts(statements());
    let defs = definitions(statements());
    let lent: HashSet<_> = statements()
        .filter_map(local_lend)
        .filter_map(|(_, mutable, place)| (mutable && is_local(place)).then_some(place))
        .collect();
    let mut predecessors: HashMap<_, Vec<_>> = HashMap::new();
    let mut successors = HashMap::new();
    let original: HashMap<_, _> = mir.blocks[body.blocks.clone()]
        .iter()
        .filter(|block| !block.cleanup)
        .filter_map(|block| {
            mir.statements[block.statements.clone()]
                .last()
                .map(|tail| (block.number, tail))
        })
        .collect();
    for (&label, tail) in &original {
        let Some(next) = normal_targets(mir, &tail.kind) else {
            return;
        };
        for target in &next {
            predecessors.entry(*target).or_default().push(label);
        }
        successors.insert(label, next);
    }
    let by_label: HashMap<_, _> = blocks.iter().map(|(label, rows)| (*label, rows)).collect();
    let mut groups: HashMap<_, Vec<_>> = HashMap::new();
    for (label, _) in blocks.iter() {
        let Some(tail) = original.get(label) else {
            continue;
        };
        let Some(call) = call(mir, tail) else {
            continue;
        };
        let Some(method) = VEC_INDEX.captures(call.callee) else {
            continue;
        };
        let dest = call.destination;
        if projected
            .get(dest)
            .is_none_or(|count| uses.get(dest) != Some(&(count + 1)))
            || defs.get(dest).map(Vec::len) != Some(1)
        {
            continue;
        }
        let [receiver, offset] = &mir.operands[call.operands.clone()] else {
            continue;
        };
        let Some(mut base) = operand_local(receiver) else {
            continue;
        };
        let index = if offset.kind == OperandKind::Constant && INDEX_CONST.is_match(offset.text) {
            format!("const {}", offset.text)
        } else if let Some(local) = operand_local(offset) {
            symbolic_index(local, *label, &defs, &by_label, &predecessors)
                .or_else(|| (locals.get(local) == Some(&"usize")).then(|| local.to_owned()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if index.is_empty() {
            continue;
        }
        let mut source = None;
        if uses.get(base) == Some(&2)
            && let Some([rhs]) = defs.get(base).map(Vec::as_slice)
            && let Some(borrow) = DIRECT_BORROW.captures(rhs)
        {
            source = Some(format!("{base} = {rhs}"));
            base = borrow.get(1).expect("origin").as_str();
        }
        let deps: HashSet<_> = local_mentions(&index).collect();
        if defs.contains_key(base)
            || locals.get(base).copied() != Some(format!("&mut std::vec::Vec<{}>", &method[1]).as_str())
            || !deps.is_disjoint(&lent)
            || !index_stays_current(dest, *label, &deps, &by_label, &successors)
        {
            continue;
        }
        let Some(target) = return_target(mir, tail) else {
            continue;
        };
        groups
            .entry((base.to_owned(), index, method[1].to_owned()))
            .or_default()
            .push((dest.to_owned(), *label, target, source));
    }
    let mut aliases = HashMap::new();
    let mut calls = HashMap::new();
    let mut reborrows = HashSet::new();
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(_, accesses)| accesses.first().map(|(_, label, _, _)| *label));
    for ((base, key, element), accesses) in groups {
        if accesses.len() < 2 {
            continue;
        }
        let local = next_local(locals, synthetic);
        synthetic.push((local.clone(), format!("&mut {element}")));
        info.indexed
            .insert(local.clone(), (base, local_mentions(&key).map(str::to_owned).collect()));
        for (alias, label, target, source) in accesses {
            aliases.insert(alias, local.clone());
            calls.insert(label, format!("goto -> bb{target};"));
            reborrows.extend(source);
        }
    }
    for (label, rows) in blocks {
        if let Some(line) = calls.get(label)
            && let Some((_, tail)) = rows.last_mut()
        {
            tail.clone_from(line);
        }
        for (_, line) in rows {
            if reborrows.contains(line) {
                line.clear();
            } else {
                substitute(line, &aliases);
            }
        }
    }
}

fn symbolic_index(
    local: &str,
    label: u32,
    defs: &HashMap<&str, Vec<&str>>,
    blocks: &HashMap<u32, &Vec<(usize, String)>>,
    predecessors: &HashMap<u32, Vec<u32>>,
) -> Option<String> {
    let [projection] = defs.get(local)?.as_slice() else {
        return None;
    };
    let projected = INDEX_SUM_VALUE.captures(projection)?;
    let source = &projected[1];
    let [sum] = defs.get(source)?.as_slice() else {
        return None;
    };
    let [previous] = predecessors.get(&label)?.as_slice() else {
        return None;
    };
    let [.., (_, add), (_, assertion)] = blocks.get(previous)?.as_slice() else {
        return None;
    };
    let [.., (_, copy), _] = blocks.get(&label)?.as_slice() else {
        return None;
    };
    if *add != format!("{source} = {sum}")
        || !assertion.starts_with(&format!("assert(!move ({source}.1: bool),"))
        || *copy != format!("{local} = {projection}")
    {
        return None;
    }
    let total = INDEX_SUM.captures(sum)?;
    Some(format!("{} + {}", &total[1], &total[2]))
}

fn index_stays_current(
    reference: &str,
    call: u32,
    deps: &HashSet<&str>,
    blocks: &HashMap<u32, &Vec<(usize, String)>>,
    successors: &HashMap<u32, Vec<u32>>,
) -> bool {
    let projection = format!("(*{reference})");
    let mut pending: Vec<_> = successors
        .get(&call)
        .into_iter()
        .flatten()
        .map(|&label| (label, false))
        .collect();
    let mut visited = HashSet::new();
    while let Some((label, mut changed)) = pending.pop() {
        if !visited.insert((label, changed)) {
            continue;
        }
        let Some(rows) = blocks.get(&label) else {
            continue;
        };
        for (_, line) in *rows {
            if changed && line.contains(&projection) {
                return false;
            }
            if deps.contains(
                line.split_once(" = ")
                    .map_or(line.as_str(), |(destination, _)| destination),
            ) {
                changed = true;
            }
        }
        if label != call {
            pending.extend(
                successors
                    .get(&label)
                    .into_iter()
                    .flatten()
                    .map(|&target| (target, changed)),
            );
        }
    }
    true
}

fn canonical_heap_payload(
    mir: &Mir<'_>,
    body: &Body<'_>,
    locals: &Locals<'_>,
    blocks: &mut Blocks,
    synthetic: &mut Vec<(String, String)>,
    info: &mut Projections,
) {
    let statements = || {
        blocks
            .iter()
            .flat_map(|(_, block)| block.iter().map(|(_, row)| row.as_str()))
    };
    let (counts, projections) = counts(statements());
    let definitions = definitions(statements());
    let calls: HashMap<_, _> = mir.blocks[body.blocks.clone()]
        .iter()
        .filter(|block| !block.cleanup)
        .filter_map(|block| call(mir, mir.statements[block.statements.clone()].last()?))
        .filter(|call| HEAP_DEREF.is_match(call.callee) || HEAP_GET.is_match(call.callee))
        .map(|call| (call.destination, call))
        .collect();
    let mut payloads = HashMap::new();
    for (&local, assignments) in &definitions {
        let [assignment] = assignments.as_slice() else {
            continue;
        };
        let Some(call) = calls
            .get(local)
            .filter(|call| HEAP_GET.is_match(call.callee) && assignment.starts_with(call.callee))
        else {
            continue;
        };
        let [owner, _] = &mir.operands[call.operands.clone()] else {
            return;
        };
        let Some(root) = operand_local(owner)
            .and_then(|owner| capability(mir, locals, owner, &definitions, &calls, &mut HashSet::new()))
        else {
            return;
        };
        payloads.insert(local, root);
    }
    if payloads.len() < 2
        || payloads.values().collect::<HashSet<_>>().len() != 1
        || payloads
            .keys()
            .any(|local| counts.get(local).copied().unwrap_or(0) != projections.get(local).copied().unwrap_or(0) + 1)
    {
        return;
    }
    let types: HashSet<_> = payloads
        .keys()
        .map(|local| unborrow(locals.get(local).copied().unwrap_or_default()))
        .collect();
    let Some(ty) = types
        .iter()
        .copied()
        .next()
        .filter(|ty| types.len() == 1 && ASYNC_TYPE.is_match(ty))
    else {
        return;
    };
    let local = next_local(locals, synthetic);
    let Some(root) = payloads.values().next() else {
        return;
    };
    info.payload = Some((local.clone(), (*root).to_owned()));
    synthetic.push((local.clone(), format!("&mut {ty}")));
    let aliases: HashMap<_, _> = payloads
        .keys()
        .map(|name| ((*name).to_owned(), local.clone()))
        .collect();
    for (_, rows) in blocks {
        for (_, line) in rows {
            substitute(line, &aliases);
        }
    }
}

fn capability<'a>(
    mir: &Mir<'a>,
    locals: &Locals<'a>,
    local: &'a str,
    defs: &HashMap<&str, Vec<&'a str>>,
    calls: &HashMap<&str, &Call<'a>>,
    seen: &mut HashSet<&'a str>,
) -> Option<&'a str> {
    if !seen.insert(local) || !HEAP_TYPE.is_match(locals.get(local).copied().unwrap_or_default()) {
        return None;
    }
    match defs.get(local).map(Vec::as_slice) {
        None | Some([]) => Some(local),
        Some([rhs]) => {
            if let Some(original) = rhs
                .strip_prefix('&')
                .and_then(|rhs| rhs.strip_suffix(';'))
                .filter(|original| is_local(original))
            {
                capability(mir, locals, original, defs, calls, seen)
            } else if let Some(call) = calls
                .get(local)
                .filter(|call| HEAP_DEREF.is_match(call.callee) && rhs.starts_with(call.callee))
            {
                let [operand] = &mir.operands[call.operands.clone()] else {
                    return None;
                };
                capability(mir, locals, operand_local(operand)?, defs, calls, seen)
            } else {
                Some(local)
            }
        }
        _ => None,
    }
}

pub(super) fn invalidate_index_projections(
    statement: &Statement<'_>,
    facts: &mut Facts,
    info: &Projections,
    terminator: bool,
) {
    if facts.is_empty() || info.indexed.is_empty() {
        return;
    }
    let assignment = statement.text.split_once(" = ").map(|(destination, _)| destination);
    let mut used: HashSet<_> = local_mentions(statement.text).collect();
    let mut writes: HashSet<_> = assignment.into_iter().flat_map(local_mentions).collect();
    if let Some((_, true, place)) = local_lend(statement.text) {
        writes.extend(local_mentions(place));
    }
    if terminator && matches!(statement.kind, StatementKind::Terminator { call: Some(_), .. }) {
        writes.extend(&used);
    }
    let bases: HashSet<_> = writes
        .iter()
        .filter_map(|root| info.indexed.get(*root).map(|(base, _)| base.as_str()))
        .collect();
    if terminator
        && let StatementKind::Terminator { operation, .. } = statement.kind
        && let Some(place) = operation
            .strip_prefix("drop(")
            .and_then(|value| value.strip_suffix(')'))
    {
        for local in local_mentions(place) {
            used.remove(local);
        }
    }
    for (root, (base, dependencies)) in &info.indexed {
        if bases.contains(base.as_str())
            || used.contains(base.as_str())
            || assignment.is_some_and(|place| dependencies.contains(place))
        {
            forget_place(facts, root);
        }
    }
}

pub(super) fn can_change_heap_payload(
    mir: &Mir<'_>,
    statement: &Statement<'_>,
    effect: Option<&(Effect, Cow<'_, str>)>,
    payload: &str,
) -> bool {
    if matches!(statement.kind, StatementKind::Terminator { operation, .. } if operation.starts_with("drop(")) {
        return true;
    }
    if effect.is_some_and(|(operation, receiver)| {
        matches!(
            operation,
            Effect::Take | Effect::Replace | Effect::Len | Effect::IsEmpty | Effect::IsNone | Effect::IsSome
        ) && local_mentions(receiver).next() == Some(payload)
    }) {
        return false;
    }
    call(mir, statement).is_some_and(|call| {
        !HEAP_GET.is_match(call.callee) && !HEAP_DEREF.is_match(call.callee) && !NON_MUTATING.is_match(call.callee)
    })
}

fn counts<'a>(statements: impl Iterator<Item = &'a str>) -> (HashMap<&'a str, usize>, HashMap<&'a str, usize>) {
    let mut uses = HashMap::new();
    let mut projections = HashMap::new();
    for row in statements {
        for local in local_mentions(row) {
            *uses.entry(local).or_insert(0) += 1;
        }
        for projected in DEREF.captures_iter(row) {
            *projections
                .entry(projected.get(1).expect("local").as_str())
                .or_insert(0) += 1;
        }
    }
    (uses, projections)
}

fn definitions<'a>(statements: impl Iterator<Item = &'a str>) -> HashMap<&'a str, Vec<&'a str>> {
    let mut definitions: HashMap<_, Vec<_>> = HashMap::new();
    for row in statements {
        if let Some((place, rhs)) = row.split_once(" = ")
            && is_local(place)
        {
            definitions.entry(place).or_default().push(rhs);
        }
    }
    definitions
}

fn next_local(locals: &Locals<'_>, synthetic: &[(String, String)]) -> String {
    let high = locals
        .keys()
        .filter_map(|name| name.strip_prefix('_')?.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    format!("_{}", high + synthetic.len() + 1)
}

fn substitute(line: &mut String, aliases: &HashMap<String, String>) {
    if aliases.is_empty() {
        return;
    }
    if let Cow::Owned(replaced) = DEREF.replace_all(line, |captures: &Captures<'_>| {
        aliases
            .get(&captures[1])
            .map_or_else(|| captures[0].to_owned(), |alias| format!("(*{alias})"))
    }) {
        *line = replaced;
    }
}

fn has_raw_local(locals: &Locals<'_>) -> bool {
    locals
        .values()
        .any(|ty| ty.starts_with("*mut ") || ty.starts_with("*const "))
}
fn unborrow(ty: &str) -> &str {
    ty.strip_prefix("&mut ").or_else(|| ty.strip_prefix('&')).unwrap_or(ty)
}
fn operand_local<'a>(arg: &Operand<'a>) -> Option<&'a str> {
    (matches!(arg.kind, OperandKind::Move | OperandKind::Copy) && is_local(arg.text)).then_some(arg.text)
}

fn call<'a, 'm>(mir: &'m Mir<'a>, statement: &Statement<'a>) -> Option<&'m Call<'a>> {
    let StatementKind::Terminator { call: Some(index), .. } = statement.kind else {
        return None;
    };
    mir.calls.get(index)
}

fn return_target(mir: &Mir<'_>, statement: &Statement<'_>) -> Option<u32> {
    let StatementKind::Terminator { edges, .. } = &statement.kind else {
        return None;
    };
    mir.edges[edges.clone()]
        .iter()
        .find(|edge| edge.kind == EdgeKind::Return)?
        .target
}
