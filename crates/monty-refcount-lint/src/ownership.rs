use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Body, BodyView, EdgeKind, Mir, Statement, StatementKind,
    flow::{NormalGraph, live_at_entry, local_mentions},
    ownership_proofs::{checked_option_overwrites, raw_heap_handoffs},
    places::{
        EmptyPlaces, Facts, ReceiverEffects, apply_return_effects, escaped, forget_place, forward_return_effects,
        paths_overlap, place_path, remember_return_effect, return_effects, trackable_place,
    },
    projections::{Projections, can_change_heap_payload, invalidate_index_projections, normalize},
    snapshot::Factories,
    storage::{SMALLVEC_INLINE_SIZE, Storage, bool_tag, local_lend, storage_effects, storage_return},
    syntax::{fields, split_top_level},
    tags::{OPTION_NONE, RuntimeTags},
    types::{
        Locals, is_local, locals as body_locals, operands, option_arg, place_type, regex, result_args, same_spelling,
    },
};

static SCALAR: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aconst (true|false|\d+(?:_\w+)?)\z"));
static SHARED_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"\Adiscriminant\(\(\*(_\d+)\)\)\z"));
static SHARED_FIELD: LazyLock<Regex> = LazyLock::new(|| regex(r"\A&\(\(\(\*(_\d+)\) as \w+\)\.\d+: [^()]+\)\z"));
static UNSIGNED_CONST: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aconst (\d+)_usize\z"));
static INT_PROJECTION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:copy|move) \((_\d+)\.([01]): (?:usize|bool)\)\z"));
static PAYLOAD_CONSTRUCTION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:(?:std::option::)?Option::<.+>::Some|(?:std::result::)?Result::<.+>::(?:Ok|Err))\z"));
static CONTINUE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A\(\(([_]\d+) as Continue\)\.0: (?:value::)?Value\)\z"));
static GUARD_VEC_PART: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:move|copy) \((_\d+)\.0: &mut (?:std::vec::)?Vec<.+>\)\z"));
static MEMBER_SLOT: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(\d+): .+\z"));

const MAX_EDGE_STATES: usize = 12;

type Edge = (u32, Facts);

#[derive(Default)]
struct Inputs {
    states: Vec<Facts>,
    widened: bool,
}

pub(super) struct Analysis {
    pub(super) reachable: HashSet<u32>,
    pub(super) empty_drops: HashSet<usize>,
    pub(super) drop_tags: HashMap<usize, String>,
    pub(super) empty_moves: HashMap<usize, HashSet<String>>,
    pub(super) returns: Facts,
    pub(super) receiver_effects: ReceiverEffects,
}

#[derive(Clone, Copy)]
pub(super) enum ObserveReturn {
    No,
    All,
    Receiver { product_arity: Option<usize>, tagged: bool },
}

struct Context<'a, 's> {
    locals: &'s Locals<'a>,
    tags: &'s RuntimeTags<'a>,
    storage: Storage<'a>,
    shared_tags: HashMap<&'a str, &'a str>,
    projections: &'s Projections,
}

/// Replay facts from the entry of each reachable block, then classify the original sites.
pub(super) fn reachable_blocks<'a>(
    mir: &Mir<'a>,
    body: &Body<'a>,
    locals: &Locals<'a>,
    tags: &RuntimeTags<'a>,
    defaults: &Factories<'a>,
    entry_facts: Facts,
    observation: ObserveReturn,
) -> Option<Analysis> {
    let rewritten;
    let rewritten_locals;
    let view = mir.view(body);
    let normalized = normalize(view, locals);
    let (view, locals, projections) = if let Some(normalized) = &normalized {
        rewritten = view.project(&normalized.edits, &normalized.synthetic);
        let body = rewritten.bodies.first()?;
        rewritten_locals = body_locals(&rewritten, body)?;
        (rewritten.view(body), &rewritten_locals, &normalized.projections)
    } else {
        (view, locals, &Projections::default())
    };
    analyze(view, locals, tags, defaults, projections, entry_facts, observation)
}

