mod callbacks;
mod constructors;
mod defaults;
mod pointers;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs, slice,
    sync::LazyLock,
};

pub(super) use callbacks::borrowing_closure;
use regex::Regex;

use super::{
    BodyKind, Call, Mir,
    syntax::{fields, split_top_level},
    types::{Locals, Owners, generic, mutable_borrow, place_type, regex, result_args, same_spelling, signature},
};

static IMPL_SPAN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"<impl at ([^<>]+?):(\d+):(\d+): (\d+):(\d+)>::(?:r#)?\w+$"));
static PYATTRS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A#\[(?:monty_macros::)?pyattrs(?:\(\s*pytrait_adapters\([\w,\s]*\)\s*\))?\]\z"));
static PATH: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:\w+::)*(?:r#)?\w+\z"));
static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:r#)?[\p{XID_Start}_]\p{XID_Continue}*\z"));
static INTO: LazyLock<Regex> = LazyLock::new(|| regex(r"\A<(.+) as (?:std::convert::)?Into<(.+)>>::into\z"));
static NATIVE_BIND: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:bind_native::)?bind(?:_slow)?::<(?:\d+|N)>\z"));
static PARAM_SPEC: LazyLock<Regex> = LazyLock::new(|| regex(r"\A&(?:(?:args::)?bind_native::)?ParamSpec\z"));
static BOUND: LazyLock<Regex> = LazyLock::new(|| regex(r"\A&mut (?:(?:args::)?bind_native::)?Bound<(?:\d+|N)>\z"));
static VEC_TO_ARRAY: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<(\[.+; (?:N|\d+)\]) as (?:std::convert::)?TryFrom<((?:std::vec::)?Vec<.+>)>>::try_from\z")
});
static BOX_TO_ARRAY: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<((?:std::boxed::)?Box<\[.+\]>) as (?:std::convert::)?TryInto<((?:std::boxed::)?Box<\[.+; \d+\]>)>>::try_into\z",
    )
});

#[derive(Hash, PartialEq, Eq)]
struct Signature<'a> {
    name: &'a str,
    parameters: Vec<&'a str>,
    result: &'a str,
    receiver: String,
    trait_name: String,
}

#[derive(Default)]
pub(super) struct Callees<'a> {
    signatures: Vec<Signature<'a>>,
    direct: HashMap<&'a str, Vec<usize>>,
    methods: HashMap<&'a str, Vec<usize>>,
    traits: HashMap<&'a str, Vec<usize>>,
    receivers: HashMap<&'a str, Vec<usize>>,
    closures: HashMap<&'a str, Vec<usize>>,
    invokers: HashSet<(usize, usize)>,
    native_pointers: Vec<String>,
    constructed: HashMap<&'a str, HashSet<usize>>,
    payload_constructors: HashMap<&'a str, (&'a str, &'a str)>,
    defaults: HashMap<&'a str, defaults::Dispatch<'a>>,
}

impl<'a> Callees<'a> {
    pub(super) fn collect(mir: &Mir<'a>) -> Self {
        let mut inventory = Self::default();
        let mut sources = HashMap::new();
        let mut seen = HashMap::new();
        let lines: Vec<_> = mir.source.lines().collect();
        for body in &mir.bodies {
            let BodyKind::Function { name, .. } = body.kind else {
                continue;
            };
            let Some((parameters, result)) = signature(body) else {
                continue;
            };
            let parameters: Vec<_> = fields(parameters, ",")
                .filter_map(|parameter| parameter.split_once(": ").map(|(_, ty)| ty))
                .collect();
            let (receiver, trait_name) = impl_identity(name, parameters.first().copied().unwrap_or(""), &mut sources);
            let method = name.rsplit("::").next().unwrap_or(name);
            let closure = parameters
                .first()
                .copied()
                .map(unborrow)
                .filter(|ty| method.starts_with("{closure#") && ty.starts_with("{closure@"));
            let invokes_callback = callbacks::callback_invoker(mir, body, &parameters);
            let from_impl = name.contains("<impl at ");
            let has_trait = !trait_name.is_empty();
            let signature = Signature {
                name,
                parameters,
                result,
                receiver,
                trait_name,
            };
            let id = if let Some(id) = seen.get(&signature) {
                *id
            } else {
                let id = inventory.signatures.len();
                seen.insert(
                    Signature {
                        name,
                        parameters: signature.parameters.clone(),
                        result,
                        receiver: signature.receiver.clone(),
                        trait_name: signature.trait_name.clone(),
                    },
                    id,
                );
                inventory.signatures.push(signature);
                id
            };
            if !from_impl {
                insert(&mut inventory.direct, name, id);
                if name
                    .rsplit_once("::")
                    .is_some_and(|(scope, _)| trait_parts(scope).is_some())
                {
                    insert(&mut inventory.traits, method, id);
                }
            }
            if let Some(closure) = closure {
                insert(&mut inventory.closures, closure, id);
            } else if from_impl && IDENTIFIER.is_match(method) {
                insert(&mut inventory.methods, method, id);
                if has_trait || inventory.signatures[id].receiver.is_empty() {
                    insert(&mut inventory.traits, method, id);
                }
            }
            if let Some(index) = invokes_callback {
                inventory.invokers.insert((id, index));
            }
            if lines[body.lines.start - 1..body.lines.end - 1]
                .iter()
                .any(|line| super::statement_annotation(line).0 == "    debug self => _1;")
            {
                insert(&mut inventory.receivers, method, id);
            }
        }
        inventory.defaults = defaults::collect(mir, &inventory);
        inventory.constructed = constructors::summarize(mir, &inventory);
        inventory.native_pointers = inventory.native_pointer_signatures(mir);
        inventory
    }

