use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Body, BodyKind, EdgeKind, Mir, OperandKind, Statement, StatementKind,
    callees::impl_identity,
    syntax::fields,
    tags::RuntimeTags,
    types::{is_local, regex, signature},
};

static VALUE_ENUM: LazyLock<Regex> = LazyLock::new(|| regex(r"(?ms)^pub\(crate\) enum Value \{\n(.*?)^}"));
static VARIANT: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(\w+)(?:\((\w+)\))?,\z"));
static NOT: LazyLock<Regex> = LazyLock::new(|| regex(r"\ANot\((?:copy|move) (_\d+)\)\z"));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| regex(r"&(?:raw (?:const|mut) |mut )\(*\*?(_\d+)\b"));
static WRAPPED: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:bytecode::vm::call::)?CallResult::Value\((?:copy|move) (_\d+)\)\z"));
static SCALAR: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aconst (?:true|false|\d+(?:_\w+)?)\z"));

pub(super) fn read_reference_tag() -> Option<u32> {
    fs::read_to_string("crates/monty/src/value.rs")
        .ok()
        .and_then(|text| reference_tag(&text))
}

pub(super) fn proven_sites(mir: &Mir<'_>, ref_tag: Option<u32>) -> (HashSet<usize>, HashSet<String>) {
    ref_tag.map_or_else(<_>::default, |tag| sites(mir, tag))
}

fn reference_tag(text: &str) -> Option<u32> {
    let value = VALUE_ENUM.captures(text)?;
    let mut conditional = false;
    let mut count = 0;
    let mut tag = None;
    for line in value[1].lines().map(str::trim) {
        if line.is_empty() || line.starts_with("//") || line.starts_with("#[serde(") {
            continue;
        }
        if line.starts_with("#[cfg(") {
            conditional = true;
            continue;
        }
        let variant = VARIANT.captures(line)?;
        let field = variant.get(2).map(|field| field.as_str());
        if conditional && !(&variant[1] == "Dereferenced" && field.is_none()) {
            return None;
        }
        match field {
            Some("HeapId") if &variant[1] == "Ref" => tag = Some(count),
            None
            | Some(
                "bool" | "i64" | "f64" | "StringId" | "InlineStr" | "BytesId" | "LongIntId" | "Builtins"
                | "ModuleFunctions" | "NativeMethod" | "FunctionId" | "Marker" | "Property",
            ) => (),
            Some(_) => return None,
        }
        count += 1;
    }
    tag
}