fn analyze<'a>(
    view: BodyView<'_, 'a>,
    locals: &Locals<'a>,
    tags: &RuntimeTags<'a>,
    defaults: &Factories<'a>,
    projections: &Projections,
    entry_facts: Facts,
    observation: ObserveReturn,
) -> Option<Analysis> {
    let observe_return = !matches!(observation, ObserveReturn::No);
    let mir = view.mir;
    let all = view.blocks();
    let graph = NormalGraph::new(view)?;
    let shared_tags = value_tag_borrows(view, locals);
    let mut storage = storage_effects(view, &graph, locals, tags, &shared_tags);
    storage.projected.extend(projections.indexed.keys().map(String::as_str));
    let raw = if tags.raw_handoffs {
        raw_heap_handoffs(view, &graph, locals)
    } else {
        HashMap::new()
    };
    let context = Context {
        locals,
        tags,
        storage,
        shared_tags,
        projections,
    };
    let live = live_at_entry(&graph, all, observe_return)?;
    let mut inputs: Vec<_> = (0..all.len()).map(|_| Inputs::default()).collect();
    let entry = graph.index(0)?;
    let mut pending = VecDeque::from([(entry, inputs[entry].admit(entry_facts)?)]);
    while let Some((index, incoming)) = pending.pop_front() {
        if !inputs[index].states.contains(&incoming) {
            continue;
        }
        let block = &all[index];
        let (tail, statements) = mir.rows(block).split_last()?;
        let mut before = incoming;
        for statement in statements {
            context.flow_step(statement, &mut before);
        }
        invalidate_index_projections(tail, &mut before, projections, true);
        for (target, mut state) in normal_edges(mir, tail, &before, &context.storage.addresses)? {
            let effect = context.storage.effects.get(&block.number);
            if let Some((payload, root)) = &projections.payload
                && (writes_root(tail, root) || can_change_heap_payload(mir, tail, effect, payload))
            {
                forget_place(&mut state, payload);
            }
            if let Some(call) = mir.call(tail) {
                storage_return(
                    mir,
                    call,
                    effect,
                    &before,
                    &mut state,
                    &context.storage,
                    tags,
                    locals,
                    defaults,
                    |place, state| context.nonowning_place(place, state),
                );
            } else {
                switch_storage_return(tail, &before, &mut state);
            }
            if let Some(place) = raw.get(&block.number) {
                state.insert((*place).to_owned(), "yes".to_owned());
            }
            context.record_variant_moves(tail, &mut state);
            let next = graph.index(target)?;
            let details: HashSet<_> = live[next]
                .iter()
                .filter_map(|name| state.get(*name))
                .filter(|value| value.starts_with("tag:"))
                .cloned()
                .collect();
            state.retain(|key, _| {
                details.contains(key) || local_mentions(key).next().is_some_and(|root| live[next].contains(root))
            });
            if let Some(state) = inputs[next].admit(state) {
                pending.push_back((next, state));
            }
        }
    }
    let mut analysis = Analysis {
        reachable: HashSet::new(),
        empty_drops: HashSet::new(),
        drop_tags: HashMap::new(),
        empty_moves: HashMap::new(),
        returns: Facts::new(),
        receiver_effects: ReceiverEffects::default(),
    };
    let mut returns: Option<Facts> = None;
    let mut receiver = ReceiverReturns::default();
    let local_receiver = context.storage.projected.contains("_1") && !context.escaped("_1");
    for (block, incoming) in all.iter().zip(inputs) {
        let mut incoming = incoming.states.into_iter();
        let Some(mut common) = incoming.next() else {
            continue;
        };
        analysis.reachable.insert(block.number);
        let statements = mir.rows(block);
        let (tail, before) = statements.split_last()?;
        let drop_place = tail.dropped();
        let mut check = |input: &Facts| {
            if drop_place.is_none() && !observe_return {
                return false;
            }
            let mut state = input.clone();
            for statement in before {
                context.flow_step(statement, &mut state);
            }
            if tail.text == "return;" {
                if let ObserveReturn::Receiver { product_arity, tagged } = observation {
                    if local_receiver {
                        receiver.observe(&context, &state, product_arity, tagged);
                    }
                } else if observe_return {
                    if context.nonowning_place("_0", &state) {
                        state.insert("immediate:_0".to_owned(), "yes".to_owned());
                    }
                    if let Some(previous) = &mut returns {
                        previous.retain(|key, value| state.get(key) == Some(value));
                    } else {
                        returns = Some(state.clone());
                    }
                }
            }
            drop_place.is_some_and(|place| context.nonowning_place(place, &state))
        };
        let mut empty = check(&common);
        for state in incoming {
            empty &= check(&state);
            common.retain(|key, value| state.get(key) == Some(value));
        }
        if empty {
            analysis.empty_drops.insert(tail.line);
        }
        if !observe_return {
            for statement in statements {
                if !common.is_empty() {
                    if let Some(place) = statement.dropped()
                        && is_local(place)
                        && !context.escaped(place)
                        && let Some(tag) = common.get(&format!("tag:{place}"))
                    {
                        analysis.drop_tags.insert(statement.line, tag.clone());
                    }
                    let empty: HashSet<_> = operands(statement.text, locals)
                        .filter_map(|(place, ty)| {
                            (!ty.starts_with('&') && context.nonowning_place(place, &common)).then(|| place.to_owned())
                        })
                        .collect();
                    if !empty.is_empty() {
                        analysis.empty_moves.insert(statement.line, empty);
                    }
                }
                context.update_facts(statement, &mut common);
            }
        }
    }
    if !observe_return {
        checked_option_overwrites(mir, &graph, locals, &mut analysis.empty_drops);
    }
    analysis.returns = returns.unwrap_or_default();
    analysis.receiver_effects = receiver.finish();
    Some(analysis)
}

