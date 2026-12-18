use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Body, BodyKind, Mir, Operand, StatementKind,
    callees::{Callees, call_stem},
    flow::local_mentions,
    ownership::{ObserveReturn, reachable_blocks},
    places::{Facts, ReceiverEffects},
    snapshot::Factories,
    storage::local_lend,
    syntax::fields,
    tags::RuntimeTags,
    types::{
        basename, first_field, generic, is_local, locals, mutable_borrow, option_arg, regex, result_args,
        same_spelling, signature,
    },
};

static EXECUTION: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\Afn execution_state::<impl at [^>]+>::new\(_1: std::vec::Vec<value::Value>, _2: Arc<str>\) -> ExecutionState \{\z",
    )
});
static COPY_IMMEDIATE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\Afn value::<impl at [^>]+>::copy_immediate\(_1: &value::Value\) -> value::Value \{\z"));
static OPTION_GENERATOR: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\(_1: (?:&mut )?(\{closure@[^}]+\})(?:, _2: usize)?\) -> (?:std::option::)?Option<.+> \{\z")
});
static OPTION_NONE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::None\z"));
static CLONE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A<(.+) as Clone>::clone\z"));

pub(super) fn summarize<'a>(
    mir: &Mir<'a>,
    tags: &mut RuntimeTags<'a>,
    callees: &Callees<'a>,
    defaults: &Factories<'a>,
) {
    if datetime_clone_is_borrowed(mir) {
        tags.borrowed_clones
            .insert("<types::datetime::DateTime as Clone>::clone");
    }
    summarize_receivers(mir, tags, callees, defaults);
    tags.empty_execution_constructor = mir
        .bodies
        .iter()
        .find(|body| EXECUTION.is_match(body.header))
        .is_some_and(|body| {
            let initial = Facts::from([("tag:size:_1".to_owned(), "0".to_owned())]);
            return_facts(mir, body, tags, defaults, initial)
                .is_some_and(|facts| facts.get("immediate:_0").is_some_and(|fact| fact == "yes"))
        });
    tags.inline_generators = inline_sequence_generators(mir, tags, defaults);
    tags.immediate_successes = immediate_success_results(mir, tags, callees, defaults);
}

struct Receiver<'m, 'a> {
    body: &'m Body<'a>,
    ty: &'a str,
    tagged: bool,
}

