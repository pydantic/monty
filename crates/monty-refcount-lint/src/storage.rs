use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    BodyView, Call, Mir, Operand, OperandKind, StatementKind,
    callees::{Bindings, sequence_try_into_array},
    flow::{NormalGraph, local_mentions},
    places::{
        DIRECT_DEREF, EscapedFields, Facts, ReceiverEffects, escaped, forget_place, forward_return_effects, place_path,
        remember_return_effect,
    },
    snapshot::Factories,
    tags::RuntimeTags,
    types::{Locals, USIZE_CONST, generic, is_local, mutable_borrow, place_type, regex},
};

static LOCAL_LEND: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(_\d+) = &(mut )?(.+);\z"));
static LOCAL_ADDRESS: LazyLock<Regex> = LazyLock::new(|| regex(r"&(?:raw (?:const|mut) |mut )\(*\*?(_\d+)\b"));
static DEREF: LazyLock<Regex> = LazyLock::new(|| regex(r"\(\*_\d+\)"));
static STORAGE_READ: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A(?:(?:(?:(?:std::vec::)?Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)::<.+>|(?:args::)?KwargsValues|<(?:args::)?(?:ArgPosIter|KwargsValuesIter) as ExactSizeIterator>)::(len|is_empty)|",
        r"(?:std::option::)?Option::<.+>::(is_none|is_some))\z"
    ))
});
static FULL_DRAIN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:std::vec::)?Vec::<.+>::drain::<(?:std::ops::)?RangeFull>\z"));
static VEC_APPEND: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::vec::)?Vec::<.+>::append\z"));
static VEC_REMOVE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::vec::)?Vec::<.+>::(?:swap_remove|remove)\z"));
static HASH_INSERT: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:ahash::)?AHashMap::<.+>::insert\z"));
static SEQUENCE_RESERVE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:(?:std::vec::)?Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)::<.+>::(?:try_)?reserve(?:_exact)?\z",
    )
});
static GUARDED_VEC: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\Aheap_traits::DropGuard::<.+, (?:std::vec::)?Vec<.+>>::(new|as_parts_mut)\z"));
pub(super) static TABLE_TAKE_ENTRIES: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:types::hash_table::)?PyHashTable::<.+>::take_entries\z"));
static BORROWED_MAP: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<std::slice::Iter<'_, value::Value> as (?:std::iter::)?Iterator>::map::<.+>\z"));
static RANGE_MAP: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<std::ops::Range<usize> as (?:std::iter::)?Iterator>::map::<(?:std::option::)?Option<value::Value>, (\{closure@[^}]+\})>\z",
    )
});
static REPEAT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<(?:std::iter::)?RepeatWith<(\{closure@[^}]+\})> as (?:std::iter::)?Iterator>::take\z"));
static COLLECT: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<(?:std::iter::)?(?:Take|Map)<.+> as (?:std::iter::)?Iterator>::collect::<(?:std::vec::)?Vec<.+>>\z")
});
static BOX_SLICE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::vec::)?Vec::<.+>::into_boxed_slice\z"));
static LENGTH_PRESERVING_ITER: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<(?:(?:std::vec::)?Vec<.+>|(?:args::)?KwargsValues) as (?:std::iter::)?IntoIterator>::into_iter\z")
});
static NEXT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<(?:(?:std::vec|std::collections::vec_deque|std::array)::(?:IntoIter|Drain)<.+>|(?:std::iter::)?Rev<std::vec::(?:IntoIter|Drain)<.+>>) as (?:std::iter::)?Iterator>::next\z",
    )
});
// These iterators also yield exactly one item when their tracked length is nonzero.
static COUNTED_LOCAL_NEXT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<(?:args::)?(?:ArgPosIter|KwargsValuesIter) as (?:std::iter::)?Iterator>::next\z"));
static OPTION_MAP: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::map::<.+>\z"));
static PUSH_ONE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:(?:std::vec::)?Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)::<.+>::(?:push|push_back|push_front)\z",
    )
});
static SEQUENCE_NEW: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:(?:std::vec::)?Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)::<.+>::(?:new|with_capacity)\z",
    )
});
static HASH_NEW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:ahash::)?AHashMap::<.+>::new\z"));
static RESULT_BRANCH: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<(?:std::result::)?Result<.+> as (?:std::ops::)?Try>::branch\z"));
static RESULT_RESIDUAL: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<(?:std::result::)?Result<.+> as (?:std::ops::)?FromResidual<.+>>::from_residual\z"));
static VEC_INDEX: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<(?:std::vec::)?Vec<(.+)> as (?:std::ops::)?(Index|IndexMut)<usize>>::index(?:_mut)?\z")
});
static FAKE_RAW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(_\d+) = &raw const \(fake\) .+;\z"));
static PTR_METADATA: LazyLock<Regex> = LazyLock::new(|| regex(r"\A_\d+ = PtrMetadata\((?:move|copy) _\d+\);\z"));
pub(super) static SMALLVEC_INLINE_SIZE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:smallvec::)?SmallVec::<\[(?:value::)?Value; (\d+)\]>::inline_size\z"));

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    Summary,
    Element,
    GuardParts,
    TakeEntries,
    Insert,
    Replace,
    ReplaceSome,
    Swap,
    TakeDefault,
    Pop,
    Take,
    Next,
    Push,
    Drain,
    AppendSource,
    Remove,
    IsNone,
    IsSome,
    RejectsRef,
    Len,
    IsEmpty,
    Observe,
}

