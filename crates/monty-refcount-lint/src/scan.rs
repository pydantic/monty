use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

use regex::{Regex, RegexSet};
use serde::Deserialize;

use super::{
    Body, BodyKind, BodyView, Call, Finding, Mir, Operand, OperandKind, Statement, StatementKind,
    callees::{Callees, borrowing_closure, sequence_try_into_array},
    discover_context_owners,
    flow::local_mentions,
    instances::Instance,
    obligations,
    ownership::{ObserveReturn, reachable_blocks},
    policy::explicit_discard,
    predicates::{proven_sites, read_reference_tag, then_some_type},
    probes::AdapterProbes,
    return_summaries::summarize,
    snapshot::{Factories, detached_place},
    storage::{Effect, TABLE_TAKE_ENTRIES, primitive_effect},
    syntax::{aggregate_fields, fields, split_top_level},
    tags::RuntimeTags,
    types::{
        Locals, Owners, Ownership, Sum, aggregate_owners, basename, enum_owners, first_field, generic, is_local,
        locals, mutable_borrow, operands, option_arg, place_type, regex, result_args, same_spelling, signature,
        type_tokens,
    },
};

pub(super) static IMMEDIATE: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A(?:(?:value::)?Value::(?:None|Undefined|NotImplemented|Bool\(.+\)|Int\(.+\)|Float\(.+\)|InternString\(.+\))",
        r"|(?:value::)?EitherStr::Interned\(.+\)|(?:args::)?ArgValues::Empty)\z"
    ))
});
static SCALAR: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aconst (?:true|false|\d+(?:_\w+)?)\z"));
static BOX_NEW: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::boxed::)?Box::<.+>::new\z"));
static BOX_DEREF: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\A_(?:\d+) = copy \((_\d+)\.0: std::ptr::Unique<.+>\) as \*(?:const|mut) .+ \(BoxDerefTransmute\);\z")
});
static AGGREGATE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A([\w:]+(?:<.*>(?:::\w+)?)?) ?([({])"));
static ERASE_GENERIC: LazyLock<Regex> = LazyLock::new(|| regex(r"::<[^<>]+>"));
pub(super) static RESULT_TRY: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<Result<.+> as (?:std::ops::)?Try>::branch\z"));
pub(super) static RESULT_RESIDUAL: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A<Result<.+> as (?:std::ops::)?FromResidual<Result<.+>>>::from_residual\z"));
static CONSUMING: LazyLock<RegexSet> = LazyLock::new(|| {
    regex_set([
    r"(?:(?:std::vec::)?Vec::<.+>::(?:push|insert|append)|(?:smallvec::)?SmallVec::<.+>::push|(?:std::collections::)?VecDeque::<.+>::(?:insert|push_(?:front|back)))",
    r"<std::vec::Vec<.+> as Extend<.+>>::extend::<(?:std::vec::(?:Vec|IntoIter|Drain)<.+>|std::option::Option<.+>|&?(?:mut )?(?:args::)?ArgPosIter|\[.+\])>",
    r"<(?:smallvec::)?SmallVec<.+> as Extend<.+>>::extend::<(?:smallvec::)?SmallVec<.+>>",
    r"<(?:std::collections::)?VecDeque<.+> as Extend<.+>>::extend::<(?:std::collections::)?VecDeque<.+>>",
]).expect("valid consuming rules")
});
static BORROWED_CALLS: LazyLock<RegexSet> = LazyLock::new(|| {
    regex_set([
    r"<(?:std::boxed::)?Box<.+> as (?:std::ops::)?Drop>::drop",
    r"<(?:std::vec::Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)<.+> as (?:std::ops::)?(?:DerefMut>::deref_mut|IndexMut<.+>>::index_mut)",
    r"(?:core|std)::slice::<impl \[.+\]>::(?:iter_mut|swap_with_slice|reverse|rotate_left|rotate_right|last_mut|first_mut)",
    r"(?:std::collections::)?VecDeque::<.+>::(?:make_contiguous|rotate_left|rotate_right)",
    r"(?:std::vec::Vec|(?:smallvec::)?SmallVec|(?:std::collections::)?VecDeque)::<.+>::(?:try_)?reserve(?:_exact)?",
    r"<&mut (?:std::vec::(?:Vec|IntoIter|Drain)<.+>|(?:std::collections::)?VecDeque<.+>|(?:smallvec::)?SmallVec<.+>|\[.+\]|(?:std::boxed::)?Box<\[.+\]>) as (?:std::iter::)?IntoIterator>::into_iter",
    r"(?:std::cell::)?UnsafeCell::<.+>::get_mut",
    r"(?:std::vec::)?Vec::<.+>::as_mut_slice",
    r"(?:std::iter::)?once::<&mut .+>",
    r"<std::iter::Once<&mut .+> as (?:std::iter::)?Iterator>::chain::<&mut std::vec::Vec<.+>>",
    r"(?:std|core)::slice::<impl \[.+\]>::sort_by::<.+>",
    r"(?:core|std)::slice::<impl \[.+\]>::get_mut::<usize>",
    r"(?:std::option::)?Option::<(?:std::boxed::)?Box<.+>>::as_deref_mut",
    r"<std::vec::(?:IntoIter|Drain)<.+> as (?:std::iter::)?Iterator>::by_ref",
    r"<std::vec::Vec<.+> as Extend<.+>>::extend::<impl IntoIterator<Item = Value>>",
    r"<std::vec::Vec<.+> as Extend<.+>>::extend::<std::iter::Map<std::slice::Iter<.+>, \{closure@[^}]+\}>>",
    r"<std::vec::Vec<.+> as Extend<.+>>::extend::<std::iter::Map<std::iter::Filter<std::slice::Iter<.+>, \{closure@[^}]+\}>, \{closure@[^}]+\}>>",
    r"<std::vec::Vec<.+> as Extend<.+>>::extend::<(?:std::iter::)?Rev<std::iter::Map<std::slice::Iter<.+>, \{closure@[^}]+\}>>>",
    r"<std::vec::Vec<.+> as Extend<.+>>::extend::<(?:std::iter::)?Rev<std::iter::Map<std::iter::Filter<std::slice::Iter<.+>, \{closure@[^}]+\}>, \{closure@[^}]+\}>>>",
]).expect("valid borrowed calls")
});
static CHAIN: LazyLock<RegexSet> = LazyLock::new(|| {
    regex_set([
    r"<std::array::IntoIter<.+> as (?:std::iter::)?Iterator>::chain::<std::vec::Vec<.+>>",
    r"<std::iter::Map<std::vec::IntoIter<u32>, \{closure@[^}]+\}> as (?:std::iter::)?Iterator>::chain::<std::iter::Once<value::Value>>",
]).expect("valid chain rules")
});
static FORWARD: LazyLock<RegexSet> = LazyLock::new(|| {
    regex_set([
    r"(?:std::vec::)?Vec::<.+>::(?:remove|swap_remove|split_off|drain)(?:::<.+>)?",
    r"<(?:std::vec::Vec|Vec|(?:std::collections::)?VecDeque|(?:smallvec::)?SmallVec)<.+> as (?:std::iter::)?IntoIterator>::into_iter",
    r"<std::(?:vec|collections::vec_deque)::(?:IntoIter|Drain)<.+> as (?:std::iter::)?(?:Iterator>::next|DoubleEndedIterator>::next_back)",
    r"(?:std::collections::)?VecDeque::<.+>::(?:remove|swap_remove_front|swap_remove_back|split_off|drain)(?:::<.+>)?",
    r"<(?:std::collections::)?VecDeque<.+> as (?:std::convert::)?From<(?:std::vec::)?Vec<.+>>>::from",
    r"(?:smallvec::)?SmallVec::<.+>::(?:from_vec|into_vec)",
    r"<(?:std::vec|std::collections::vec_deque)::(?:IntoIter|Drain)<.+> as (?:std::iter::)?Iterator>::(?:rev|enumerate)",
    r"<\[.+\] as (?:std::iter::)?IntoIterator>::into_iter",
    r"<std::vec::Vec<.+> as (?:std::convert::)?Into<SmallVec<.+>>>::into",
    r"<(?:std::vec::(?:IntoIter|Drain)|std::array::IntoIter|std::collections::vec_deque::Drain|smallvec::IntoIter)<.+> as (?:std::iter::)?Iterator>::collect::<(?:std::vec::Vec|SmallVec)<.+>>",
    r"<(?:(?:std::iter::)?Rev<std::vec::(?:IntoIter|Drain)<.+>>|std::vec::(?:IntoIter|Drain)<.+>) as (?:std::iter::)?IntoIterator>::into_iter",
    r"<std::iter::Chain<std::array::IntoIter<.+>, std::vec::IntoIter<.+>> as (?:std::iter::)?Iterator>::collect::<std::vec::Vec<.+>>",
    r"(?:std::iter::)?once::<.+>",
    r"(?:std::vec::)?Vec::<.+>::into_boxed_slice",
    r"(?:std::cell::)?UnsafeCell::<.+>::(?:new|into_inner)",
    r"<(?:std::option::)?Option<.+> as (?:std::ops::)?Try>::branch",
    r"(?:std::option::)?Option::<(?:std::result::)?Result<.+>>::transpose",
    r"(?:std::option::)?Option::<(?:std::option::)?Option<.+>>::flatten",
    r"<(?:(?:std::vec|std::collections::vec_deque|std::array)::(?:IntoIter|Drain)<.+>|(?:std::iter::)?Rev<std::vec::(?:IntoIter|Drain)<.+>>) as (?:std::iter::)?Iterator>::next",
    r"<std::iter::Chain<std::iter::Map<std::vec::IntoIter<u32>, \{closure@[^}]+\}>, std::iter::Once<value::Value>> as (?:std::iter::)?Iterator>::collect::<(?:smallvec::)?SmallVec<\[value::Value; \d+\]>>",
]).expect("valid forwarding rules")
});
static OPTION_FORWARD: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"\A(?:std::option::)?Option::<.+>::(unwrap|expect|unwrap_or|unwrap_or_default|unwrap_or_else|ok_or_else)(?:::<.+>)?\z",
    )
});
static ARGS_MAP_OR: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A(?:std::option::)?Option::<(?:value::)?Value>::map_or::<(?:args::)?ArgValues, ",
        r"fn\((?:value::)?Value\) -> (?:args::)?ArgValues \{(?:args::)?ArgValues::One\}>\z"
    ))
});