fn summarize_receivers<'a>(mir: &Mir<'a>, tags: &mut RuntimeTags<'a>, callees: &Callees<'a>, defaults: &Factories<'a>) {
    let bodies: HashMap<_, _> = mir
        .runtime_functions()
        .into_iter()
        .filter_map(|(name, body)| {
            let body = body?;
            let (params, result) = signature(body)?;
            let ty = mutable_borrow(first_field(params, ",").strip_prefix("_1: ")?)?;
            if mir
                .view(body)
                .normal_statements()
                .any(|stmt| stmt.text.starts_with("_1 = "))
            {
                return None;
            }
            let tagged = option_arg(result).is_some() || result_args(result).is_some();
            Some((
                name,
                Receiver {
                    body,
                    ty: type_head(ty),
                    tagged,
                },
            ))
        })
        .collect();
    let methods: HashSet<_> = bodies.keys().map(|name| basename(name)).collect();
    let candidates: HashMap<_, _> = mir
        .calls
        .iter()
        .map(|call| call.callee)
        .collect::<HashSet<_>>()
        .into_iter()
        .filter_map(|callee| {
            methods.contains(basename(call_stem(callee))).then_some(())?;
            Some((callee, bodies.get(callees.resolved_name(callee)?)?))
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let shapes = receiver_shapes(mir, &candidates);
    // A caller can gain facts after a callee has been summarized. Keep only proven effects.
    loop {
        let mut changed = false;
        let mut analyzed = HashMap::new();
        for (&callee, &product_arity) in &shapes {
            let receiver = candidates[callee];
            let effects = analyzed
                .entry((receiver.body.header, product_arity))
                .or_insert_with(|| {
                    let locals = locals(mir, receiver.body)?;
                    let observation = ObserveReturn::Receiver {
                        product_arity,
                        tagged: receiver.tagged,
                    };
                    let analysis =
                        reachable_blocks(mir, receiver.body, &locals, tags, defaults, Facts::new(), observation)?;
                    (analysis.receiver_effects != ReceiverEffects::default()).then_some(analysis.receiver_effects)
                });
            if let Some(effects) = effects {
                changed |= tags.receiver_effects.entry(callee).or_default().merge(effects);
            }
        }
        if !changed {
            break;
        }
    }
}

/// For each unambiguous receiver, recover its field count from a complete MIR aggregate if present.
fn receiver_shapes<'a>(
    mir: &Mir<'a>,
    candidates: &HashMap<&'a str, &Receiver<'_, 'a>>,
) -> HashMap<&'a str, Option<usize>> {
    let names: HashSet<_> = candidates.values().map(|receiver| basename(receiver.ty)).collect();
    let mut receivers = HashMap::new();
    let mut products = HashMap::new();
    for body in &mir.bodies {
        let mut local_types = None;
        for stmt in mir.view(body).statements() {
            if let Some(call) = mir.call(stmt) {
                let Some(receiver) = candidates.get(call.callee) else {
                    continue;
                };
                let Some(locals) = local_types.get_or_insert_with(|| locals(mir, body)) else {
                    continue;
                };
                let ty = mir
                    .arguments(call)
                    .first()
                    .and_then(Operand::local)
                    .and_then(|arg| locals.get(arg))
                    .and_then(|ty| mutable_borrow(ty))
                    .map(type_head)
                    .filter(|ty| same_spelling(ty, receiver.ty));
                insert_consistent(&mut receivers, call.callee, ty);
            } else if let StatementKind::Assign { place, value } = stmt.kind
                && is_local(place)
                && let Some((head, contents)) = aggregate(value)
                && names.contains(basename(head))
                && let Some(locals) = local_types.get_or_insert_with(|| locals(mir, body))
                && let Some(ty) = locals.get(place).map(|ty| type_head(ty))
                && same_spelling(head, ty)
            {
                insert_consistent(&mut products, ty, Some(fields(contents, ",").count()));
            }
        }
    }
    receivers
        .into_iter()
        .filter_map(|(callee, ty)| Some((callee, products.get(ty?).copied().flatten())))
        .collect()
}

fn aggregate(value: &str) -> Option<(&str, &str)> {
    let (head, rest) = value.split_once(['(', ' '])?;
    let contents = if let Some(named) = rest.strip_prefix("{ ") {
        named.strip_suffix(" }")?
    } else {
        rest.strip_suffix(')')?
    };
    Some((type_head(head), contents))
}

fn insert_consistent<'a, T: Copy + Eq>(map: &mut HashMap<&'a str, Option<T>>, key: &'a str, value: Option<T>) {
    map.entry(key)
        .and_modify(|old| {
            if *old != value {
                *old = None;
            }
        })
        .or_insert(value);
}

fn type_head(ty: &str) -> &str {
    generic(ty).map_or(ty, |(name, _)| name.trim_end_matches("::"))
}

fn inline_sequence_generators<'a>(mir: &Mir<'a>, tags: &RuntimeTags<'a>, defaults: &Factories<'a>) -> HashSet<&'a str> {
    let mut results = HashMap::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        let (name, immediate) = if COPY_IMMEDIATE.is_match(body.header) {
            (
                "value::Value::copy_immediate",
                tags.value_ref.is_some()
                    && return_facts(mir, body, tags, defaults, Facts::new())
                        .is_some_and(|facts| facts.get("immediate:_0").is_some_and(|fact| fact == "yes")),
            )
        } else if name.contains("::{closure#")
            && let Some(closure) = OPTION_GENERATOR
                .captures(body.header)
                .and_then(|capture| capture.get(1))
        {
            let mut rows = mir.view(body).statements();
            let safe = rows.next().is_some_and(|assign| matches!(assign.kind, StatementKind::Assign { place: "_0", value } if OPTION_NONE.is_match(value)))
                && rows.next().is_some_and(|ret| ret.text == "return;") && rows.next().is_none();
            (closure.as_str(), safe)
        } else {
            continue;
        };
        results
            .entry(name)
            .and_modify(|safe| *safe = false)
            .or_insert(immediate);
    }
    results
        .into_iter()
        .filter_map(|(name, safe)| safe.then_some(name))
        .collect()
}