/// Intersect the receiver facts across normal returns and, separately, across each result variant.
#[derive(Default)]
struct ReceiverReturns {
    always: Option<EmptyPlaces>,
    variants: [Option<EmptyPlaces>; 2],
}

impl ReceiverReturns {
    fn observe(&mut self, context: &Context<'_, '_>, state: &Facts, arity: Option<usize>, tagged: bool) {
        let intersect = |slot: &mut Option<EmptyPlaces>, facts: &Facts| {
            let empty = context.empty_receiver_places(facts, arity);
            if let Some(common) = slot {
                common.retain(|place| empty.contains(place));
            } else {
                *slot = Some(empty);
            }
        };
        intersect(&mut self.always, state);
        if tagged {
            for (tag, slot) in ["0", "1"].into_iter().zip(&mut self.variants) {
                if !state.get("tag:_0").is_some_and(|known| excludes_tag(known, tag)) {
                    let mut refined = state.clone();
                    apply_return_effects(&mut refined, "_0", tag);
                    intersect(slot, &refined);
                }
            }
        }
    }

    fn finish(self) -> ReceiverEffects {
        let always = self.always.unwrap_or_default();
        let variants = self.variants.map(Option::unwrap_or_default);
        ReceiverEffects { always, variants }
    }
}

impl Inputs {
    fn admit(&mut self, mut state: Facts) -> Option<Facts> {
        if self.states.contains(&state) {
            return None;
        }
        if self.widened || self.states.len() >= MAX_EDGE_STATES {
            self.widened = true;
            state.retain(|key, value| self.states.iter().all(|old| old.get(key) == Some(value)));
            if self.states.len() == 1 && self.states[0] == state {
                return None;
            }
            self.states.clear();
        }
        self.states.push(state.clone());
        Some(state)
    }
}

