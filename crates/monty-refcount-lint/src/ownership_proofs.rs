use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Block, Body, BodyKind, Call, EdgeKind, Mir, OperandKind, Statement, StatementKind,
    flow::{local_mentions, normal_targets},
    ownership::switch_place,
    places::place_path,
    storage::local_lend,
    types::{Locals, is_local, option_arg, place_type, regex},
};

static TASK_DROP: LazyLock<Regex> = LazyLock::new(|| regex(r"\Ascheduler::<impl at [^>]+>::drop_with\z"));
static INTO_VALUE: LazyLock<Regex> = LazyLock::new(|| regex(r"\Avalue::<impl at [^>]+>::into_value\z"));
static ALLOCATION: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aheap::<impl at [^>]+>::(?:into_id|drop_with)\z"));
static READER_BORROW: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A_\d+ = &mut \(_1\.2: std::option::Option<heap::HeapObjectRead<'_, T>>\);\z"));
static NEXT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<(?:(?:std::vec|std::collections::vec_deque|std::array)::(?:IntoIter|Drain)<.+>|(?:std::iter::)?Rev<std::vec::(?:IntoIter|Drain)<.+>>) as (?:std::iter::)?Iterator>::next\z",
    )
});

pub(super) fn raw_heap_handoffs(
    mir: &Mir<'_>,
    body: &Body<'_>,
    blocks: &[&Block],
    locals: &Locals<'_>,
) -> HashMap<u32, &'static str> {
    let BodyKind::Function { name, .. } = body.kind else {
        return HashMap::new();
    };
    let receiver = locals.get("_1").copied().unwrap_or_default();
    let mut result = HashMap::new();
    let find = |label| {
        blocks
            .iter()
            .find(|block| block.number == label)
            .map(|block| &mir.statements[block.statements.clone()])
    };
    for block in blocks {
        let statements = &mir.statements[block.statements.clone()];
        if receiver == "TaskState" && TASK_DROP.is_match(name) {
            let [copy, heap] = statements else {
                continue;
            };
            let StatementKind::Assign {
                place,
                value: "copy ((_1 as Blocked).0: heap::HeapId)",
            } = copy.kind
            else {
                continue;
            };
            let Some(heap_call) = call(mir, heap).filter(|call| {
                call.callee == "<C as ContainsHeap>::heap_mut" && has_arguments(mir, call, &[(OperandKind::Copy, "_2")])
            }) else {
                continue;
            };
            let Some(next) = return_target(mir, heap) else {
                continue;
            };
            let Some([release]) = find(next) else {
                continue;
            };
            if blocks
                .iter()
                .filter(|block| {
                    mir.statements[block.statements.clone()].last().is_some_and(|tail| {
                        let StatementKind::Terminator { edges, .. } = &tail.kind else {
                            return false;
                        };
                        mir.edges[edges.clone()].iter().any(|edge| edge.target == Some(next))
                    })
                })
                .count()
                != 1
            {
                continue;
            }
            if call(mir, release).is_some_and(|call| {
                call.destination == "_0"
                    && call.callee == "Heap::dec_ref"
                    && has_arguments(
                        mir,
                        call,
                        &[(OperandKind::Copy, heap_call.destination), (OperandKind::Copy, place)],
                    )
            }) {
                result.insert(next, "moved:((_1 as Blocked).0: heap::HeapId)");
            }
        } else if receiver == "EitherStr" && INTO_VALUE.is_match(name) {
            let [copy, wrap, jump] = statements else {
                continue;
            };
            let StatementKind::Assign {
                place,
                value: "copy ((_1 as Heap).0: heap::HeapId)",
            } = copy.kind
            else {
                continue;
            };
            if !matches!(wrap.kind, StatementKind::Assign { place: "_0", value } if value == format!("value::Value::Ref(copy {place})"))
            {
                continue;
            }
            let StatementKind::Terminator {
                operation: "goto",
                edges,
                ..
            } = &jump.kind
            else {
                continue;
            };
            let [edge] = &mir.edges[edges.clone()] else {
                continue;
            };
            let Some([drop]) = edge.target.and_then(find) else {
                continue;
            };
            if dropped(drop) == Some("_1")
                && matches!(return_target(mir, drop).and_then(find), Some([ret]) if ret.text == "return;")
            {
                result.insert(block.number, "moved:((_1 as Heap).0: heap::HeapId)");
            }
        } else if receiver == "HeapAllocation<'_, T>" && ALLOCATION.is_match(name) {
            let released = if name.ends_with("::into_id") {
                let [lend, invoke] = statements else {
                    continue;
                };
                let Some((owner, false, "_1")) = local_lend(lend.text) else {
                    continue;
                };
                call(mir, invoke).is_some_and(|invoke| {
                    invoke.destination == "_0"
                        && invoke.callee == "HeapAllocation::<'_, T>::id"
                        && single_local_argument(mir, invoke, owner)
                }) && blocks
                    .iter()
                    .flat_map(|block| &mir.statements[block.statements.clone()])
                    .filter(|line| local_mentions(line.text).any(|local| local == "_0"))
                    .count()
                    == 1
                    && blocks
                        .iter()
                        .flat_map(|block| &mir.statements[block.statements.clone()])
                        .all(|line| {
                            !local_mentions(line.text).any(|local| local == "_1")
                                || line.line == lend.line
                                || dropped(line) == Some("_1")
                                || READER_BORROW.is_match(line.text)
                        })
            } else {
                let [.., copy, wrap, release] = statements else {
                    continue;
                };
                let StatementKind::Assign {
                    place: source,
                    value: "copy (_1.0: heap::HeapId)",
                } = copy.kind
                else {
                    continue;
                };
                let StatementKind::Assign { place: wrapper, value } = wrap.kind else {
                    continue;
                };
                (value == format!("value::Value::Ref(move {source})")
                    || value == format!("value::Value::Ref(copy {source})"))
                    && call(mir, release).is_some_and(|call| {
                        call.callee == "value::Value::drop_with::<C>"
                            && (has_arguments(mir, call, &[(OperandKind::Copy, wrapper), (OperandKind::Copy, "_2")])
                                || has_arguments(mir, call, &[(OperandKind::Move, wrapper), (OperandKind::Copy, "_2")]))
                    })
            };
            if released {
                result.insert(block.number, "released:(_1.0: heap::HeapId)");
            }
        }
    }
    result
}

