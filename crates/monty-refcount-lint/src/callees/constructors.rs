use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use super::{Callees, Signature, call_stem};
use crate::{
    Body, BodyKind, Mir, Statement, StatementKind,
    flow::local_mentions,
    syntax::{copied_local, fields},
    types::same_spelling,
};

impl<'a> Signature<'a> {
    fn identity_target(&self) -> Option<&'a str> {
        self.parameters.first()?.strip_prefix("impl Into<")?.strip_suffix('>')
    }

    fn instantiated_as(&self, callee: &str, ty: &str) -> bool {
        let stem = call_stem(callee);
        (stem == self.name || stem.rsplit_once("::").is_some_and(|(scope, _)| scope == self.result))
            && callee[stem.len()..] == format!("::<{ty}>")
    }
}

impl Callees<'_> {
    pub(super) fn stores_arguments(&self, callee: &str, sig: &Signature<'_>, args: &[(Cow<'_, str>, bool)]) -> bool {
        let Some(stored) = self.constructed.get(sig.name) else {
            return false;
        };
        let Some(target) = sig.identity_target() else {
            return false;
        };
        sig.instantiated_as(callee, target)
            && self.resolved_name(callee) == Some(sig.name)
            && sig
                .parameters
                .iter()
                .zip(args)
                .enumerate()
                .all(|(index, (formal, (actual, tracked)))| {
                    (!tracked || stored.contains(&index))
                        && (actual.is_empty() && !tracked
                            || same_spelling(if index == 0 { target } else { formal }, actual))
                })
    }
}

/// Parameter indices stored in a returned aggregate, directly or by a single forwarding call.
pub(super) fn summarize<'a>(mir: &Mir<'a>, callees: &Callees<'a>) -> HashMap<&'a str, HashSet<usize>> {
    let mut candidates: HashMap<_, _> = callees
        .signatures
        .iter()
        .filter_map(|sig| Some((sig.name, (sig, sig.identity_target()?, None))))
        .collect();
    for body in &mir.bodies {
        if let BodyKind::Function { name, .. } = body.kind
            && let Some((_, _, slot)) = candidates.get_mut(name)
            && slot.replace(body).is_some()
        {
            candidates.remove(name);
        }
    }
    let mut result = HashMap::new();
    for wrappers in [false, true] {
        let mut next = HashMap::new();
        for (&name, &(sig, target, body)) in &candidates {
            if let Some(stored) =
                body.and_then(|body| stored_parameters(mir, body, sig, target, wrappers.then_some((&result, callees))))
                && !stored.is_empty()
            {
                next.insert(name, stored);
            }
        }
        result.extend(next);
    }
    result
}

type Summaries<'a> = HashMap<&'a str, HashSet<usize>>;

fn stored_parameters<'a>(
    mir: &Mir<'a>,
    body: &Body<'a>,
    sig: &Signature<'a>,
    target: &str,
    wrappers: Option<(&Summaries<'a>, &Callees<'a>)>,
) -> Option<HashSet<usize>> {
    let mut uses: HashMap<&str, Vec<&Statement<'_>>> = HashMap::new();
    for row in mir.view(body).normal_statements() {
        for local in local_mentions(row.text) {
            if matches!(row.kind, StatementKind::Assign { place, value } if place != local && (value.strip_prefix('&') == Some(local) || value.strip_prefix("discriminant(").and_then(|s| s.strip_suffix(')')) == Some(local)))
            {
                continue;
            }
            uses.entry(local).or_default().push(row);
        }
    }
    let &[ret] = uses.get("_0")?.as_slice() else {
        return None;
    };
    let sources: Vec<_> = if let Some((summaries, callees)) = wrappers {
        let call = mir.call(ret)?;
        let wrapped = callees.unique_signature(call.callee)?;
        if call.destination != "_0"
            || !wrapped.instantiated_as(call.callee, sig.parameters[0])
            || wrapped.identity_target() != Some(target)
            || !same_spelling(wrapped.result, sig.result)
        {
            return None;
        }
        let args = mir.arguments(call);
        summaries
            .get(wrapped.name)?
            .iter()
            .filter_map(|&index| args.get(index)?.local())
            .collect()
    } else {
        let StatementKind::Assign { place: "_0", value } = ret.kind else {
            return None;
        };
        let (head, values) = value.strip_suffix(" }")?.split_once(" { ")?;
        if !same_spelling(head, sig.result) {
            return None;
        }
        fields(values, ",")
            .filter_map(|field| copied_local(field.split_once(": ")?.1))
            .collect()
    };
    let into = format!("<{} as Into<{target}>>::into", sig.parameters[0]);
    let mut stored = HashSet::new();
    for mut local in sources {
        let mut consumer = ret.line;
        while let Some(rows) = uses.get(local) {
            let Ok(index) = local[1..].parse::<usize>() else { break };
            if (1..=sig.parameters.len()).contains(&index) {
                if rows.len() == 1 && rows[0].line == consumer {
                    stored.insert(index - 1);
                }
                break;
            }
            let &[first, second] = rows.as_slice() else { break };
            // Require one definition and one consumer on normal paths.
            if second.line != consumer || first.line >= consumer {
                break;
            }
            consumer = first.line;
            if let StatementKind::Assign { place, value } = first.kind
                && place == local
                && let Some(source) = copied_local(value)
            {
                local = source;
            } else if let Some(call) = mir.call(first)
                && call.destination == local
                && call.callee == into
                && let [arg] = mir.arguments(call)
                && let Some(source) = arg.local()
            {
                local = source;
            } else {
                break;
            }
        }
    }
    Some(stored)
}
