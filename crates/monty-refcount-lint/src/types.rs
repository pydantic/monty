use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    iter,
    sync::LazyLock,
};

use regex::Regex;

use super::{
    Body, BodyKind, Mir, StatementKind,
    callees::impl_scope,
    syntax::{fields, find_top_level, split_top_level},
};

static TYPE_PATH: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:(?:r#)?\w+::)*(?:r#)?\w+\z"));
static TYPE_TOKEN: LazyLock<Regex> = LazyLock::new(|| regex(r"\b(?:(?:r#)?\w+::)*(?:r#)?\w+\b"));
static LOCAL: LazyLock<Regex> = LazyLock::new(|| regex(r"\A_\d+\z"));
pub(super) static USIZE_CONST: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[0-9]+_usize\z"));
static MOVE: LazyLock<Regex> = LazyLock::new(|| regex(r"\b(?:move|copy) "));
static MUT_BORROW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A&(?:'\w+ )?mut (.+)\z"));

pub(super) fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid MIR pattern")
}

#[derive(Default)]
pub(super) struct Owners {
    spellings: HashSet<String>,
    pub(super) guards: HashSet<String>,
    qualified: HashSet<String>,
    pub(super) payload_products: HashSet<String>,
}

impl Owners {
    pub(super) fn insert(&mut self, ty: String) {
        self.spellings.extend(qualified_suffixes(&ty).map(str::to_owned));
        if let Some((_, base)) = ty.rsplit_once("::") {
            self.spellings.insert(format!("::{base}"));
        }
        self.spellings.insert(ty);
    }

    /// The return signature and `_0` denote the same type. Qualify destructor receivers only
    /// from witnesses in the same impl module and source file. Keep the generic arguments:
    /// a witness for one instantiation doesn't establish a destructor for all instantiations.
    pub(super) fn qualify_receivers(&mut self, mir: &Mir<'_>) {
        let mut receivers = HashMap::new();
        for body in &mir.bodies {
            if let BodyKind::Function { name, .. } = body.kind
                && name.ends_with("::drop_with")
                && let Some(scope) = impl_scope(name)
                && let Some(receiver) = signature(body).and_then(|(args, _)| args.strip_prefix("_1: "))
                && let receiver = first_field(receiver, ",")
                && owner_name(receiver).is_some()
            {
                receivers.insert((scope, receiver), HashSet::new());
            }
        }
        for body in &mir.bodies {
            let BodyKind::Function { name, .. } = body.kind else {
                continue;
            };
            if name.contains("<impl at ")
                && let Some(scope) = impl_scope(name)
                && let Some((_, result)) = signature(body)
                && let Some(witnesses) = receivers.get_mut(&(scope, result))
                && let Some(local) = mir.locals[body.locals.clone()].iter().find(|local| local.name == "_0")
            {
                witnesses.insert(local.ty);
            }
        }
        for ((_, receiver), witnesses) in receivers {
            if witnesses.len() == 1
                && let Some(ty) = witnesses.into_iter().next()
            {
                let (short, args) = generic(receiver).unwrap_or((receiver, ""));
                let (long, local_args) = generic(ty).unwrap_or((ty, ""));
                if args == local_args
                    && long.strip_suffix(short).is_some_and(|prefix| prefix.ends_with("::"))
                    && TYPE_PATH.is_match(long)
                {
                    self.qualified.insert(ty.to_owned());
                }
            }
        }
    }

    pub(super) fn may_own(&self, ty: &str, guards: bool) -> bool {
        if ty.starts_with(['&', '*']) {
            return false;
        }
        let guarded = |name| guards && self.guards.contains(name);
        if self.spellings.contains(ty) || guarded(ty) || self.qualified.contains(ty) {
            return true;
        }
        if TYPE_PATH.is_match(ty) {
            if let Some((_, base)) = ty.rsplit_once("::") {
                return self.spellings.contains(base)
                    || qualified_suffixes(ty).any(|suffix| self.spellings.contains(suffix))
                    || guarded(base);
            }
            return self.spellings.contains(&format!("::{ty}"));
        }
        if let Some(tuple) = ty.strip_prefix('(').and_then(|ty| ty.strip_suffix(')')) {
            return fields(tuple, ",").any(|item| self.may_own(item, guards));
        }
        if let Some(array) = ty.strip_prefix('[').and_then(|ty| ty.strip_suffix(']')) {
            return self.may_own(first_field(array, ";"), guards);
        }
        if let Some((name, arguments)) = generic(ty) {
            if self.spellings.contains(name) || self.spellings.contains(basename(name)) {
                return true;
            }
            if container(name) || guarded(name) || self.payload_products.contains(name) {
                return (guarded(name) && fields(arguments, ",").all(|arg| arg.starts_with('\'')))
                    || fields(arguments, ",").any(|item| self.may_own(item, guards));
            }
        }
        false
    }
}

/// Find receivers of contextual destructors and nonempty heap cleanup hooks.
#[must_use]
pub fn discover_context_owners<'a>(mir: &Mir<'a>) -> BTreeSet<&'a str> {
    let mut owners = BTreeSet::new();
    for body in &mir.bodies {
        if !matches!(body.kind, BodyKind::Function { .. }) {
            continue;
        }
        if body.header.contains("::drop_with(_1: ")
            && let Some(receiver) = signature(body).and_then(|(args, _)| args.strip_prefix("_1: "))
        {
            owners.extend(owner_name(receiver));
        } else if (body.header.contains("::py_dec_ref_ids(_1: &mut ")
            || body.header.starts_with("fn py_dec_ref_ids_for_data(_1: &mut "))
            && let Some((_, receiver)) = body.header.split_once("(_1: &mut ")
            && mir.blocks[body.blocks.clone()]
                .iter()
                .any(|block| mir.rows(block).iter().any(|statement| statement.text != "return;"))
        {
            owners.extend(owner_name(receiver));
        }
    }
    owners
}

