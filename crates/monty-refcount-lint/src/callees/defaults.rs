//! Local trait defaults are emitted as `Trait::method`, not as the qualified call target.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    sync::LazyLock,
};

use proc_macro2::LineColumn;
use regex::Regex;
use syn::{Item, ItemTrait, ReceiverKind, TraitItem, Visibility};

use super::{Callees, Signature, call_stem, checked_parameter, lookup, outer, same_shape, trait_parts};
use crate::{
    Body, BodyKind, Mir,
    flow::local_mentions,
    policy::SourceSpan,
    syntax::fields,
    types::{Owners, basename, generic, mutable_borrow, regex, same_spelling},
};

static SELF: LazyLock<Regex> = LazyLock::new(|| regex(r"\bSelf\b"));

pub(super) struct Dispatch<'a> {
    pub(super) id: usize,
    target: &'a str,
    method: &'a str,
    // Concrete receiver types checked in each implementation to which the default lends `self`.
    loans: Option<Vec<&'a str>>,
}

impl Dispatch<'_> {
    pub(super) fn unoverridden(&self, callees: &Callees<'_>) -> bool {
        !callees.traits.contains_key(self.method)
    }

    /// The source impl header may abbreviate a generic receiver. Require the full MIR receiver
    /// before selecting one override rather than checking the whole family.
    pub(super) fn selects_override(&self, callees: &Callees<'_>, body: &Signature<'_>) -> bool {
        let Some(formal @ ("Self" | "&Self" | "&mut Self")) = callees.signatures[self.id].parameters.first().copied()
        else {
            return false;
        };
        self.target != "Self"
            && body
                .parameters
                .first()
                .is_some_and(|ty| same_spelling(ty, &SELF.replace(formal, self.target)))
    }

    /// In open dispatch, this proves an argument arrives in an independently scanned owner slot
    /// in *every* possible body. It does not select the default for a behavioural summary.
    pub(super) fn forwards(
        &self,
        callees: &Callees<'_>,
        args: &[(Cow<'_, str>, bool)],
        result: &str,
        owners: &Owners,
    ) -> bool {
        let default = &callees.signatures[self.id];
        let instantiate = |ty| SELF.replace_all(ty, self.target);
        if args.len() != default.parameters.len() || !same_shape(&instantiate(default.result), result) {
            return false;
        }
        args.iter()
            .zip(&default.parameters)
            .enumerate()
            .all(|(i, ((actual, tracked), formal))| {
                if !tracked {
                    return if matches!(*formal, "Self" | "&Self" | "&mut Self") {
                        same_spelling(&instantiate(formal), actual)
                    } else {
                        actual.is_empty() || same_shape(&instantiate(formal), actual)
                    };
                }
                let checked_loan = i == 0
                    && *formal == "&mut Self"
                    && mutable_borrow(actual).is_some_and(|ty| same_spelling(ty, self.target))
                    && self
                        .loans
                        .as_ref()
                        .is_some_and(|types| types.iter().all(|ty| owners.may_own(ty, true)));
                (checked_parameter(formal, actual, owners) || checked_loan)
                    && implementations(callees, self.method).all(|other| {
                        other.parameters.len() != args.len() || checked_parameter(other.parameters[i], actual, owners)
                    })
            })
    }
}

/// Include unidentified and macro-generated impls. A missing source identity cannot rule out an override.
fn implementations<'s, 'a>(callees: &'s Callees<'a>, method: &str) -> impl Iterator<Item = &'s Signature<'a>> {
    lookup(&callees.traits, method)
        .iter()
        .map(|&id| &callees.signatures[id])
}

pub(super) fn collect<'a>(mir: &Mir<'a>, callees: &Callees<'a>) -> HashMap<&'a str, Dispatch<'a>> {
    let mut bodies = HashMap::new();
    for body in &mir.bodies {
        if let BodyKind::Function { name, ctfe: false } = body.kind {
            bodies.entry(name).and_modify(|slot| *slot = None).or_insert(Some(body));
        }
    }
    let mut declarations = HashMap::new();
    let mut sources = HashMap::new();
    let names: HashSet<_> = mir
        .calls
        .iter()
        .map(|call| call.callee)
        .filter(|name| name.starts_with('<'))
        .collect();
    names
        .into_iter()
        .filter_map(|name| {
            let (scope, method) = call_stem(name).rsplit_once("::")?;
            let (target, trait_ty) = trait_parts(scope)?;
            if generic(trait_ty).is_some_and(|(_, args)| !fields(args, ",").all(|arg| arg.starts_with('\''))) {
                return None;
            }
            let trait_path = outer(trait_ty);
            let [id] = *lookup(&callees.direct, &format!("{trait_path}::{method}")) else {
                return None;
            };
            let sig = &callees.signatures[id];
            let body = bodies.get(sig.name).copied().flatten()?;
            let required = declarations
                .entry(id)
                .or_insert_with(|| required_methods(mir, body, basename(trait_path), method, &mut sources))
                .as_ref()?;
            let loans = (sig.parameters.first() == Some(&"&mut Self"))
                .then(|| receiver_loans(mir, body, trait_ty, target, required, callees))
                .flatten();
            Some((
                name,
                Dispatch {
                    id,
                    target,
                    method,
                    loans,
                },
            ))
        })
        .collect()
}

