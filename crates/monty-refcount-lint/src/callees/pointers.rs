use std::{borrow::Cow, collections::HashSet, sync::LazyLock};

use regex::Regex;

use super::{Callees, call_stem, lookup, matches_name, tracks_parameter, unborrow};
use crate::{
    Mir, OperandKind,
    syntax::{fields, split_top_level},
    types::{Locals, is_local, locals, regex, same_spelling},
};

static FN_CAST: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A_\d+ = (.+) as (.+) \((PointerCoercion\(.+\)|Transmute)\);\z"));
static FN_CAST_PREFIX: LazyLock<Regex> = LazyLock::new(|| regex(r" as (?:for<[^>]+> )?fn\("));
static BINDER: LazyLock<Regex> = LazyLock::new(|| regex(r"for<(?:'\w+(?:, )?)+> "));
static BORROW_LIFETIME: LazyLock<Regex> = LazyLock::new(|| regex(r"&'\w+ "));
static LIFETIME: LazyLock<Regex> = LazyLock::new(|| regex(r"'\w+"));

impl<'a> Callees<'a> {
    /// Admit a private ArgValues pointer signature only when all its coercions are accounted for.
    pub(super) fn native_pointer_signatures(&self, mir: &Mir<'a>) -> Vec<String> {
        let mut checked = HashSet::new();
        let mut opaque = HashSet::new();
        for body in &mir.bodies {
            let mut types = None;
            for block in &mir.blocks[body.blocks.clone()] {
                for statement in &mir.statements[block.statements.clone()] {
                    if !statement.text.contains("ArgValues") {
                        continue;
                    }
                    let Some(cast) = FN_CAST.captures(statement.text) else {
                        if FN_CAST_PREFIX.is_match(statement.text) {
                            return Vec::new();
                        }
                        continue;
                    };
                    let (item, ty, kind) = (&cast[1], &cast[2], &cast[3]);
                    let normalized = erase_lifetime_names(ty);
                    let Some((params, result)) = pointer_signature(&normalized) else {
                        continue;
                    };
                    if params.iter().filter(|ty| native_args(ty)).count() != 1 {
                        continue;
                    }
                    let matches = |formal: &[&str], ret: &str| {
                        formal.len() == params.len()
                            && formal
                                .iter()
                                .zip(&params)
                                .all(|(a, b)| tracks_parameter(&erase_lifetime_names(a), b))
                            && same_spelling(&erase_lifetime_names(ret), result)
                    };
                    let verified = if kind.contains("ClosureFnPointer(Safe)")
                        && let Some(local) = indirect_local(item)
                    {
                        let types = types.get_or_insert_with(|| {
                            locals(mir, body).unwrap_or_else(|| {
                                mir.locals[body.locals.clone()]
                                    .iter()
                                    .map(|local| (local.name, local.ty))
                                    .collect()
                            })
                        });
                        let closure = types.get(local).copied().unwrap_or_default();
                        lookup(&self.closures, closure).iter().any(|&id| {
                            let sig = &self.signatures[id];
                            sig.parameters
                                .split_first()
                                .is_some_and(|(first, rest)| unborrow(first) == closure && matches(rest, sig.result))
                        })
                    } else if kind.contains("ReifyFnPointer(Safe)") {
                        let target = call_stem(item);
                        let (first, second) = self.candidates(target);
                        let suffixes = target.match_indices("::").map(|(offset, _)| &target[offset + 2..]);
                        first
                            .iter()
                            .chain(second)
                            .chain(suffixes.flat_map(|suffix| lookup(&self.direct, suffix)))
                            .any(|&id| {
                                let sig = &self.signatures[id];
                                (matches_name(target, sig) || same_spelling(target, sig.name))
                                    && matches(&sig.parameters, sig.result)
                            })
                    } else {
                        false
                    };
                    let key = normalize_pointer(&params, result);
                    if verified {
                        checked.insert(key);
                    } else {
                        opaque.insert(key);
                    }
                }
            }
        }
        checked
            .into_iter()
            .filter(|key| !opaque.iter().any(|other| same_spelling(key, other)))
            .collect()
    }

    pub(crate) fn forwards_native_pointer(
        &self,
        mir: &Mir<'a>,
        call: &crate::Call<'a>,
        moves: &[(&str, Cow<'_, str>)],
        locals: &Locals<'a>,
    ) -> bool {
        let [(place, ty)] = moves else {
            return false;
        };
        if self.native_pointers.is_empty() || !native_args(ty) {
            return false;
        }
        let Some(ty) = indirect_local(call.callee).and_then(|local| locals.get(local)) else {
            return false;
        };
        let normalized = erase_lifetime_names(ty);
        let Some((params, result)) = pointer_signature(&normalized) else {
            return false;
        };
        let key = normalize_pointer(&params, result);
        if !self.native_pointers.iter().any(|known| same_spelling(&key, known)) {
            return false;
        }
        let args = &mir.operands[call.operands.clone()];
        args.len() == params.len()
            && args.iter().zip(params).any(|(arg, param)| {
                native_args(param) && matches!(arg.kind, OperandKind::Copy | OperandKind::Move) && arg.text == *place
            })
    }
}

fn erase_lifetime_names(ty: &str) -> String {
    let ty = BINDER.replace_all(ty, "");
    let ty = BORROW_LIFETIME.replace_all(&ty, "&");
    LIFETIME.replace_all(&ty, "'_").into_owned()
}

fn pointer_signature(ty: &str) -> Option<(Vec<&str>, &str)> {
    let (args, output) = split_top_level(ty.strip_prefix("fn(")?, ")")?;
    Some((fields(args, ",").collect(), output.strip_prefix("-> ")?))
}

fn normalize_pointer(params: &[&str], result: &str) -> String {
    let mut key = params.join("|");
    key.push('|');
    key.push_str(result);
    key
}

fn indirect_local(text: &str) -> Option<&str> {
    let local = text.strip_prefix("copy ").or_else(|| text.strip_prefix("move "))?;
    is_local(local).then_some(local)
}

fn native_args(ty: &str) -> bool {
    matches!(ty, "ArgValues" | "args::ArgValues")
}
