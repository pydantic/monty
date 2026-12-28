//! Contiguous move paths for the owned fields of a local. Enum arms have disjoint ranges.

use std::{collections::HashMap, ops::Range};

use crate::{
    syntax::{fields, split_top_level},
    types::{Locals, Owners, Ownership, Sum, same_spelling},
};

#[derive(Clone, Copy, Default)]
pub(super) struct Slots {
    pub start: usize,
    pub len: usize,
}

impl Slots {
    pub fn ids(self) -> Range<usize> {
        self.start..self.start + self.len
    }
}

pub(super) struct Place<'a> {
    pub ty: &'a str,
    pub slots: Slots,
    pub unknown: bool,
    fields: Vec<Self>,
}

impl<'a> Place<'a> {
    fn build(ty: &'a str, owners: &Owners, root: &'a str, slots: &mut Vec<Slot<'a>>) -> Self {
        let start = slots.len();
        let class = owners.classify(ty, false);
        let mut child = |t| Self::build(t, owners, root, slots);
        let fields = if let Some(sum) = Sum::parse(ty) {
            Vec::from(sum.arms().map(|(_, t)| child(t.unwrap_or("()"))))
        } else if let Some(parts) = tuple(ty) {
            fields(parts, ",").filter(|t| !t.is_empty()).map(child).collect()
        } else {
            if class != Ownership::Plain {
                slots.push(Slot {
                    root,
                    unknown: (class == Ownership::Unknown).then_some(ty),
                });
            }
            Vec::new()
        };
        Self {
            ty,
            slots: Slots {
                start,
                len: slots.len() - start,
            },
            unknown: class == Ownership::Unknown,
            fields,
        }
    }

    pub fn arm(&self, variant: &str) -> Option<&Self> {
        let n = Sum::parse(self.ty)?.arms().iter().position(|(v, _)| *v == variant)?;
        self.fields.get(n)
    }

    pub fn field(&self, index: usize) -> Option<&Self> {
        self.fields.get(index)
    }
}

fn tuple(ty: &str) -> Option<&str> {
    ty.strip_prefix('(')?.strip_suffix(')')
}

/// The local solver handles intrinsic owners and products/sums of them. Opaque carriers
/// still get MIR drop and handoff checks; they don't promise an indivisible obligation.
fn supported(ty: &str, owners: &Owners) -> bool {
    if let Some(sum) = Sum::parse(ty) {
        sum.arms().iter().filter_map(|(_, t)| *t).any(|t| supported(t, owners))
    } else if let Some(parts) = tuple(ty) {
        fields(parts, ",").any(|t| supported(t, owners))
    } else {
        owners.atomic(ty)
    }
}

pub(super) struct Slot<'a> {
    pub root: &'a str,
    pub unknown: Option<&'a str>,
}

pub(super) struct Layout<'a> {
    pub roots: HashMap<&'a str, Place<'a>>,
    pub slots: Vec<Slot<'a>>,
}

impl<'a> Layout<'a> {
    pub fn new(locals: &Locals<'a>, owners: &Owners) -> Self {
        let mut roots = HashMap::new();
        let mut slots = Vec::new();
        for (&p, &ty) in locals {
            if supported(ty, owners) {
                roots.insert(p, Place::build(ty, owners, p, &mut slots));
            }
        }
        Self { roots, slots }
    }

    pub fn get(&self, p: &str) -> Option<&Place<'a>> {
        if !p.starts_with('(') {
            return self.roots.get(p);
        }
        let (field, ty) = split_top_level(p.strip_prefix('(')?.strip_suffix(')')?, ": ")?;
        let (base, index) = field.rsplit_once('.')?;
        let projected = if let Some((parent, variant)) = base
            .strip_prefix('(')
            .and_then(|v| v.strip_suffix(')'))
            .and_then(|p| split_top_level(p, " as "))
        {
            (index == "0").then_some(())?;
            self.get(parent)?.arm(variant)?
        } else {
            let parent = self.get(base)?;
            tuple(parent.ty)?;
            parent.field(index.parse().ok()?)?
        };
        same_spelling(projected.ty, ty).then_some(projected)
    }
}