/// Select the ownership scope and checks to run before applying report policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Drops,
    ExplicitDiscards,
    WholeCrate,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(default)]
    owned: Vec<String>,
    #[serde(default)]
    plain: HashMap<String, String>,
    #[serde(default)]
    guards: HashSet<String>,
    #[serde(default)]
    calls: Vec<String>,
    #[serde(default)]
    storage_calls: Vec<String>,
    #[serde(default)]
    aggregate_storage: HashMap<String, HashMap<String, Vec<String>>>,
}

struct Verifier<'a, 'p> {
    mode: ScanMode,
    probes: &'p AdapterProbes,
    include_unwind: bool,
    pending: RefCell<BTreeSet<Instance>>,
    active_type: Option<String>,
    callees: Option<Callees<'a>>,
    proven_sites: HashSet<usize>,
    factories: Option<Factories<'a>>,
    owners: Owners,
    calls: RegexSet,
    storage_calls: RegexSet,
    aggregate_storage: Option<&'a HashMap<String, HashMap<String, Vec<String>>>>,
    unmatched_slots: RefCell<BTreeSet<(&'a str, &'a str, &'a str)>>,
}

pub(super) enum Handoff<'a> {
    Verified,
    Unknown(&'a str),
}

type Candidate<'a> = (&'static str, Cow<'a, str>, Cow<'a, str>);