    pub(super) fn forwards(
        &self,
        mir: &Mir<'a>,
        call: &Call<'a>,
        destination: &str,
        moves: &[(&str, Cow<'_, str>)],
        locals: &Locals<'a>,
        owners: &Owners,
    ) -> bool {
        let mut name = Cow::Borrowed(call_stem(call.callee));
        if let Some(conversion) = INTO.captures(&name) {
            if conversion[1] == conversion[2] {
                return moves.len() == 1 && moves[0].1 == destination;
            }
            name = Cow::Owned(format!("<{} as From<{}>>::from", &conversion[2], &conversion[1]));
        }
        let arguments = mir.arguments(call);
        if let ([(place, ty)], [arg]) = (moves, arguments)
            && arg.local() == Some(*place)
            && self.wraps_payload(call.callee, ty, destination)
        {
            return true;
        }
        let inherited = self.defaults.get(call.callee);
        let (first, second) = self.candidates(&name);
        if inherited.is_none() && first.is_empty() && second.is_empty() {
            return false;
        }
        if !moves
            .iter()
            .all(|(place, _)| arguments.iter().any(|argument| argument.text == *place))
        {
            return false;
        }
        let types: Vec<_> = arguments
            .iter()
            .map(|argument| {
                (
                    place_type(argument.text, locals),
                    moves.iter().any(|(place, _)| *place == argument.text),
                )
            })
            .collect();
        let mut found = false;
        for id in first.iter().chain(second.iter().filter(|id| !first.contains(id))) {
            let body = &self.signatures[*id];
            if body.parameters.len() == types.len()
                && same_shape(body.result, destination)
                && matches_name(&name, body)
                && inherited.is_none_or(|dispatch| dispatch.selects_override(self, body))
                && (body.parameters.iter().zip(&types).all(|(formal, (actual, tracked))| {
                    if *tracked {
                        checked_parameter(formal, actual, owners)
                    } else {
                        actual.is_empty() || same_shape(formal, actual)
                    }
                }) || (owners.may_own(destination, false) && self.stores_arguments(call.callee, body, &types)))
            {
                if found {
                    return false;
                }
                found = true;
            }
        }
        found || inherited.is_some_and(|dispatch| dispatch.forwards(self, &types, destination, owners))
    }

    fn named_signatures<'s>(&'s self, callee: &'s str) -> impl Iterator<Item = &'s Signature<'a>> {
        let stem = call_stem(callee);
        let inherited = self.defaults.get(callee);
        let default = inherited.filter(|dispatch| dispatch.unoverridden(self));
        let (first, second) = if let Some(dispatch) = default {
            (slice::from_ref(&dispatch.id), &[][..])
        } else {
            self.candidates(stem)
        };
        first
            .iter()
            .chain(second.iter().filter(|id| !first.contains(id)))
            .map(|&id| &self.signatures[id])
            .filter(move |body| {
                default.is_some()
                    || (matches_name(stem, body) && inherited.is_none_or(|d| d.selects_override(self, body)))
            })
    }

    pub(super) fn all_named_bodies(&self, callee: &str, mut check: impl FnMut(&str) -> bool) -> bool {
        let mut matches = self.named_signatures(callee).peekable();
        matches.peek().is_some() && matches.all(|sig| check(sig.name))
    }

    fn unique_signature<'s>(&'s self, callee: &'s str) -> Option<&'s Signature<'a>> {
        let mut matches = self.named_signatures(callee);
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    pub(super) fn resolved_name(&self, callee: &str) -> Option<&'a str> {
        Some(self.unique_signature(callee)?.name)
    }