impl<'a> Context<'a, '_> {
    fn flow_step(&self, statement: &Statement<'a>, facts: &mut Facts) {
        invalidate_index_projections(statement, facts, self.projections, false);
        if let Some((payload, root)) = &self.projections.payload
            && writes_root(statement, root)
        {
            forget_place(facts, payload);
        }
        self.update_facts(statement, facts);
    }

    fn update_facts(&self, statement: &Statement<'a>, facts: &mut Facts) {
        if let Some((_, true, place)) = local_lend(statement.text)
            && self.locals.get(place) == Some(&"usize")
        {
            forget_place(facts, place);
        }
        match statement.kind {
            StatementKind::Assign { place, value } if is_local(place) => {
                let source = operand(value);
                let immediate = source.map_or_else(
                    || self.inline_payload(value, facts),
                    |source| self.nonowning_place(source, facts),
                );
                let size = source.and_then(|source| facts.get(&format!("tag:size:{source}")).cloned());
                let tag = source.and_then(|source| facts.get(&format!("tag:{source}")).cloned());
                let ty = self.locals.get(place).copied().unwrap_or_default();
                let tuple = self.tuple_facts(place, ty, value, facts);
                forget_place(facts, place);
                if let Some(part) = GUARD_VEC_PART.captures(value)
                    && facts.remove(&format!("tag:guard_parts:{}", &part[1])).is_some()
                {
                    let dest = format!("(*{place})");
                    if self.trackable(&dest) {
                        facts.insert(format!("tag:size:{dest}"), "0".to_owned());
                    }
                }
                if self.escaped(place) {
                    return;
                }
                facts.extend(tuple);
                if immediate || self.tags.immediate_value(value) || self.known_empty_product(ty, value, facts) {
                    facts.insert(format!("immediate:{place}"), "yes".to_owned());
                }
                if let Some(size) = size {
                    facts.insert(format!("tag:size:{place}"), size);
                }
                let mut tag = tag.or_else(|| self.tags.unit_variant_tag(ty, value).map(str::to_owned));
                let option = option_arg(ty).is_some();
                let result = result_args(ty).is_some();
                if option || result {
                    if let Some(source) = source {
                        forward_return_effects(facts, source, place, None);
                    }
                    if option && OPTION_NONE.is_match(value) {
                        facts.insert(format!("tag:size:{place}"), "0".to_owned());
                        tag = Some("0".to_owned());
                    } else if let Some((head, _)) = split_top_level(value, "(")
                        && PAYLOAD_CONSTRUCTION.is_match(head)
                    {
                        if option && head.ends_with("::Some") || result && head.ends_with("::Err") {
                            tag = Some("1".to_owned());
                        } else if result && head.ends_with("::Ok") {
                            tag = Some("0".to_owned());
                        }
                    }
                }
                if result && self.immediate_success(value, facts) {
                    facts.insert(format!("ok_immediate:{place}"), "yes".to_owned());
                }
                if let Some(tag) = tag {
                    facts.insert(format!("tag:{place}"), tag);
                }
                if let Some(scalar) = SCALAR.captures(value) {
                    let scalar = &scalar[1];
                    let scalar = match scalar {
                        "true" => "1",
                        "false" => "0",
                        value => value.split('_').next().unwrap_or(value),
                    };
                    facts.insert(place.to_owned(), scalar.to_owned());
                } else if let Some(scalar) = source.and_then(|source| facts.get(source)).cloned() {
                    facts.insert(place.to_owned(), scalar);
                } else if let Some(borrowed) = SHARED_TAG.captures(value)
                    && let Some(owner) = self.shared_tags.get(&borrowed[1])
                    && self.trackable(owner)
                {
                    facts.insert(place.to_owned(), format!("tag:{owner}"));
                } else if let Some(tag) = value
                    .strip_prefix("discriminant(")
                    .and_then(|value| value.strip_suffix(')'))
                    .filter(|tag| self.trackable(tag))
                {
                    if option_arg(&place_type(tag, self.locals)).is_some()
                        && facts.get(&format!("tag:size:{tag}")).is_some_and(|size| size == "0")
                    {
                        facts.insert(format!("tag:{tag}"), "0".to_owned());
                    }
                    facts.insert(place.to_owned(), format!("tag:{tag}"));
                    forward_return_effects(facts, tag, place, None);
                } else if let Some(values) = unsigned_binop(value, facts) {
                    if let Some(overflow) = values.1 {
                        facts.insert(format!("field0:{place}"), values.0);
                        facts.insert(format!("field1:{place}"), overflow);
                    } else {
                        facts.insert(place.to_owned(), values.0);
                    }
                } else if let Some(test) = length_test(value, facts) {
                    facts.insert(place.to_owned(), test);
                } else if let Some(projection) = INT_PROJECTION.captures(value)
                    && let Some(result) = facts
                        .get(&format!("field{}:{}", &projection[2], &projection[1]))
                        .cloned()
                {
                    facts.insert(place.to_owned(), result);
                }
            }
            StatementKind::Assign { place, value } => {
                let immediate = self.tags.immediate_value(value)
                    || operand(value).is_some_and(|source| self.nonowning_place(source, facts));
                forget_place(facts, place);
                if self.trackable(place) && place_path(place).is_some() {
                    if immediate {
                        facts.insert(format!("immediate:{place}"), "yes".to_owned());
                    }
                    if let Some(tag) = self.tags.unit_variant_tag(&place_type(place, self.locals), value) {
                        facts.insert(format!("tag:{place}"), tag.to_owned());
                    }
                }
            }
            _ => {
                if let Some((place, _)) = statement.text.split_once(") = ")
                    && let Some(place) = place
                        .strip_prefix("SetDiscriminant(")
                        .or_else(|| place.strip_prefix("discriminant("))
                {
                    forget_place(facts, place);
                }
            }
        }
        self.record_variant_moves(statement, facts);
    }

    fn tuple_facts(&self, dest: &str, ty: &str, value: &str, before: &Facts) -> Facts {
        let mut result = Facts::new();
        if before.is_empty() {
            return result;
        }
        let Some((types, values)) = tuple_contents(ty).zip(tuple_contents(value)) else {
            return result;
        };
        let types: Vec<_> = fields(types, ",").collect();
        let values: Vec<_> = fields(values, ",").collect();
        if types.len() != values.len() {
            return result;
        }
        for (index, (ty, value)) in types.into_iter().zip(values).enumerate() {
            let Some(source) = operand(value) else {
                continue;
            };
            let field = format!("({dest}.{index}: {ty})");
            if let Some(tag) = before.get(&format!("tag:{source}")) {
                result.insert(format!("tag:{field}"), tag.clone());
            }
            for (tag, effect) in return_effects(before, source) {
                if !local_mentions(effect).any(|local| local == dest) {
                    remember_return_effect(&mut result, &field, tag, effect.to_owned());
                }
            }
            if self.nonowning_place(source, before) {
                result.insert(format!("immediate:{field}"), "yes".to_owned());
            }
        }
        result
    }

    fn inline_payload(&self, value: &str, facts: &Facts) -> bool {
        let Some((head, payload)) =
            split_top_level(value, "(").and_then(|(head, args)| Some((head, args.strip_suffix(')')?)))
        else {
            return false;
        };
        PAYLOAD_CONSTRUCTION.is_match(head)
            && operand(payload).is_some_and(|payload| is_local(payload) && self.nonowning_place(payload, facts))
    }

    fn immediate_success(&self, value: &str, facts: &Facts) -> bool {
        if let Some(source) = operand(value).filter(|source| is_local(source)) {
            return facts.contains_key(&format!("ok_immediate:{source}"));
        }
        let Some((head, _)) = split_top_level(value, "(") else {
            return false;
        };
        (head.starts_with("Result::") || head.starts_with("std::result::"))
            && PAYLOAD_CONSTRUCTION.is_match(head)
            && (head.ends_with("::Err") || self.inline_payload(value, facts))
    }

    fn known_empty_product(&self, ty: &str, value: &str, facts: &Facts) -> bool {
        let Some(product) = self.tags.products.get(ty) else {
            return false;
        };
        let Some((head, body)) = value
            .split_once(" { ")
            .and_then(|(head, body)| Some((head, body.strip_suffix(" }")?)))
        else {
            return false;
        };
        if !same_spelling(head, ty) {
            return false;
        }
        let named: HashMap<_, _> = fields(body, ",").filter_map(|field| field.split_once(": ")).collect();
        product.iter().all(|(field, _, _)| {
            named
                .get(field)
                .and_then(|value| operand(value))
                .is_some_and(|place| is_local(place) && self.nonowning_place(place, facts))
        })
    }

    fn record_variant_moves(&self, statement: &Statement<'a>, facts: &mut Facts) {
        if !statement.text.contains("move (") || self.tags.unit_enums.is_empty() {
            return;
        }
        let destination = statement
            .text
            .split_once(" = ")
            .and_then(|(destination, _)| place_path(destination));
        for (operand, _) in operands(statement.text, self.locals) {
            if operand.starts_with('(')
                && let Some(path) = place_path(operand)
                && !path.iter().any(|part| *part == "*" || part.starts_with('['))
                && !destination.as_ref().is_some_and(|dest| paths_overlap(&path, dest))
                && !self.escaped(operand)
                && statement
                    .text
                    .match_indices("move ")
                    .any(|(offset, _)| statement.text[offset + 5..].starts_with(operand))
            {
                facts.insert(format!("moved:{operand}"), "yes".to_owned());
            }
        }
    }

    fn nonowning_place(&self, place: &str, facts: &Facts) -> bool {
        if facts.contains_key(&format!("immediate:{place}"))
            || facts.contains_key(&format!("moved:{place}"))
            || facts.get(&format!("tag:size:{place}")).is_some_and(|size| size == "0")
        {
            return true;
        }
        if CONTINUE
            .captures(place)
            .is_some_and(|payload| facts.contains_key(&format!("continue_immediate:{}", &payload[1])))
        {
            return true;
        }
        let ty = place_type(place, self.locals);
        if ty == "HeapAllocation<'_, T>" && facts.contains_key(&format!("released:({place}.0: heap::HeapId)")) {
            return true;
        }
        if self.tags.products.get(ty.as_ref()).is_some_and(|product| {
            product
                .iter()
                .all(|(_, index, field_ty)| self.nonowning_place(&format!("({place}.{index}: {field_ty})"), facts))
        }) {
            return true;
        }
        let Some(tag) = facts.get(&format!("tag:{place}")) else {
            return false;
        };
        if matches!(ty.as_ref(), "Value" | "value::Value") {
            return self
                .tags
                .owning_tag(&ty)
                .is_some_and(|owning| excludes_tag(tag, &owning.to_string()));
        }
        let layout = self.tags.unit_enums.get(ty.as_ref());
        if self
            .tags
            .variant_fields(&ty)
            .is_some_and(|layout| self.enum_payloads_empty(place, tag, &layout, facts))
        {
            return true;
        }
        self.tags
            .owning_tag(&ty)
            .is_some_and(|owning| excludes_tag(tag, &owning.to_string()))
            || layout.is_some_and(|layout| {
                !layout.units.is_empty()
                    && tags_only(
                        tag,
                        &layout.units.values().map(String::as_str).collect(),
                        layout.payloads.len(),
                    )
            })
    }

    fn enum_payloads_empty(&self, place: &str, tag: &str, layout: &[(&str, usize)], facts: &Facts) -> bool {
        let mut empty_tags = HashSet::new();
        for (index, (variant, slots)) in layout.iter().enumerate() {
            let prefix = format!("(({place} as {variant}).");
            let empty_fields = self.empty_fields(&prefix, facts);
            if (0..*slots).all(|slot| empty_fields.contains(&slot)) {
                empty_tags.insert(index.to_string());
            }
        }
        tags_only(tag, &empty_tags.iter().map(String::as_str).collect(), layout.len())
    }

    fn empty_receiver_places(&self, facts: &Facts, arity: Option<usize>) -> EmptyPlaces {
        let root = "(*_1)";
        let whole = self.trackable(root)
            && (self.nonowning_place(root, facts)
                || arity.is_some_and(|arity| {
                    let empty = self.empty_fields("((*_1).", facts);
                    (0..arity).all(|slot| empty.contains(&slot))
                }));
        let mut empty: EmptyPlaces = facts
            .keys()
            .filter_map(|key| {
                let place = key.strip_prefix("immediate:").or_else(|| key.strip_prefix("tag:"))?;
                let place = place.strip_prefix("size:").unwrap_or(place);
                // Downcast fields require a receiver-variant precondition, not just a return tag.
                if !place.contains(" as ")
                    && let Some(path) = place_path(place)
                    && path.starts_with(&["_1", "*"])
                    && path[2..].iter().all(|slot| !slot.starts_with('['))
                    && self.trackable(place)
                    && self.nonowning_place(place, facts)
                {
                    Some(place.to_owned())
                } else {
                    None
                }
            })
            .collect();
        if whole {
            empty.insert(root.to_owned());
        }
        empty
    }

    fn empty_fields(&self, prefix: &str, facts: &Facts) -> HashSet<usize> {
        facts
            .keys()
            .filter_map(|key| {
                let member = key
                    .strip_prefix("tag:")
                    .or_else(|| key.strip_prefix("immediate:"))
                    .or_else(|| key.strip_prefix("moved:"))?;
                let member = member.strip_prefix("size:").unwrap_or(member);
                let slot = MEMBER_SLOT.captures(member.strip_prefix(prefix)?)?;
                self.nonowning_place(member, facts)
                    .then(|| slot[1].parse().ok())
                    .flatten()
            })
            .collect()
    }

    fn escaped(&self, place: &str) -> bool {
        escaped(place, &self.storage.addresses, &self.storage.escaped_fields)
    }
    fn trackable(&self, place: &str) -> bool {
        trackable_place(
            place,
            &self.storage.addresses,
            &self.storage.projected,
            &self.storage.escaped_fields,
        )
    }
}