#[derive(Default)]
struct BlockFacts<'a> {
    immediate: HashSet<&'a str>,
    borrowing: HashMap<&'a str, &'a str>,
}

/// Produce findings before applying source annotations.
pub fn scan(mir: &Mir<'_>, policy: &str, mode: ScanMode, include_unwind: bool) -> Result<Vec<Finding>, String> {
    Ok(scan_checked(mir, policy, mode, include_unwind)?.0)
}

/// Return findings and diagnostics for invalid or unmatched policy contracts.
pub fn scan_checked(
    mir: &Mir<'_>,
    policy: &str,
    mode: ScanMode,
    include_unwind: bool,
) -> Result<(Vec<Finding>, Vec<String>), String> {
    scan_checked_in(mir, policy, mode, include_unwind, Path::new("crates/monty/src"))
}

/// Scan MIR against the type declarations in the crate that emitted it.
pub fn scan_checked_in(
    mir: &Mir<'_>,
    policy: &str,
    mode: ScanMode,
    include_unwind: bool,
    source_root: &Path,
) -> Result<(Vec<Finding>, Vec<String>), String> {
    scan_with_probes_in(
        mir,
        policy,
        mode,
        include_unwind,
        source_root,
        &AdapterProbes::default(),
    )
}

/// Scan Monty's MIR with ownership summaries from a separate probe build.
pub fn scan_with_probes(
    mir: &Mir<'_>,
    policy: &str,
    mode: ScanMode,
    include_unwind: bool,
    probes: &AdapterProbes,
) -> Result<(Vec<Finding>, Vec<String>), String> {
    scan_with_probes_in(mir, policy, mode, include_unwind, Path::new("crates/monty/src"), probes)
}

