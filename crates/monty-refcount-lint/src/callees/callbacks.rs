use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{Bindings, Callees, call_stem, constructors::Variant, lookup, matches_name};
use crate::{
    Block, Body, Call, EdgeKind, Mir, Operand, OperandKind, Statement, StatementKind,
    flow::{local_mentions, normal_targets},
    syntax::{copied_local, fields, split_top_level},
    types::{Locals, Owners, generic, locals, option_arg, place_type, regex, result_args, same_spelling},
};

static FN_ONCE: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aimpl (?:for<[^>]+> )?FnOnce\("));
static CALL_ONCE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A<impl .+ as (?:std::ops::)?FnOnce<.+>>::call_once\z"));
static CLOSURE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(\{closure@[^}]+\}) \{ (.+) \}\z"));
static CLOSURE_TYPE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A\{closure@[^}]+\}\z"));
static OPTIONAL_CALLBACK: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::(?:map|unwrap_or_else)::<.+>\z"));
static PAYLOAD_ADAPTER: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:(?:std::result::)?Result|(?:std::option::)?Option)::<.+>::(map|map_err|and_then|unwrap_or_else)::<.+>\z",
    )
});
static BOX_NEW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::boxed::)?Box::<.+>::new\z"));
static OPTION_SOME: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::Some\z"));
static ITERATOR_MAP: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<(?P<iterator>std::vec::(?:IntoIter|Drain)<.+>|(?:args::)?ArgPosIter) as (?:std::iter::)?Iterator>::map::<(?P<args>.+)>\z",
    )
});
static ITERATOR_COLLECT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<(?P<iterator>(?:std::iter::)?Map<.+>) as (?:std::iter::)?Iterator>::collect::<(?P<output>(?:std::vec::)?Vec<.+>|(?:smallvec::)?SmallVec<\[.+; \d+\]>)>\z",
    )
});
static ITERATOR_FOR_EACH: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<std::vec::(?:IntoIter|Drain)<.+> as (?:std::iter::)?Iterator>::for_each::<(\{closure@[^}]+\})>\z")
});
static SMALL_VEC: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:smallvec::)?SmallVec<\[(.+); \d+\]>\z"));

#[derive(Default)]
pub(crate) struct CallbackSites {
    pub(crate) collected_maps: HashSet<usize>,
    pub(crate) invoked_captures: HashSet<usize>,
}

/// Prove a crate-local callback parameter is invoked on every normal return.
pub(super) fn callback_invoker(mir: &Mir<'_>, body: &Body<'_>, parameters: &[&str]) -> Option<usize> {
    let mut callbacks = parameters.iter().enumerate().filter(|(_, ty)| FN_ONCE.is_match(ty));
    let (index, ty) = callbacks.next()?;
    if callbacks.next().is_some() {
        return None;
    }
    let parameter = format!("_{}", index + 1);
    consumes_callback(mir, body, &locals(mir, body)?, &parameter, ty).then_some(index)
}

fn consumes_callback<'a>(mir: &Mir<'a>, body: &Body<'a>, locals: &Locals<'a>, parameter: &str, ty: &str) -> bool {
    let mut blocks = HashMap::new();
    let mut uses: HashMap<_, Vec<_>> = HashMap::new();
    for block in mir.view(body).normal_blocks() {
        let statements = mir.rows(block);
        let Some(tail) = statements.last() else {
            return false;
        };
        blocks.insert(block.number, tail);
        for statement in statements {
            for place in local_mentions(statement.text) {
                uses.entry(place).or_default().push((block.number, statement));
            }
        }
    }
    let mut place = parameter;
    let mut moved = false;
    let mut seen = HashSet::new();
    let invoked = loop {
        if !seen.insert(place) {
            return false;
        }
        let Some(mentions) = uses.get(place).and_then(|uses| uses.get(usize::from(moved)..)) else {
            return false;
        };
        let [(label, statement)] = mentions else {
            return false;
        };
        if let StatementKind::Assign { place: dest, value } = statement.kind
            && copied_local(value) == Some(place)
            && locals.get(dest) == Some(&ty)
        {
            // The first mention of the new local must be this assignment.
            if !uses
                .get(dest)
                .and_then(|uses| uses.first())
                .is_some_and(|(first_label, first)| first_label == label && first.line == statement.line)
            {
                return false;
            }
            place = dest;
            moved = true;
        } else if let Some(call) = mir.call(statement)
            && CALL_ONCE.is_match(call.callee)
            && let [arg, _] = mir.arguments(call)
            && arg.local() == Some(place)
        {
            break *label;
        } else {
            return false;
        }
    };
    let mut pending = vec![0];
    let mut visited = HashSet::from([invoked]);
    while let Some(label) = pending.pop() {
        if !visited.insert(label) {
            continue;
        }
        let Some(tail) = blocks.get(&label) else {
            return false;
        };
        if tail.text == "return;" {
            return false;
        }
        let Some(targets) = normal_targets(mir, &tail.kind) else {
            return false;
        };
        pending.extend(targets);
    }
    true
}