/// The signature accounts for every operand and the result; the effect describes the borrowed
/// storage on normal return. `TakeDefault` alone says nothing about the new contents.
pub(super) fn primitive_effect(mir: &Mir<'_>, call: &Call<'_>, locals: &Locals<'_>) -> Option<Effect> {
    const OPTION: &str = "std::option::Option<Self>";
    const OPT_SLOT: &str = "&mut std::option::Option<Self>";
    let (head, tail) = call.callee.split_once("::<")?;
    let (ty, method) = tail.rsplit_once('>')?;
    let (args, result, effect): (&[&str], _, _) = match (head, method) {
        ("std::mem::replace", "") => (&["&mut Self", "Self"], "Self", Effect::Replace),
        ("std::mem::take", "") => (&["&mut Self"], "Self", Effect::TakeDefault),
        ("std::mem::swap", "") => (&["&mut Self", "&mut Self"], "()", Effect::Swap),
        ("core::slice" | "std::slice", "::swap") => (&["&mut Self", "usize", "usize"], "()", Effect::Swap),
        ("Option" | "std::option::Option", "::replace") => (&[OPT_SLOT, "Self"], OPTION, Effect::ReplaceSome),
        ("Option" | "std::option::Option", "::take") => (&[OPT_SLOT], OPTION, Effect::Take),
        ("Vec" | "std::vec::Vec", "::pop") => (&["&mut std::vec::Vec<Self>"], OPTION, Effect::Pop),
        ("VecDeque" | "std::collections::VecDeque", "::pop_back" | "::pop_front") => {
            (&["&mut std::collections::VecDeque<Self>"], OPTION, Effect::Pop)
        }
        _ => return None,
    };
    let ty = if matches!(head, "core::slice" | "std::slice") {
        ty.strip_prefix("impl ")
            .filter(|s| s.starts_with('[') && s.ends_with(']'))?
    } else {
        ty
    };
    let operands = mir.arguments(call);
    if args.len() != operands.len() || ty.is_empty() {
        return None;
    }
    let actual: Vec<_> = operands
        .iter()
        .map(|op| match op.kind {
            OperandKind::Move | OperandKind::Copy => Some(place_type(op.text, locals)),
            OperandKind::Constant if matches!(op.text, "true" | "false") => Some(Cow::Borrowed("bool")),
            OperandKind::Constant if USIZE_CONST.is_match(op.text) => Some(Cow::Borrowed("usize")),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let destination = place_type(call.destination, locals);
    let mut bindings = Bindings::with_self(&[], ty);
    (bindings.matches(result, &destination) && args.iter().zip(&actual).all(|(f, a)| bindings.matches(f, a)))
        .then_some(effect)
}

#[derive(Default)]
pub(super) struct Storage<'a> {
    pub(super) effects: HashMap<u32, (Effect, Cow<'a, str>)>,
    pub(super) addresses: HashSet<&'a str>,
    pub(super) projected: HashSet<&'a str>,
    pub(super) escaped_fields: EscapedFields<'a>,
}

/// Associate a modeled call with the place borrowed by its single-use receiver.
pub(super) fn storage_effects<'a>(
    view: BodyView<'_, 'a>,
    graph: &NormalGraph<'_, 'a>,
    locals: &Locals<'a>,
    tags: &RuntimeTags<'_>,
    shared_tags: &HashMap<&str, &str>,
) -> Storage<'a> {
    let mir = view.mir;
    let statements = || view.normal_statements();
    let mut uses = HashMap::new();
    for line in statements() {
        for local in local_mentions(line.text) {
            *uses.entry(local).or_insert(0_usize) += 1;
        }
    }
    let lends: HashMap<_, _> = statements()
        .filter_map(|statement| {
            let (receiver, mutable, place) = local_lend(statement.text)?;
            (uses.get(receiver) == Some(&2)).then_some((receiver, (statement, mutable, place)))
        })
        .collect();
    let mut modeled = HashSet::new();
    let raw = has_exposing_raw_pointers(view, locals);
    let mut storage = Storage::default();
    if !raw {
        storage.projected.extend(
            locals
                .iter()
                .filter_map(|(&place, ty)| mutable_borrow(ty).map(|_| place)),
        );
    }
    for block in view.normal_blocks() {
        let Some(tail) = mir.rows(block).last() else {
            continue;
        };
        let call = mir.call(tail);
        let callee = call.map_or("", |call| call.callee);
        let operands = call.map_or(&[][..], |call| mir.arguments(call));
        let guard_parts = GUARDED_VEC
            .captures(callee)
            .is_some_and(|guard| &guard[1] == "as_parts_mut")
            && call.is_some_and(|call| {
                uses.get(call.destination) == Some(&3) && statements().all(|line| line.line == tail.line
                || !local_mentions(line.text).any(|local| local == call.destination)
                || matches!(line.kind, StatementKind::Assign { value, .. } if guard_part(value, call.destination)))
            });
        let element = VEC_INDEX.captures(callee);
        let first = operands.first().and_then(Operand::local);
        let effect = if tags.rejects_ref.contains(callee) {
            Some(Effect::RejectsRef)
        } else if NEXT.is_match(callee) {
            Some(Effect::Next)
        } else if PUSH_ONE.is_match(callee) {
            Some(Effect::Push)
        } else if FULL_DRAIN.is_match(callee) {
            Some(Effect::Drain)
        } else if VEC_APPEND.is_match(callee) {
            Some(Effect::AppendSource)
        } else if VEC_REMOVE.is_match(callee) {
            Some(Effect::Remove)
        } else if HASH_INSERT.is_match(callee) {
            Some(Effect::Insert)
        } else if guard_parts {
            Some(Effect::GuardParts)
        } else if TABLE_TAKE_ENTRIES.is_match(callee) {
            Some(Effect::TakeEntries)
        } else if element.is_some() {
            Some(Effect::Element)
        } else if SEQUENCE_RESERVE.is_match(callee) || SMALLVEC_INLINE_SIZE.is_match(callee) {
            Some(Effect::Observe)
        } else if let Some(call) = call
            && let Some(effect) = primitive_effect(mir, call, locals)
        {
            (effect != Effect::Swap).then_some(effect) // Neither swap loan keeps its old facts.
        } else if let Some(read) = STORAGE_READ.captures(callee) {
            Some(match read.get(1).or_else(|| read.get(2)).map(|name| name.as_str()) {
                Some("len") => Effect::Len,
                Some("is_none") => Effect::IsNone,
                Some("is_some") => Effect::IsSome,
                _ => Effect::IsEmpty,
            })
        } else {
            tags.receiver_effects.get(callee).map(|summary| {
                if COUNTED_LOCAL_NEXT.is_match(callee)
                    && (summary.always.contains("(*_1)") || summary.variants[0].contains("(*_1)"))
                {
                    Effect::Next
                } else {
                    Effect::Summary
                }
            })
        };
        let effect = effect.filter(|effect| match effect {
            Effect::Summary
            | Effect::Replace
            | Effect::ReplaceSome
            | Effect::Pop
            | Effect::Take
            | Effect::TakeDefault => true,
            Effect::Insert => operands.len() == 3,
            Effect::Push | Effect::Drain | Effect::AppendSource | Effect::Remove | Effect::Element => {
                operands.len() == 2
            }
            Effect::Observe if SEQUENCE_RESERVE.is_match(callee) => operands.len() == 2,
            _ => operands.len() == 1,
        });
        let direct = matches!(
            effect,
            Some(
                Effect::Summary
                    | Effect::Replace
                    | Effect::ReplaceSome
                    | Effect::Pop
                    | Effect::Take
                    | Effect::TakeDefault
                    | Effect::Push
                    | Effect::Next
            )
        );
        if let Some(first) = first
            && direct
            && storage.projected.contains(first)
            && let Some(effect) = effect
        {
            storage
                .effects
                .insert(block.number, (effect, Cow::Owned(format!("(*{first})"))));
        }
        if !storage.projected.is_empty() {
            for line in mir.rows(block) {
                let source = if let Some((destination, rhs)) = line.text.split_once(" = ")
                    && is_local(destination)
                {
                    rhs
                } else {
                    line.text
                };
                let source = DEREF.replace_all(source, "");
                let mut used: Vec<_> = local_mentions(&source).collect();
                if line.line == tail.line
                    && direct
                    && let Some(first) = first
                    && used.iter().filter(|&&local| local == first).count() == 1
                {
                    used.retain(|&local| local != first);
                }
                for local in used {
                    storage.projected.remove(local);
                }
            }
        }
        let Some(effect) = effect else {
            continue;
        };
        let receiver = if effect == Effect::AppendSource {
            operands[1].local()
        } else {
            first
        };
        let Some(&(lend, mutable, place)) = receiver.and_then(|receiver| lends.get(receiver)) else {
            continue;
        };
        if effect == Effect::Drain
            && !(operands[1].kind == OperandKind::Constant
                && matches!(operands[1].text, "RangeFull" | "std::ops::RangeFull"))
        {
            continue;
        }
        let shared = matches!(
            effect,
            Effect::Len | Effect::IsEmpty | Effect::IsNone | Effect::IsSome | Effect::RejectsRef
        ) || SMALLVEC_INLINE_SIZE.is_match(callee);
        if let Some(element) = element {
            if mutable != (&element[2] == "IndexMut")
                || !is_local(place)
                || locals.get(place).copied() != Some(format!("std::vec::Vec<{}>", &element[1]).as_str())
            {
                continue;
            }
        } else if mutable == shared {
            continue;
        }
        if (place_path(place).is_none() && !DIRECT_DEREF.is_match(place))
            || (place.contains('[') && !block.lines.contains(&lend.line))
            || (effect == Effect::RejectsRef && !matches!(place_type(place, locals).as_ref(), "Value" | "value::Value"))
        {
            continue;
        }
        modeled.insert(lend.line);
        if effect != Effect::Observe {
            storage.effects.insert(block.number, (effect, Cow::Borrowed(place)));
        }
    }
    for statement in statements() {
        if modeled.contains(&statement.line) {
            continue;
        }
        if let Some((receiver, mutable, place)) = local_lend(statement.text) {
            if !mutable && shared_tags.get(receiver) == Some(&place) {
                continue;
            }
            if mutable
                && !raw
                && let Some(path) = place_path(place)
                && path
                    .last()
                    .is_some_and(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
            {
                storage.escaped_fields.entry(path[0]).or_default().insert(path);
                continue;
            }
        }
        storage.addresses.extend(
            LOCAL_ADDRESS
                .captures_iter(statement.text)
                .filter_map(|address| address.get(1).map(|local| local.as_str())),
        );
    }
    storage.effects.retain(|label, (effect, place)| {
        if place.contains('*')
            && let Some(root) = local_mentions(place).next()
            && !storage.projected.contains(root)
        {
            if let Some((&root, _)) = locals.get_key_value(root) {
                storage.addresses.insert(root);
            }
            return false;
        }
        if *effect != Effect::Element {
            return true;
        }
        let destination = graph
            .rows(*label)
            .and_then(|rows| rows.last())
            .and_then(|statement| statement.text.split_once(" = "))
            .map(|(destination, _)| destination);
        if destination.is_some_and(|destination| storage.projected.contains(destination)) {
            return true;
        }
        if let Cow::Borrowed(place) = place {
            storage.addresses.insert(place);
        }
        false
    });
    storage
}

#[expect(clippy::too_many_arguments)]
pub(super) fn storage_return<'a>(
    mir: &Mir<'a>,
    call: &Call<'a>,
    effect: Option<&(Effect, Cow<'a, str>)>,
    before: &Facts,
    state: &mut Facts,
    storage: &Storage<'a>,
    tags: &RuntimeTags<'_>,
    locals: &Locals<'a>,
    defaults: &Factories<'_>,
    nonowner: impl Fn(&str, &Facts) -> bool,
) {
    let destination = call.destination;
    let callee = call.callee;
    let args = mir.arguments(call);
    let safe_destination = is_local(destination) && !escaped(destination, &storage.addresses, &storage.escaped_fields);
    let old_value = |index: usize| {
        args.get(index)
            .filter(|arg| matches!(arg.kind, OperandKind::Move | OperandKind::Copy))
            .map(|arg| arg.text)
    };
    if let Some((operation, place)) = effect {
        let Some(root) = local_mentions(place).next() else {
            return;
        };
        if local_mentions(destination).any(|local| local == root) {
            forget_place(state, place);
            return;
        }
        if *operation == Effect::Summary {
            forget_place(state, place);
            if let Some(summary) = tags.receiver_effects.get(callee) {
                apply_receiver_summary(state, place, safe_destination.then_some(destination), summary, storage);
            }
            return;
        }
        if escaped(place, &storage.addresses, &storage.escaped_fields) {
            return;
        }
        let key = format!("tag:size:{place}");
        let size = before.get(&key).map_or("", String::as_str);
        let n = size.parse::<usize>().ok();
        match operation {
            Effect::Element => {
                forget_place(state, place);
                if safe_destination && nonowner(place, before) {
                    state.insert(format!("immediate:(*{destination})"), "yes".to_owned());
                }
            }
            Effect::GuardParts => {
                forget_place(state, place);
                if safe_destination && before.contains_key(&format!("tag:guard_empty:{place}")) {
                    state.insert(format!("tag:guard_parts:{destination}"), "yes".to_owned());
                }
            }
            Effect::TakeEntries => {
                forget_place(state, place);
                state.insert(key, "0".to_owned());
            }
            Effect::Insert => {
                forget_place(state, place);
                state.insert(key, "!0".to_owned());
                if size == "0" && safe_destination {
                    state.insert(format!("tag:{destination}"), "0".to_owned());
                }
            }
            Effect::Replace | Effect::ReplaceSome | Effect::Take | Effect::TakeDefault => {
                let replacement = args.get(1).map_or("", |arg| arg.text);
                let ty = place_type(place, locals);
                forget_place(state, place);
                if safe_destination {
                    if nonowner(place, before) {
                        state.insert(format!("immediate:{destination}"), "yes".to_owned());
                    }
                    if let Some(old) = before.get(&format!("tag:{place}")) {
                        state.insert(format!("tag:{destination}"), old.clone());
                    }
                    if !size.is_empty() {
                        state.insert(format!("tag:size:{destination}"), size.to_owned());
                    }
                }
                match operation {
                    Effect::Take => {
                        state.insert(key, "0".to_owned());
                        state.insert(format!("tag:{place}"), "0".to_owned());
                    }
                    Effect::TakeDefault
                        if matches!(generic(&ty), Some(("std::vec::Vec" | "std::option::Option", _))) =>
                    {
                        state.insert(key, "0".to_owned());
                    }
                    Effect::TakeDefault
                        if defaults.default(&format!("<{ty} as std::default::Default>::default"))
                            || ty == "bytecode::vm::module_cache::ModuleCache"
                                && defaults.default("<ModuleCache as std::default::Default>::default") =>
                    {
                        state.insert(format!("immediate:{place}"), "yes".to_owned());
                    }
                    Effect::Replace | Effect::ReplaceSome => {
                        if tags.immediate_value(replacement) || old_value(1).is_some_and(|old| nonowner(old, before)) {
                            state.insert(format!("immediate:{place}"), "yes".to_owned());
                        }
                        if *operation == Effect::ReplaceSome {
                            state.insert(format!("tag:{place}"), "1".to_owned());
                        } else if let Some(tag) = tags.unit_variant_tag(&ty, replacement) {
                            state.insert(format!("tag:{place}"), tag.to_owned());
                        }
                    }
                    _ => (),
                }
            }
            Effect::Pop | Effect::Next | Effect::Push | Effect::Drain | Effect::AppendSource | Effect::Remove => {
                let exhaustion: Vec<_> = if *operation == Effect::Next {
                    state
                        .iter()
                        .filter(|(name, value)| name.starts_with("when:") && **value == key)
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect()
                } else {
                    Vec::new()
                };
                forget_place(state, place);
                state.extend(exhaustion);
                if matches!(operation, Effect::Drain | Effect::AppendSource) {
                    state.insert(key.clone(), "0".to_owned());
                } else if *operation == Effect::Push {
                    state.insert(
                        key.clone(),
                        n.filter(|&n| n < 3)
                            .map_or_else(|| "!0".to_owned(), |n| (n + 1).to_string()),
                    );
                } else if let Some(n) = n {
                    state.insert(key.clone(), n.saturating_sub(1).to_string());
                }
                if safe_destination {
                    if *operation == Effect::Drain && n.is_some() {
                        state.insert(format!("tag:size:{destination}"), size.to_owned());
                    }
                    if matches!(operation, Effect::Pop | Effect::Next) {
                        if n.is_some() || size == "!0" {
                            state.insert(format!("tag:{destination}"), bool_tag(size != "0").to_owned());
                        }
                        remember_return_effect(state, destination, "0", key);
                    }
                }
            }
            _ if safe_destination => {
                let result = match operation {
                    Effect::IsNone | Effect::IsSome => {
                        let tag = if size == "0" {
                            Some("0")
                        } else {
                            before.get(&format!("tag:{place}")).map(String::as_str)
                        };
                        let polarity = bool_tag(*operation == Effect::IsSome);
                        if let Some(tag @ ("0" | "1")) = tag {
                            bool_tag(tag == polarity).to_owned()
                        } else {
                            format!("tag:option:{polarity}:{place}")
                        }
                    }
                    Effect::RejectsRef => format!("tag:rejects_ref:{place}"),
                    Effect::Len => key,
                    Effect::IsEmpty if n.is_some() || size == "!0" => bool_tag(size == "0").to_owned(),
                    Effect::IsEmpty => format!("tag:empty:{place}"),
                    _ => return,
                };
                state.insert(destination.to_owned(), result);
            }
            _ => (),
        }
    } else if safe_destination {
        if SEQUENCE_NEW.is_match(callee) || HASH_NEW.is_match(callee) || defaults.default(callee) {
            state.insert(format!("tag:size:{destination}"), "0".to_owned());
        } else if GUARDED_VEC.captures(callee).is_some_and(|guard| &guard[1] == "new") && args.len() == 2 {
            if old_value(0).is_some_and(|old| before.get(&format!("tag:size:{old}")).is_some_and(|size| size == "0")) {
                state.insert(format!("tag:guard_empty:{destination}"), "yes".to_owned());
            }
        } else if tags.empty_execution_constructor && callee == "ExecutionState::new" && args.len() == 2 {
            if old_value(0).is_some_and(|old| before.get(&format!("tag:size:{old}")).is_some_and(|size| size == "0")) {
                state.insert(format!("immediate:{destination}"), "yes".to_owned());
            }
        } else if tags.immediate_successes.contains(callee) || RESULT_RESIDUAL.is_match(callee) {
            state.insert(format!("ok_immediate:{destination}"), "yes".to_owned());
        } else if RESULT_BRANCH.is_match(callee) && args.len() == 1 {
            if old_value(0).is_some_and(|old| before.contains_key(&format!("ok_immediate:{old}"))) {
                state.insert(format!("continue_immediate:{destination}"), "yes".to_owned());
            }
        } else if OPTION_MAP.is_match(callee) && args.len() == 2 {
            // On normal return, map preserves the discriminant and does not call its closure on None.
            if let Some(source) = old_value(0) {
                if let Some(tag) = state.get(&format!("tag:{source}")).cloned() {
                    state.insert(format!("tag:{destination}"), tag);
                }
                forward_return_effects(state, source, destination, Some("0"));
            }
        } else if nonowning_sequence_call(mir, call, locals, tags, |source| nonowner(source, before)) {
            state.insert(format!("immediate:{destination}"), "yes".to_owned());
        } else if LENGTH_PRESERVING_ITER.is_match(callee) && args.len() == 1 {
            if let Some(size) = old_value(0).and_then(|old| before.get(&format!("tag:size:{old}"))) {
                state.insert(format!("tag:size:{destination}"), size.clone());
            }
        } else if tags.borrowed_clones.contains(callee)
            || (tags.immediate_results.contains(callee)
                && matches!(locals.get(destination), Some(&("Value" | "value::Value"))))
        {
            state.insert(format!("immediate:{destination}"), "yes".to_owned());
        }
    }
}

fn apply_receiver_summary(
    state: &mut Facts,
    receiver: &str,
    result: Option<&str>,
    summary: &ReceiverEffects,
    storage: &Storage<'_>,
) {
    let rebase = |place: &str| {
        let place = place.replace("(*_1)", receiver);
        (!escaped(&place, &storage.addresses, &storage.escaped_fields)).then(|| format!("immediate:{place}"))
    };
    for place in &summary.always {
        if let Some(effect) = rebase(place) {
            state.insert(effect, "yes".to_owned());
        }
    }
    if let Some(result) = result {
        for (tag, places) in ["0", "1"].into_iter().zip(&summary.variants) {
            for place in places.difference(&summary.always) {
                if let Some(effect) = rebase(place) {
                    remember_return_effect(state, result, tag, effect);
                }
            }
        }
    }
}

fn nonowning_sequence_call(
    mir: &Mir<'_>,
    call: &Call<'_>,
    locals: &Locals<'_>,
    tags: &RuntimeTags<'_>,
    nonowner: impl Fn(&str) -> bool,
) -> bool {
    let callee = call.callee;
    if tags.inline_generators.is_empty()
        || !["::map::", "::take", "::collect::", "::into_boxed_slice", "::try_into"]
            .iter()
            .any(|word| callee.contains(word))
    {
        return false;
    }
    match mir.arguments(call) {
        [_, mapper] if BORROWED_MAP.is_match(callee) => {
            mapper.kind == OperandKind::Other
                && mapper.text == "value::Value::copy_immediate"
                && tags.inline_generators.contains(mapper.text)
        }
        [first, second] => {
            if let Some(mapper) = RANGE_MAP.captures(callee) {
                let closure = &mapper[1];
                return tags.inline_generators.contains(closure)
                    && second.kind == OperandKind::Constant
                    && second.text.strip_prefix("ZeroSized: ") == Some(closure);
            }
            if let Some(repeater) = REPEAT.captures(callee) {
                let closure = &repeater[1];
                return tags.inline_generators.contains(closure)
                    && first.kind == OperandKind::Constant
                    && first.text.strip_prefix("std::iter::").unwrap_or(first.text)
                        == format!("RepeatWith::<{closure}> {{{{ repeater: ZeroSized: {closure} }}}}");
            }
            false
        }
        [source]
            if matches!(source.kind, OperandKind::Move | OperandKind::Copy)
                && is_local(source.text)
                && nonowner(source.text) =>
        {
            COLLECT.is_match(callee)
                || BOX_SLICE.is_match(callee)
                || sequence_try_into_array(
                    callee,
                    locals.get(call.destination).copied().unwrap_or_default(),
                    locals.get(source.text).copied().unwrap_or_default(),
                )
        }
        _ => false,
    }
}

pub(super) fn local_lend(text: &str) -> Option<(&str, bool, &str)> {
    let lend = LOCAL_LEND.captures(text)?;
    Some((lend.get(1)?.as_str(), lend.get(2).is_some(), lend.get(3)?.as_str()))
}

fn guard_part(value: &str, destination: &str) -> bool {
    value
        .strip_prefix("move (")
        .and_then(|tail| tail.strip_prefix(destination))
        .is_some_and(|tail| tail.starts_with(".0: &mut ") || tail.starts_with(".1: &mut "))
}

pub(super) fn bool_tag(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

pub(super) fn has_exposing_raw_pointers(view: BodyView<'_, '_>, locals: &Locals<'_>) -> bool {
    let raw: HashSet<_> = locals
        .iter()
        .filter_map(|(&local, ty)| (ty.starts_with("*mut ") || ty.starts_with("*const ")).then_some(local))
        .collect();
    if raw.is_empty() {
        return false;
    }
    let mut definitions = HashMap::new();
    for statement in view.normal_statements() {
        let mentioned: HashSet<_> = local_mentions(statement.text)
            .filter(|place| raw.contains(place))
            .collect();
        if mentioned.is_empty() {
            continue;
        }
        if let Some(fake) = FAKE_RAW.captures(statement.text)
            && mentioned.len() == 1
            && mentioned.contains(&fake[1])
        {
            *definitions.entry(fake.get(1).expect("local").as_str()).or_insert(0) += 1;
        } else if !PTR_METADATA.is_match(statement.text) {
            return true;
        }
    }
    raw.iter().any(|place| definitions.get(place) != Some(&1))
}