/// Scan with adapter probes and the type declarations from an explicit source root.
pub fn scan_with_probes_in(
    mir: &Mir<'_>,
    policy: &str,
    mode: ScanMode,
    include_unwind: bool,
    source_root: &Path,
    probes: &AdapterProbes,
) -> Result<(Vec<Finding>, Vec<String>), String> {
    let transfers = mode != ScanMode::Drops;
    let policy: Policy = toml::from_str(policy).map_err(|error| error.to_string())?;
    let mut missing: BTreeSet<_> = policy.owned.iter().map(String::as_str).collect();
    let mut owners = Owners::default();
    owners.configured.extend(policy.owned.iter().cloned());
    for ty in &policy.owned {
        owners.insert(ty.clone());
    }
    let whole_crate = mode == ScanMode::WholeCrate;
    let mut callees = whole_crate.then(|| Callees::collect(mir));
    if let Some(callees) = &mut callees {
        callees.index_payload_products(mir, &mut owners);
    }
    if transfers {
        let mut add = |owners: &mut Owners, discovered: BTreeSet<_>| {
            for ty in discovered {
                missing.insert(ty);
                owners.insert(ty.to_owned());
            }
        };
        add(&mut owners, discover_context_owners(mir));
        owners.qualify_receivers(mir);
        let enums = enum_owners(mir, &owners);
        add(&mut owners, enums);
        if mode == ScanMode::WholeCrate {
            let native = native_arg_owners(mir, &owners);
            add(&mut owners, native);
            missing.extend(aggregate_owners(mir, &mut owners, &policy.aggregate_storage));
        }
        owners.guards.clone_from(&policy.guards);
    }
    let ref_tag = read_reference_tag(source_root);
    let (proven_sites, rejects_ref) = proven_sites(mir, ref_tag);
    let mut tags = whole_crate.then(|| RuntimeTags::collect(mir, &owners, ref_tag, rejects_ref, source_root));
    if let Some(tags) = &tags {
        owners.fieldless.extend(
            tags.unit_enums
                .iter()
                .filter(|(_, layout)| layout.payloads.iter().all(|(_, count)| *count == 0))
                .map(|(ty, _)| ty.clone()),
        );
    }
    let mut policy_errors: Vec<_> = policy
        .plain
        .into_iter()
        .filter_map(|(ty, reason)| owners.audit_plain(ty, &reason).err())
        .collect();
    if !include_unwind && let Some((callees, tags)) = callees.as_mut().zip(tags.as_ref()) {
        callees.index_delegates(mir, tags, &owners);
    }
    let mut verifier = Verifier {
        mode,
        probes,
        include_unwind,
        pending: RefCell::default(),
        active_type: None,
        callees,
        proven_sites,
        factories: whole_crate.then(|| Factories::collect(mir)),
        owners,
        calls: regex_set(&policy.calls).map_err(|error| error.to_string())?,
        storage_calls: regex_set(&policy.storage_calls).map_err(|error| error.to_string())?,
        aggregate_storage: whole_crate.then_some(&policy.aggregate_storage),
        unmatched_slots: RefCell::new(
            policy
                .aggregate_storage
                .iter()
                .flat_map(|(ty, variants)| {
                    variants.iter().flat_map(move |(variant, slots)| {
                        slots
                            .iter()
                            .map(move |slot| (ty.as_str(), variant.as_str(), slot.as_str()))
                    })
                })
                .collect(),
        ),
    };
    if let Some((tags, (callees, factories))) = tags
        .as_mut()
        .zip(verifier.callees.as_ref().zip(verifier.factories.as_ref()))
    {
        summarize(mir, tags, callees, factories);
    }
    let mut findings = Vec::new();
    let mut body_findings = Vec::new();
    let mut saw_body = false;
    let mut guards = policy.guards;
    for body in &mir.bodies {
        if !matches!(body.kind, BodyKind::Function { .. }) {
            continue;
        }
        let Some(locals) = locals(mir, body) else {
            return Err(format!("line {}: unrecognized function signature", body.lines.start));
        };
        if !missing.is_empty() || !guards.is_empty() {
            for ty in locals.values() {
                for token in type_tokens(ty) {
                    guards.remove(token);
                    missing.remove(token);
                    missing.remove(basename(token));
                }
            }
        }
        saw_body |= !body.blocks.is_empty();
        verifier.scan_body(mir.view(body), &locals, None, tags.as_ref(), &mut body_findings);
        findings.append(&mut body_findings);
    }
    let instance_calls = verifier.check_instances(mir, tags.as_ref(), &mut findings);
    if !saw_body {
        return Err("no MIR function bodies found".to_owned());
    }
    if transfers && !missing.is_empty() {
        return Err(format!(
            "configured owner types not found in MIR: {}",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    let mut stale = Vec::new();
    if whole_crate {
        let names: HashSet<_> = mir
            .calls
            .iter()
            .map(|call| call.callee)
            .chain(instance_calls.iter().map(String::as_str))
            .collect();
        for (kind, patterns, set) in [
            ("calls", &policy.calls, &verifier.calls),
            ("storage_calls", &policy.storage_calls, &verifier.storage_calls),
        ] {
            let mut seen = vec![false; patterns.len()];
            for name in &names {
                for index in set.matches(name) {
                    seen[index] = true;
                }
            }
            stale.extend(
                patterns
                    .iter()
                    .zip(seen)
                    .filter(|(_, seen)| !seen)
                    .map(|(p, _)| format!("{kind}: {p}")),
            );
        }
        stale.extend(guards.into_iter().map(|name| format!("guards: {name}")));
        stale.extend(
            verifier
                .unmatched_slots
                .into_inner()
                .into_iter()
                .map(|(ty, variant, slot)| format!("aggregate_storage: {ty}.{variant}.{slot}")),
        );
        stale.extend(verifier.owners.unused_plain().map(|ty| format!("plain: {ty}")));
        policy_errors.extend(
            stale
                .into_iter()
                .map(|entry| format!("unmatched refcount policy entry: {entry}")),
        );
    }
    policy_errors.sort_unstable();
    Ok((findings, policy_errors))
}

impl<'m> Verifier<'m, '_> {
    fn check_instances(
        &mut self,
        mir: &Mir<'m>,
        tags: Option<&RuntimeTags<'_>>,
        findings: &mut Vec<Finding>,
    ) -> HashSet<String> {
        let mut calls = HashSet::new();
        if self.pending.get_mut().is_empty() {
            return calls;
        }
        let bodies = mir.runtime_functions();
        let mut checked = BTreeSet::new();
        while let Some(instance) = self.pending.get_mut().pop_first() {
            if checked.contains(&instance) {
                continue;
            }
            let body = bodies[instance.body.as_str()].expect("unique runtime body");
            self.active_type = Some(instance.witness.clone());
            instance.check(mir.view(body), |specialized| {
                calls.extend(specialized.calls.iter().map(|call| call.callee.to_owned()));
                if let Some(callees) = &mut self.callees {
                    callees.index_instance_calls(
                        mir,
                        &bodies,
                        specialized,
                        tags.filter(|_| !self.include_unwind),
                        &self.owners,
                    );
                }
                let concrete = &specialized.bodies[0];
                let types = locals(specialized, concrete).expect("instantiated function signature");
                let mut found = Vec::new();
                let formal = locals(mir, body).expect("indexed function signature");
                self.scan_body(specialized.view(concrete), &types, Some(&formal), tags, &mut found);
                if !found.is_empty() {
                    let mut prior = HashMap::new();
                    for f in findings.iter().filter(|f| body.lines.contains(&f.line)) {
                        prior.entry(f.line).or_insert_with(Vec::new).push(f.site_key());
                    }
                    found.retain_mut(|f| {
                        restore_site(f, mir, &formal, specialized, &types);
                        !prior.get_mut(&f.line).is_some_and(|sites| {
                            if let Some(index) = sites.iter().position(|&site| site == f.site_key()) {
                                sites.swap_remove(index);
                                true
                            } else {
                                false
                            }
                        })
                    });
                    findings.extend(found);
                }
            });
            checked.insert(instance);
        }
        calls
    }

    fn filter<'a>(
        &self,
        mir: &Mir<'a>,
        body: &Body<'a>,
        locals: &Locals<'a>,
        template: Option<&Locals<'_>>,
        tags: Option<&RuntimeTags<'_>>,
        findings: &mut Vec<Finding>,
    ) {
        let Some(callees) = self.callees.as_ref().filter(|_| !findings.is_empty()) else {
            return;
        };
        let callbacks = callees.callback_sites(mir, body, locals, &self.owners);
        findings.retain(|finding| {
            !(finding.operation.starts_with("unmodeled call ") && callbacks.collected_maps.contains(&finding.line)
                || finding.operation == "unmodeled ownership transfer"
                    && callbacks.invoked_captures.contains(&finding.line))
        });
        if let Some((tags, factories)) = tags.zip(self.factories.as_ref())
            && let Some(flow) = reachable_blocks(mir, body, locals, tags, factories, ObserveReturn::No)
        {
            findings.retain(|finding| {
                if explicit_discard(&finding.operation) {
                    return true;
                }
                let block = finding.block.strip_prefix("bb").and_then(|block| block.parse().ok());
                if block.is_some_and(|block| !flow.reachable.contains(&block)) {
                    return false;
                }
                !(finding.operation == "drop"
                    && (flow.empty_drops.contains(&finding.line)
                        || flow.drop_tags.get(&finding.line).is_some_and(|tag| {
                            self.plain_sum_arm(&finding.ty, tag)
                                || template.is_some_and(|formal| {
                                    Instance::unchanged_result_arm(
                                        body,
                                        &finding.place,
                                        tag,
                                        formal,
                                        locals,
                                        &self.owners,
                                    )
                                })
                        }))
                    || finding.operation.starts_with("unmodeled ")
                        && flow
                            .empty_moves
                            .get(&finding.line)
                            .is_some_and(|places| places.contains(finding.place.as_str())))
            });
        }
    }

    /// A known plain arm needs no cleanup, even if the other arm has opaque ownership.
    fn plain_sum_arm(&self, ty: &str, tag: &str) -> bool {
        let index = match tag {
            "0" => 0,
            "1" => 1,
            _ => return false,
        };
        Sum::parse(ty).is_some_and(|sum| {
            sum.arms()[index]
                .1
                .is_none_or(|payload| self.owners.classify(payload, false) == Ownership::Plain)
        })
    }

    fn scan_body<'a>(
        &self,
        view: BodyView<'_, 'a>,
        locals: &Locals<'a>,
        template: Option<&Locals<'_>>,
        tags: Option<&RuntimeTags<'_>>,
        findings: &mut Vec<Finding>,
    ) {
        let include_unwind = self.include_unwind;
        let BodyView { mir, body } = view;
        let BodyKind::Function { name, .. } = body.kind else {
            return;
        };
        let mut facts = BlockFacts::default();
        let visitor = self.factories.as_ref().filter(|factory| factory.visitor(mir, body));
        let origins = visitor
            .filter(|_| !include_unwind)
            .and_then(|factory| factory.origins(mir, body, locals, &self.owners));
        let mut report = |block, line, operation: &str, place: &str, ty: &str, unknown: Option<&str>| {
            if self.mode != ScanMode::ExplicitDiscards || operation != "drop" {
                let snapshot = !explicit_discard(operation) && visitor.is_some();
                findings.push(Finding {
                    line,
                    function: name.to_owned(),
                    block: format!("bb{block}"),
                    operation: operation.to_owned(),
                    place: place.to_owned(),
                    ty: ty.to_owned(),
                    unknown_type: unknown.map(str::to_owned),
                    snapshot,
                    detached: snapshot
                        && origins
                            .as_ref()
                            .and_then(|origins| origins.before.get(&line))
                            .is_some_and(|roots| detached_place(place, roots)),
                });
            }
        };
        let tracked = if let Some(tags) = tags {
            obligations::check(view, locals, &self.owners, tags, origins.as_ref(), &mut report)
        } else {
            HashSet::new()
        };
        for block in view.blocks() {
            if block.cleanup && !include_unwind {
                continue;
            }
            facts.immediate.clear();
            facts.borrowing.clear();
            let mut box_alias: Option<(&str, &Statement<'_>)> = None;
            let mut emit = |line, operation: &str, place: &str, ty: &str, unknown: Option<&str>| {
                report(block.number, line, operation, place, ty, unknown);
            };
            for statement in mir.rows(block) {
                if let Some((place, pending)) = box_alias {
                    if BOX_DEREF
                        .captures(statement.text)
                        .is_some_and(|captures| &captures[1] == place)
                    {
                        box_alias = None;
                        continue;
                    }
                    if matches!(statement.kind, StatementKind::Assign { place: target, value }
                        if target != place && SCALAR.is_match(value))
                    {
                        continue;
                    }
                    self.statement(mir, pending, locals, &facts, &mut emit);
                    box_alias = None;
                }
                if !block.cleanup && statement.dropped().is_some_and(|p| tracked.contains(p)) {
                    continue;
                }
                if let StatementKind::Assign { place, value } = statement.kind
                    && let Some(source) = value.strip_prefix("no_retag copy ")
                    && let Some(ty) = locals.get(place)
                    && ty.starts_with("std::boxed::Box<")
                    && same_spelling(ty, &place_type(source, locals))
                {
                    box_alias = Some((place, statement));
                    continue;
                }
                self.statement(mir, statement, locals, &facts, &mut emit);
                if statement.text.starts_with('(') || statement.text.starts_with("SetDiscriminant(") {
                    facts.immediate.clear();
                }
                if !facts.immediate.is_empty() || !facts.borrowing.is_empty() {
                    for local in local_mentions(statement.text) {
                        facts.immediate.remove(local);
                        facts.borrowing.remove(local);
                    }
                }
                if let StatementKind::Assign { place, value } = statement.kind
                    && is_local(place)
                {
                    if IMMEDIATE.is_match(value) {
                        facts.immediate.insert(place);
                    }
                    if let Some((closure, captures)) = borrowing_closure(value) {
                        let capture_operands: Vec<_> = operands(captures, locals).collect();
                        if capture_operands.len() == fields(captures, ",").count()
                            && capture_operands.iter().all(|(_, ty)| ty.starts_with('&'))
                        {
                            facts.borrowing.insert(place, closure);
                        }
                    }
                }
            }
        }
        if !include_unwind {
            self.filter(mir, body, locals, template, tags, findings);
        }
    }

    fn statement<'a>(
        &self,
        mir: &Mir<'a>,
        statement: &Statement<'a>,
        locals: &Locals<'a>,
        facts: &BlockFacts<'a>,
        emit: &mut impl FnMut(usize, &str, &str, &str, Option<&str>),
    ) {
        if self.proven_sites.contains(&statement.line) {
            return;
        }
        let call = mir.call(statement);
        if let Some((operation, place, ty)) = discard(mir, statement, locals, call) {
            if self.owners.may_own(&ty, operation == "std::mem::forget") {
                emit(statement.line, operation, &place, &ty, None);
            } else if matches!(operation, "Result::ok" | "Result::err") {
                let receiver = place_type(&place, locals);
                if let Some((ok, err)) = result_args(&receiver)
                    && self.owners.may_own(&receiver, false)
                {
                    let payload = if operation == "Result::ok" { err } else { ok };
                    match self.owners.classify(payload, false) {
                        Ownership::Plain if same_spelling(payload, &ty) => (),
                        Ownership::Plain | Ownership::Owner => emit(statement.line, operation, &place, &ty, None),
                        Ownership::Unknown => emit(statement.line, operation, &place, &ty, Some(payload)),
                    }
                }
            }
            return;
        }
        let fallback = call.and_then(|call| eager_default(mir, call, locals));
        if let Some((operation, place, ty)) = &fallback
            && !facts.immediate.contains(place.as_ref())
            && self.owners.may_own(ty, false)
        {
            emit(statement.line, operation, place, ty, None);
            return;
        }
        if self.mode != ScanMode::WholeCrate {
            return;
        }
        let with_borrows = matches!(statement.kind, StatementKind::Terminator { .. });
        let mut moves: Vec<_> = operands(statement.text, locals)
            .filter(|(place, ty)| {
                self.owners.may_own(
                    if with_borrows {
                        mutable_borrow(ty).unwrap_or(ty)
                    } else {
                        ty
                    },
                    true,
                ) && !fallback
                    .as_ref()
                    .is_some_and(|(_, default, _)| *place == default.as_ref() && facts.immediate.contains(place))
            })
            .collect();
        let instance = |call: &Call<'a>, destination: &str| {
            if let Some(instance) = self
                .callees
                .as_ref()
                .and_then(|c| c.instance(mir, call, destination, locals, &self.owners, &moves))
                && self.active_type.as_ref().is_none_or(|ty| *ty == instance.witness)
            {
                self.pending.borrow_mut().insert(instance);
                true
            } else {
                false
            }
        };
        if moves.is_empty() {
            if let Some(call) = call.filter(|c| c.callee.ends_with('>')) {
                instance(call, &place_type(call.destination, locals));
            }
            return;
        }
        let mut unknown = None;
        let operation = if let Some(call) = call {
            if call.callee.ends_with("::drop_with")
                && let Some(instance) = self
                    .callees
                    .as_ref()
                    .and_then(|c| c.cleanup_instance(mir, call, locals, &self.owners))
                && self.active_type.as_ref().is_none_or(|ty| *ty == instance.witness)
            {
                self.pending.borrow_mut().insert(instance);
            }
            let destination = place_type(call.destination, locals);
            if primitive_effect(mir, call, locals)
                .is_some_and(|op| op == Effect::Swap || self.owners.may_own(&destination, true))
                || self.accepts_call(call.callee, &destination, &moves)
                || (fallback
                    .as_ref()
                    .is_some_and(|(_, place, _)| facts.immediate.contains(place.as_ref()))
                    && ARGS_MAP_OR.is_match(call.callee))
                || self.callees.as_ref().is_some_and(|callees| {
                    callees.forwards_native_pointer(mir, call, &moves, locals)
                        || callees.follows_unwrap_or_else(
                            mir,
                            call,
                            &destination,
                            &moves,
                            &self.owners,
                            &facts.borrowing,
                        )
                        || callees.forwards_required(statement.line, mir, call, locals, &self.owners, &moves)
                        || callees.forwards(mir, call, &destination, &moves, locals, &self.owners)
                })
            {
                return;
            }
            if instance(call, &destination) {
                return;
            }
            if let [(place, ty)] = moves.as_slice() {
                let arguments = mir.arguments(call);
                let probed = if !self.include_unwind
                    && let [source, ..] = arguments
                    && matches!(source.kind, OperandKind::Move | OperandKind::Copy)
                    && source.text == *place
                    && let Some(callees) = &self.callees
                    && let Some(requirements) = self.probes.requirements(call.callee, ty, &destination, arguments.len())
                {
                    callees.check_probe(&requirements, arguments, &self.owners, &facts.borrowing)
                } else {
                    None
                };
                match probed.or_else(|| self.result_unwrap(mir, call, locals, place, ty, &destination)) {
                    Some(Handoff::Verified) => return,
                    Some(Handoff::Unknown(error)) => unknown = Some(error.to_owned()),
                    None => (),
                }
            }
            // Unknown loans leave a possible obligation on the borrowed place.
            moves.retain(|(_, ty)| mutable_borrow(ty).is_none());
            if moves.is_empty() {
                return;
            }
            Cow::Owned(format!("unmodeled call {}", call.callee))
        } else if let StatementKind::Assign { place, value } = statement.kind {
            let destination = place_type(place, locals);
            if self.owners.may_own(&destination, true)
                && (is_aggregate(value, &destination)
                    || value.strip_prefix("move ").or_else(|| value.strip_prefix("copy ")) == Some(moves[0].0))
            {
                return;
            }
            let stored = self.stored_operands(value, &destination);
            moves.retain(|(place, _)| !stored.contains(place));
            Cow::Borrowed("unmodeled ownership transfer")
        } else {
            Cow::Borrowed("unmodeled ownership use")
        };
        for (place, ty) in moves {
            emit(statement.line, &operation, place, &ty, unknown.as_deref());
        }
    }

    fn accepts_call(&self, callee: &str, destination: &str, moves: &[(&str, Cow<'_, str>)]) -> bool {
        if (moves.len() == 1 && self.calls.is_match(callee))
            || (moves.len() <= 2
                && moves.iter().filter(|(_, ty)| mutable_borrow(ty).is_some()).count() <= 1
                && self.storage_calls.is_match(callee))
            || CONSUMING.is_match(callee)
            || (BORROWED_CALLS.is_match(callee) && moves.iter().all(|(_, ty)| mutable_borrow(ty).is_some()))
            || (CHAIN.is_match(callee) && self.owners.may_own(destination, false))
        {
            return true;
        }
        if let [(_, ty)] = moves {
            if let Some(source) = result_args(ty) {
                if RESULT_TRY.is_match(callee) && self.owners.may_own(destination, false) {
                    return true;
                }
                if RESULT_RESIDUAL.is_match(callee)
                    && matches!(source.0, "!" | "Infallible" | "std::convert::Infallible")
                    && result_args(destination).is_some_and(|(_, target)| {
                        target == source.1
                            || self
                                .callees
                                .as_ref()
                                .is_some_and(|callees| callees.check_from(source.1, target, &self.owners))
                    })
                {
                    return true;
                }
            }
            return sequence_try_into_array(callee, destination, ty) || self.forwards(callee, ty, destination);
        }
        false
    }

    fn forwards(&self, callee: &str, ty: &str, destination: &str) -> bool {
        if BOX_NEW.is_match(callee) {
            return matches!(generic(destination), Some(("Box" | "std::boxed::Box", inner)) if same_spelling(inner, ty))
                && self.owners.may_own(destination, true);
        }
        if TABLE_TAKE_ENTRIES.is_match(callee) {
            let Some(("PyHashTable" | "types::hash_table::PyHashTable", entry)) = mutable_borrow(ty).and_then(generic)
            else {
                return false;
            };
            return matches!(generic(destination), Some(("Vec" | "std::vec::Vec", item)) if same_spelling(entry, item))
                && self.owners.may_own(destination, true);
        }
        if FORWARD.is_match(callee) {
            return self.owners.may_own(destination, false);
        }
        if let Some(method) = OPTION_FORWARD.captures(callee) {
            return option_arg(ty).is_some()
                && if &method[1] == "ok_or_else" {
                    result_args(destination).is_some_and(|(ok, _)| self.owners.may_own(ok, false))
                } else {
                    self.owners.may_own(destination, false)
                };
        }
        false
    }

    /// Check the returned `Ok` payload. The `Err` arm is lost only while panicking.
    fn result_unwrap<'a>(
        &self,
        mir: &Mir<'_>,
        call: &Call<'_>,
        locals: &Locals<'_>,
        place: &str,
        ty: &'a str,
        destination: &'a str,
    ) -> Option<Handoff<'a>> {
        let (ok, error) = result_args(ty)?;
        let (head, args) = call.callee.split_once("::<")?;
        let (receiver, method) = split_top_level(args, ">")?;
        let (this_ok, this_error) = split_top_level(receiver, ",")?;
        let (first, rest) = mir.arguments(call).split_first()?;
        if !(head == "std::result::Result" || head == "Result" && ty.starts_with("std::result::Result<"))
            || first.text != place
            || !matches!(first.kind, OperandKind::Move | OperandKind::Copy)
            || !same_spelling(this_ok, ok)
            || !same_spelling(this_error, error)
        {
            return None;
        }
        let output = match (method, rest) {
            ("::unwrap", []) => destination,
            ("::expect", [msg])
                if (msg.kind == OperandKind::Constant && msg.text.starts_with('"'))
                    || place_type(msg.text, locals) == "&str" =>
            {
                destination
            }
            _ => return None,
        };
        if !same_spelling(ok, output) || !same_spelling(this_ok, output) {
            return None;
        }
        if !self.include_unwind {
            match self.owners.classify(output, false) {
                Ownership::Owner => Some(Handoff::Verified),
                Ownership::Plain => (!self.owners.may_own(ok, false)).then_some(Handoff::Verified),
                Ownership::Unknown => Some(Handoff::Unknown(output)),
            }
        } else if self.owners.may_own(output, false) {
            match self.owners.classify(error, false) {
                Ownership::Plain => Some(Handoff::Verified),
                Ownership::Owner => None,
                Ownership::Unknown => Some(Handoff::Unknown(error)),
            }
        } else {
            None
        }
    }

    fn stored_operands<'a>(&self, rhs: &'a str, destination: &str) -> HashSet<&'a str> {
        let target = destination.split_once('<').map_or(destination, |(target, _)| target);
        let Some((target_key, rules)) = self.aggregate_storage.and_then(|storage| storage.get_key_value(target)) else {
            return HashSet::new();
        };
        let Some(aggregate) = AGGREGATE.captures(rhs) else {
            return HashSet::new();
        };
        let head = ERASE_GENERIC.replace_all(&aggregate[1], "");
        let (base, variant) = head
            .rsplit_once("::")
            .filter(|(base, _)| same_spelling(base, target))
            .map_or((head.as_ref(), "__struct__"), |(base, variant)| (base, variant));
        let Some((variant_key, slots)) = rules.get_key_value(variant).filter(|_| same_spelling(base, target)) else {
            return HashSet::new();
        };
        let Some(fields) = aggregate_fields(rhs) else {
            return HashSet::new();
        };
        let moved = |value: &'a str| value.strip_prefix("copy ").or_else(|| value.strip_prefix("move "));
        fields
            .iter()
            .filter_map(|(slot, value)| {
                let place = moved(value)?;
                let known = slots.iter().find(|known| *known == slot)?;
                if fields.iter().filter(|(_, v)| moved(v) == Some(place)).count() == 1 {
                    self.unmatched_slots
                        .borrow_mut()
                        .remove(&(target_key, variant_key, known));
                    Some(place)
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Report at the generic MIR site, not once per concrete spelling of the same operand.
fn restore_site(f: &mut Finding, mir: &Mir<'_>, formal: &Locals<'_>, instance: &Mir<'_>, types: &Locals<'_>) {
    let row = |mir: &Mir<'_>| {
        mir.statements
            .binary_search_by_key(&f.line, |r| r.line)
            .expect("preserved MIR line")
    };
    if f.operation == "abandon"
        && let Some(ty) = formal.get(f.place.as_str())
    {
        f.ty = (*ty).to_owned();
        return;
    }
    let original = &mir.statements[row(mir)];
    let concrete = &instance.statements[row(instance)];
    let call = mir.call(original);
    if let Some((_, place, ty)) = discard(mir, original, formal, call)
        .or_else(|| eager_default(mir, call?, formal))
        .filter(|(op, _, _)| *op == f.operation)
    {
        f.place = place.into_owned();
        f.ty = ty.into_owned();
    } else if let Some((_, (place, ty))) = operands(concrete.text, types)
        .zip(operands(original.text, formal))
        .find(|((place, _), _)| *place == f.place)
    {
        f.place = place.to_owned();
        f.ty = ty.into_owned();
    }
    if f.operation.starts_with("unmodeled call ")
        && let Some(call) = call
    {
        f.operation = format!("unmodeled call {}", call.callee);
    }
}

fn discard<'a>(
    mir: &Mir<'a>,
    statement: &Statement<'a>,
    locals: &Locals<'a>,
    call: Option<&Call<'a>>,
) -> Option<Candidate<'a>> {
    if let Some(place) = statement.dropped() {
        return Some(("drop", Cow::Borrowed(place), place_type(place, locals)));
    }
    let call = call?;
    let operands = mir.arguments(call);
    if let Some(ty) = then_some_type(call.callee) {
        return Some(("bool::then_some", operand_place(operands.get(1)?), Cow::Borrowed(ty)));
    }
    let (head, suffix) = call.callee.split_once("::<")?;
    let (args, suffix) = split_top_level(suffix, ">")?;
    let (operation, index, ty) = match head {
        "std::mem::drop" if suffix.is_empty() => ("std::mem::drop", 0, args),
        "std::mem::forget" if suffix.is_empty() => ("std::mem::forget", 0, args),
        "Result" | "std::result::Result" => {
            let (ok, err) = split_top_level(args, ",")?;
            match suffix {
                "::ok" => ("Result::ok", 0, err),
                "::err" => ("Result::err", 0, ok),
                _ => return None,
            }
        }
        "Option" | "std::option::Option" if suffix.starts_with("::filter::<") => ("Option::filter", 0, args),
        "Option" | "std::option::Option" if suffix == "::insert" => ("Option::insert", 0, args),
        "Vec" | "std::vec::Vec" | "VecDeque" | "std::collections::VecDeque" => {
            let sequence = basename(head);
            let method = suffix.strip_prefix("::")?;
            let method = method.split_once("::<").map_or(method, |(name, _)| name);
            (discard_sequence(sequence, method)?, 0, first_field(args, ","))
        }
        _ => return None,
    };
    Some((operation, operand_place(operands.get(index)?), Cow::Borrowed(ty)))
}