pub(super) fn enum_owners<'a>(mir: &Mir<'a>, known: &Owners) -> BTreeSet<&'a str> {
    let mut owners = BTreeSet::new();
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        let Some((scope, variant)) = name.rsplit_once("::") else {
            continue;
        };
        if !variant.starts_with(char::is_uppercase) || !TYPE_PATH.is_match(scope) {
            continue;
        }
        let Some((parameters, result)) = signature(body) else {
            continue;
        };
        if !same_spelling(scope, result.split_once('<').map_or(result, |(outer, _)| outer))
            || !fields(parameters, ",").any(|parameter| {
                parameter
                    .split_once(": ")
                    .is_some_and(|(_, ty)| known.may_own(ty, false))
            })
        {
            continue;
        }
        if let Some(declaration) = mir.locals[body.locals.clone()].iter().find(|local| local.name == "_0")
            && same_spelling(declaration.ty, result)
            && mir.blocks[body.blocks.clone()].iter().any(|block| {
                mir.rows(block).iter().any(|statement| {
                    matches!(statement.kind, StatementKind::Assign { place: "_0", value }
                        if value.strip_prefix(name).is_some_and(|tail| tail.starts_with('(') && tail.ends_with(')')))
                })
            })
        {
            owners.extend(owner_name(declaration.ty));
        }
    }
    owners
}