/// Only private traits have their entire impl inventory in the crate dump. Bind a default
/// by its body span as well as its name: a same-named module function is not a declaration.
fn required_methods(
    mir: &Mir<'_>,
    body: &Body<'_>,
    trait_name: &str,
    method: &str,
    sources: &mut HashMap<String, Vec<ItemTrait>>,
) -> Option<HashSet<String>> {
    mir.view(body)
        .normal_statements()
        .filter_map(|row| SourceSpan::parse(row.source_span?))
        .find_map(|span| {
            let start = LineColumn {
                line: span.line,
                column: span.column.checked_sub(1)?,
            };
            let traits = sources.entry(span.path).or_insert_with_key(|path| private_traits(path));
            let defines_default = |member: &TraitItem| {
                let TraitItem::Fn(f) = member else { return false };
                f.sig.ident == method
                    && f.default.as_ref().is_some_and(|body| {
                        let span = body.brace_token.span;
                        (span.open().start()..span.close().end()).contains(&start)
                    })
            };
            let item = traits
                .iter()
                .find(|item| item.ident == trait_name && item.items.iter().any(defines_default))?;
            Some(item.items.iter().filter_map(required_loan_method).collect())
        })
}

/// With an elided receiver lifetime the impl cannot store that borrow in an out-parameter.
fn required_loan_method(member: &TraitItem) -> Option<String> {
    let TraitItem::Fn(f) = member else { return None };
    let receiver = f.sig.receiver()?;
    (f.default.is_none()
        && matches!(receiver.kind, ReceiverKind::Reference(_, None, Some(_)))
        && f.attrs.iter().all(|a| a.path().is_ident("doc")))
    .then(|| f.sig.ident.to_string())
}

fn private_traits(path: &str) -> Vec<ItemTrait> {
    let Some(file) = fs::read_to_string(path).ok().and_then(|s| syn::parse_file(&s).ok()) else {
        return Vec::new();
    };
    file.items
        .into_iter()
        .filter_map(|item| match item {
            Item::Trait(item) if !matches!(item.vis, Visibility::Public(_)) => Some(item),
            _ => None,
        })
        .collect()
}

/// `&mut Self` is not itself scanned as an owner in a default. Accept a loan only if every
/// use passes that local directly to a required receiver method with checked impls.
fn receiver_loans<'a>(
    mir: &Mir<'a>,
    body: &Body<'_>,
    trait_ty: &str,
    target: &str,
    required: &HashSet<String>,
    callees: &Callees<'a>,
) -> Option<Vec<&'a str>> {
    let mut types = Vec::new();
    for row in mir.view(body).normal_statements() {
        let count = local_mentions(row.text).filter(|&place| place == "_1").count();
        if count == 0 {
            continue;
        }
        let call = mir.call(row)?;
        let (scope, method) = call.callee.rsplit_once("::")?;
        if count != 1
            || trait_parts(scope) != Some(("Self", trait_ty))
            || !required.contains(method)
            || mir.arguments(call).first()?.local() != Some("_1")
        {
            return None;
        }
        let mut matched = false;
        for sig in implementations(callees, method) {
            // Other traits may have methods with this name. Only signatures with a mutable
            // receiver and this arity can implement the required method.
            if sig.parameters.len() == mir.arguments(call).len()
                && let Some(ty) = sig.parameters.first()?.strip_prefix("&mut ")
            {
                if sig.result.contains(['&', '*', '\'']) || sig.result.contains("impl ") {
                    return None;
                }
                matched |= same_spelling(&sig.trait_name, outer(trait_ty)) && same_spelling(ty, target);
                types.push(ty);
            }
        }
        if !matched {
            return None;
        }
    }
    Some(types)
}
