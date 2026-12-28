//! Complete field layouts witnessed by typed MIR aggregate assignments.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, hash_map::Entry},
};

use super::{
    BodyKind, Mir, StatementKind,
    syntax::aggregate_fields,
    tags::EnumLayout,
    types::{Locals, Owners, Ownership, basename, is_local, is_type_path, locals, place_type, same_spelling},
};

struct Field<'a> {
    name: Cow<'a, str>,
    ty: &'a str,
}

/// Fields that must be empty for an owning product to be empty.
pub(super) type Products<'a> = HashMap<&'a str, Vec<(Cow<'a, str>, usize, &'a str)>>;

type Witnesses<'a> = HashMap<(&'a str, Option<&'a str>), Option<Vec<Field<'a>>>>;

pub(super) fn collect<'a>(
    mir: &Mir<'a>,
    owners: &Owners,
    named_structs: &HashSet<String>,
    enums: &mut HashMap<String, EnumLayout>,
) -> Products<'a> {
    let mut witnesses = Witnesses::new();
    for body in &mir.bodies {
        if !matches!(body.kind, BodyKind::Function { ctfe: false, .. }) {
            continue;
        }
        let mut types = None;
        for stmt in mir.view(body).statements() {
            let StatementKind::Assign { place, value } = stmt.kind else {
                continue;
            };
            let Some((head, _)) = value.split_once(['(', ' ']) else {
                continue;
            };
            if !is_type_path(head) || !is_local(place) {
                continue;
            }
            let Some(types) = types.get_or_insert_with(|| locals(mir, body)) else {
                continue;
            };
            let Some(&ty) = types.get(place).filter(|ty| is_type_path(ty)) else {
                continue;
            };
            // Local declarations use canonical type names; signatures can abbreviate them.
            if !mir.locals[body.locals.clone()].iter().any(|local| local.name == place) {
                continue;
            }
            let variant = if same_spelling(head, ty) {
                None
            } else if let Some((prefix, variant)) = head.rsplit_once("::")
                && same_spelling(prefix, ty)
                && enums.get(ty).is_some_and(|layout| layout.qualified == ty)
            {
                Some(variant)
            } else {
                continue;
            };
            let Some(fields) = typed_fields(value, types) else {
                continue;
            };
            // MIR prints a union initializer as a named aggregate with just its active field.
            if variant.is_none() && value.ends_with('}') && fields.len() == 1 && !named_structs.contains(ty) {
                continue;
            }
            merge_witness(&mut witnesses, (ty, variant), fields);
        }
    }

    // An unknown field (or a recursive type without a plain base) cannot prove emptiness.
    let mut plain = HashSet::new();
    loop {
        let mut changed = false;
        for (&(ty, variant), fields) in &witnesses {
            if variant.is_none()
                && !plain.contains(ty)
                // A raw heap ID can own a reference even though it contains only an index.
                && basename(ty) != "HeapId"
                && owners.classify(ty, true) != Ownership::Owner
                && fields
                    .as_ref()
                    .is_some_and(|fields| fields.iter().all(|field| field_is_plain(field.ty, owners, &plain)))
            {
                changed |= plain.insert(ty);
            }
        }
        if !changed {
            break;
        }
    }

    for layout in enums.values_mut() {
        for (tag, (variant, count)) in layout.payloads.iter().enumerate() {
            if let Some(Some(fields)) = witnesses.get(&(layout.qualified.as_str(), Some(variant)))
                && fields.len() == *count
                && fields.iter().all(|field| field_is_plain(field.ty, owners, &plain))
            {
                layout.units.insert(variant.clone(), tag.to_string());
            }
        }
    }

    witnesses
        .into_iter()
        .filter_map(|((ty, variant), fields)| {
            if variant.is_some() || plain.contains(ty) || !owners.compound.contains(ty) {
                return None;
            }
            let fields = fields?
                .into_iter()
                .enumerate()
                .filter_map(|(index, field)| {
                    (!field_is_plain(field.ty, owners, &plain)).then_some((field.name, index, field.ty))
                })
                .collect::<Vec<_>>();
            (!fields.is_empty()).then_some((ty, fields))
        })
        .collect()
}

fn typed_fields<'a>(value: &'a str, locals: &Locals<'a>) -> Option<Vec<Field<'a>>> {
    aggregate_fields(value)?
        .into_iter()
        .map(|(name, value)| {
            let place = value.strip_prefix("move ").or_else(|| value.strip_prefix("copy "))?;
            let Cow::Borrowed(ty) = place_type(place, locals) else {
                return None;
            };
            (!ty.is_empty()).then_some(Field { name, ty })
        })
        .collect()
}

/// A disagreement between complete witnesses disables the proof. Within a concrete
/// aggregate, Rust type-checks every operand against the same field type.
fn merge_witness<'a>(layouts: &mut Witnesses<'a>, key: (&'a str, Option<&'a str>), fields: Vec<Field<'a>>) {
    match layouts.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(Some(fields));
        }
        Entry::Occupied(mut entry) => {
            if let Some(known) = entry.get_mut() {
                if known.len() == fields.len()
                    && known
                        .iter()
                        .zip(&fields)
                        .all(|(a, b)| a.name == b.name && same_spelling(a.ty, b.ty))
                {
                    for (old, new) in known.iter_mut().zip(fields) {
                        if new.ty.len() > old.ty.len() {
                            old.ty = new.ty;
                        }
                    }
                } else {
                    entry.insert(None);
                }
            }
        }
    }
}

fn field_is_plain(ty: &str, owners: &Owners, plain: &HashSet<&str>) -> bool {
    plain.contains(ty) || owners.classify(ty, true) == Ownership::Plain
}