fn eager_default<'a>(mir: &Mir<'a>, call: &Call<'a>, locals: &Locals<'a>) -> Option<Candidate<'a>> {
    let (option, rest) = call.callee.split_once("::<")?;
    if !matches!(option, "Option" | "std::option::Option") {
        return None;
    }
    let (payload, suffix) = split_top_level(rest, ">")?;
    let (operation, fallback) = if suffix == "::unwrap_or" {
        ("Option::unwrap_or", payload)
    } else {
        let args = suffix.strip_prefix("::map_or::<")?;
        ("Option::map_or", first_field(args, ","))
    };
    let operand = mir.operands.get(call.operands.clone())?.get(1)?;
    let ty = place_type(operand.text, locals);
    Some((
        operation,
        operand_place(operand),
        if ty.is_empty() { Cow::Borrowed(fallback) } else { ty },
    ))
}

fn operand_place<'a>(operand: &Operand<'a>) -> Cow<'a, str> {
    if operand.kind == OperandKind::Constant {
        Cow::Owned(format!("const {}", operand.text))
    } else {
        Cow::Borrowed(operand.text)
    }
}

fn discard_sequence(sequence: &str, method: &str) -> Option<&'static str> {
    Some(match (sequence, method) {
        ("Vec", "clear") => "Vec::clear",
        ("Vec", "truncate") => "Vec::truncate",
        ("Vec", "retain") => "Vec::retain",
        ("Vec", "retain_mut") => "Vec::retain_mut",
        ("VecDeque", "clear") => "VecDeque::clear",
        ("VecDeque", "truncate") => "VecDeque::truncate",
        ("VecDeque", "retain") => "VecDeque::retain",
        ("VecDeque", "retain_mut") => "VecDeque::retain_mut",
        _ => return None,
    })
}

