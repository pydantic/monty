//! The host's half of a glob: reads the entries a pattern can reach.
//!
//! [`GlobSelector`] enumerates matches as CPython does, one state per route to
//! a directory, and a pattern can multiply the routes far beyond the tree
//! (`**/..` repeated). A host runs [`read_glob`] instead, which keeps per
//! directory the *set* of pattern parts that reach it: each (directory, part)
//! pair is processed once, so the work is at most pattern parts × entries read.
//!
//! The reply is every entry some part consumed. The sandbox runs the selector
//! over that tree, under its own limits, and gets what it would get from the
//! whole tree: an entry left out is one no selector state would have kept, and
//! one a part only looked up is marked as not [`listed`](ScanEntry::listed),
//! so that a wildcard over its parent does not find it.

use std::{collections::HashMap, mem};

use super::{EntryInfo, GlobSelector, Listing, MultiPart, ScanEntry, ScanSource, Step};

/// Most pattern parts [`read_glob`] takes: one bit of [`Node::reached`] per
/// part, and one for the end of the pattern.
pub(super) const MAX_PARTS: usize = 127;

/// Reads what `selector` can reach below a root directory described by `root`,
/// returning every entry the sandbox's run of the selector needs, sorted by path.
///
/// `selector` must have at most [`MAX_PARTS`] parts.
pub(super) fn read_glob<E>(
    selector: &GlobSelector<'_>,
    root: EntryInfo,
    source: &mut impl ScanSource<Error = E>,
) -> Result<Vec<ScanEntry>, E> {
    let mut reader = Reader {
        selector,
        roles: roles(selector),
        source,
        nodes: vec![Node::new(None, "", Once::Read(Some(root)))],
        queue: Vec::new(),
    };
    reader.reach(ROOT, 0);
    while let Some(node) = reader.queue.pop() {
        // Parts that reach the node while these run queue it again.
        let mut pending = mem::take(&mut reader.nodes[node].pending);
        while pending != 0 {
            let part = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            reader.step(node, part)?;
        }
    }
    Ok(reader.into_entries())
}

/// The root's index in [`Reader::nodes`].
const ROOT: usize = 0;

/// Bytes a [`Node`] holds beside its name, which it stores twice: once itself
/// and once as its parent's key to it. Covers its slot in its parent's map
/// and the one slot it can hold in [`Reader::queue`].
const NODE_BYTES: usize = size_of::<Node>() + 3 * size_of::<usize>();

/// What reaching a directory at one pattern part does.
enum Role<'s> {
    /// A step of the selector's own chain.
    Step(&'s Step),
    /// A part the selector merged into the matcher of the `**` step before it
    /// (see `compile_step`); `end` is where that step continues.
    Merged { part: &'s MultiPart, end: usize },
    /// No step leads here.
    Unused,
}

/// Maps each part index, and the end of the pattern, to its [`Role`].
fn roles<'s>(selector: &'s GlobSelector<'_>) -> Vec<Role<'s>> {
    let mut roles: Vec<Role<'s>> = selector.steps.iter().map(|_| Role::Unused).collect();
    for (index, step) in selector.steps.iter().enumerate() {
        if let Some(step) = step {
            roles[index] = Role::Step(step);
            if let Step::Recursive {
                matcher: Some(matcher),
                next,
            } = step
            {
                // The matcher is the `**` itself, then the parts just before `next`.
                let merged = &matcher.0[1..];
                let first = next - merged.len();
                for (offset, part) in merged.iter().enumerate() {
                    roles[first + offset] = Role::Merged { part, end: *next };
                }
            }
        }
    }
    roles
}

/// A path the pattern reached, which need not exist.
struct Node {
    /// The directory holding it; `None` for the root.
    parent: Option<usize>,
    /// Its name there.
    name: Box<str>,
    /// Its children that are nodes, by name.
    children: HashMap<Box<str>, usize>,
    /// What it is, once a listing or a lookup says; `None` if it does not
    /// exist. Every node that exists is part of the reply.
    info: Once<Option<EntryInfo>>,
    /// Its listing; `None` if it cannot be listed.
    listing: Once<Option<Listing>>,
    /// Whether a listing of its parent returned it, rather than only a lookup.
    listed: bool,
    /// Bit `i` is set once part `i` has reached it (bit `parts`: the pattern's end).
    reached: u128,
    /// The reached parts still to run here; the node is queued while any are.
    pending: u128,
}

impl Node {
    fn new(parent: Option<usize>, name: &str, info: Once<Option<EntryInfo>>) -> Self {
        Self {
            parent,
            name: name.into(),
            children: HashMap::new(),
            info,
            listing: Once::Unread,
            listed: false,
            reached: 0,
            pending: 0,
        }
    }
}

/// A value read from the source at most once.
#[derive(Clone)]
enum Once<T> {
    Unread,
    Read(T),
}

/// The state of one [`read_glob`] run.
struct Reader<'s, S> {
    selector: &'s GlobSelector<'s>,
    roles: Vec<Role<'s>>,
    source: &'s mut S,
    /// Every path reached, the root first.
    nodes: Vec<Node>,
    /// Nodes with parts still to run: one slot a node at most, so the queue
    /// is no larger than the nodes it indexes however many parts reach each.
    queue: Vec<usize>,
}

