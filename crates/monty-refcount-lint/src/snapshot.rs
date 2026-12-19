use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Body, BodyKind, Mir, StatementKind,
    flow::NormalGraph,
    scan::{RESULT_RESIDUAL, RESULT_TRY, is_aggregate},
    syntax::split_top_level,
    types::{Locals, Owners, Ownership, is_local, operands, place_type, regex, same_spelling, signature},
};

static ACCESS: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A<(?:__A|<__A as EnumAccess<'_>>::Variant) as (?:SeqAccess|MapAccess|EnumAccess|VariantAccess)<'_>>::",
        r"(?:next_element|next_key|next_value|variant|unit_variant|newtype_variant|tuple_variant|struct_variant)(?:::<.+>)?\z"
    ))
});
static ERROR: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A<<__A as (?:SeqAccess|MapAccess|EnumAccess)<'_>>::Error as (?:[\w:]+::)?de::Error>::",
        r"(?:missing_field|duplicate_field|invalid_length)(?:::<.+>)?\z"
    ))
});
static MISSING: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:\w+::)+_::_serde::__private\d+::de::missing_field::<.+>\z"));
static OPTION_PREDICATE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::is_(?:some|none)\z"));
static OPTION_NONE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::None\z"));
static MAP_CONSTRUCTOR: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:std::result::)?Result::<.+>::map::<.+, fn\(.+\) -> .+ \{[\w:]+::[A-Z]\w*\}>\z"));
static DEFAULT: LazyLock<Regex> = LazyLock::new(|| regex(r"\A<(.+) as std::default::Default>::default\z"));
static STANDARD_EMPTY: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<(?:(?:std::vec::)?Vec|(?:std::option::)?Option|(?:std::collections::)?BTreeMap)<.+> as std::default::Default>::default\z",
    )
});
static EMPTY_MAP: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<(?:std::collections::)?BTreeMap<.+> as std::default::Default>::default\z"));
static FIELD: LazyLock<Regex> = LazyLock::new(|| regex(r"\A_0 = (?:move|copy) \(_2\.0: (.+)\);\z"));
static ROOT: LazyLock<Regex> = LazyLock::new(|| regex(r"\b_\d+\b"));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| regex(r"&(?:raw (?:const|mut) |mut )\(*\*?(_\d+)\b"));

#[derive(Default)]
pub(super) struct Factories<'a> {
    defaults: HashSet<&'a str>,
    unwraps: HashSet<(&'a str, &'a str, &'a str)>,
}

impl<'a> Factories<'a> {
    pub(super) fn collect(mir: &Mir<'a>) -> Self {
        let mut defaults = HashMap::new();
        let mut unwraps = HashMap::new();
        for body in &mir.bodies {
            let BodyKind::Function { name, .. } = body.kind else {
                continue;
            };
            if name.ends_with(">::default") {
                if let Some(("", ty)) = signature(body)
                    && matches!(
                        ty,
                        "ModuleCache" | "GeneratorRole" | "FrameResult" | "SleepDestination" | "MissingNames"
                    )
                {
                    let good = empty_default(mir, body, ty);
                    defaults.entry(ty).and_modify(|prev| *prev &= good).or_insert(good);
                }
            } else if let Some((name, closure)) = name.rsplit_once("::")
                && closure.starts_with("{closure#")
                && visitor_name(name)
            {
                let Some((args, result)) = signature(body) else {
                    continue;
                };
                let Some((first, second)) = split_top_level(args, ",") else {
                    continue;
                };
                let Some(capture) = first.strip_prefix("_1: ").filter(|ty| ty.starts_with("{closure@")) else {
                    continue;
                };
                let Some(payload) = second
                    .strip_prefix("_2: ")
                    .filter(|ty| ty.contains("::__DeserializeWith<"))
                else {
                    continue;
                };
                let good = if let [block] = mir.view(body).blocks()
                    && block.number == 0
                    && !block.cleanup
                    && let [assign, ret] = mir.rows(block)
                {
                    ret.text == "return;"
                        && FIELD
                            .captures(assign.text)
                            .is_some_and(|m| same_spelling(&m[1], result))
                } else {
                    false
                };
                unwraps
                    .entry((capture, payload, result))
                    .and_modify(|prev| *prev &= good)
                    .or_insert(good);
            }
        }
        Self {
            defaults: defaults
                .into_iter()
                .filter_map(|(ty, known)| known.then_some(ty))
                .collect(),
            unwraps: unwraps
                .into_iter()
                .filter_map(|(key, known)| known.then_some(key))
                .collect(),
        }
    }