fn writes_root(statement: &Statement<'_>, root: &str) -> bool {
    statement.text.split_once(" = ").is_some_and(|(place, _)| place == root)
}

fn normal_edges(mir: &Mir<'_>, tail: &Statement<'_>, facts: &Facts, addresses: &HashSet<&str>) -> Option<Vec<Edge>> {
    let StatementKind::Terminator { operation, edges, call } = &tail.kind else {
        return matches!(tail.text, "return;" | "unreachable;" | "resume;" | "abort;").then(Vec::new);
    };
    let edges = &mir.edges[edges.clone()];
    if operation.starts_with("switchInt(") {
        let (default, choices) = edges.split_last()?;
        if default.kind != EdgeKind::Otherwise {
            return None;
        }
        let default = default.target?;
        let choices: Vec<_> = choices
            .iter()
            .map(|edge| match edge.kind {
                EdgeKind::Case(n) => Some((n, edge.target?)),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let input = switch_place(operation);
        let Some(input) = input.filter(|place| is_local(place)) else {
            return Some(
                choices
                    .iter()
                    .map(|(_, target)| (*target, facts.clone()))
                    .chain([(default, facts.clone())])
                    .collect(),
            );
        };
        let key = facts
            .get(input)
            .filter(|value| value.starts_with("tag:"))
            .map_or(input, String::as_str);
        let known = facts.get(key).map_or("", String::as_str);
        if !known.is_empty() && !known.starts_with('!') {
            let mut targets = Vec::new();
            for value in known.split(',') {
                let target = choices
                    .iter()
                    .find(|(case, _)| *case == value)
                    .map_or(default, |(_, target)| *target);
                record_target(&mut targets, target, value);
            }
            return Some(
                targets
                    .into_iter()
                    .map(|(target, mut values)| {
                        let mut facts = facts.clone();
                        if known.contains(',') {
                            values.sort_unstable();
                            facts.insert(key.to_owned(), values.join(","));
                        }
                        (target, facts)
                    })
                    .collect(),
            );
        }
        if addresses.contains(key) {
            return Some(
                choices
                    .iter()
                    .map(|(_, target)| (*target, facts.clone()))
                    .chain([(default, facts.clone())])
                    .collect(),
            );
        }
        let mut excluded: HashSet<_> = known
            .strip_prefix('!')
            .map_or_else(HashSet::new, |values| values.split(',').collect());
        let mut targets = Vec::new();
        for (value, target) in choices {
            if excluded.insert(value) {
                record_target(&mut targets, target, value);
            }
        }
        let mut targets: Vec<_> = targets
            .into_iter()
            .map(|(target, mut values)| {
                values.sort_unstable();
                let mut facts = facts.clone();
                facts.insert(key.to_owned(), values.join(","));
                (target, facts)
            })
            .collect();
        let mut values: Vec<_> = excluded.into_iter().collect();
        values.sort_unstable();
        let mut facts = facts.clone();
        facts.insert(key.to_owned(), format!("!{}", values.join(",")));
        targets.push((default, facts));
        Some(targets)
    } else {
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
            let mut next = facts.clone();
            if let Some(call) = call {
                let call = mir.calls.get(*call)?;
                forget_place(&mut next, call.destination);
                if is_local(call.destination)
                    && !addresses.contains(call.destination)
                    && let Some(size) = SMALLVEC_INLINE_SIZE.captures(call.callee)
                {
                    next.insert(call.destination.to_owned(), size[1].to_owned());
                }
            } else if let Some((destination, _)) = tail.text.split_once(" = ") {
                forget_place(&mut next, destination);
            }
            Some(vec![(edge.target?, next)])
        } else if edges
            .iter()
            .any(|edge| matches!(edge.kind, EdgeKind::Unwind | EdgeKind::UnwindExit(_)))
        {
            Some(Vec::new())
        } else {
            None
        }
    }
}

fn record_target<'a>(targets: &mut Vec<(u32, Vec<&'a str>)>, target: u32, value: &'a str) {
    if let Some((_, values)) = targets.iter_mut().find(|(known, _)| *known == target) {
        values.push(value);
    } else {
        targets.push((target, vec![value]));
    }
}