    fn candidates(&self, name: &str) -> (&[usize], &[usize]) {
        if let Some(ids) = self.direct.get(name) {
            return (ids, &[]);
        }
        if let Some((scope, method)) = name.rsplit_once("::")
            && IDENTIFIER.is_match(method)
        {
            if scope.contains("<impl at ") || scope.contains("<impl ") {
                return (lookup(&self.methods, method), &[]);
            }
            if !scope.starts_with('<') {
                return (lookup(&self.methods, method), lookup(&self.receivers, method));
            }
            if trait_parts(scope).is_some() {
                return (lookup(&self.traits, method), &[]);
            }
        }
        (&[], &[])
    }
}

pub(super) fn binds_native_args<'a>(mir: &Mir<'a>, call: &Call<'a>, locals: &Locals<'a>) -> bool {
    if call.callee != "invalid_receiver" && !NATIVE_BIND.is_match(call.callee) {
        return false;
    }
    let types: Vec<_> = mir.operands[call.operands.clone()]
        .iter()
        .map(|operand| place_type(operand.text, locals))
        .collect();
    let Some((vm, args)) = types.split_last() else {
        return false;
    };
    if !matches!(vm.as_ref(), "&mut VM<'_>" | "&mut bytecode::vm::VM<'_>") {
        return false;
    }
    let native_args = |ty: &str| matches!(ty, "ArgValues" | "args::ArgValues");
    if call.callee == "invalid_receiver" {
        matches!(args, [name, args] if matches!(name.as_ref(), "StaticStrings" | "intern::StaticStrings" | "intern::static_strings::StaticStrings") && native_args(args))
    } else {
        matches!(args, [spec, bound, args] if PARAM_SPEC.is_match(spec) && BOUND.is_match(bound) && native_args(args))
    }
}

pub(super) fn sequence_try_into_array(callee: &str, destination: &str, source: &str) -> bool {
    let Some((array, error)) = result_args(destination) else {
        return false;
    };
    same_shape(source, error)
        && (VEC_TO_ARRAY
            .captures(callee)
            .is_some_and(|m| same_shape(&m[1], array) && same_shape(&m[2], source))
            || BOX_TO_ARRAY
                .captures(callee)
                .is_some_and(|m| same_shape(&m[1], source) && same_shape(&m[2], array)))
}

/// The module prefix and source file shared by distinct impls in a MIR naming scope.
pub(super) fn impl_scope(name: &str) -> Option<(&str, &str)> {
    let span = IMPL_SPAN.captures(name)?;
    Some((&name[..span.get(0)?.start()], span.get(1)?.as_str()))
}

pub(super) fn impl_identity(
    name: &str,
    mir_receiver: &str,
    sources: &mut HashMap<String, Vec<String>>,
) -> (String, String) {
    fn read(name: &str, mir_receiver: &str, sources: &mut HashMap<String, Vec<String>>) -> Option<(String, String)> {
        let span = IMPL_SPAN.captures(name)?;
        let path = &span[1];
        let lines = sources.entry(path.to_owned()).or_insert_with(|| {
            fs::read_to_string(path).map_or_else(|_| Vec::new(), |text| text.lines().map(str::to_owned).collect())
        });
        let start = span[2].parse::<usize>().ok()?.checked_sub(1)?;
        let column = span[3].parse::<usize>().ok()?.checked_sub(1)?;
        let end = span[4].parse::<usize>().ok()?.checked_sub(1)?;
        let end_column = span[5].parse::<usize>().ok()?.checked_sub(1)?;
        if start > end {
            return None;
        }
        let first = lines.get(start)?;
        let last = lines.get(end)?;
        let offset = |line: &str, column| line.char_indices().map(|(i, _)| i).nth(column).unwrap_or(line.len());
        let header = if first.as_ptr() == last.as_ptr() {
            Cow::Borrowed(first.get(offset(first, column)..offset(first, end_column))?)
        } else {
            let mut parts = Vec::with_capacity(end - start + 1);
            parts.push(&first[offset(first, column)..]);
            parts.extend(lines[start + 1..end].iter().map(String::as_str));
            parts.push(&last[..offset(last, end_column)]);
            Cow::Owned(parts.join(" "))
        };
        let pyattrs = PYATTRS.is_match(&header);
        let header = if pyattrs { lines.get(end + 1)?.trim() } else { &header };
        if !header.starts_with("impl ") && !header.starts_with("impl<") {
            return None;
        }
        let mut header = header.strip_prefix("impl")?.trim();
        if let Some(args) = header.strip_prefix('<') {
            header = split_top_level(args, ">")?.1;
        }
        let head = split_top_level(header, " where ")
            .map_or(header, |(head, _)| head)
            .split('{')
            .next()?
            .trim();
        let (trait_name, receiver) =
            split_top_level(head, " for ").map_or(("", head), |(trait_name, receiver)| (outer(trait_name), receiver));
        let receiver = if !trait_name.is_empty() && receiver.starts_with('$') {
            unborrow(mir_receiver)
        } else {
            receiver
        };
        let receiver = outer(receiver);
        if !PATH.is_match(receiver)
            || (!trait_name.is_empty() && !PATH.is_match(trait_name))
            || (pyattrs && trait_name != "PyAttrs")
        {
            return None;
        }
        Some((
            receiver.to_owned(),
            if pyattrs { String::new() } else { trait_name.to_owned() },
        ))
    }
    read(name, mir_receiver, sources).unwrap_or_default()
}