    pub(super) fn default(&self, callee: &str) -> bool {
        STANDARD_EMPTY.is_match(callee) || DEFAULT.captures(callee).is_some_and(|m| self.defaults.contains(&m[1]))
    }

    fn unwrap(&self, callee: &str) -> bool {
        let callee = callee.strip_prefix("std::option::").unwrap_or(callee);
        let Some((payload, suffix)) = callee
            .strip_prefix("Option::<")
            .and_then(|args| split_top_level(args, ">"))
        else {
            return false;
        };
        let Some((result, closure)) = suffix
            .strip_prefix("::map::<")
            .and_then(|args| args.strip_suffix('>'))
            .and_then(|args| split_top_level(args, ","))
        else {
            return false;
        };
        self.unwraps.contains(&(closure, payload, result))
    }

    /// Recognize only derive visitors whose calls are closed over detached inputs.
    pub(super) fn visitor(&self, mir: &Mir<'a>, body: &Body<'a>) -> bool {
        let BodyKind::Function { name, .. } = body.kind else {
            return false;
        };
        if !visitor_name(name) {
            return false;
        }
        let Some((args, _)) = signature(body) else {
            return false;
        };
        let Some((visitor, "_2: __A")) = split_top_level(args, ",") else {
            return false;
        };
        if !visitor.contains("::_serde::Deserialize<") || !visitor.contains("::__Visitor<") {
            return false;
        }
        let mut origin = false;
        for block in mir.view(body).blocks() {
            for statement in mir.rows(block) {
                if let Some(call) = mir.call(statement) {
                    let callee = call.callee;
                    if ACCESS.is_match(callee) || self.default(callee) {
                        origin = true;
                    } else if !(ERROR.is_match(callee)
                        || MISSING.is_match(callee)
                        || OPTION_PREDICATE.is_match(callee)
                        || forwarded(callee)
                        || self.unwrap(callee)
                        || (DEFAULT.is_match(callee) && mir.arguments(call).is_empty()))
                    {
                        return false;
                    }
                } else if statement.text.contains(" -> ")
                    && !["drop(", "goto -> ", "switchInt(", "assert("]
                        .iter()
                        .any(|prefix| statement.text.starts_with(prefix))
                {
                    return false;
                }
            }
        }
        origin
    }

