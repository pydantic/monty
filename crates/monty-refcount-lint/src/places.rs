use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    iter::once,
    sync::LazyLock,
};

use regex::Regex;

use super::{
    flow::local_mentions,
    syntax::split_top_level,
    types::{is_local, regex},
};

static INDEX: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:_\d+|\d+ of \d+)\z"));
static FIELD: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(.+)\.(\d+)\z"));
static IDENTIFIER: LazyLock<Regex> = LazyLock::new(|| regex(r"\A[\p{XID_Start}_]\p{XID_Continue}*\z"));
static INDEX_LOCAL: LazyLock<Regex> = LazyLock::new(|| regex(r"\[(_\d+)\]"));
pub(super) static DIRECT_DEREF: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:\(\*_\d+\)|\(\(\*_\d+\)\.\d+: .+\)|\(\(\(\*_\d+\) as \w+\)\.\d+: .+\))\z"));

pub(super) type Facts = BTreeMap<String, String>;
pub(super) type EscapedFields<'a> = HashMap<&'a str, HashSet<Vec<&'a str>>>;
pub(super) type EmptyPlaces = BTreeSet<String>;

/// Receiver places proved non-owning on normal return, relative to `(*_1)`.
#[derive(Default, PartialEq, Eq)]
pub(super) struct ReceiverEffects {
    pub(super) always: EmptyPlaces,
    pub(super) variants: [EmptyPlaces; 2],
}

impl ReceiverEffects {
    pub(super) fn merge(&mut self, other: &Self) -> bool {
        let mut changed = false;
        let ours = once(&mut self.always).chain(&mut self.variants);
        let theirs = once(&other.always).chain(&other.variants);
        for (ours, theirs) in ours.zip(theirs) {
            let before = ours.len();
            ours.extend(theirs.iter().cloned());
            changed |= ours.len() != before;
        }
        changed
    }
}

/// Key each effect separately so a result can refine multiple places and writes can invalidate them independently.
pub(super) fn remember_return_effect(facts: &mut Facts, result: &str, tag: &str, effect: String) {
    facts.insert(format!("when:{result}:{tag}:{effect}"), effect);
}

pub(super) fn return_effects<'a>(facts: &'a Facts, from: &str) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
    let prefix = format!("when:{from}:");
    let len = prefix.len();
    facts
        .range(prefix.clone()..)
        .take_while(move |(key, _)| key.starts_with(&prefix))
        .filter_map(move |(key, effect)| Some((key[len..].split_once(':')?.0, effect.as_str())))
}

pub(super) fn forward_return_effects(facts: &mut Facts, from: &str, to: &str, only_tag: Option<&str>) {
    let forwarded: Vec<_> = return_effects(facts, from)
        .filter(|(tag, _)| only_tag.is_none_or(|wanted| *tag == wanted))
        .map(|(tag, effect)| (tag.to_owned(), effect.to_owned()))
        .collect();
    for (tag, effect) in forwarded {
        remember_return_effect(facts, to, &tag, effect);
    }
}

pub(super) fn apply_return_effects(facts: &mut Facts, result: &str, tag: &str) {
    let prefix = format!("when:{result}:{tag}:");
    let effects: Vec<_> = facts
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
        .map(|(_, effect)| effect.clone())
        .collect();
    for effect in effects {
        let value = if effect.starts_with("tag:size:") { "0" } else { "yes" };
        facts.insert(effect, value.to_owned());
    }
}

/// Separate static fields so an assignment preserves facts about siblings.
pub(super) fn place_path(place: &str) -> Option<Vec<&str>> {
    if is_local(place) {
        return Some(vec![place]);
    }
    if let Some(deref) = place.strip_prefix("(*").and_then(|place| place.strip_suffix(')'))
        && is_local(deref)
    {
        return Some(vec![deref, "*"]);
    }
    if place.ends_with(']')
        && let Some((base, index)) = split_top_level(place, "[")
        && INDEX.is_match(index.strip_suffix(']')?)
    {
        let mut path = place_path(base)?;
        path.push(&place[place.len() - index.len() - 1..]);
        return Some(path);
    }
    let inner = place.strip_prefix('(')?.strip_suffix(')')?;
    if let Some((field, _)) = split_top_level(inner, ": ")
        && let Some(field) = FIELD.captures(field)
    {
        let mut path = place_path(field.get(1)?.as_str())?;
        path.push(field.get(2)?.as_str());
        Some(path)
    } else if let Some((base, variant)) = split_top_level(inner, " as ")
        && IDENTIFIER.is_match(variant)
    {
        place_path(base)
    } else {
        None
    }
}

pub(super) fn forget_place(facts: &mut Facts, place: &str) {
    if facts.is_empty() {
        return;
    }
    let Some(root) = local_mentions(place).next() else {
        return;
    };
    let path = place_path(place).unwrap_or_else(|| vec![root]);
    let overlaps = |fact: &str| {
        let Some(found) = local_mentions(fact).next().filter(|found| *found == root) else {
            return fact.contains('[') && INDEX_LOCAL.captures_iter(fact).any(|index| &index[1] == root);
        };
        if path.len() == 1 {
            return true;
        }
        let offset = found.as_ptr() as usize - fact.as_ptr() as usize;
        let local = fact[..offset]
            .rfind(':')
            .map_or(fact, |separator| &fact[separator + 1..]);
        let other = place_path(local).unwrap_or_else(|| vec![root]);
        if let Some(tag) = fact.strip_prefix("tag:")
            && !tag.starts_with("size:")
            && !tag.starts_with("guard_")
            && other.len() < path.len()
            && path.starts_with(&other)
            && place_path(tag).is_some()
        {
            return false;
        }
        paths_overlap(&path, &other)
    };
    facts.retain(|key, value| {
        !(overlaps(key) || (value.starts_with("tag:") || key.starts_with("when:")) && overlaps(value))
    });
}

pub(super) fn paths_overlap(left: &[&str], right: &[&str]) -> bool {
    left.iter()
        .zip(right)
        .all(|(a, b)| a == b || (a.starts_with('[') && b.starts_with('[')))
}

pub(super) fn escaped(place: &str, roots: &HashSet<&str>, fields: &EscapedFields<'_>) -> bool {
    if is_local(place) {
        return roots.contains(place) || fields.contains_key(place);
    }
    let Some(root) = local_mentions(place).next() else {
        return true;
    };
    roots.contains(root)
        || fields.get(root).is_some_and(|fields| {
            let path = place_path(place).unwrap_or_else(|| vec![root]);
            fields.iter().any(|other| paths_overlap(&path, other))
        })
}

pub(super) fn trackable_place(
    place: &str,
    roots: &HashSet<&str>,
    projected: &HashSet<&str>,
    fields: &EscapedFields<'_>,
) -> bool {
    local_mentions(place).next().is_some_and(|root| {
        !escaped(place, roots, fields)
            && (!place.contains(['*', '['])
                || (projected.contains(root) && (place_path(place).is_some() || DIRECT_DEREF.is_match(place))))
    })
}