impl<'a> Callees<'a> {
    pub(crate) fn callback_sites(
        &self,
        mir: &Mir<'a>,
        body: &Body<'a>,
        locals: &Locals<'a>,
        owners: &Owners,
    ) -> CallbackSites {
        let blocks = mir.view(body).blocks();
        let mut proofs = CallbackSites::default();
        self.collected_map_calls(mir, blocks, locals, owners, &mut proofs.collected_maps);
        self.invoked_captures(mir, blocks, locals, &mut proofs.invoked_captures);
        proofs
    }

    fn collected_map_calls(
        &self,
        mir: &Mir<'a>,
        blocks: &[Block],
        locals: &Locals<'a>,
        owners: &Owners,
        proven: &mut HashSet<usize>,
    ) {
        let mut uses = None;
        for block in blocks.iter().filter(|block| !block.cleanup) {
            let statements = mir.rows(block);
            let Some((tail, previous)) = statements.split_last() else {
                continue;
            };
            let Some(invoke) = mir.call(tail) else {
                continue;
            };
            if !invoke.callee.contains("Iterator>::map::<") && !invoke.callee.contains("Iterator>::for_each::<") {
                continue;
            }
            let [source, mapper] = mir.arguments(invoke) else {
                continue;
            };
            let Some(source) = source.local() else {
                continue;
            };
            let Some(iterator) = locals.get(source).copied() else {
                continue;
            };
            if let Some(each) = ITERATOR_FOR_EACH.captures(invoke.callee) {
                let closure = &each[1];
                if iterator_payload(iterator)
                    .is_some_and(|payload| owners.may_own(payload, false) && self.mapper_takes(closure, payload, "()"))
                    && (zero_sized(mapper) == Some(closure)
                        || mapper.local().and_then(|local| locals.get(local).copied()) == Some(closure))
                {
                    proven.insert(tail.line);
                }
                continue;
            }
            let Some(mapped) = ITERATOR_MAP.captures(invoke.callee) else {
                continue;
            };
            let uses = uses.get_or_insert_with(|| {
                let mut uses = HashMap::new();
                for block in blocks.iter().filter(|block| !block.cleanup) {
                    for statement in mir.rows(block) {
                        for local in local_mentions(statement.text) {
                            *uses.entry(local).or_insert(0) += 1;
                        }
                    }
                }
                uses
            });
            if uses.get(invoke.destination) != Some(&2) {
                continue;
            }
            let StatementKind::Terminator { edges, .. } = &tail.kind else {
                continue;
            };
            let Some(target) = mir.edges[edges.clone()]
                .iter()
                .find_map(|edge| (edge.kind == EdgeKind::Return).then_some(edge.target).flatten())
            else {
                continue;
            };
            let Some(collector) = blocks
                .iter()
                .find(|block| block.number == target && !block.cleanup)
                .and_then(|block| mir.rows(block).last())
                .and_then(|tail| mir.call(tail))
            else {
                continue;
            };
            let Some(conversion) = ITERATOR_COLLECT.captures(collector.callee) else {
                continue;
            };
            let [collection] = mir.arguments(collector) else {
                continue;
            };
            if collection.kind != OperandKind::Move || collection.text != invoke.destination {
                continue;
            }
            let Some((element, mapper_type)) = split_top_level(&mapped["args"], ",") else {
                continue;
            };
            let output = &conversion["output"];
            if !same_spelling(
                &conversion["iterator"],
                &format!("std::iter::Map<{}, {mapper_type}>", &mapped["iterator"]),
            ) || (!same_spelling(output, &format!("std::vec::Vec<{element}>"))
                && !SMALL_VEC
                    .captures(output)
                    .is_some_and(|small| same_spelling(&small[1], element)))
                || !same_spelling(iterator, &mapped["iterator"])
            {
                continue;
            }
            let payload = if matches!(&mapped["iterator"], "ArgPosIter" | "args::ArgPosIter") {
                "value::Value"
            } else if let Some(payload) = iterator_payload(&mapped["iterator"]) {
                payload
            } else {
                continue;
            };
            if !owners.may_own(payload, false) {
                continue;
            }
            if if CLOSURE_TYPE.is_match(mapper_type) {
                borrow_only_mapper(mapper, mapper_type, previous, locals)
                    && self.mapper_takes(mapper_type, payload, element)
            } else {
                OPTION_SOME.is_match(mapper.text)
                    && item_signature_ends_with(mapper_type, mapper.text)
                    && option_arg(element).is_some_and(|inner| same_spelling(inner, payload))
            } {
                proven.insert(tail.line);
            }
        }
    }