pub(super) fn checked_option_overwrites(
    mir: &Mir<'_>,
    blocks: &[&Block],
    locals: &Locals<'_>,
    drops: &mut HashSet<usize>,
) {
    let mut calls = Vec::new();
    for block in blocks {
        let [.., lend, invoke] = &mir.statements[block.statements.clone()] else {
            continue;
        };
        let Some((reference, false, place)) = local_lend(lend.text) else {
            continue;
        };
        if place_path(place).is_none() {
            continue;
        }
        let ty = place_type(place, locals);
        let Some(payload) = option_arg(&ty) else {
            continue;
        };
        let Some(call) = call(mir, invoke) else {
            continue;
        };
        if locals.get(call.destination) != Some(&"bool") || !has_arguments(mir, call, &[(OperandKind::Move, reference)])
        {
            continue;
        }
        let spelling = call.callee.strip_prefix("std::option::").unwrap_or(call.callee);
        let Some(method @ ("is_none" | "is_some")) = spelling.strip_prefix(&format!("Option::<{payload}>::")) else {
            continue;
        };
        if let Some(target) = return_target(mir, invoke) {
            calls.push((block.number, target, call.destination, method == "is_none", place));
        }
    }
    if calls.is_empty() {
        return;
    }
    let Some(graph) = Graph::new(mir, blocks) else {
        return;
    };
    for (label, branch, test, empty, place) in calls {
        if branch == 0 || !graph.single_previous(branch, label) {
            continue;
        }
        let Some([switch]) = graph.blocks.get(&branch).copied() else {
            continue;
        };
        let StatementKind::Terminator { operation, edges, .. } = &switch.kind else {
            continue;
        };
        if switch_place(operation) != Some(test) {
            continue;
        }
        let edges = &mir.edges[edges.clone()];
        let target = |value: &str| {
            edges
                .iter()
                .find(|edge| edge.kind == EdgeKind::Case(value))
                .or_else(|| edges.iter().find(|edge| edge.kind == EdgeKind::Otherwise))
                .and_then(|edge| edge.target)
        };
        let Some(mut current) = target(if empty { "1" } else { "0" }) else {
            continue;
        };
        if Some(current) == target(if empty { "0" } else { "1" }) {
            continue;
        }
        let used: HashSet<_> = local_mentions(place).collect();
        let mut visited = HashSet::from([0, label, branch]);
        let mut previous = branch;
        while visited.insert(current) && graph.single_previous(current, previous) {
            let Some((tail, statements)) = graph.blocks.get(&current).and_then(|block| block.split_last()) else {
                break;
            };
            if !statements.iter().all(|statement| matches!(statement.kind, StatementKind::Assign { place, value }
                if is_local(place) && !used.contains(place) && (!value.contains("move ") || !local_mentions(value).any(|place| used.contains(place))))) { break; }
            if dropped(tail) == Some(place) {
                drops.insert(tail.line);
                break;
            }
            let Some([next]) = graph.successors.get(&current).map(Vec::as_slice) else {
                break;
            };
            if !tail.text.starts_with("goto ->") && !tail.text.starts_with("assert(") {
                break;
            }
            previous = current;
            current = *next;
        }
    }
}

