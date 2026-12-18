use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    facts.retain(|key, value| !(overlaps(key) || value.starts_with("tag:") && overlaps(value)));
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