/// Infer concrete struct and enum owners from the typed operands of MIR constructors.
pub(super) fn aggregate_owners<'a>(mir: &Mir<'a>, known: &mut Owners) -> Vec<&'a str> {
    let mut edges = HashSet::new();
    for body in &mir.bodies {
        let Some(locals) = locals(mir, body) else {
            continue;
        };
        for block in mir.view(body).blocks() {
            for statement in mir.rows(block) {
                let StatementKind::Assign { place, value } = statement.kind else {
                    continue;
                };
                let Some((head, _)) = value.split_once(" { ").or_else(|| value.split_once('(')) else {
                    continue;
                };
                if !TYPE_PATH.is_match(head) {
                    continue;
                }
                let Cow::Borrowed(ty) = place_type(place, &locals) else {
                    continue;
                };
                if !TYPE_PATH.is_match(ty) || container(ty) || known.may_own(ty, false) {
                    continue;
                }
                if !same_spelling(head, ty)
                    && !head
                        .rsplit_once("::")
                        .is_some_and(|(outer, _)| same_spelling(outer, ty))
                {
                    continue;
                }
                edges.extend(
                    operands(value, &locals)
                        .filter_map(|(_, field)| (!field.starts_with(['&', '*'])).then_some((ty, field))),
                );
            }
        }
    }
    let mut inferred = BTreeSet::new();
    loop {
        let mut changed = false;
        edges.retain(|(target, field)| {
            if inferred.contains(target) {
                false
            } else if known.may_own(field, false) {
                known.insert((*target).to_owned());
                inferred.insert(*target);
                changed = true;
                false
            } else {
                true
            }
        });
        if !changed {
            break;
        }
    }
    inferred.into_iter().collect()
}

pub(super) fn signature<'a>(body: &Body<'a>) -> Option<(&'a str, &'a str)> {
    let BodyKind::Function { name, .. } = body.kind else {
        return None;
    };
    let arguments = body.header.strip_prefix("fn ")?.strip_prefix(name)?.strip_prefix('(')?;
    let (parameters, rest) = split_top_level(arguments, ")")?;
    let result = rest.strip_prefix("-> ")?.strip_suffix(" {")?;
    Some((parameters, result))
}

pub(super) type Locals<'a> = HashMap<&'a str, &'a str>;

pub(super) fn locals<'a>(mir: &Mir<'a>, body: &Body<'a>) -> Option<Locals<'a>> {
    let (arguments, _) = signature(body)?;
    let mut locals: Locals<'_> = fields(arguments, ",")
        .filter_map(|argument| argument.split_once(": "))
        .collect();
    locals.extend(
        mir.locals[body.locals.clone()]
            .iter()
            .map(|local| (local.name, local.ty)),
    );
    Some(locals)
}

pub(super) fn type_tokens(text: &str) -> impl Iterator<Item = &str> {
    TYPE_TOKEN.find_iter(text).map(|token| token.as_str())
}

pub(super) fn owner_name(ty: &str) -> Option<&str> {
    let ty = first_field(ty, ",");
    let mut name = ty.split_once('<').map_or(ty, |(name, _)| name);
    if matches!(name, "Box" | "std::boxed::Box")
        && let Some((_, inner)) = generic(ty)
    {
        name = inner.split_once('<').map_or(inner, |(name, _)| name);
    }
    (!container(name) && TYPE_PATH.is_match(name)).then_some(name)
}

pub(super) fn same_spelling(left: &str, right: &str) -> bool {
    left == right
        || (TYPE_TOKEN.split(left).eq(TYPE_TOKEN.split(right))
            && type_tokens(left).zip(type_tokens(right)).all(|(a, b)| {
                a == b
                    || (a.strip_suffix(b).is_some_and(|prefix| prefix.ends_with("::")))
                    || (b.strip_suffix(a).is_some_and(|prefix| prefix.ends_with("::")))
            }))
}

pub(super) fn generic(ty: &str) -> Option<(&str, &str)> {
    let (name, contents) = ty.split_once('<')?;
    Some((name, contents.strip_suffix('>')?))
}

pub(super) fn result_args(ty: &str) -> Option<(&str, &str)> {
    let (name, arguments) = generic(ty)?;
    matches!(name, "Result" | "std::result::Result").then_some(())?;
    split_top_level(arguments, ",")
}

pub(super) fn option_arg(ty: &str) -> Option<&str> {
    let (name, arguments) = generic(ty)?;
    matches!(name, "Option" | "std::option::Option").then_some(arguments)
}

pub(super) fn basename(ty: &str) -> &str {
    ty.rsplit_once("::").map_or(ty, |(_, base)| base)
}

pub(super) fn is_local(place: &str) -> bool {
    LOCAL.is_match(place)
}

pub(super) fn mutable_borrow(ty: &str) -> Option<&str> {
    MUT_BORROW.captures(ty)?.get(1).map(|m| m.as_str())
}

