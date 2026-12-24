//! Conditional handoff summaries for by-value trait methods that unpack an enum receiver.

use std::collections::HashMap;

use super::{Bindings, Callees, Signature, call_stem, defaults, impl_header, impl_scope, lookup, trait_parts};
use crate::{
    Body, EdgeKind, Mir, StatementKind,
    flow::NormalGraph,
    syntax::split_top_level,
    tags::RuntimeTags,
    types::{Owners, generic, is_local, locals, same_spelling, type_tokens},
};

impl<'a> Callees<'a> {
    /// Check each generic body once, then discharge its payload calls for each concrete receiver.
    pub(crate) fn index_delegates(&mut self, mir: &Mir<'a>, tags: &RuntimeTags<'_>, owners: &Owners) {
        self.delegates = self.delegates_for(mir, &mir.runtime_functions(), tags, owners, self.defaults.keys());
    }

    fn delegates_for<'n>(
        &self,
        mir: &Mir<'a>,
        bodies: &HashMap<&str, Option<&Body<'a>>>,
        tags: &RuntimeTags<'_>,
        owners: &Owners,
        names: impl Iterator<Item = &'n String>,
    ) -> HashMap<String, (usize, &'a str, Option<&'a str>)> {
        let mut result = HashMap::new();
        let mut proofs = HashMap::new();
        let mut sources = HashMap::new();
        for name in names {
            let Some((scope, method)) = call_stem(name).rsplit_once("::") else {
                continue;
            };
            let Some((target, trait_ty)) = trait_parts(scope) else {
                continue;
            };
            if !owners.may_own(target, false) {
                continue;
            }
            let candidates = lookup(&self.traits, method);
            let mut selected = None;
            for &id in candidates {
                let sig = &self.signatures[id];
                let [param] = sig.vars.as_slice() else { continue };
                if sig.trait_name != trait_ty || sig.result != "()" {
                    continue;
                }
                let Some(&receiver) = sig.parameters.first() else {
                    continue;
                };
                let mut bindings = Bindings::new(&sig.vars);
                if !bindings.matches(receiver, target) {
                    continue;
                }
                let Some((_, payload)) = generic(target) else { continue };
                if bindings.get(param) != Some(payload) {
                    continue;
                }
                let delegated = proofs.entry(id).or_insert_with(|| {
                    let (header, false) = impl_header(sig.name, &mut sources)? else {
                        return None;
                    };
                    single_trait_bound(&header, param, trait_ty, receiver)?;
                    delegations(mir, bodies.get(sig.name).copied().flatten()?, tags, sig, param)
                });
                let Some(method) = delegated else { continue };
                let Some(leaf) = self.payload_override(sig, method, payload, &mut sources) else {
                    continue;
                };
                let short = leaf.parameters[0];
                let qualified = self.qualified_payload(mir, bodies, leaf, short);
                if (payload == short || Some(payload) == qualified)
                    && owners.may_own(short, false)
                    && selected.replace((id, short, qualified)).is_some()
                {
                    selected = None;
                    break;
                }
            }
            if let Some(id) = selected {
                result.insert(name.clone(), id);
            }
        }
        result
    }

    pub(crate) fn index_instance_calls(
        &mut self,
        mir: &Mir<'a>,
        bodies: &HashMap<&str, Option<&Body<'a>>>,
        instance: &Mir<'_>,
        tags: Option<&RuntimeTags<'_>>,
        owners: &Owners,
    ) {
        let new = defaults::collect(mir, self, bodies, instance.calls.iter().map(|c| c.callee));
        if let Some(tags) = tags.filter(|_| !new.is_empty()) {
            let delegates = self.delegates_for(mir, bodies, tags, owners, new.keys());
            self.delegates.extend(delegates);
        }
        self.defaults.extend(new);
    }

    /// Match a sibling method's return spelling to its `_0` declaration. A short name alone
    /// does not establish that a qualified caller operand is the override's payload type.
    fn qualified_payload(
        &self,
        mir: &Mir<'a>,
        bodies: &HashMap<&str, Option<&Body<'a>>>,
        leaf: &Signature<'_>,
        payload: &str,
    ) -> Option<&'a str> {
        let prefix = leaf.name.rsplit_once("::")?.0;
        let mut witnesses = self
            .signatures
            .iter()
            .filter(|s| s.name.rsplit_once("::").is_some_and(|(p, _)| p == prefix))
            .filter_map(|s| {
                let body = bodies.get(s.name)?.as_ref()?;
                let ret = mir.locals[body.locals.clone()].iter().find(|l| l.name == "_0")?;
                same_spelling(s.result, ret.ty).then(|| type_tokens(s.result).zip(type_tokens(ret.ty)))
            })
            .flatten()
            .filter_map(|(s, f)| (s == payload && s != f).then_some(f));
        let first = witnesses.next()?;
        witnesses.all(|ty| ty == first).then_some(first)
    }

    /// A concrete by-value override witnesses both the wrapper's bound and the handoff to
    /// an independently scanned parameter. A default taking `Self` witnesses neither.
    fn payload_override(
        &self,
        wrapper: &Signature<'_>,
        method: &str,
        payload: &str,
        sources: &mut HashMap<String, Vec<String>>,
    ) -> Option<&Signature<'a>> {
        let mut concrete = lookup(&self.traits, method)
            .iter()
            .map(|&id| &self.signatures[id])
            .filter(|sig| {
                sig.trait_name == wrapper.trait_name
                    && sig.parameters.first().is_some_and(|ty| same_spelling(ty, payload))
                    && sig.vars.is_empty()
            });
        let sig = concrete.next()?;
        (concrete.next().is_none()
            && impl_scope(sig.name) == impl_scope(wrapper.name)
            && sig.parameters[1..] == wrapper.parameters[1..]
            && sig.result == "()"
            && impl_header(sig.name, sources).is_some_and(|(header, generated)| {
                !generated
                    && header
                        .strip_prefix("impl ")
                        .and_then(|s| s.split_once(" for "))
                        .is_some_and(|(tr, receiver)| tr == wrapper.trait_name && same_spelling(receiver, payload))
            }))
        .then_some(sig)
    }
}