fn matches_name(callee: &str, body: &Signature<'_>) -> bool {
    if callee == body.name {
        return true;
    }
    let Some((scope, method)) = callee.rsplit_once("::") else {
        return false;
    };
    if let Some((target, trait_name)) = trait_parts(scope) {
        return !body.trait_name.is_empty()
            && same_spelling(outer(target), &body.receiver)
            && same_spelling(outer(trait_name), &body.trait_name);
    }
    if let Some((module, receiver)) = scope.split_once("::<impl ") {
        let Some(receiver) = receiver.strip_suffix('>') else {
            return false;
        };
        return !receiver.is_empty()
            && body.trait_name.is_empty()
            && body
                .name
                .strip_prefix(module)
                .is_some_and(|suffix| suffix.starts_with("::<impl at "))
            && if body.receiver.is_empty() {
                body.parameters
                    .first()
                    .is_some_and(|ty| same_spelling(receiver, unborrow(ty)))
            } else {
                same_spelling(outer(receiver), &body.receiver)
            };
    }
    if !body.receiver.is_empty() {
        return body.trait_name.is_empty() && same_spelling(outer(scope).trim_end_matches("::"), &body.receiver);
    }
    method == "from_args"
        && PATH.is_match(scope)
        && same_spelling(scope, result_args(body.result).map_or(body.result, |(ok, _)| ok))
}

pub(super) fn call_stem(callee: &str) -> &str {
    for (head, args) in split_top_level(callee, "::<")
        .into_iter()
        .chain(callee.rsplit_once("::<"))
    {
        if !head.is_empty()
            && args.ends_with('>')
            && split_top_level(args, ">").is_some_and(|(_, tail)| tail.is_empty())
        {
            return head;
        }
    }
    callee
}

fn trait_parts(scope: &str) -> Option<(&str, &str)> {
    split_top_level(scope.strip_prefix('<')?.strip_suffix('>')?, " as ")
}

fn checked_parameter(formal: &str, actual: &str, owners: &Owners) -> bool {
    tracks_parameter(formal, actual) && owners.may_own(formal.strip_prefix("&mut ").unwrap_or(formal), true)
}

fn tracks_parameter(formal: &str, actual: &str) -> bool {
    let array = |ty| split_top_level(bracket_contents(ty)?, ";");
    same_spelling(formal, actual)
        || (array(formal)
            .zip(array(actual))
            .is_some_and(|((element, constant), (actual, length))| {
                generic_parameter(constant)
                    && !length.is_empty()
                    && length.bytes().all(|byte| byte.is_ascii_digit())
                    && tracks_parameter(element, actual)
            }))
}

pub(super) fn same_shape(formal: &str, actual: &str) -> bool {
    if same_spelling(formal, actual) {
        return true;
    }
    if generic_parameter(formal) || formal.starts_with("impl ") {
        return !actual.is_empty();
    }
    for borrow in ["&mut ", "&"] {
        if let Some(formal) = formal.strip_prefix(borrow) {
            return actual
                .strip_prefix(borrow)
                .is_some_and(|actual| same_shape(formal, actual));
        }
    }
    let Some(((formal, left), (actual, right))) = generic(formal).zip(generic(actual)) else {
        return false;
    };
    if !same_spelling(formal, actual) {
        return false;
    }
    let mut right = fields(right, ",");
    fields(left, ",").all(|a| right.next().is_some_and(|b| same_shape(a, b))) && right.next().is_none()
}

fn outer(ty: &str) -> &str {
    ty.split('<').next().unwrap_or("").trim()
}
fn unborrow(ty: &str) -> &str {
    mutable_borrow(ty).or_else(|| ty.strip_prefix('&')).unwrap_or(ty)
}
fn bracket_contents(ty: &str) -> Option<&str> {
    ty.strip_prefix('[')?.strip_suffix(']')
}
fn generic_parameter(ty: &str) -> bool {
    ty.len() == 1 && ty.as_bytes()[0].is_ascii_uppercase()
}
fn lookup<'a>(map: &'a HashMap<&str, Vec<usize>>, method: &str) -> &'a [usize] {
    map.get(method).map_or(&[], Vec::as_slice)
}
fn insert<'a>(map: &mut HashMap<&'a str, Vec<usize>>, name: &'a str, id: usize) {
    let ids = map.entry(name).or_default();
    if !ids.contains(&id) {
        ids.push(id);
    }
}
