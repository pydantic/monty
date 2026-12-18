use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    BodyKind, BodyView, Call, EdgeKind, Mir, OperandKind, Statement, StatementKind,
    flow::{NormalGraph, local_mentions},
    ownership::switch_place,
    places::place_path,
    storage::local_lend,
    syntax::copied_local,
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
    view: BodyView<'_, '_>,
    graph: &NormalGraph<'_, '_>,
    locals: &Locals<'_>,
) -> HashMap<u32, &'static str> {
    let mir = view.mir;
    let BodyKind::Function { name, .. } = view.body.kind else {
        return HashMap::new();
    };
    let receiver = locals.get("_1").copied().unwrap_or_default();
    let mut result = HashMap::new();
    let find = |label| graph.rows(label);
    for (label, statements) in graph.blocks() {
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
            let Some(heap_call) = mir.call(heap).filter(|call| {
                call.callee == "<C as ContainsHeap>::heap_mut" && has_arguments(mir, call, &[(OperandKind::Copy, "_2")])
            }) else {
                continue;
            };
            let Some(next) = mir.return_target(heap) else {
                continue;
            };
            let Some([release]) = find(next) else {
                continue;
            };
            if view
                .normal_blocks()
                .filter(|block| {
                    mir.rows(block).last().is_some_and(|tail| {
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
            if mir.call(release).is_some_and(|call| {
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
            if drop.dropped() == Some("_1")
                && matches!(mir.return_target(drop).and_then(find), Some([ret]) if ret.text == "return;")
            {
                result.insert(label, "moved:((_1 as Heap).0: heap::HeapId)");
            }
        } else if receiver == "HeapAllocation<'_, T>" && ALLOCATION.is_match(name) {
            let released = if name.ends_with("::into_id") {
                let [lend, invoke] = statements else {
                    continue;
                };
                let Some((owner, false, "_1")) = local_lend(lend.text) else {
                    continue;
                };
                mir.call(invoke).is_some_and(|invoke| {
                    invoke.destination == "_0"
                        && invoke.callee == "HeapAllocation::<'_, T>::id"
                        && single_local_argument(mir, invoke, owner)
                }) && view
                    .normal_statements()
                    .filter(|line| local_mentions(line.text).any(|local| local == "_0"))
                    .count()
                    == 1
                    && view.normal_statements().all(|line| {
                        !local_mentions(line.text).any(|local| local == "_1")
                            || line.line == lend.line
                            || line.dropped() == Some("_1")
                            || READER_BORROW.is_match(line.text)
                    })
            } else {
                released_heap_field(mir, statements) == Some("(_1.0: heap::HeapId)")
            };
            if released {
                result.insert(label, "released:(_1.0: heap::HeapId)");
            }
        }
    }
    result
}

/// Identify the `HeapId` field released by `dec_ref` or through a `Value::Ref` wrapper.
/// The caller must separately prove that the field is owned.
pub(super) fn released_heap_field<'a>(mir: &Mir<'a>, rows: &[Statement<'a>]) -> Option<&'a str> {
    let (release, setup) = rows.split_last()?;
    mir.return_target(release)?;
    let call = mir.call(release)?;
    let [first, second] = mir.arguments(call) else {
        return None;
    };
    let field = if call.callee.starts_with("value::Value::drop_with::<") {
        let (wrap, copies) = setup.split_last()?;
        let StatementKind::Assign { place: wrapper, value } = wrap.kind else {
            return None;
        };
        if first.local() != Some(wrapper) {
            return None;
        }
        let id = copied_local(value.strip_prefix("value::Value::Ref(")?.strip_suffix(')')?)?;
        copied_field(copies.last()?, id)?
    } else if matches!(call.callee, "Heap::dec_ref" | "heap::Heap::dec_ref")
        || call
            .callee
            .strip_prefix('<')
            .and_then(|callee| callee.rsplit_once(" as "))
            .is_some_and(|(_, method)| {
                matches!(method, "ContainsHeap>::dec_ref" | "heap_traits::ContainsHeap>::dec_ref")
            })
    {
        match second.kind {
            OperandKind::Copy | OperandKind::Move if is_local(second.text) => copied_field(setup.last()?, second.text)?,
            OperandKind::Copy | OperandKind::Move => second.text,
            _ => return None,
        }
    } else {
        return None;
    };
    (field.ends_with(": heap::HeapId)") && place_path(field).is_some()).then_some(field)
}

/// Resolve a local copied directly from a field in the preceding MIR statement.
fn copied_field<'a>(row: &Statement<'a>, local: &str) -> Option<&'a str> {
    let StatementKind::Assign { place, value } = row.kind else {
        return None;
    };
    (place == local).then_some(())?;
    value.strip_prefix("copy ")
}

pub(super) fn checked_option_overwrites(
    mir: &Mir<'_>,
    graph: &NormalGraph<'_, '_>,
    locals: &Locals<'_>,
    drops: &mut HashSet<usize>,
) {
    let mut calls = Vec::new();
    for (label, rows) in graph.blocks() {
        let [.., lend, invoke] = rows else {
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
        let Some(call) = mir.call(invoke) else {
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
        if let Some(target) = mir.return_target(invoke) {
            calls.push((label, target, call.destination, method == "is_none", place));
        }
    }
    for (label, branch, test, empty, place) in calls {
        if branch == 0 || graph.only_predecessor(branch) != Some(label) {
            continue;
        }
        let Some([switch]) = graph.rows(branch) else {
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
        while visited.insert(current) && graph.only_predecessor(current) == Some(previous) {
            let Some((tail, statements)) = graph.rows(current).and_then(|block| block.split_last()) else {
                break;
            };
            if !statements.iter().all(|statement| matches!(statement.kind, StatementKind::Assign { place, value }
                if is_local(place) && !used.contains(place) && (!value.contains("move ") || !local_mentions(value).any(|place| used.contains(place))))) { break; }
            if tail.dropped() == Some(place) {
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

pub(super) fn exhausted_iterator_drops(mir: &Mir<'_>, graph: &NormalGraph<'_, '_>, drops: &mut HashSet<usize>) {
    for (label, statements) in graph.blocks() {
        let [tag, switch] = statements else {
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
            || graph.only_predecessor(target) != Some(label)
        {
            continue;
        }
        let Some([drop]) = graph.rows(target) else {
            continue;
        };
        let Some(owner) = drop.dropped().filter(|owner| is_local(owner)) else {
            continue;
        };
        let Some(previous) = graph.only_predecessor(label).filter(|_| label != 0) else {
            continue;
        };
        let Some([.., borrow, invoke]) = graph.rows(previous) else {
            continue;
        };
        let Some((reference, true, source)) = local_lend(borrow.text) else {
            continue;
        };
        if source != owner {
            continue;
        }
        if mir.call(invoke).is_some_and(|call| {
            call.destination == result && NEXT.is_match(call.callee) && single_local_argument(mir, call, reference)
        }) {
            drops.insert(drop.line);
        }
    }
}

fn has_arguments(mir: &Mir<'_>, call: &Call<'_>, args: &[(OperandKind, &str)]) -> bool {
    mir.operands[call.operands.clone()]
        .iter()
        .map(|arg| (arg.kind, arg.text))
        .eq(args.iter().copied())
}

fn single_local_argument(mir: &Mir<'_>, call: &Call<'_>, place: &str) -> bool {
    matches!(mir.arguments(call), [arg] if matches!(arg.kind, OperandKind::Move | OperandKind::Copy) && arg.text == place)
}