/// Match the entire impl header: extra bounds or a `where` clause would need their own witnesses.
fn single_trait_bound(header: &str, param: &str, trait_ty: &str, receiver: &str) -> Option<()> {
    let (decl, rest) = split_top_level(header.strip_prefix("impl<")?, ">")?;
    let (var, bound) = decl.split_once(':')?;
    let (implemented, source_ty) = rest.trim().split_once(" for ")?;
    (var.trim() == param && bound.trim() == trait_ty && implemented == trait_ty && same_spelling(source_ty, receiver))
        .then_some(())
}

/// For every inhabited discriminant, account for every field before returning. Unknown
/// layouts, extra uses, and partially consumed variants produce no summary.
fn delegations<'a>(
    mir: &Mir<'a>,
    body: &Body<'a>,
    tags: &RuntimeTags<'_>,
    sig: &Signature<'_>,
    param: &str,
) -> Option<&'a str> {
    let receiver = *sig.parameters.first()?;
    // A short receiver without a qualified impl header cannot identify the layout.
    let qualified = [receiver, &sig.receiver]
        .into_iter()
        .find(|ty| generic(ty).is_some_and(|(path, _)| path.contains("::")))?;
    let layout = tags.variant_fields(qualified)?;
    let graph = NormalGraph::new(mir.view(body))?;
    let [tag, switch] = graph.rows(0)? else { return None };
    let StatementKind::Assign {
        place,
        value: "discriminant(_1)",
    } = tag.kind
    else {
        return None;
    };
    let StatementKind::Terminator { operation, edges, .. } = &switch.kind else {
        return None;
    };
    if !is_local(place) || *operation != format!("switchInt(move {place})") {
        return None;
    }
    let locals = locals(mir, body)?;
    let mut delegated = None;
    for (i, (variant, fields)) in layout.into_iter().enumerate() {
        let tag = i.to_string();
        let edges = &mir.edges[edges.clone()];
        let target = edges
            .iter()
            .find(|e| e.kind == EdgeKind::Case(&tag))
            .or_else(|| edges.iter().find(|e| e.kind == EdgeKind::Otherwise))?
            .target?;
        match (fields, graph.rows(target)?) {
            (0, [ret]) if ret.text == "return;" => (),
            (1, [extract, delegate]) => {
                let StatementKind::Assign { place, value } = extract.kind else {
                    return None;
                };
                if value != format!("move ((_1 as {variant}).0: {param})") || locals.get(place) != Some(&param) {
                    return None;
                }
                let call = mir.call(delegate)?;
                let (scope, method) = call_stem(call.callee).rsplit_once("::")?;
                let args = mir.arguments(call);
                let [ret] = graph.rows(mir.return_target(delegate)?)? else {
                    return None;
                };
                if trait_parts(scope) != Some((param, sig.trait_name.as_str()))
                    || ret.text != "return;"
                    || args.len() != sig.parameters.len()
                    || args.first()?.local() != Some(place)
                    || !args
                        .iter()
                        .skip(1)
                        .enumerate()
                        .all(|(i, arg)| arg.local().is_some_and(|s| s == format!("_{}", i + 2)))
                {
                    return None;
                }
                if delegated.replace(method).is_some_and(|previous| previous != method) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    delegated
}