impl<E, S: ScanSource<Error = E>> Reader<'_, S> {
    /// Does what part `part` does at `node`, queueing what it reaches.
    fn step(&mut self, node: usize, part: usize) -> Result<(), E> {
        let parts = self.selector.parts.len();
        let recurse_symlinks = self.selector.recurse_symlinks;
        match self.roles[part] {
            Role::Unused => {}
            // The selector checks the path exists; the lookup puts it in the reply.
            Role::Step(Step::Exists) => {
                self.resolve(node)?;
            }
            Role::Step(Step::Special) => {
                if let Some(target) = self.follow(node, &self.selector.parts[part])? {
                    self.reach(target, part + 1);
                }
            }
            Role::Step(Step::Literal { joined, next }) => {
                let mut target = Some(node);
                for component in joined.split('/') {
                    target = match target {
                        Some(target) => self.follow(target, component)?,
                        None => None,
                    };
                }
                if let Some(target) = target {
                    self.reach(target, *next);
                }
            }
            Role::Step(Step::Wildcard { matcher, next }) => {
                for (name, info) in self.listing(node)?.unwrap_or_default().iter() {
                    self.source.visit()?;
                    if matcher.as_ref().is_none_or(|matcher| matcher.matches(name)) {
                        self.consume(node, name, *info, *next)?;
                    }
                }
            }
            Role::Step(Step::Recursive { matcher, next }) => {
                // `**` matches no segments: on to what follows it, here.
                let after = matcher.as_ref().map_or(*next, |matcher| next + 1 - matcher.0.len());
                self.reach(node, after);
                for (name, info) in self.listing(node)?.unwrap_or_default().iter() {
                    self.source.visit()?;
                    if info.is_dir && (recurse_symlinks || !info.is_symlink) {
                        let child = self.child(node, name, Some(*info))?;
                        self.reach(child, part);
                    } else if matcher.is_none() && *next == parts {
                        // a final `**` yields what it does not descend, too
                        self.child(node, name, Some(*info))?;
                    }
                }
            }
            Role::Merged {
                part: MultiPart::Segment(pattern),
                end,
            } => {
                for (name, info) in self.listing(node)?.unwrap_or_default().iter() {
                    self.source.visit()?;
                    if pattern.matches(name) {
                        self.consume(node, name, *info, if part + 1 == end { end } else { part + 1 })?;
                    }
                }
            }
            Role::Merged {
                part: MultiPart::Recursive,
                end,
            } => {
                // Last in its matcher, `**` takes at least one segment; before
                // that it may take none.
                let last = part + 1 == end;
                if !last {
                    self.reach(node, part + 1);
                }
                for (name, info) in self.listing(node)?.unwrap_or_default().iter() {
                    self.source.visit()?;
                    if last {
                        self.consume(node, name, *info, end)?;
                    }
                    if info.is_dir {
                        let child = self.child(node, name, Some(*info))?;
                        self.reach(child, part);
                    }
                }
            }
        }
        Ok(())
    }

    /// Takes `node`'s child `name` as the segment a part matched, continuing at
    /// `next`: the pattern's end keeps any entry, a further part only a directory.
    fn consume(&mut self, node: usize, name: &str, info: EntryInfo, next: usize) -> Result<(), E> {
        if next == self.selector.parts.len() {
            self.child(node, name, Some(info))?;
        } else if info.is_dir {
            let child = self.child(node, name, Some(info))?;
            self.reach(child, next);
        }
        Ok(())
    }

    /// Has `part` run at `node` unless it reached it before.
    fn reach(&mut self, node: usize, part: usize) {
        let bit = 1_u128 << part;
        let node_state = &mut self.nodes[node];
        if node_state.reached & bit == 0 {
            node_state.reached |= bit;
            if node_state.pending == 0 {
                self.queue.push(node);
            }
            node_state.pending |= bit;
        }
    }

    /// The node one path component leads to from `node`, as the selector's
    /// normalization takes it: `..` is the parent, and nothing above the root.
    fn follow(&mut self, node: usize, component: &str) -> Result<Option<usize>, E> {
        match component {
            "" | "." => Ok(Some(node)),
            ".." => Ok(self.nodes[node].parent),
            name => self.child(node, name, None).map(Some),
        }
    }

    /// The node for `parent`'s child `name`, created if it is new; `info` is
    /// what a listing said of it.
    fn child(&mut self, parent: usize, name: &str, info: Option<EntryInfo>) -> Result<usize, E> {
        let child = if let Some(child) = self.nodes[parent].children.get(name) {
            *child
        } else {
            self.source.charge(NODE_BYTES + 2 * name.len())?;
            let child = self.nodes.len();
            self.nodes.push(Node::new(Some(parent), name, Once::Unread));
            self.nodes[parent].children.insert(name.into(), child);
            child
        };
        if info.is_some() {
            let child = &mut self.nodes[child];
            child.info = Once::Read(info);
            child.listed = true;
        }
        Ok(child)
    }

    /// What `node` is, looked up unless a listing or an earlier lookup said.
    fn resolve(&mut self, node: usize) -> Result<Option<EntryInfo>, E> {
        if let Once::Read(info) = self.nodes[node].info {
            Ok(info)
        } else {
            let info = self.source.lookup(&self.path(node))?;
            self.nodes[node].info = Once::Read(info);
            Ok(info)
        }
    }

    /// `node`'s children, read once however many parts list it; `None` when it
    /// is not a directory that can be listed.
    fn listing(&mut self, node: usize) -> Result<Option<Listing>, E> {
        if let Once::Read(listing) = &self.nodes[node].listing {
            Ok(listing.clone())
        } else {
            let listing = if self.resolve(node)?.is_some_and(|info| info.is_dir) {
                self.source.list(&self.path(node))?
            } else {
                None
            };
            self.nodes[node].listing = Once::Read(listing.clone());
            Ok(listing)
        }
    }

    /// `node`'s path relative to the root.
    fn path(&self, node: usize) -> String {
        let mut names = Vec::new();
        let mut current = &self.nodes[node];
        while let Some(parent) = current.parent {
            names.push(&*current.name);
            current = &self.nodes[parent];
        }
        names.reverse();
        names.join("/")
    }

    /// Every node that exists, as the reply's entries.
    fn into_entries(self) -> Vec<ScanEntry> {
        let mut entries: Vec<ScanEntry> = (0..self.nodes.len())
            .filter_map(|node| {
                let Once::Read(Some(info)) = self.nodes[node].info else {
                    return None;
                };
                Some(ScanEntry {
                    path: self.path(node),
                    info,
                    // the root has no parent to list it
                    listed: self.nodes[node].listed || node == ROOT,
                })
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries
    }
}