fn immediate_success_results<'a>(
    mir: &Mir<'a>,
    tags: &RuntimeTags<'a>,
    callees: &Callees<'a>,
    defaults: &Factories<'a>,
) -> HashSet<&'a str> {
    let mut verdicts = HashMap::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        let Some((ok, _)) = signature(body).and_then(|(_, result)| result_args(result)) else {
            continue;
        };
        if !matches!(ok, "Value" | "value::Value") {
            continue;
        }
        let safe = return_facts(mir, body, tags, defaults, Facts::new())
            .is_some_and(|facts| facts.get("ok_immediate:_0").is_some_and(|fact| fact == "yes"));
        verdicts.entry(name).and_modify(|old| *old &= safe).or_insert(safe);
    }
    mir.calls
        .iter()
        .map(|call| call.callee)
        .filter(|callee| !callee.starts_with('<') && !callee.starts_with("std::") && !callee.starts_with("core::"))
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|callee| callees.all_named_bodies(callee, |name| verdicts.get(name) == Some(&true)))
        .collect()
}

fn datetime_clone_is_borrowed(mir: &Mir<'_>) -> bool {
    let Some(body) = mir.bodies.iter().find(|body| {
        body.header
            .contains("::clone(_1: &types::datetime::DateTime) -> types::datetime::DateTime {")
    }) else {
        return false;
    };
    let types = [
        "jiff::civil::DateTime",
        "std::option::Option<i32>",
        "std::option::Option<std::string::String>",
        "std::option::Option<heap::HeapId>",
    ];
    let places: HashMap<_, _> = types
        .iter()
        .enumerate()
        .map(|(index, ty)| (format!("((*_1).{index}: {ty})"), *ty))
        .collect();
    let mut borrows = HashMap::new();
    let mut cloned = HashMap::new();
    for statement in mir.view(body).statements() {
        if let Some((local, false, place)) = local_lend(statement.text)
            && let Some(ty) = places.get(place)
        {
            borrows.insert(local, *ty);
            continue;
        }
        if let Some(call) = mir.call(statement)
            && let Some(clone) = CLONE.captures(call.callee)
            && let [source] = mir.arguments(call)
            && let Some(ty) = source.local().and_then(|local| borrows.get(local))
            && same_spelling(&clone[1], ty)
        {
            cloned.insert(call.destination, *ty);
            continue;
        }
        if let StatementKind::Assign { place: "_0", value } = statement.kind
            && value.starts_with("types::datetime::DateTime {")
            && local_mentions(value).collect::<HashSet<_>>() == cloned.keys().copied().collect()
        {
            continue;
        }
        if matches!(statement.text, "return;" | "resume;")
            || matches!(statement.kind, StatementKind::Terminator { operation, .. } if operation.starts_with("drop("))
        {
            continue;
        }
        return false;
    }
    cloned.values().copied().collect::<HashSet<_>>() == types.into_iter().collect()
}

fn return_facts<'a>(
    mir: &Mir<'a>,
    body: &Body<'a>,
    tags: &RuntimeTags<'a>,
    defaults: &Factories<'a>,
    entry: Facts,
) -> Option<Facts> {
    Some(
        reachable_blocks(
            mir,
            body,
            &locals(mir, body)?,
            tags,
            defaults,
            entry,
            ObserveReturn::All,
        )?
        .returns,
    )
}
