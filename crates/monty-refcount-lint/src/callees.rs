mod bindings;
mod callbacks;
mod cleanup;
mod constructors;
mod defaults;
mod delegates;
mod pointers;
mod required;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs, iter, slice,
    sync::LazyLock,
};

pub(crate) use bindings::Bindings;
pub(super) use callbacks::borrowing_closure;
use regex::Regex;
use syn::GenericParam;

use super::{
    BodyKind, Call, Mir,
    instances::Instance,
    policy::SourceSpan,
    statement_annotation,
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
static VEC_TO_ARRAY: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A<(\[.+; (?:N|\d+)\]) as (?:std::convert::)?TryFrom<((?:std::vec::)?Vec<.+>)>>::try_from\z")
});
static BOX_TO_ARRAY: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A<((?:std::boxed::)?Box<\[.+\]>) as (?:std::convert::)?TryInto<((?:std::boxed::)?Box<\[.+; \d+\]>)>>::try_into\z",
    )
});

#[derive(Clone, Hash, PartialEq, Eq)]
struct Signature<'a> {
    name: &'a str,
    parameters: Vec<&'a str>,
    result: &'a str,
    receiver: String,
    trait_name: String,
    vars: Vec<String>,
    method_vars: usize,
}

impl Signature<'_> {
    /// Changing an array length leaves the same element type visible to the body scan.
    /// Binding a type parameter to an owner, in contrast, needs an instantiated body proof.
    fn checked_parameter(&self, formal: &str, actual: &str, owners: &Owners) -> bool {
        let array = |s| split_top_level(bracket_contents(s)?, ";");
        let tracked = same_spelling(formal, actual)
            || array(formal)
                .zip(array(actual))
                .is_some_and(|((element, length), (ty, n))| {
                    self.vars.iter().any(|v| v == length)
                        && !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                        && same_spelling(element, ty)
                });
        tracked && owners.may_own(mutable_borrow(formal).unwrap_or(formal), true)
    }

    fn bindings<'s>(&'s self, callee: &'s str, target: Option<&'s str>) -> Option<Bindings<'s>> {
        let mut bindings = target.map_or_else(|| Bindings::new(&self.vars), |ty| Bindings::with_self(&self.vars, ty));
        if self.method_vars != 0
            && let Some(args) = callee[call_stem(callee).len()..]
                .strip_prefix("::<")
                .and_then(|args| args.strip_suffix('>'))
        {
            let mut actual = fields(args, ",").filter(|arg| !arg.starts_with('\''));
            for name in &self.vars[self.vars.len() - self.method_vars..] {
                if !bindings.matches(name, actual.next()?) {
                    return None;
                }
            }
            let extra = actual.count();
            if extra > 0
                && extra
                    != self
                        .parameters
                        .iter()
                        .map(|ty| ty.matches("impl ").count())
                        .sum::<usize>()
            {
                return None;
            }
        }
        let stem = call_stem(callee);
        if !self.receiver.is_empty()
            && stem != self.name
            && let Some((scope, _)) = stem.rsplit_once("::")
        {
            if let Some((receiver, tr)) = trait_parts(scope) {
                if !bindings.matches(&self.trait_name, tr) || !bindings.matches(&self.receiver, receiver) {
                    return None;
                }
            } else if let Some((_, receiver)) = scope.split_once("::<impl ") {
                if !bindings.matches(&self.receiver, receiver.strip_suffix('>')?) {
                    return None;
                }
            } else if let Some((_, args)) = scope.split_once("::<")
                && !scope.contains("<impl at ")
            {
                let (_, formal) = generic(&self.receiver)?;
                if !bindings.list(formal, args.strip_suffix('>')?, ",") {
                    return None;
                }
            }
        }
        Some(bindings)
    }
}

#[derive(Default)]
pub(super) struct Callees<'a> {
    signatures: Vec<Signature<'a>>,
    instantiable: HashSet<&'a str>,
    unary_cleanup: HashMap<&'a str, Option<(&'a str, &'a str)>>,
    direct: HashMap<&'a str, Vec<usize>>,
    methods: HashMap<&'a str, Vec<usize>>,
    traits: HashMap<&'a str, Vec<usize>>,
    receivers: HashMap<&'a str, Vec<usize>>,
    closures: HashMap<&'a str, Vec<usize>>,
    invokers: HashSet<(usize, usize)>,
    native_pointers: Vec<String>,
    constructed: HashMap<&'a str, HashSet<usize>>,
    variants: HashMap<&'a str, constructors::Variant<'a>>,
    payload_constructors: HashMap<&'a str, (&'a str, &'a str)>,
    required: HashMap<usize, required::Required<'a>>,
    defaults: HashMap<String, defaults::Dispatch<'a>>,
    delegates: HashMap<String, (usize, &'a str, Option<&'a str>)>,
}

