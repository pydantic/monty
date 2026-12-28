//! Local trait defaults are emitted as `Trait::method`, not as the qualified call target.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
};

use proc_macro2::LineColumn;
use syn::{Item, ItemTrait, ReceiverKind, TraitItem, Visibility};

use super::{Bindings, Callees, Signature, call_stem, lookup, outer, trait_parts};
use crate::{
    Body, Call, Mir, OperandKind,
    flow::local_mentions,
    instances::Instance,
    policy::SourceSpan,
    syntax::fields,
    types::{Locals, Owners, basename, generic, mutable_borrow, place_type, same_spelling, type_tokens},
};

pub(super) struct Dispatch<'a> {
    pub(super) id: usize,
    target: String,
    method: &'a str,
    self_loan: bool,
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
                .is_some_and(|ty| Bindings::with_self(&[], &self.target).matches(formal, ty))
    }

    /// In open dispatch, this proves an argument arrives in an independently scanned owner slot
    /// in *every* possible body. It does not select the default for a behavioural summary.
    pub(super) fn forwards(
        &self,
        callees: &Callees<'_>,
        callee: &str,
        args: &[(Cow<'_, str>, bool)],
        result: &str,
        owners: &Owners,
    ) -> bool {
        let default = &callees.signatures[self.id];
        let Some(mut bindings) = default.bindings(callee, Some(&self.target)) else {
            return false;
        };
        if args.len() != default.parameters.len() || !bindings.matches(default.result, result) {
            return false;
        }
        args.iter()
            .zip(&default.parameters)
            .enumerate()
            .all(|(i, ((actual, tracked), formal))| {
                if !tracked {
                    return if actual.is_empty() {
                        !formal.contains("Self")
                    } else {
                        bindings.matches(formal, actual)
                    };
                }
                let checked_loan = i == 0
                    && *formal == "&mut Self"
                    && mutable_borrow(actual).is_some_and(|ty| same_spelling(ty, &self.target))
                    && self
                        .loans
                        .as_ref()
                        .is_some_and(|types| types.iter().all(|ty| owners.may_own(ty, true)));
                (bindings.matches(formal, actual) && default.checked_parameter(formal, actual, owners) || checked_loan)
                    && implementations(callees, self.method).all(|other| {
                        other.parameters.len() != args.len()
                            || other.checked_parameter(other.parameters[i], actual, owners)
                    })
            })
    }
}

impl Callees<'_> {
    /// A private default with a `Self` loan, or a local function with one explicit type argument.
    pub(crate) fn instance(
        &self,
        mir: &Mir<'_>,
        call: &Call<'_>,
        result: &str,
        locals: &Locals<'_>,
        owners: &Owners,
        moves: &[(&str, Cow<'_, str>)],
    ) -> Option<Instance> {
        let (sig, parameter, target) = if let Some(dispatch) = self.defaults.get(call.callee) {
            if !dispatch.self_loan || !dispatch.unoverridden(self) {
                return None;
            }
            (&self.signatures[dispatch.id], "Self", Some(dispatch.target.as_str()))
        } else {
            if !call.callee.ends_with('>') || call.callee.starts_with('<') {
                return None;
            }
            let sig = self.unique_signature(call.callee)?;
            if !self.instantiable.contains(sig.name) {
                return None;
            }
            let [param] = sig.vars.as_slice() else { return None };
            // Direct loans of the generic value need alias and escape analysis of the pointee.
            if sig.parameters.iter().any(|p| mutable_borrow(p) == Some(param.as_str())) {
                return None;
            }
            (sig, param.as_str(), None)
        };
        let args = mir.arguments(call);
        if args.len() != sig.parameters.len() || !moves.iter().all(|(p, _)| args.iter().any(|a| a.text == *p)) {
            return None;
        }
        let types: Vec<_> = args.iter().map(|a| place_type(a.text, locals)).collect();
        let mut bindings = sig.bindings(call.callee, target)?;
        if !owners.may_own(bindings.get(parameter)?, false)
            || !args.iter().zip(&sig.parameters).any(|(a, formal)| {
                formal.strip_prefix("fn() -> ") == Some(parameter)
                    || moves.iter().any(|(p, _)| *p == a.text) && type_tokens(formal).any(|t| t == parameter)
            })
        {
            return None;
        }
        if !bindings.matches(sig.result, result)
            || !args.iter().zip(&types).zip(&sig.parameters).all(|((arg, ty), formal)| {
                if ty.is_empty() {
                    arg.kind == OperandKind::Constant && !type_tokens(formal).any(|t| t == parameter)
                } else {
                    bindings.matches(formal, ty)
                        && (!moves.iter().any(|(p, _)| *p == arg.text)
                            || type_tokens(formal).any(|t| t == parameter)
                            || sig.checked_parameter(formal, ty, owners))
                }
            })
        {
            return None;
        }
        Some(Instance {
            body: sig.name.to_owned(),
            parameter: parameter.to_owned(),
            witness: bindings.get(parameter)?.to_owned(),
        })
    }
}

/// Include unidentified and macro-generated impls. A missing source identity cannot rule out an override.
fn implementations<'s, 'a>(callees: &'s Callees<'a>, method: &str) -> impl Iterator<Item = &'s Signature<'a>> {
    lookup(&callees.traits, method)
        .iter()
        .map(|&id| &callees.signatures[id])
}

pub(super) fn collect<'a, 'n>(
    mir: &Mir<'a>,
    callees: &Callees<'a>,
    bodies: &HashMap<&str, Option<&Body<'a>>>,
    names: impl Iterator<Item = &'n str>,
) -> HashMap<String, Dispatch<'a>> {
    let mut declarations = HashMap::new();
    let mut sources = HashMap::new();
    let names: HashSet<_> = names
        .filter(|name| name.starts_with('<') && !callees.defaults.contains_key(*name))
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
            let (required, self_loan) = declarations
                .entry(id)
                .or_insert_with(|| required_methods(mir, body, basename(trait_path), method, &mut sources))
                .as_ref()?;
            let loans = (sig.parameters.first() == Some(&"&mut Self"))
                .then(|| receiver_loans(mir, body, trait_ty, target, required, callees))
                .flatten();
            Some((
                name.to_owned(),
                Dispatch {
                    id,
                    target: target.to_owned(),
                    method: sig.name.rsplit_once("::")?.1,
                    self_loan: *self_loan,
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
) -> Option<(HashSet<String>, bool)> {
    mir.view(body)
        .normal_statements()
        .filter_map(|row| SourceSpan::parse(row.source_span?))
        .find_map(|span| {
            let start = LineColumn {
                line: span.line,
                column: span.column.checked_sub(1)?,
            };
            let traits = sources.entry(span.path).or_insert_with_key(|path| private_traits(path));
            let item = traits.iter().find(|item| item.ident == trait_name)?;
            let method = item.items.iter().find_map(|m| {
                let TraitItem::Fn(f) = m else { return None };
                let span = f.default.as_ref()?.brace_token.span;
                (f.sig.ident == method && (span.open().start()..span.close().end()).contains(&start)).then_some(f)
            })?;
            let self_loan = method.sig.receiver().is_none()
                && method.sig.generics.params.is_empty()
                && item.generics.params.is_empty()
                && Instance::self_loan(mir.view(body));
            Some((item.items.iter().filter_map(required_loan_method).collect(), self_loan))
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
