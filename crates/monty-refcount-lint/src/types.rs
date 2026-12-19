use std::{
    borrow::Cow,
    cell::Cell,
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
static LIFETIMES: LazyLock<Regex> = LazyLock::new(|| regex(r"\A'\w+(?:, '\w+)*\z"));
static TYPE_TOKEN: LazyLock<Regex> = LazyLock::new(|| regex(r"\b(?:(?:r#)?\w+::)*(?:r#)?\w+\b"));
static LOCAL: LazyLock<Regex> = LazyLock::new(|| regex(r"\A_\d+\z"));
pub(super) static USIZE_CONST: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[0-9]+_usize\z"));
static MOVE: LazyLock<Regex> = LazyLock::new(|| regex(r"\b(?:move|copy) "));
static MUT_BORROW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A&(?:'\w+ )?mut (.+)\z"));

pub(super) fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid MIR pattern")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Ownership {
    Plain,
    Unknown,
    Owner,
}

#[derive(Default)]
pub(super) struct Owners {
    spellings: HashSet<String>,
    plain: HashMap<String, Cell<bool>>,
    pub(super) guards: HashSet<String>,
    qualified: HashSet<String>,
    pub(super) payload_products: HashSet<String>,
    pub(super) compound: HashSet<String>,
    pub(super) fieldless: HashSet<String>,
    pub(super) configured: HashSet<String>,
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

    pub(super) fn audit_plain(&mut self, ty: String, reason: &str) -> Result<(), String> {
        if !ty.contains("::") || !TYPE_PATH.is_match(&ty) {
            Err(format!(
                "plain: `{ty}` must be an exact qualified, non-generic type path"
            ))
        } else if reason.trim().is_empty() {
            Err(format!("plain: `{ty}` requires an audit reason"))
        } else {
            match self.classification::<false>(&ty, true) {
                Ownership::Owner => Err(format!("plain: `{ty}` conflicts with a known owner or guard")),
                Ownership::Plain => Err(format!("plain: `{ty}` is already known plain")),
                Ownership::Unknown => {
                    self.plain.insert(ty, Cell::new(false));
                    Ok(())
                }
            }
        }
    }

    pub(super) fn unused_plain(&self) -> impl Iterator<Item = &str> {
        self.plain
            .iter()
            .filter_map(|(ty, used)| (!used.get()).then_some(ty.as_str()))
    }

    pub(super) fn may_own(&self, ty: &str, guards: bool) -> bool {
        // A positive owner query does not use an audit that distinguishes Unknown from Plain.
        self.classification::<false>(ty, guards) == Ownership::Owner
    }

    pub(super) fn classify(&self, ty: &str, guards: bool) -> Ownership {
        self.classification::<true>(ty, guards)
    }

    fn classification<const AUDITED: bool>(&self, ty: &str, guards: bool) -> Ownership {
        if ty.starts_with(['&', '*'])
            || ty.starts_with("fn(")
            || matches!(
                ty,
                "()" | "!"
                    | "bool"
                    | "char"
                    | "str"
                    | "f32"
                    | "f64"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "std::string::String"
                    | "std::convert::Infallible"
                    | "std::num::TryFromIntError"
            )
        {
            return Ownership::Plain;
        }
        let guarded = |name| guards && self.guards.contains(name);
        if self.spellings.contains(ty) || guarded(ty) || self.qualified.contains(ty) {
            return Ownership::Owner;
        }
        if TYPE_PATH.is_match(ty) {
            if let Some((_, base)) = ty.rsplit_once("::") {
                if self.spellings.contains(base)
                    || qualified_suffixes(ty).any(|suffix| self.spellings.contains(suffix))
                    || guarded(base)
                {
                    return Ownership::Owner;
                }
            } else if self.spellings.contains(&format!("::{ty}")) {
                return Ownership::Owner;
            }
            return if self.fieldless.contains(ty) {
                Ownership::Plain
            } else if AUDITED && let Some(used) = self.plain.get(ty) {
                used.set(true);
                Ownership::Plain
            } else {
                Ownership::Unknown
            };
        }
        if let Some(tuple) = ty.strip_prefix('(').and_then(|ty| ty.strip_suffix(')')) {
            return fields(tuple, ",")
                .filter(|t| !t.is_empty())
                .map(|t| self.classification::<AUDITED>(t, guards))
                .max()
                .unwrap_or(Ownership::Plain);
        }
        if let Some(array) = ty.strip_prefix('[').and_then(|ty| ty.strip_suffix(']')) {
            return self.classification::<AUDITED>(first_field(array, ";"), guards);
        }
        if let Some((name, arguments)) = generic(ty) {
            if matches!(name, "std::marker::PhantomData" | "core::marker::PhantomData") {
                return Ownership::Plain;
            }
            if self.spellings.contains(name) || self.spellings.contains(basename(name)) {
                return Ownership::Owner;
            }
            if container(name)
                || guarded(name)
                || self.payload_products.contains(name) && split_top_level(arguments, ",").is_none()
            {
                let payload = fields(arguments, ",")
                    .filter(|t| !t.starts_with('\''))
                    .map(|t| self.classification::<AUDITED>(t, guards))
                    .max();
                return match payload {
                    Some(Ownership::Owner) => Ownership::Owner,
                    Some(Ownership::Plain)
                        if matches!(
                            name,
                            "std::result::Result"
                                | "std::option::Option"
                                | "std::vec::Vec"
                                | "std::boxed::Box"
                                | "std::collections::BTreeMap"
                        ) =>
                    {
                        Ownership::Plain
                    }
                    None if guarded(name) => Ownership::Owner,
                    _ => Ownership::Unknown,
                };
            }
        }
        Ownership::Unknown
    }

    pub(super) fn atomic(&self, ty: &str) -> bool {
        TYPE_PATH.is_match(ty)
            && (self.configured.contains(ty) || !self.compound.contains(ty) && self.may_own(ty, false))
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
pub(super) fn aggregate_owners<'a>(
    mir: &Mir<'a>,
    known: &mut Owners,
    storage: &HashMap<String, HashMap<String, Vec<String>>>,
) -> Vec<&'a str> {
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
                let lifetime_struct = head.contains("::<'") && value.ends_with(" }");
                if !lifetime_struct && !TYPE_PATH.is_match(head) {
                    continue;
                }
                let Cow::Borrowed(ty) = place_type(place, &locals) else {
                    continue;
                };
                let matches = if lifetime_struct {
                    generic(head)
                        .zip(generic(ty))
                        .is_some_and(|((ctor, args), (path, params))| {
                            // Keep explicit storage contracts field-specific.
                            !storage.contains_key(path)
                                && args == params
                                && LIFETIMES.is_match(args)
                                && TYPE_PATH.is_match(path)
                                && ctor
                                    .strip_suffix("::")
                                    .is_some_and(|ctor| TYPE_PATH.is_match(ctor) && same_spelling(ctor, path))
                        })
                } else {
                    TYPE_PATH.is_match(ty)
                        && !container(ty)
                        && (same_spelling(head, ty)
                            || head
                                .rsplit_once("::")
                                .is_some_and(|(outer, _)| same_spelling(outer, ty)))
                };
                if !matches {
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
            if known.may_own(field, false) {
                known.compound.insert((*target).to_owned());
                if !known.may_own(target, false) {
                    if target.contains('<') {
                        known.qualified.insert((*target).to_owned());
                    } else {
                        known.insert((*target).to_owned());
                        inferred.insert(*target);
                    }
                    changed = true;
                }
                false
            } else {
                true
            }
        });
        if !changed {
            break;
        }
    }
    let short: Vec<_> = known
        .compound
        .iter()
        .filter(|ty| {
            ty.contains("::")
                && known
                    .spellings
                    .iter()
                    .filter(|other| !other.starts_with("::") && basename(other) == basename(ty))
                    .all(|other| same_spelling(other, ty))
        })
        .flat_map(|ty| {
            qualified_suffixes(ty)
                .chain(iter::once(basename(ty)))
                .map(str::to_owned)
        })
        .collect();
    known.compound.extend(short);
    qualify_lifetime_aggregates(mir, known);
    inferred.into_iter().collect()
}