    fn mapper_takes(&self, mapper: &str, payload: &str, element: &str) -> bool {
        let candidates = lookup(&self.closures, mapper);
        !candidates.is_empty() && candidates.iter().all(|&id| {
            let body = &self.signatures[id];
            matches!(body.parameters.as_slice(), [closure, formal] if closure.strip_prefix("&mut ").unwrap_or(closure) == mapper && same_spelling(formal, payload))
                && same_spelling(body.result, element)
        })
    }

    fn invoked_captures(&self, mir: &Mir<'a>, blocks: &[Block], locals: &Locals<'a>, proven: &mut HashSet<usize>) {
        for block in blocks {
            let [.., previous, invoke] = mir.rows(block) else {
                continue;
            };
            let StatementKind::Assign { place, value } = previous.kind else {
                continue;
            };
            let Some((closure, captures)) = borrowing_closure(value) else {
                continue;
            };
            let candidates = lookup(&self.closures, closure);
            if candidates.is_empty()
                || !candidates
                    .iter()
                    .all(|&id| self.signatures[id].parameters.first() == Some(&closure))
            {
                continue;
            }
            if let Some(invoke) = mir.call(invoke)
                && self.forwards_capture(mir, invoke, place, captures, locals)
            {
                proven.insert(previous.line);
            }
        }
    }