fn switch_storage_return(statement: &Statement<'_>, before: &Facts, state: &mut Facts) {
    let StatementKind::Terminator { operation, .. } = statement.kind else {
        return;
    };
    let Some(place) = switch_place(operation) else {
        return;
    };
    let Some(test) = before.get(place) else {
        return;
    };
    let Some(condition) = state.get(test).cloned() else {
        return;
    };
    apply_return_effects(state, place, &condition);
    if let Some((comparison, arguments)) = test.strip_prefix("tag:len_").and_then(|rest| rest.split_once(':'))
        && let Some((count, size)) = arguments.split_once(':')
        && (if comparison == "eq" {
            matches!(condition.as_str(), "1" | "!0")
        } else {
            matches!(condition.as_str(), "0" | "!1")
        })
    {
        state.insert(size.to_owned(), count.to_owned());
    }
    if let Some((polarity, place)) = test.strip_prefix("tag:option:").and_then(|rest| rest.split_once(':'))
        && matches!(condition.as_str(), "0" | "1" | "!0" | "!1")
    {
        let outcome = matches!(condition.as_str(), "1" | "!0");
        let some = outcome == (polarity == "1");
        state.insert(format!("tag:{place}"), bool_tag(some).to_owned());
        apply_return_effects(state, place, bool_tag(some));
    }
    if matches!(condition.as_str(), "1" | "!0") {
        if let Some(place) = test.strip_prefix("tag:empty:") {
            state.insert(format!("tag:size:{place}"), "0".to_owned());
        } else if let Some(place) = test.strip_prefix("tag:rejects_ref:") {
            state.insert(format!("immediate:{place}"), "yes".to_owned());
        }
    }
}