fn native_arg_owners<'a>(mir: &Mir<'a>, owners: &Owners) -> BTreeSet<&'a str> {
    let mut discovered = BTreeSet::new();
    for body in &mir.bodies {
        if !matches!(body.kind, BodyKind::Function { name, .. } if name.ends_with(">::from_args")) {
            continue;
        }
        let Some((result, _)) = signature(body).and_then(|(_, result)| result_args(result)) else {
            continue;
        };
        let Some(locals) = locals(mir, body) else { continue };
        let destination = mir.blocks[body.blocks.clone()].iter().find_map(|block| {
            mir.rows(block).iter().find_map(|statement| {
                let StatementKind::Assign { place, value } = statement.kind else {
                    return None;
                };
                let Cow::Borrowed(destination) = place_type(place, &locals) else {
                    return None;
                };
                (same_spelling(destination, result)
                    && is_aggregate(value, destination)
                    && operands(value, &locals).any(|(_, ty)| owners.may_own(&ty, false)))
                .then_some(destination)
            })
        });
        discovered.extend(destination);
    }
    discovered
}

pub(super) fn is_aggregate(rhs: &str, destination: &str) -> bool {
    if rhs.starts_with('(') {
        return destination.starts_with('(') && rhs.ends_with(')');
    }
    if rhs.starts_with('[') {
        return destination.starts_with('[') && rhs.ends_with(']');
    }
    AGGREGATE.captures(rhs).is_some_and(|matched| {
        let base = basename(generic(destination).map_or(destination, |(name, _)| name));
        let head = matched[1].split('<').next().unwrap_or("").trim_end_matches("::");
        head.rsplit("::").take(2).any(|name| name == base)
    })
}

fn regex_set(patterns: impl IntoIterator<Item = impl AsRef<str>>) -> Result<RegexSet, regex::Error> {
    RegexSet::new(
        patterns
            .into_iter()
            .map(|pattern| format!(r"\A(?:{})\z", pattern.as_ref())),
    )
}