fn sites(mir: &Mir<'_>, ref_tag: u32) -> (HashSet<usize>, HashSet<String>) {
    let tags = RuntimeTags {
        value_ref: Some(ref_tag),
        ..RuntimeTags::default()
    };
    let mut verdicts = HashMap::new();
    let mut sources = HashMap::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        let Some((args, "bool")) = signature(body) else {
            continue;
        };
        let mut args = fields(args, ",");
        let Some(arg) = args.next().and_then(|arg| arg.strip_prefix("_1: ")) else {
            continue;
        };
        let (predicate, input) =
            if arg.starts_with("{closure@") && matches!(args.next(), Some("_2: &value::Value" | "_2: &Value")) {
                (arg.to_owned(), "_2")
            } else if matches!(arg, "&value::Value" | "&Value") && args.next().is_none() {
                if name.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
                    (name.to_owned(), "_1")
                } else if name.starts_with("value::<impl at ") {
                    let (receiver, trait_name) = impl_identity(name, "", &mut sources);
                    if receiver != "Value" || !trait_name.is_empty() {
                        continue;
                    }
                    (
                        format!("value::Value::{}", name.rsplit("::").next().unwrap_or(name)),
                        "_1",
                    )
                } else {
                    continue;
                }
            } else {
                continue;
            };
        let result = evaluate(mir, body, input, ref_tag);
        verdicts
            .entry(predicate)
            .and_modify(|known| {
                if *known != result {
                    *known = None;
                }
            })
            .or_insert(result);
    }
    let mut safe = HashSet::new();
    for body in &mir.bodies {
        let blocks = &mir.blocks[body.blocks.clone()];
        let mut then_some = Vec::new();
        for block in blocks {
            let statements = &mir.statements[block.statements.clone()];
            let Some(last) = statements.last() else {
                continue;
            };
            let StatementKind::Terminator { call: Some(call), .. } = last.kind else {
                continue;
            };
            let call = &mir.calls[call];
            let args = &mir.operands[call.operands.clone()];
            let [_, predicate] = args else {
                continue;
            };
            if let Some(closure) = filter_closure(call.callee)
                && verdicts.get(closure) == Some(&Some(true))
                && predicate.kind == OperandKind::Constant
                && predicate.text.strip_prefix("ZeroSized: ") == Some(closure)
            {
                safe.insert(last.line);
            } else if let Some(ty) = then_some_type(call.callee) {
                then_some.push((block.number, statements, args, ty));
            }
        }
        if then_some.is_empty() {
            continue;
        }
        let mut borrowed = HashSet::new();
        let mut parents = HashMap::new();
        for block in blocks {
            let statements = &mir.statements[block.statements.clone()];
            borrowed.extend(
                statements
                    .iter()
                    .flat_map(|statement| ADDRESS.captures_iter(statement.text))
                    .filter_map(|matches| matches.get(1).map(|found| found.as_str())),
            );
            if let Some(Statement {
                kind: StatementKind::Terminator { edges, .. },
                ..
            }) = statements.last()
            {
                for target in mir.edges[edges.clone()].iter().filter_map(|edge| edge.target) {
                    parents
                        .entry(target)
                        .and_modify(|parent| {
                            if *parent != Some(block.number) {
                                *parent = None;
                            }
                        })
                        .or_insert(Some(block.number));
                }
            }
        }
        for (label, statements, args, ty) in then_some {
            let [condition, payload] = args else {
                continue;
            };
            if !matches!(payload.kind, OperandKind::Move | OperandKind::Copy)
                || !is_local(payload.text)
                || borrowed.contains(payload.text)
            {
                continue;
            }
            let [before @ .., assign, last] = statements else {
                continue;
            };
            let Some((place, value)) = assignment(assign) else {
                continue;
            };
            if place != payload.text {
                continue;
            }
            let proof = match ty {
                "value::Value" | "Value" if tags.immediate_value(value) => true,
                "CallResult" | "bytecode::vm::call::CallResult" => WRAPPED.captures(value).is_some_and(|wrapped| {
                    before.last().and_then(assignment).is_some_and(|(place, value)| {
                        place == &wrapped[1] && !borrowed.contains(place) && tags.immediate_value(value)
                    })
                }),
                "value::Value" | "Value"
                    if label != 0
                        && matches!(condition.kind, OperandKind::Move | OperandKind::Copy)
                        && is_local(condition.text)
                        && !borrowed.contains(condition.text) =>
                {
                    let Some(source) = copied_local(value).filter(|source| !borrowed.contains(source)) else {
                        continue;
                    };
                    let Some(parent) = parents
                        .get(&label)
                        .copied()
                        .flatten()
                        .and_then(|parent| blocks.iter().find(|block| block.number == parent))
                    else {
                        continue;
                    };
                    let [branch, middle @ ..] = before else {
                        continue;
                    };
                    let Some((dest, negated)) = assignment(branch) else {
                        continue;
                    };
                    let Some(negated) = NOT.captures(negated) else {
                        continue;
                    };
                    dest == condition.text
                        && middle.iter().all(|statement| {
                            assignment(statement).is_some_and(|(place, value)| {
                                place != condition.text && place != source && SCALAR.is_match(value)
                            })
                        })
                        && guard_call(
                            mir,
                            &mir.statements[parent.statements.clone()],
                            label,
                            &negated[1],
                            source,
                            &verdicts,
                        )
                }
                _ => false,
            };
            if proof {
                safe.insert(last.line);
            }
        }
    }
    let rejects = verdicts
        .into_iter()
        .filter_map(|(name, verdict)| (verdict == Some(false) && !name.starts_with("{closure@")).then_some(name))
        .collect();
    (safe, rejects)
}