/// Require a return signature and its `_0` declaration to witness the alias.
/// A short name in a local declaration may belong to a distinct type.
fn qualify_lifetime_aggregates(mir: &Mir<'_>, known: &mut Owners) {
    let local_types: HashSet<_> = mir.locals.iter().map(|local| local.ty).collect();
    let signature_types: HashSet<_> = mir
        .bodies
        .iter()
        .filter_map(signature)
        .flat_map(|(args, result)| [args, result])
        .collect();
    let mut names: HashMap<_, HashSet<_>> = HashMap::new();
    // Opaque locals print their source bounds, not the concrete types in those bounds.
    for name in local_types
        .into_iter()
        .filter(|ty| !ty.starts_with("impl "))
        .flat_map(type_tokens)
        .chain(
            signature_types
                .into_iter()
                .flat_map(type_tokens)
                .filter(|name| name.contains("::")),
        )
    {
        names.entry(basename(name)).or_default().insert(name);
    }
    let aliases: HashSet<_> = mir
        .bodies
        .iter()
        .filter_map(|body| {
            let (_, result) = signature(body)?;
            let (short, args) = generic(result)?;
            if !LIFETIMES.is_match(args) || !TYPE_PATH.is_match(short) {
                return None;
            }
            let local = mir.locals[body.locals.clone()]
                .iter()
                .find(|local| local.name == "_0")?;
            let (full, full_args) = generic(local.ty)?;
            (args == full_args
                && known.compound.contains(local.ty)
                && full.strip_suffix(short).is_some_and(|prefix| prefix.ends_with("::"))
                && names.get(basename(short)).is_some_and(|paths| {
                    paths
                        .iter()
                        .all(|path| path.contains("::") && same_spelling(path, full))
                }))
            .then(|| result.to_owned())
        })
        .collect();
    known.qualified.extend(aliases.iter().cloned());
    known.compound.extend(aliases);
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

pub(super) fn is_type_path(ty: &str) -> bool {
    TYPE_PATH.is_match(ty)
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

#[derive(Clone, Copy)]
pub(super) enum Sum<'a> {
    Option(&'a str),
    Result(&'a str, &'a str),
}

impl<'a> Sum<'a> {
    pub(super) fn parse(ty: &'a str) -> Option<Self> {
        option_arg(ty)
            .map(Self::Option)
            .or_else(|| result_args(ty).map(|(ok, err)| Self::Result(ok, err)))
    }

    pub(super) fn arms(self) -> [(&'static str, Option<&'a str>); 2] {
        match self {
            Self::Option(t) => [("None", None), ("Some", Some(t))],
            Self::Result(ok, err) => [("Ok", Some(ok)), ("Err", Some(err))],
        }
    }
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
            | "BTreeMap"
            | "std::collections::BTreeMap"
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
