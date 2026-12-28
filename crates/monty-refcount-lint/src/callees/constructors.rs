use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use super::{Bindings, Callees, Signature, call_stem};
use crate::{
    Body, BodyKind, BodyView, Mir, Statement, StatementKind,
    flow::local_mentions,
    syntax::{copied_local, fields},
    types::{Owners, generic, is_local, same_spelling, signature},
};

/// A unary variant constructor whose only assignment moves the parameter into `_0`.
#[derive(Clone, Copy)]
pub(super) struct Variant<'a> {
    pub(super) parameter: &'a str,
    pub(super) result: &'a str,
    pub(super) qualified: &'a str,
}

impl<'a> Variant<'a> {
    pub(super) fn from_body(view: BodyView<'_, 'a>, name: &str, params: &[&'a str], result: &'a str) -> Option<Self> {
        let [parameter] = params else { return None };
        let [block] = view.blocks() else { return None };
        let [assign, ret] = view.mir.rows(block) else {
            return None;
        };
        let StatementKind::Assign { place: "_0", value } = assign.kind else {
            return None;
        };
        let qualified = view.mir.locals[view.body.locals.clone()]
            .iter()
            .find(|l| l.name == "_0")?
            .ty;
        (name.rsplit_once("::")?.0 == result
            && value.strip_prefix(name) == Some("(move _1)")
            && ret.text == "return;"
            && same_spelling(qualified, result))
        .then_some(Self {
            parameter,
            result,
            qualified,
        })
    }
}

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

impl<'a> Callees<'a> {
    /// A bounded cleanup impl or a constructor storing its sole argument supplies positive
    /// evidence about the payload, not proof that it is the product's only owning field.
    pub(crate) fn index_payload_products(&mut self, mir: &Mir<'a>, owners: &mut Owners) {
        owners.payload_products.extend(
            self.unary_cleanup
                .iter()
                .filter_map(|(&head, rule)| rule.map(|_| head.to_owned())),
        );
        let mut seen = HashSet::new();
        let declared: HashMap<_, _> = self.signatures.iter().map(|sig| (sig.name, &sig.vars)).collect();
        for body in &mir.bodies {
            let BodyKind::Function { name, .. } = body.kind else {
                continue;
            };
            let Some((params, result)) = signature(body) else {
                continue;
            };
            let Some((product, param)) = generic(result) else {
                continue;
            };
            if !declared.get(name).is_some_and(|vars| vars.iter().any(|v| v == param))
                || params.strip_prefix("_1: ") != Some(param)
            {
                continue;
            }
            if !seen.insert(name) {
                self.payload_constructors.remove(name);
                continue;
            }
            let [block] = &mir.blocks[body.blocks.clone()] else {
                continue;
            };
            let [setup @ .., assignment, ret] = mir.rows(block) else {
                continue;
            };
            let StatementKind::Assign { place: "_0", value } = assignment.kind else {
                continue;
            };
            let Some((head, fields_text)) = value
                .strip_suffix(" }")
                .and_then(|v| v.split_once(" { "))
                .or_else(|| value.strip_suffix(')').and_then(|v| v.split_once('(')))
            else {
                continue;
            };
            let Some((path, args)) = generic(head) else { continue };
            let independent = setup.iter().all(|row| {
                matches!(row.kind, StatementKind::Assign { place, .. } if is_local(place))
                    && !local_mentions(row.text).any(|p| matches!(p, "_1" | "_0"))
            });
            let carries_input = fields(fields_text, ",")
                .any(|field| copied_local(field.split_once(": ").map_or(field, |(_, value)| value)) == Some("_1"));
            if ret.text != "return;"
                || path.strip_suffix("::") != Some(product)
                || args != param
                || !independent
                || !carries_input
            {
                continue;
            }
            let Some((qualified, arg)) = mir.locals[body.locals.clone()]
                .iter()
                .find(|l| l.name == "_0")
                .and_then(|l| generic(l.ty))
            else {
                continue;
            };
            if arg == param && same_spelling(qualified, product) {
                owners
                    .payload_products
                    .extend([qualified.to_owned(), product.to_owned()]);
                self.payload_constructors.insert(name, (product, qualified));
            }
        }
    }

    pub(super) fn wraps_payload(&self, callee: &str, payload: &str, result: &str) -> bool {
        let Some((scope, _)) = callee.rsplit_once("::") else {
            return false;
        };
        let Some((product, arg)) = generic(scope) else {
            return false;
        };
        let Some(product) = product.strip_suffix("::") else {
            return false;
        };
        let Some(sig) = self.unique_signature(callee) else {
            return false;
        };
        let Some(&(short, qualified)) = self.payload_constructors.get(sig.name) else {
            return false;
        };
        let paths = [short, qualified];
        let mut bindings = Bindings::new(&sig.vars);
        paths.contains(&product)
            && generic(result).is_some_and(|(path, _)| paths.contains(&path))
            && bindings.matches(sig.parameters[0], arg)
            && bindings.matches(sig.parameters[0], payload)
            && bindings.matches(sig.result, result)
    }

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