pub(super) fn place_type<'a>(place: &'a str, locals: &Locals<'a>) -> Cow<'a, str> {
    if place.ends_with(']')
        && let Some((base, projection)) = split_top_level(place, "[")
    {
        let ty = place_type(base, locals);
        if let Some(array) = ty.strip_prefix('[').and_then(|ty| ty.strip_suffix(']')) {
            let element = first_field(array, ";");
            if projection.contains("..") {
                return Cow::Owned(format!("[{element}]"));
            }
            return match ty {
                Cow::Borrowed(ty) => Cow::Borrowed(first_field(&ty[1..ty.len() - 1], ";")),
                Cow::Owned(_) => Cow::Owned(element.to_owned()),
            };
        }
    }
    if let Some(inner) = place.strip_prefix('(').and_then(|place| place.strip_suffix(')')) {
        if let Some((_, ty)) = split_top_level(inner, ": ") {
            return Cow::Borrowed(ty);
        }
        if let Some(place) = inner.strip_prefix('*') {
            return match place_type(place, locals) {
                Cow::Borrowed(ty) => Cow::Borrowed(unborrow(ty).unwrap_or("")),
                Cow::Owned(ty) => Cow::Owned(unborrow(&ty).unwrap_or("").to_owned()),
            };
        }
    }
    Cow::Borrowed(locals.get(place).copied().unwrap_or(""))
}

pub(super) fn operands<'a, 'l>(
    text: &'a str,
    locals: &'l Locals<'a>,
) -> impl Iterator<Item = (&'a str, Cow<'a, str>)> + use<'a, 'l> {
    MOVE.find_iter(text).filter_map(move |token| {
        let text = &text[token.end()..];
        let mut end = if let Some(projected) = text.strip_prefix('(') {
            find_top_level(projected, ")")? + 2
        } else {
            let local = text.strip_prefix('_')?;
            let digits = local.as_bytes().iter().take_while(|byte| byte.is_ascii_digit()).count();
            if digits == 0
                || local
                    .as_bytes()
                    .get(digits)
                    .is_some_and(|byte| *byte == b'_' || byte.is_ascii_alphanumeric())
            {
                return None;
            }
            digits + 1
        };
        while let Some(index) = text[end..].strip_prefix('[') {
            end += find_top_level(index, "]")? + 2;
        }
        let place = &text[..end];
        Some((place, place_type(place, locals)))
    })
}

fn unborrow(ty: &str) -> Option<&str> {
    let ty = ty.strip_prefix('&')?;
    let ty = if ty.starts_with('\'') {
        ty.split_once(' ')?.1
    } else {
        ty
    };
    Some(ty.strip_prefix("mut ").unwrap_or(ty))
}

pub(super) fn first_field<'a>(text: &'a str, separator: &str) -> &'a str {
    split_top_level(text, separator).map_or_else(|| text.trim(), |(field, _)| field)
}

fn qualified_suffixes(mut name: &str) -> impl Iterator<Item = &str> {
    iter::from_fn(move || {
        name = name.split_once("::")?.1;
        name.contains("::").then_some(name)
    })
}

fn container(ty: &str) -> bool {
    matches!(
        ty,
        "Box"
            | "ControlFlow"
            | "Option"
            | "Poll"
            | "Result"
            | "SmallVec"
            | "Vec"
            | "VecDeque"
            | "smallvec::SmallVec"
            | "smallvec::IntoIter"
            | "std::collections::VecDeque"
            | "std::collections::vec_deque::Drain"
            | "std::collections::vec_deque::IntoIter"
            | "std::boxed::Box"
            | "std::ops::ControlFlow"
            | "std::task::Poll"
            | "std::option::Option"
            | "std::result::Result"
            | "std::vec::Vec"
            | "std::vec::Drain"
            | "std::vec::IntoIter"
            | "std::array::IntoIter"
            | "std::cell::UnsafeCell"
            | "UnsafeCell"
            | "std::iter::Chain"
            | "std::iter::Once"
            | "std::iter::Rev"
            | "std::iter::Enumerate"
    )
}