fn evaluate(mir: &Mir<'_>, body: &Body<'_>, input: &str, ref_tag: u32) -> Option<bool> {
    let mut label = 0;
    let mut visited = HashSet::new();
    let mut constants = HashMap::new();
    let discriminant = format!("discriminant((*{input}))");
    while visited.insert(label) {
        let block = mir.blocks[body.blocks.clone()]
            .iter()
            .find(|block| block.number == label)?;
        let (last, statements) = mir.statements[block.statements.clone()].split_last()?;
        for statement in statements {
            let (destination, value) = assignment(statement)?;
            if destination == input {
                return None;
            }
            let value = match value {
                "const false" => 0,
                "const true" => 1,
                value if value == discriminant => ref_tag,
                value => {
                    if let Some(local) = copied_local(value) {
                        *constants.get(local)?
                    } else {
                        match constants.get(&NOT.captures(value)?[1])? {
                            0 => 1,
                            1 => 0,
                            _ => return None,
                        }
                    }
                }
            };
            constants.insert(destination, value);
        }
        if last.text == "return;" {
            return match constants.get("_0")? {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            };
        }
        let StatementKind::Terminator {
            operation,
            edges,
            call: None,
        } = &last.kind
        else {
            return None;
        };
        let edges = &mir.edges[edges.clone()];
        label = if *operation == "goto" {
            let [edge] = edges else {
                return None;
            };
            if edge.kind != EdgeKind::Jump {
                return None;
            }
            edge.target?
        } else {
            let operand = operation.strip_prefix("switchInt(")?.strip_suffix(')')?;
            let case = constants.get(copied_local(operand)?)?;
            let mut otherwise = None;
            let mut chosen = None;
            for edge in edges {
                match edge.kind {
                    EdgeKind::Case(n) if n.parse::<u32>().ok().as_ref() == Some(case) => chosen = edge.target,
                    EdgeKind::Case(_) => (),
                    EdgeKind::Otherwise => otherwise = edge.target,
                    _ => return None,
                }
            }
            chosen.or(otherwise)?
        };
    }
    None
}

fn guard_call(
    mir: &Mir<'_>,
    statements: &[Statement<'_>],
    label: u32,
    result: &str,
    payload: &str,
    verdicts: &HashMap<String, Option<bool>>,
) -> bool {
    let [.., lend, invoke] = statements else {
        return false;
    };
    let Some((dest, value)) = assignment(lend) else {
        return false;
    };
    if value.strip_prefix('&') != Some(payload) {
        return false;
    }
    let StatementKind::Terminator {
        call: Some(call),
        edges,
        ..
    } = &invoke.kind
    else {
        return false;
    };
    let call = &mir.calls[*call];
    let [arg] = &mir.operands[call.operands.clone()] else {
        return false;
    };
    call.destination == result
        && verdicts.get(call.callee) == Some(&Some(false))
        && !call.callee.starts_with("{closure@")
        && matches!(arg.kind, OperandKind::Move | OperandKind::Copy)
        && arg.text == dest
        && mir.edges[edges.clone()]
            .iter()
            .any(|edge| edge.kind == EdgeKind::Return && edge.target == Some(label))
}

fn filter_closure(callee: &str) -> Option<&str> {
    let callee = callee.strip_prefix("std::option::").unwrap_or(callee);
    let (ty, closure) = callee.strip_prefix("Option::<")?.split_once(">::filter::<")?;
    let closure = closure.strip_suffix('>')?;
    (matches!(ty, "Value" | "value::Value") && closure.starts_with("{closure@") && closure.ends_with('}'))
        .then_some(closure)
}

pub(super) fn then_some_type(callee: &str) -> Option<&str> {
    let (module, rest) = callee.split_once("::")?;
    if !matches!(module, "core" | "__core" | "std") {
        return None;
    }
    rest.strip_prefix("bool::<impl bool>::then_some::<")?.strip_suffix('>')
}

fn assignment<'a>(statement: &Statement<'a>) -> Option<(&'a str, &'a str)> {
    let StatementKind::Assign { place, value } = statement.kind else {
        return None;
    };
    is_local(place).then_some((place, value))
}

fn copied_local(operand: &str) -> Option<&str> {
    let place = operand
        .strip_prefix("copy ")
        .or_else(|| operand.strip_prefix("move "))?;
    is_local(place).then_some(place)
}