pub(super) fn exhausted_iterator_drops(mir: &Mir<'_>, blocks: &[&Block], drops: &mut HashSet<usize>) {
    let Some(graph) = Graph::new(mir, blocks) else {
        return;
    };
    for (&label, statements) in &graph.blocks {
        let [tag, switch] = *statements else {
            continue;
        };
        let StatementKind::Assign { place, value } = tag.kind else {
            continue;
        };
        if !is_local(place) {
            continue;
        }
        let Some(result) = value
            .strip_prefix("discriminant(")
            .and_then(|stage| stage.strip_suffix(')'))
        else {
            continue;
        };
        let StatementKind::Terminator { operation, edges, .. } = &switch.kind else {
            continue;
        };
        if switch_place(operation) != Some(place) {
            continue;
        }
        let Some((first, rest)) = mir.edges[edges.clone()].split_first() else {
            continue;
        };
        let Some(target) = first.target.filter(|target| *target != 0) else {
            continue;
        };
        if first.kind != EdgeKind::Case("0")
            || rest.iter().any(|edge| edge.target == Some(target))
            || !graph.single_previous(target, label)
        {
            continue;
        }
        let Some([drop]) = graph.blocks.get(&target).copied() else {
            continue;
        };
        let Some(owner) = dropped(drop).filter(|owner| is_local(owner)) else {
            continue;
        };
        let Some(previous) = graph
            .predecessors
            .get(&label)
            .filter(|previous| label != 0 && previous.len() == 1)
            .and_then(|rows| rows.iter().next())
        else {
            continue;
        };
        let Some([.., borrow, invoke]) = graph.blocks.get(previous).copied() else {
            continue;
        };
        let Some((reference, true, source)) = local_lend(borrow.text) else {
            continue;
        };
        if source != owner {
            continue;
        }
        if call(mir, invoke).is_some_and(|call| {
            call.destination == result && NEXT.is_match(call.callee) && single_local_argument(mir, call, reference)
        }) {
            drops.insert(drop.line);
        }
    }
}

struct Graph<'a, 'm> {
    blocks: HashMap<u32, &'m [Statement<'a>]>,
    predecessors: HashMap<u32, HashSet<u32>>,
    successors: HashMap<u32, Vec<u32>>,
}

impl<'a, 'm> Graph<'a, 'm> {
    fn new(mir: &'m Mir<'a>, blocks: &[&Block]) -> Option<Self> {
        let mut graph = Self {
            blocks: HashMap::new(),
            predecessors: HashMap::new(),
            successors: HashMap::new(),
        };
        for block in blocks {
            let statements = &mir.statements[block.statements.clone()];
            let targets = normal_targets(mir, &statements.last()?.kind)?;
            for target in &targets {
                graph.predecessors.entry(*target).or_default().insert(block.number);
            }
            graph.successors.insert(block.number, targets);
            graph.blocks.insert(block.number, statements);
        }
        Some(graph)
    }

    fn single_previous(&self, target: u32, source: u32) -> bool {
        self.predecessors
            .get(&target)
            .is_some_and(|predecessors| predecessors.len() == 1 && predecessors.contains(&source))
    }
}

fn call<'a, 'm>(mir: &'m Mir<'a>, statement: &Statement<'a>) -> Option<&'m Call<'a>> {
    let StatementKind::Terminator { call: Some(index), .. } = statement.kind else {
        return None;
    };
    mir.calls.get(index)
}

fn dropped<'a>(statement: &Statement<'a>) -> Option<&'a str> {
    let StatementKind::Terminator { operation, .. } = statement.kind else {
        return None;
    };
    operation.strip_prefix("drop(")?.strip_suffix(')')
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

fn has_arguments(mir: &Mir<'_>, call: &Call<'_>, args: &[(OperandKind, &str)]) -> bool {
    mir.operands[call.operands.clone()]
        .iter()
        .map(|arg| (arg.kind, arg.text))
        .eq(args.iter().copied())
}

fn single_local_argument(mir: &Mir<'_>, call: &Call<'_>, place: &str) -> bool {
    matches!(&mir.operands[call.operands.clone()], [arg] if matches!(arg.kind, OperandKind::Move | OperandKind::Copy) && arg.text == place)
}
