use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Body, BodyKind, Mir, StatementKind,
    callees::{Callees, call_stem},
    flow::local_mentions,
    ownership::reachable_blocks,
    places::{DIRECT_DEREF, Facts},
    snapshot::Factories,
    storage::local_lend,
    tags::RuntimeTags,
    types::{Owners, first_field, locals, regex, result_args, same_spelling, signature},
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
    owners: &Owners,
    defaults: &Factories<'a>,
) {
    if datetime_clone_is_borrowed(mir) {
        tags.borrowed_clones
            .insert("<types::datetime::DateTime as Clone>::clone");
    }
    tags.cleared_fields = cleared_receiver_places(mir, tags.value_ref, callees, defaults);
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
    tags.immediate_successes = immediate_success_results(mir, tags, callees, owners, defaults);
}

fn cleared_receiver_places<'a>(
    mir: &Mir<'a>,
    ref_tag: Option<u32>,
    callees: &Callees<'a>,
    defaults: &Factories<'_>,
) -> HashMap<&'a str, (&'a str, HashSet<String>)> {
    let mut bodies = HashMap::new();
    let mut methods = HashSet::new();
    for body in &mir.bodies {
        if let BodyKind::Function { name, .. } = body.kind
            && let Some((args, "()")) = signature(body)
            && let Some(receiver) = first_field(args, ",").strip_prefix("_1: &mut ")
        {
            methods.insert(name.rsplit("::").next().unwrap_or(name));
            bodies
                .entry(name)
                .and_modify(|entry| *entry = None)
                .or_insert(Some((body, receiver)));
        }
    }
    let mut results = HashMap::new();
    let tags = RuntimeTags {
        value_ref: ref_tag,
        ..RuntimeTags::default()
    };
    for callee in mir.calls.iter().map(|call| call.callee).collect::<HashSet<_>>() {
        let stem = call_stem(callee);
        let Some((scope, method)) = stem.rsplit_once("::") else {
            continue;
        };
        if !methods.contains(method) {
            continue;
        }
        let Some((body, receiver)) = callees
            .resolved_name(callee)
            .and_then(|name| bodies.get(name).copied().flatten())
        else {
            continue;
        };
        if scope.replace("::<", "<") != receiver
            || mir
                .view(body)
                .normal_statements()
                .any(|row| row.text.starts_with("_1 = "))
        {
            continue;
        }
        let Some(locals) = locals(mir, body) else { continue };
        let Some(analysis) = reachable_blocks(mir, body, &locals, &tags, defaults, Facts::new(), true) else {
            continue;
        };
        if !analysis.local_receiver {
            continue;
        }
        let fields: HashSet<_> = analysis
            .returns
            .into_iter()
            .filter_map(|(key, value)| {
                let place = if value == "yes" {
                    key.strip_prefix("immediate:")?
                } else if value == "0" {
                    key.strip_prefix("tag:size:")?
                } else {
                    return None;
                };
                (DIRECT_DEREF.is_match(place) && local_mentions(place).next() == Some("_1")).then(|| place.to_owned())
            })
            .collect();
        if !fields.is_empty() {
            results.insert(callee, (receiver, fields));
        }
    }
    results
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
    owners: &Owners,
    defaults: &Factories<'a>,
) -> HashSet<&'a str> {
    let mut verdicts = HashMap::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        let Some((ok, err)) = signature(body).and_then(|(_, result)| result_args(result)) else {
            continue;
        };
        if !matches!(ok, "Value" | "value::Value") || owners.may_own(err, false) {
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
    Some(reachable_blocks(mir, body, &locals(mir, body)?, tags, defaults, entry, true)?.returns)
}