fn value_tag_borrows<'a>(view: BodyView<'_, 'a>, locals: &Locals<'a>) -> HashMap<&'a str, &'a str> {
    let mut reads = HashMap::new();
    for block in view.normal_blocks() {
        let mut lends = HashMap::new();
        for statement in view.mir.rows(block) {
            if let StatementKind::Assign { value, .. } = statement.kind
                && let Some(test) = SHARED_TAG.captures(value)
                && let Some(owner) = lends.get(&test[1])
                && let Some(local) = test.get(1)
            {
                reads.insert(local.as_str(), *owner);
            }
            for local in local_mentions(statement.text) {
                lends.remove(local);
            }
            if let Some((local, false, place)) = local_lend(statement.text)
                && place_path(place).is_some()
                && locals.get(local).is_some_and(|ty| ty.starts_with('&'))
            {
                lends.insert(local, place);
            }
        }
    }
    let mut definitions = HashMap::new();
    for block in view.normal_blocks() {
        for statement in view.mir.rows(block) {
            let mut text = statement.text;
            if let StatementKind::Assign { place, value } = statement.kind
                && is_local(place)
            {
                *definitions.entry(place).or_insert(0) += 1;
                if let Some((local, false, place)) = local_lend(text)
                    && reads.get(local) == Some(&place)
                {
                    continue;
                }
                if let Some(test) = SHARED_TAG.captures(value).or_else(|| SHARED_FIELD.captures(value)) {
                    reads.remove(place);
                    let nested = test.get(1).expect("local").as_str();
                    for local in local_mentions(value).filter(|local| *local != nested) {
                        reads.remove(local);
                    }
                    continue;
                }
                text = statement.text;
            }
            for local in local_mentions(text) {
                reads.remove(local);
            }
        }
    }
    reads.retain(|place, _| definitions.get(place) == Some(&1));
    reads
}