    fn forwards_capture(
        &self,
        mir: &Mir<'a>,
        invoke: &Call<'a>,
        closure: &str,
        captures: &str,
        locals: &Locals<'a>,
    ) -> bool {
        let args = mir.arguments(invoke);
        let mut indices = args
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.kind == OperandKind::Move && arg.text == closure);
        let Some((index, _)) = indices.next() else {
            return false;
        };
        if indices.next().is_some() {
            return false;
        }
        if index == 1 && OPTIONAL_CALLBACK.is_match(invoke.callee) {
            return fields(captures, ",").all(|capture| {
                capture
                    .split_once(": ")
                    .and_then(|(_, value)| value.strip_prefix("move ").or_else(|| value.strip_prefix("copy ")))
                    .is_some_and(|place| {
                        let ty = place_type(place, locals);
                        ty.starts_with('&') || ty.starts_with("heap_traits::DropGuard<")
                    })
            });
        }
        let stem = call_stem(invoke.callee);
        let method = stem.rsplit("::").next().unwrap_or(stem);
        if !self
            .invokers
            .iter()
            .any(|(id, _)| self.signatures[*id].name.rsplit("::").next() == Some(method))
        {
            return false;
        }
        let (first, second) = self.candidates(stem);
        let types: Vec<_> = args.iter().map(|arg| place_type(arg.text, locals)).collect();
        let mut candidates = first
            .iter()
            .chain(second.iter().filter(|id| !first.contains(id)))
            .filter(|&&id| {
                let body = &self.signatures[id];
                let Some(mut bindings) = body.bindings(invoke.callee, None) else {
                    return false;
                };
                body.parameters.len() == args.len()
                    && matches_name(stem, body)
                    && body
                        .parameters
                        .iter()
                        .zip(&types)
                        .all(|(formal, actual)| actual.is_empty() || bindings.matches(formal, actual))
            });
        candidates
            .next()
            .is_some_and(|&id| self.invokers.contains(&(id, index)))
            && candidates.next().is_none()
    }

    /// The mapper is the enum variant's function item. Its MIR moves the whole error
    /// into the returned variant; the source error need not be known plain.
    fn maps_error_to_variant(
        &self,
        call: &Call<'_>,
        item: &str,
        source: &str,
        destination: &str,
        owners: &Owners,
    ) -> bool {
        let Some(&Variant {
            parameter: param,
            result,
            qualified,
        }) = self.variants.get(item)
        else {
            return false;
        };
        let Some((ok, err)) = result_args(source) else {
            return false;
        };
        let Some((next_ok, next_err)) = result_args(destination) else {
            return false;
        };
        let Some((head, args)) = call.callee.split_once("::<") else {
            return false;
        };
        let Some((receiver, method)) = split_top_level(args, ">") else {
            return false;
        };
        let Some((call_ok, call_err)) = split_top_level(receiver, ",") else {
            return false;
        };
        matches!(head, "Result" | "std::result::Result")
            && call_err == param
            && same_spelling(err, param)
            && method == format!("::map_err::<{result}, fn({param}) -> {result} {{{item}}}>")
            && same_spelling(call_ok, ok)
            && same_spelling(call_ok, next_ok)
            && same_spelling(ok, next_ok)
            && same_spelling(next_err, qualified)
            && owners.may_own(next_err, false)
    }

    pub(crate) fn follows_mapper(
        &self,
        mir: &Mir<'a>,
        invoke: &Call<'a>,
        destination: &str,
        moves: &[(&str, Cow<'_, str>)],
        owners: &Owners,
        borrowing: &HashMap<&str, &str>,
    ) -> bool {
        let [(place, ty)] = moves else {
            return false;
        };
        let Some(adapter) = PAYLOAD_ADAPTER.captures(invoke.callee) else {
            return false;
        };
        let [source, mapper] = mir.arguments(invoke) else {
            return false;
        };
        if source.text != *place {
            return false;
        }
        let method = &adapter[1];
        if method == "map_err" {
            return self.maps_error_to_variant(invoke, mapper.text, ty, destination, owners);
        }
        let (payload, output) =
            if invoke.callee.starts_with("Option::") || invoke.callee.starts_with("std::option::Option::") {
                if method == "unwrap_or_else" {
                    return false;
                }
                let Some(parts) = option_arg(ty).zip(option_arg(destination)) else {
                    return false;
                };
                parts
            } else {
                let Some((ok, err)) = result_args(ty) else {
                    return false;
                };
                if method == "unwrap_or_else" {
                    if !same_spelling(ok, destination) {
                        return false;
                    }
                    (err, destination)
                } else {
                    let Some((next_ok, next_err)) = result_args(destination) else {
                        return false;
                    };
                    if !same_spelling(err, next_err) {
                        return false;
                    }
                    (ok, next_ok)
                }
            };
        if payload.is_empty() || output.is_empty() || !owners.may_own(payload, false) {
            return false;
        }
        let output = if method == "and_then" { destination } else { output };
        if let Some(closure) =
            zero_sized(mapper).or_else(|| mapper.local().and_then(|place| borrowing.get(place).copied()))
        {
            let candidates = lookup(&self.closures, closure);
            return !candidates.is_empty() && candidates.iter().all(|&id| {
                let body = &self.signatures[id];
                matches!(body.parameters.as_slice(), [first, second] if *first == closure && same_spelling(second, payload) && owners.may_own(second, false))
                    && Bindings::new(&body.vars).matches(body.result, output)
            });
        }
        let item = mapper.text;
        if !invoke
            .callee
            .strip_suffix('>')
            .is_some_and(|signature| item_signature_ends_with(signature, item))
        {
            return false;
        }
        if method == "map" && self.wraps_payload(item, payload, output) {
            return true;
        }
        if BOX_NEW.is_match(item) {
            return owners.may_own(output, false)
                && (output == format!("Box<{payload}>") || output == format!("std::boxed::Box<{payload}>"));
        }
        let stem = call_stem(item);
        let first = lookup(&self.direct, stem);
        let second = lookup(&self.methods, stem.rsplit("::").next().unwrap_or(stem));
        first.iter().chain(second.iter().filter(|id| !first.contains(id))).filter(|&&id| {
            let body = &self.signatures[id];
            let Some(mut bindings) = body.bindings(item, None) else { return false };
            matches!(body.parameters.as_slice(), [formal] if same_spelling(formal, payload) && owners.may_own(formal, false) && bindings.matches(formal, payload))
                && bindings.matches(body.result, output) && matches_name(stem, body)
        }).take(2).count() == 1
    }
}

pub(crate) fn borrowing_closure(value: &str) -> Option<(&str, &str)> {
    let matched = CLOSURE.captures(value)?;
    Some((matched.get(1)?.as_str(), matched.get(2)?.as_str()))
}

fn borrow_only_mapper<'a>(
    operand: &Operand<'a>,
    mapper: &str,
    previous: &[Statement<'a>],
    locals: &Locals<'a>,
) -> bool {
    if zero_sized(operand) == Some(mapper) {
        return true;
    }
    let Some(local) = operand.local() else {
        return false;
    };
    if locals.get(local).copied() != Some(mapper) {
        return false;
    }
    let mut writes = previous.iter().filter_map(|statement| match statement.kind {
        StatementKind::Assign { place, value } if place == local => Some(value),
        _ => None,
    });
    let Some((actual, captures)) = writes.next().and_then(borrowing_closure) else {
        return false;
    };
    actual == mapper
        && writes.next().is_none()
        && fields(captures, ",").all(|field| {
            field
                .split_once(": ")
                .and_then(|(_, value)| copied_local(value))
                .and_then(|place| locals.get(place))
                .is_some_and(|ty| ty.starts_with('&'))
        })
}

fn iterator_payload(iterator: &str) -> Option<&str> {
    fields(generic(iterator)?.1, ",").last()
}

fn item_signature_ends_with(signature: &str, item: &str) -> bool {
    signature
        .strip_suffix('}')
        .and_then(|signature| signature.strip_suffix(item))
        .is_some_and(|head| head.ends_with(" {"))
}

fn zero_sized<'a>(arg: &Operand<'a>) -> Option<&'a str> {
    (arg.kind == OperandKind::Constant).then(|| arg.text.strip_prefix("ZeroSized: "))?
}