impl<'a> Callees<'a> {
    pub(super) fn collect(mir: &Mir<'a>) -> Self {
        let mut inventory = Self::default();
        let bodies = mir.runtime_functions();
        let mut sources = HashMap::new();
        let mut seen = HashMap::new();
        let lines: Vec<_> = mir.source.lines().collect();
        for body in &mir.bodies {
            let BodyKind::Function { name, ctfe } = body.kind else {
                continue;
            };
            let Some((inputs, result)) = signature(body) else {
                continue;
            };
            let parameters: Vec<_> = fields(inputs, ",")
                .filter_map(|parameter| parameter.split_once(": ").map(|(_, ty)| ty))
                .collect();
            let (mut receiver, trait_name, mut vars) =
                impl_identity(name, parameters.first().copied().unwrap_or(""), &mut sources);
            let method = name.rsplit("::").next().unwrap_or(name);
            if !ctfe
                && method.starts_with(char::is_uppercase)
                && bodies.get(name).is_some_and(Option::is_some)
                && let Some(variant) = constructors::Variant::from_body(mir.view(body), name, &parameters, result)
            {
                inventory.variants.insert(name, variant);
            }
            let closure = parameters
                .first()
                .copied()
                .map(unborrow)
                .filter(|ty| method.starts_with("{closure#") && ty.starts_with("{closure@"));
            let invokes_callback = callbacks::callback_invoker(mir, body, &parameters);
            let from_impl = name.contains("<impl at ");
            let has_trait = !trait_name.is_empty();
            let impl_vars = vars.len();
            if let Some(ret) = mir.locals[body.locals.clone()].iter().find(|l| l.name == "_0")
                && let Some(span) = statement_annotation(lines[ret.line - 1]).1.and_then(SourceSpan::parse)
                && let Some(decl) = method_declaration(span, method, &mut sources)
            {
                if impl_vars == 0
                    && !has_trait
                    && (!from_impl || !receiver.is_empty())
                    && decl.generics.params.len() == 1
                    && let Some(GenericParam::Type(param)) = decl.generics.params.first()
                    && bodies.get(name).is_some_and(Option::is_some)
                    && Instance::supports(mir.view(body), &param.ident.to_string())
                {
                    inventory.instantiable.insert(name);
                }
                vars.extend(decl.generics.params.into_iter().filter_map(|p| match p {
                    GenericParam::Type(p) => Some(p.ident.to_string()),
                    GenericParam::Const(p) => Some(p.ident.to_string()),
                    GenericParam::Lifetime(_) => None,
                }));
            }
            // The derive span has no source signature. Its sibling from_args at the same
            // span identifies Self, while bind and bind_mut return the callback's result.
            if from_impl
                && receiver.is_empty()
                && matches!(method, "bind" | "bind_mut")
                && vars.is_empty()
                && parameters.first().is_some_and(|ty| same_spelling(ty, "ArgValues"))
                && parameters.last() == Some(&"F")
                && let Some(("R", error)) = result_args(result)
                && let Some((scope, _)) = name.rsplit_once("::")
                && let Some(Some(extractor)) = bodies.get(format!("{scope}::from_args").as_str())
                && let Some((args, output)) = signature(extractor)
                && inputs.rsplit_once(", ").is_some_and(|(prefix, _)| prefix == args)
                && let Some((ty, err)) = result_args(output)
                && err == error
            {
                ty.clone_into(&mut receiver);
                vars.extend(["R".to_owned(), "F".to_owned()]);
            }
            let method_vars = vars.len() - impl_vars;
            let signature = Signature {
                name,
                parameters,
                result,
                receiver,
                trait_name,
                vars,
                method_vars,
            };
            if !ctfe
                && method == "drop_with"
                && bodies.get(name).is_some_and(Option::is_some)
                && let Some((header, false)) = impl_header(name, &mut sources)
            {
                inventory.index_unary_cleanup(mir.view(body), &signature, &header);
            }
            let id = if let Some(id) = seen.get(&signature) {
                *id
            } else {
                let id = inventory.signatures.len();
                seen.insert(signature.clone(), id);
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
                .any(|line| statement_annotation(line).0 == "    debug self => _1;")
            {
                insert(&mut inventory.receivers, method, id);
            }
        }
        inventory.defaults = defaults::collect(mir, &inventory, &bodies, mir.calls.iter().map(|call| call.callee));
        inventory.index_required(mir, &bodies);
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
            let callee = match &name {
                Cow::Owned(converted) => converted,
                Cow::Borrowed(_) => call.callee,
            };
            let Some(mut bindings) = body.bindings(callee, None) else {
                continue;
            };
            let delegated = self.delegates.get(call.callee).is_some_and(|(selected, short, full)| {
                selected == id
                    && types
                        .first()
                        .and_then(|(actual, _)| generic(actual))
                        .is_some_and(|(_, ty)| ty == *short || Some(ty) == *full)
            });
            if body.parameters.len() == types.len()
                && bindings.matches(body.result, destination)
                && matches_name(&name, body)
                && (delegated || inherited.is_none_or(|dispatch| dispatch.selects_override(self, body)))
                && (body
                    .parameters
                    .iter()
                    .zip(&types)
                    .enumerate()
                    .all(|(index, (formal, (actual, tracked)))| {
                        if *tracked {
                            bindings.matches(formal, actual)
                                && ((delegated && index == 0) || body.checked_parameter(formal, actual, owners))
                        } else {
                            actual.is_empty() || bindings.matches(formal, actual)
                        }
                    })
                    || (owners.may_own(destination, false) && self.stores_arguments(call.callee, body, &types)))
            {
                if found {
                    return false;
                }
                found = true;
            }
        }
        found || inherited.is_some_and(|dispatch| dispatch.forwards(self, call.callee, &types, destination, owners))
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
                    || (matches_name(stem, body)
                        && body.bindings(callee, None).is_some()
                        && inherited.is_none_or(|d| d.selects_override(self, body)))
            })
    }

    /// A `Result` residual delegates error conversion to `From::from`.
    /// Accept only a local body whose parameter is already tracked by the scanner.
    pub(super) fn check_from(&self, source: &str, target: &str, owners: &Owners) -> bool {
        let callee = format!("<{target} as From<{source}>>::from");
        self.unique_signature(&callee).is_some_and(|body| {
            body.vars.is_empty()
                && same_spelling(body.result, target)
                && matches!(body.parameters.as_slice(), [formal] if body.checked_parameter(formal, source, owners))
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

pub(super) fn sequence_try_into_array(callee: &str, destination: &str, source: &str) -> bool {
    let Some((array, error)) = result_args(destination) else {
        return false;
    };
    same_spelling(source, error)
        && (VEC_TO_ARRAY
            .captures(callee)
            .is_some_and(|m| same_spelling(&m[1], array) && same_spelling(&m[2], source))
            || BOX_TO_ARRAY
                .captures(callee)
                .is_some_and(|m| same_spelling(&m[1], source) && same_spelling(&m[2], array)))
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
) -> (String, String, Vec<String>) {
    fn read(
        name: &str,
        mir_receiver: &str,
        sources: &mut HashMap<String, Vec<String>>,
    ) -> Option<(String, String, Vec<String>)> {
        let (header, pyattrs) = impl_header(name, sources)?;
        let mut header = header.strip_prefix("impl")?.trim();
        let vars = declared_parameters(header);
        if let Some(args) = header.strip_prefix('<') {
            header = split_top_level(args, ">")?.1;
        }
        let head = split_top_level(header, " where ")
            .map_or(header, |(head, _)| head)
            .split('{')
            .next()?
            .trim();
        let (trait_name, receiver) = split_top_level(head, " for ").unwrap_or(("", head));
        let receiver = if !trait_name.is_empty() && receiver.starts_with('$') {
            unborrow(mir_receiver)
        } else {
            receiver
        };
        if !PATH.is_match(outer(receiver))
            || (!trait_name.is_empty() && !PATH.is_match(outer(trait_name)))
            || (pyattrs && outer(trait_name) != "PyAttrs")
        {
            return None;
        }
        let receiver = receiver.to_owned();
        let mut trait_name = if pyattrs { String::new() } else { trait_name.to_owned() };
        if let Some((path, meta)) = generic(&trait_name)
            && meta.strip_prefix('$').is_some_and(|ident| IDENTIFIER.is_match(ident))
        {
            // In `impl Trait<$ty>`, the source ties `$ty` to a MIR type if the method
            // starts with `fn method(arg: $ty)`. Without that witness leave it unresolved.
            let span = IMPL_SPAN.captures(name)?;
            let method = name.rsplit_once("::")?.1;
            let line = sources.get(&span[1])?.get(span[4].parse::<usize>().ok()?)?.trim();
            let params = line.strip_prefix("fn ")?.strip_prefix(method)?.strip_prefix('(')?;
            let (params, _) = split_top_level(params, ")")?;
            let (arg, ty) = fields(params, ",").next()?.split_once(": ")?;
            if !IDENTIFIER.is_match(arg) || ty != meta || mir_receiver.is_empty() {
                return None;
            }
            trait_name = format!("{path}<{mir_receiver}>");
        }
        Some((receiver, trait_name, vars))
    }
    read(name, mir_receiver, sources).unwrap_or_default()
}

fn impl_header<'s>(name: &str, sources: &'s mut HashMap<String, Vec<String>>) -> Option<(Cow<'s, str>, bool)> {
    let span = IMPL_SPAN.captures(name)?;
    let path = &span[1];
    let lines = sources.entry(path.to_owned()).or_insert_with_key(|p| source_lines(p));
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
    let header = if pyattrs {
        Cow::Borrowed(lines.get(end + 1)?.trim())
    } else {
        header
    };
    if !header.starts_with("impl ") && !header.starts_with("impl<") {
        return None;
    }
    Some((header, pyattrs))
}

/// Rustc locates `_0` at the return type. Only take binders from a complete function
/// signature ending at that span, not an earlier same-named declaration or macro expansion.
fn method_declaration(
    span: SourceSpan,
    method: &str,
    sources: &mut HashMap<String, Vec<String>>,
) -> Option<syn::Signature> {
    let lines = sources.entry(span.path).or_insert_with_key(|p| source_lines(p));
    let (last, before) = lines.get(..span.line)?.split_last()?;
    let column = span.column.checked_sub(1)?;
    let last = last.get(..last.char_indices().nth(column).map_or(last.len(), |(byte, _)| byte))?;
    for (i, line) in iter::once(last)
        .chain(before.iter().rev().map(String::as_str))
        .take(24)
        .enumerate()
    {
        if let Some((_, tail)) = line.split_once("fn ") {
            tail.strip_prefix(method)?.strip_prefix('<')?;
            let mut decl = format!("fn {tail}");
            if i > 0 {
                for continued in &before[before.len() + 1 - i..] {
                    decl.push('\n');
                    decl.push_str(continued);
                }
                decl.push('\n');
                decl.push_str(last);
            }
            if decl.trim_end().ends_with("->") {
                decl.push_str("()");
            }
            return syn::parse_str(&decl).ok();
        }
        if line.contains(['{', '}']) || line.trim_end().ends_with(';') {
            break;
        }
    }
    None
}

fn source_lines(path: &str) -> Vec<String> {
    fs::read_to_string(path).map_or_else(|_| Vec::new(), |s| s.lines().map(str::to_owned).collect())
}

fn declared_parameters(header: &str) -> Vec<String> {
    header
        .strip_prefix('<')
        .and_then(|s| split_top_level(s, ">"))
        .into_iter()
        .flat_map(|(params, _)| fields(params, ","))
        .filter_map(|decl| {
            let decl = decl.strip_prefix("const ").unwrap_or(decl);
            let name = decl.split([':', '=']).next()?.trim();
            IDENTIFIER.is_match(name).then(|| name.to_owned())
        })
        .collect()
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
            && same_spelling(outer(target), outer(&body.receiver))
            && same_spelling(outer(trait_name), outer(&body.trait_name));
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
                same_spelling(outer(receiver), outer(&body.receiver))
            };
    }
    if !body.receiver.is_empty() {
        return body.trait_name.is_empty() && same_spelling(outer(scope).trim_end_matches("::"), outer(&body.receiver));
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

fn outer(ty: &str) -> &str {
    ty.split('<').next().unwrap_or("").trim()
}
fn unborrow(ty: &str) -> &str {
    mutable_borrow(ty).or_else(|| ty.strip_prefix('&')).unwrap_or(ty)
}
fn bracket_contents(ty: &str) -> Option<&str> {
    ty.strip_prefix('[')?.strip_suffix(']')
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
