//! A required method may receive a concrete owner even when the implementor is not known.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
};

use proc_macro2::LineColumn;
use syn::{
    Block, FnArg, ImplItem, Item, ReturnType, Signature as Declaration, TraitItem, TypeParamBound, Visibility,
    spanned::Spanned,
};

use super::{Bindings, Callees, Signature, lookup, trait_parts};
use crate::{
    Body, Call, Mir,
    policy::SourceSpan,
    types::{Locals, Owners, place_type, type_tokens},
};

pub(super) struct Required<'a> {
    callee: &'a str,
    target: &'a str,
    parameters: Vec<String>,
    result: String,
    method: &'a str,
}

impl<'a> Callees<'a> {
    pub(super) fn index_required(&mut self, mir: &Mir<'a>, bodies: &HashMap<&str, Option<&Body<'a>>>) {
        let defaults: HashSet<_> = self.defaults.values().map(|d| d.id).collect();
        let mut files = HashMap::new();
        for (id, caller) in self.signatures.iter().enumerate() {
            let Some((scope, _)) = caller.name.rsplit_once("::") else {
                continue;
            };
            let (target, tr) = if defaults.contains(&id) {
                ("Self", scope)
            } else if let [param] = caller.vars.as_slice()
                && !caller.trait_name.is_empty()
            {
                (param.as_str(), caller.trait_name.as_str())
            } else {
                continue;
            };
            let Some(Some(body)) = bodies.get(caller.name) else {
                continue;
            };
            self.required.extend(mir.view(body).statements().filter_map(|row| {
                let call = mir.call(row)?;
                let (scope, method) = call.callee.rsplit_once("::")?;
                let (subject, trait_name) = trait_parts(scope).filter(|&parts| parts == (target, tr))?;
                let span = SourceSpan::parse(row.source_span?)?;
                let start = LineColumn {
                    line: span.line,
                    column: span.column.saturating_sub(1),
                };
                let items = files.entry(span.path).or_insert_with_key(|p| {
                    fs::read_to_string(p)
                        .ok()
                        .and_then(|s| syn::parse_file(&s).ok())
                        .map_or_else(Vec::new, |file| file.items)
                });
                let decl = declaration(items, start, caller, trait_name, target, method)?;
                let parameters = decl
                    .inputs
                    .iter()
                    .map(|arg| match arg {
                        FnArg::Typed(p) if p.attrs.is_empty() => p.ty.span().source_text(),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                let result = match &decl.output {
                    ReturnType::Default => "()".to_owned(),
                    ReturnType::Type(_, ty) => ty.span().source_text()?,
                };
                // Unidentified impls are possible targets too. Do not exclude one by spelling.
                let family = lookup(&self.traits, method);
                let checked = family.iter().any(|&id| self.signatures[id].trait_name == tr)
                    && family.iter().all(|&id| {
                        let sig = &self.signatures[id];
                        sig.parameters.len() == parameters.len() && bodies.get(sig.name).is_some_and(Option::is_some)
                    });
                checked.then_some((
                    row.line,
                    Required {
                        callee: call.callee,
                        target: subject,
                        parameters,
                        result,
                        method,
                    },
                ))
            }));
        }
    }

    pub(crate) fn forwards_required(
        &self,
        line: usize,
        mir: &Mir<'_>,
        call: &Call<'_>,
        locals: &Locals<'_>,
        owners: &Owners,
        moves: &[(&str, Cow<'_, str>)],
    ) -> bool {
        let Some(r) = self.required.get(&line).filter(|r| r.callee == call.callee) else {
            return false;
        };
        let args = mir.arguments(call);
        if args.len() != r.parameters.len() || !moves.iter().all(|(p, _)| args.iter().any(|a| a.text == *p)) {
            return false;
        }
        let result = place_type(call.destination, locals);
        let types: Vec<_> = args.iter().map(|a| place_type(a.text, locals)).collect();
        let mut bindings = Bindings::with_self(&[], r.target);
        bindings.matches(&r.result, &result)
            && r.parameters
                .iter()
                .zip(&types)
                .enumerate()
                .all(|(i, (formal, actual))| {
                    let tracked = moves.iter().any(|(p, _)| *p == args[i].text);
                    bindings.matches(formal, actual)
                        && (!tracked
                            || !type_tokens(formal).any(|t| t == "Self")
                                && lookup(&self.traits, r.method).iter().all(|&id| {
                                    let sig = &self.signatures[id];
                                    sig.checked_parameter(sig.parameters[i], actual, owners)
                                }))
                })
    }
}

/// Both the declaration and the calling default or bounded impl must be in the same module.
fn declaration<'a>(
    items: &'a [Item],
    at: LineColumn,
    caller: &Signature<'_>,
    tr: &str,
    target: &str,
    method: &str,
) -> Option<&'a Declaration> {
    let mut traits = items.iter().filter_map(|item| match item {
        Item::Trait(t) if t.ident == tr => Some(t),
        _ => None,
    });
    let t = traits.next()?;
    if traits.next().is_some() || matches!(t.vis, Visibility::Public(_)) || !t.generics.params.is_empty() {
        return None;
    }
    let (_, enclosing) = caller.name.rsplit_once("::")?;
    let contains_call = |sig: &Declaration, b: &Block| {
        sig.ident == enclosing && (b.brace_token.span.open().start()..b.brace_token.span.close().end()).contains(&at)
    };
    let bound = if target == "Self" {
        t.items
            .iter()
            .any(|m| matches!(m, TraitItem::Fn(f) if f.default.as_ref().is_some_and(|b| contains_call(&f.sig, b))))
    } else {
        items.iter().any(|item| {
            let Item::Impl(i) = item else { return false };
            i.trait_.as_ref().is_some_and(|(path, _)| path.is_ident(tr))
                && i.generics.type_params().any(|p| {
                    p.ident == target
                        && p.bounds
                            .iter()
                            .any(|b| matches!(b, TypeParamBound::Trait(t) if t.path.is_ident(tr) && t.maybe.is_none()))
                })
                && i.items
                    .iter()
                    .any(|m| matches!(m, ImplItem::Fn(f) if contains_call(&f.sig, &f.block)))
        })
    };
    if !bound {
        return None;
    }
    let mut methods = t.items.iter().filter_map(|m| match m {
        TraitItem::Fn(f) if f.sig.ident == method => Some(f),
        _ => None,
    });
    let f = methods.next()?;
    (methods.next().is_none() && f.default.is_none() && f.sig.generics.params.is_empty()).then_some(&f.sig)
}