fn length_test(value: &str, facts: &Facts) -> Option<String> {
    let (op, left, right) = unsigned_arguments(value)?;
    if op == "AddWithOverflow" {
        return None;
    }
    for (expression, literal, mut op) in [(left, right, op), (right, left, reverse(op))] {
        let Some(count) = UNSIGNED_CONST.captures(literal) else {
            continue;
        };
        let Some(size) = operand(expression)
            .and_then(|local| facts.get(local))
            .filter(|size| size.starts_with("tag:size:"))
        else {
            continue;
        };
        if let Some(known) = facts.get(size).and_then(|value| value.parse::<u128>().ok()) {
            return Some(bool_tag(compare_unsigned(op, known, count[1].parse().ok()?)?).to_owned());
        }
        if &count[1] == "0" {
            op = match op {
                "Le" => "Eq",
                "Gt" => "Ne",
                op => op,
            };
        }
        if matches!(op, "Eq" | "Ne") {
            return Some(format!("tag:len_{}:{}:{size}", op.to_ascii_lowercase(), &count[1]));
        }
    }
    None
}

fn unsigned_binop(value: &str, facts: &Facts) -> Option<(String, Option<String>)> {
    let (op, lhs, rhs) = unsigned_arguments(value)?;
    let get = |arg| {
        UNSIGNED_CONST
            .captures(arg)
            .and_then(|capture| capture[1].parse::<u128>().ok())
            .or_else(|| {
                operand(arg)
                    .filter(|place| is_local(place))
                    .and_then(|local| facts.get(local)?.parse().ok())
            })
    };
    let (left, right) = (get(lhs)?, get(rhs)?);
    if op == "AddWithOverflow" {
        let sum = left.checked_add(right)?;
        (sum < 128).then(|| (sum.to_string(), Some("0".to_owned())))
    } else {
        Some((bool_tag(compare_unsigned(op, left, right)?).to_owned(), None))
    }
}

fn unsigned_arguments(value: &str) -> Option<(&str, &str, &str)> {
    let (op, args) = value.split_once('(')?;
    if !matches!(op, "AddWithOverflow" | "Le" | "Eq" | "Ne" | "Lt" | "Ge" | "Gt") {
        return None;
    }
    let (lhs, rhs) = split_top_level(args.strip_suffix(')')?, ",")?;
    Some((op, lhs, rhs))
}

fn compare_unsigned(op: &str, a: u128, b: u128) -> Option<bool> {
    Some(match op {
        "Le" => a <= b,
        "Eq" => a == b,
        "Ne" => a != b,
        "Lt" => a < b,
        "Ge" => a >= b,
        "Gt" => a > b,
        _ => return None,
    })
}

fn reverse(op: &str) -> &str {
    match op {
        "Le" => "Ge",
        "Lt" => "Gt",
        "Ge" => "Le",
        "Gt" => "Lt",
        op => op,
    }
}
fn tuple_contents(value: &str) -> Option<&str> {
    value.strip_prefix('(')?.strip_suffix(')')
}
fn operand(value: &str) -> Option<&str> {
    value.strip_prefix("move ").or_else(|| value.strip_prefix("copy "))
}
pub(super) fn switch_place(operation: &str) -> Option<&str> {
    operand(operation.strip_prefix("switchInt(")?.strip_suffix(')')?)
}

fn tags_only(tag: &str, allowed: &HashSet<&str>, universe: usize) -> bool {
    if let Some(excluded) = tag.strip_prefix('!') {
        universe != 0
            && (0..universe)
                .map(|index| index.to_string())
                .all(|index| allowed.contains(index.as_str()) || excluded.split(',').any(|n| n == index))
    } else {
        !tag.is_empty() && tag.split(',').all(|tag| allowed.contains(tag))
    }
}

fn excludes_tag(tag: &str, forbidden: &str) -> bool {
    if let Some(excluded) = tag.strip_prefix('!') {
        excluded.split(',').any(|tag| tag == forbidden)
    } else {
        !tag.is_empty() && tag.split(',').all(|tag| tag != forbidden)
    }
}