    pub(super) fn origins(
        &self,
        mir: &Mir<'a>,
        body: &Body<'a>,
        locals: &Locals<'a>,
        owners: &Owners,
    ) -> Option<Origins<'a>> {
        let view = mir.view(body);
        let graph = NormalGraph::new(view)?;
        let addresses: HashSet<_> = view
            .normal_statements()
            .flat_map(|statement| ADDRESS.captures_iter(statement.text))
            .filter_map(|m| m.get(1).map(|m| m.as_str()))
            .collect();
        let mut origins = Origins::default();
        graph.forward(
            HashSet::new(),
            |i, present| {
                for statement in mir.rows(&view.blocks()[i]) {
                    if present.is_empty() {
                        origins.before.remove(&statement.line);
                    } else {
                        origins.before.insert(statement.line, present.clone());
                    }
                    let invoke = mir.call(statement);
                    let (destination, value) = if let Some(call) = invoke {
                        (call.destination, statement.text)
                    } else if let StatementKind::Assign { place, value } = statement.kind {
                        (place, value)
                    } else {
                        continue;
                    };
                    let Some(root) = ROOT.find(destination).map(|found| found.as_str()) else {
                        continue;
                    };
                    let ty = place_type(destination, locals);
                    let detached = if let Some(call) = invoke {
                        let callee = call.callee;
                        if ACCESS.is_match(callee) || MISSING.is_match(callee) || self.default(callee) {
                            true
                        } else if ERROR.is_match(callee) || OPTION_PREDICATE.is_match(callee) {
                            owners.classify(&ty, false) == Ownership::Plain
                        } else {
                            (forwarded(callee) || self.unwrap(callee))
                                && operands(value, locals).all(|(place, _)| detached_place(place, present))
                        }
                    } else {
                        (["copy ", "move ", "const ", "discriminant("]
                            .iter()
                            .any(|prefix| value.starts_with(prefix))
                            || OPTION_NONE.is_match(value)
                            || is_aggregate(value, &ty))
                            && operands(value, locals).all(|(place, _)| detached_place(place, present))
                    };
                    if is_local(destination) && detached && !addresses.contains(destination) {
                        origins.detached_writes.insert(statement.line);
                        present.insert(destination);
                    } else {
                        origins.detached_writes.remove(&statement.line);
                        if !detached {
                            present.remove(root);
                        }
                    }
                }
            },
            |_, _, _| None,
            |known, present| {
                let previous = known.len();
                known.retain(|p| present.contains(p));
                previous != known.len()
            },
        );
        Some(origins)
    }
}

#[derive(Default)]
pub(super) struct Origins<'a> {
    pub(super) before: HashMap<usize, HashSet<&'a str>>,
    pub(super) detached_writes: HashSet<usize>,
}

pub(super) fn detached_place(place: &str, roots: &HashSet<&str>) -> bool {
    !place.contains('*') && ROOT.find(place).is_some_and(|root| roots.contains(root.as_str()))
}

fn visitor_name(name: &str) -> bool {
    let Some((_, suffix)) = name.split_once("::_::<impl at ") else {
        return false;
    };
    let Some((span, mut suffix)) = suffix.split_once(">::deserialize::") else {
        return false;
    };
    loop {
        let Some(rest) = suffix
            .strip_prefix("<impl at ")
            .and_then(|rest| rest.strip_prefix(span))
            .and_then(|rest| rest.strip_prefix(">::"))
        else {
            return false;
        };
        match rest {
            "visit_enum" | "visit_map" | "visit_seq" => return true,
            _ => {
                if let Some(nested) = rest.strip_prefix("visit_enum::") {
                    suffix = nested;
                } else {
                    return false;
                }
            }
        }
    }
}

fn empty_default(mir: &Mir<'_>, body: &Body<'_>, ty: &str) -> bool {
    let blocks = mir.view(body).blocks();
    if ty == "ModuleCache" {
        let [first, second] = blocks else {
            return false;
        };
        let [allocate] = mir.rows(first) else {
            return false;
        };
        let [wrap, ret] = mir.rows(second) else {
            return false;
        };
        return first.number == 0
            && second.number == 1
            && !first.cleanup
            && !second.cleanup
            && mir.call(allocate).is_some_and(|call| {
                call.destination == "_1" && call.operands.is_empty() && EMPTY_MAP.is_match(call.callee)
            })
            && allocate.text.ends_with("() -> [return: bb1, unwind continue];")
            && wrap.text == "_0 = ModuleCache(move _1);"
            && ret.text == "return;";
    }
    let [block] = blocks else {
        return false;
    };
    let [assign, ret] = mir.rows(block) else {
        return false;
    };
    let variant = match ty {
        "GeneratorRole" => "Plain",
        "FrameResult" | "SleepDestination" => "Value",
        "MissingNames" => "Raise",
        _ => return false,
    };
    block.number == 0 && !block.cleanup && ret.text == "return;" && assign.text == format!("_0 = {ty}::{variant};")
}

fn forwarded(callee: &str) -> bool {
    RESULT_TRY.is_match(callee) || RESULT_RESIDUAL.is_match(callee) || MAP_CONSTRUCTOR.is_match(callee)
}
