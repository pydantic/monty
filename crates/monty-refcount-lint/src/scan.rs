use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    sync::LazyLock,
};

use regex::{Regex, RegexSet};
use serde::Deserialize;

use super::{
    Body, BodyKind, Call, Finding, Mir, Operand, OperandKind, Statement, StatementKind,
    callees::{Callees, binds_native_args, borrowing_closure, forwards_named_tuple, sequence_try_into_array},
    discover_context_owners,
    flow::local_mentions,
    ownership::reachable_blocks,
    places::Facts,
    policy::explicit_discard,
    predicates::{proven_sites, read_reference_tag, then_some_type},
    return_summaries::summarize,
    snapshot::{Factories, detached_place},
    syntax::{fields, split_top_level},
    tags::RuntimeTags,
    types::{
        Locals, Owners, basename, enum_owners, first_field, generic, is_local, locals, mutable_borrow, operands,
        option_arg, place_type, regex, result_args, same_spelling, signature, type_tokens,
    },
};

pub(super) static IMMEDIATE: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A(?:(?:value::)?Value::(?:None|Undefined|NotImplemented|Bool\(.+\)|Int\(.+\)|Float\(.+\)|InternString\(.+\))",
        r"|(?:value::)?EitherStr::Interned\(.+\)|(?:args::)?ArgValues::Empty)\z"
    ))
});
static SCALAR: LazyLock<Regex> = LazyLock::new(|| regex(r"\Aconst (?:true|false|\d+(?:_\w+)?)\z"));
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
    r"std::mem::(?:replace|swap|take)::<.+>",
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
    r"(?:core|std)::slice::<impl \[.+\]>::(?:iter_mut|swap|swap_with_slice|reverse|rotate_left|rotate_right|last_mut|first_mut)",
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
    r"(?:std::vec::)?Vec::<.+>::(?:pop|remove|swap_remove|split_off|drain)(?:::<.+>)?",
    r"<(?:std::vec::Vec|Vec|(?:std::collections::)?VecDeque|(?:smallvec::)?SmallVec)<.+> as (?:std::iter::)?IntoIterator>::into_iter",
    r"<std::(?:vec|collections::vec_deque)::(?:IntoIter|Drain)<.+> as (?:std::iter::)?(?:Iterator>::next|DoubleEndedIterator>::next_back)",
    r"(?:std::collections::)?VecDeque::<.+>::(?:pop_front|pop_back|remove|swap_remove_front|swap_remove_back|split_off|drain)(?:::<.+>)?",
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
static RESULT_FORWARD: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:std::result::)?Result::<.+>::(unwrap|expect|map_err)(?:::<.+>)?\z"));
static ARGS_MAP_OR: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"\A(?:std::option::)?Option::<(?:value::)?Value>::map_or::<(?:args::)?ArgValues, ",
        r"fn\((?:value::)?Value\) -> (?:args::)?ArgValues \{(?:args::)?ArgValues::One\}>\z"
    ))
});
static PAYLOAD_MAP: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\A(?:(?:std::result::)?Result|(?:std::option::)?Option)::<.+>::map::<.+>\z"));
static PAYLOAD_MAPPER: LazyLock<Regex> = LazyLock::new(|| {
    regex(concat!(
        r"(?:\{(?:bytecode::vm::call::)?CallResult::Value\}|\{(?:std::option::)?Option::<.+>::Some\}",
        r"|\{<value::Value as (?:std::convert::)?Into<(?:bytecode::vm::call::)?CallResult>>::into\})>\z"
    ))
});
static INTO_MAPPER: LazyLock<Regex> = LazyLock::new(|| regex(r"\{<(.+) as (?:std::convert::)?Into<(.+)>>::into\}>\z"));
static OPTION_REPLACE: LazyLock<Regex> = LazyLock::new(|| regex(r"\A(?:std::option::)?Option::<.+>::replace\z"));

/// Select the ownership scope and checks to run before applying report policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanMode {
    Drops,
    VmTransfers,
    ExplicitDiscards,
    WholeCrate,
    Combined,
}

impl ScanMode {
    fn whole_crate(self) -> bool {
        matches!(self, Self::WholeCrate | Self::Combined)
    }
}

#[derive(Deserialize)]
struct Policy {
    owned: Vec<String>,
    #[serde(default)]
    discovery_non_owners: BTreeSet<String>,
    #[serde(default)]
    advisory_aggregate_owners: Vec<String>,
    #[serde(default)]
    guards: HashSet<String>,
    #[serde(default)]
    calls: Vec<String>,
    #[serde(default)]
    storage_calls: Vec<String>,
    #[serde(default)]
    aggregate_storage: HashMap<String, HashMap<String, Vec<String>>>,
}

struct Verifier<'a> {
    mode: ScanMode,
    callees: Option<Callees<'a>>,
    proven_sites: HashSet<usize>,
    factories: Option<Factories<'a>>,
    owners: Owners,
    calls: RegexSet,
    storage_calls: RegexSet,
    aggregate_storage: HashMap<String, HashMap<String, Vec<String>>>,
}

type BodyFindings<'a, 'mir> = (&'a mut Vec<Finding>, Option<(&'a Verifier<'mir>, &'a mut Vec<Finding>)>);

type Candidate<'a> = (&'static str, Cow<'a, str>, Cow<'a, str>);

#[derive(Default)]
struct BlockFacts<'a> {
    immediate: HashSet<&'a str>,
    borrowing: HashMap<&'a str, &'a str>,
}

/// Produce findings before applying discard exceptions and source ignores.
pub fn scan(mir: &Mir<'_>, policy: &str, mode: ScanMode, include_unwind: bool) -> Result<Vec<Finding>, String> {
    scan_with_options(
        mir,
        Some(policy),
        mode,
        ScanOptions {
            discover_owners: mode == ScanMode::ExplicitDiscards || mode.whole_crate(),
            include_unwind,
            ..ScanOptions::default()
        },
    )
}

/// Command-line discovery, type and unwind options for a scan.
#[derive(Clone, Copy, Default)]
pub struct ScanOptions<'a> {
    pub discover_owners: bool,
    pub include_unwind: bool,
    pub owned_types: &'a [String],
}

/// Scan without applying source annotations or audit exceptions.
pub fn scan_with_options(
    mir: &Mir<'_>,
    policy: Option<&str>,
    mode: ScanMode,
    options: ScanOptions<'_>,
) -> Result<Vec<Finding>, String> {
    let include_unwind = options.include_unwind;
    let transfers = policy.is_some() && mode != ScanMode::Drops;
    let mut policy: Policy =
        toml::from_str(policy.unwrap_or("owned = ['value::Value']")).map_err(|error| error.to_string())?;
    if !options.owned_types.is_empty() {
        policy.owned = options.owned_types.to_vec();
    }
    let strict_owners = (mode == ScanMode::Combined).then(|| policy.owned.clone());
    if options.discover_owners {
        let discovered: BTreeSet<_> = discover_context_owners(mir).into_iter().map(str::to_owned).collect();
        let stale: Vec<_> = policy
            .discovery_non_owners
            .difference(&discovered)
            .map(String::as_str)
            .collect();
        if !stale.is_empty() {
            return Err(format!(
                "non-owner exclusions not found in discovery: {}",
                stale.join(", ")
            ));
        }
        policy
            .owned
            .extend(discovered.difference(&policy.discovery_non_owners).cloned());
        if mode != ScanMode::ExplicitDiscards {
            policy.owned.append(&mut policy.advisory_aggregate_owners);
        }
        let owners = Owners::new(policy.owned.iter().cloned(), HashSet::new());
        policy.owned.extend(
            enum_owners(mir, &owners)
                .into_iter()
                .filter(|owner| !policy.discovery_non_owners.contains(*owner))
                .map(str::to_owned),
        );
        if mode.whole_crate() {
            let owners = Owners::new(policy.owned.iter().cloned(), HashSet::new());
            policy.owned.extend(
                native_arg_owners(mir, &owners)
                    .into_iter()
                    .filter(|owner| !policy.discovery_non_owners.contains(*owner))
                    .map(str::to_owned),
            );
        }
    }
    let mut missing: BTreeSet<_> = policy.owned.iter().map(String::as_str).collect();
    let ref_tag = read_reference_tag();
    let (proven_sites, rejects_ref) = proven_sites(mir, ref_tag);
    let mut tags = mode
        .whole_crate()
        .then(|| RuntimeTags::collect(mir, ref_tag, rejects_ref));
    let calls = regex_set(&policy.calls).map_err(|error| error.to_string())?;
    let storage_calls = regex_set(&policy.storage_calls).map_err(|error| error.to_string())?;
    let strict = strict_owners.map(|owners| Verifier {
        mode: ScanMode::VmTransfers,
        callees: None,
        proven_sites: proven_sites.clone(),
        factories: None,
        owners: Owners::new(owners, policy.guards.clone()),
        calls: calls.clone(),
        storage_calls: storage_calls.clone(),
        aggregate_storage: HashMap::new(),
    });
    let verifier = Verifier {
        mode,
        callees: mode.whole_crate().then(|| Callees::collect(mir)),
        proven_sites,
        factories: mode.whole_crate().then(|| Factories::collect(mir)),
        owners: Owners::new(
            policy.owned.iter().cloned(),
            if transfers { policy.guards } else { HashSet::new() },
        ),
        calls,
        storage_calls,
        aggregate_storage: if mode.whole_crate() {
            policy.aggregate_storage
        } else {
            HashMap::new()
        },
    };
    if let Some((tags, (callees, factories))) = tags
        .as_mut()
        .zip(verifier.callees.as_ref().zip(verifier.factories.as_ref()))
    {
        summarize(mir, tags, callees, &verifier.owners, factories);
    }
    let mut findings = Vec::new();
    let mut body_findings = Vec::new();
    let mut strict_findings = Vec::new();
    let mut saw_body = false;
    for body in &mir.bodies {
        let BodyKind::Function { name, .. } = body.kind else {
            continue;
        };
        let Some(locals) = locals(mir, body) else {
            return Err(format!("line {}: unrecognized function signature", body.lines.start));
        };
        if !missing.is_empty() {
            for ty in locals.values() {
                for token in type_tokens(ty) {
                    missing.remove(token);
                    missing.remove(basename(token));
                }
            }
        }
        saw_body |= !body.blocks.is_empty();
        verifier.scan_body(
            mir,
            body,
            name,
            &locals,
            include_unwind,
            (
                &mut body_findings,
                strict.as_ref().map(|strict| (strict, &mut strict_findings)),
            ),
        );
        if !include_unwind
            && !body_findings.is_empty()
            && let Some(callees) = &verifier.callees
        {
            let callbacks = callees.callback_sites(mir, body, &locals, &verifier.owners);
            body_findings.retain(|finding| {
                !(finding.operation.starts_with("unmodeled call ") && callbacks.collected_maps.contains(&finding.line)
                    || finding.operation == "unmodeled ownership transfer"
                        && callbacks.invoked_captures.contains(&finding.line))
            });
            if let Some((tags, factories)) = tags.as_ref().zip(verifier.factories.as_ref())
                && let Some(flow) = reachable_blocks(mir, body, &locals, tags, factories, Facts::new(), false)
            {
                body_findings.retain(|finding| {
                    if mode == ScanMode::Combined && explicit_discard(&finding.operation) {
                        return true;
                    }
                    let block = finding.block.strip_prefix("bb").and_then(|block| block.parse().ok());
                    if block.is_some_and(|block| !flow.reachable.contains(&block)) {
                        return false;
                    }
                    !(finding.operation == "drop" && flow.empty_drops.contains(&finding.line)
                        || finding.operation.starts_with("unmodeled ")
                            && flow
                                .empty_moves
                                .get(&finding.line)
                                .is_some_and(|places| places.contains(finding.place.as_str())))
                });
            }
        }
        if !strict_findings.is_empty() {
            merge_strict_findings(&mut body_findings, &mut strict_findings);
        }
        findings.append(&mut body_findings);
    }
    if !saw_body {
        return Err("no MIR function bodies found".to_owned());
    }
    if transfers && !missing.is_empty() {
        return Err(format!(
            "configured owner types not found in MIR: {}",
            missing.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(findings)
}

/// Keep strict VM findings even when whole-crate analysis proves or detaches the same site.
fn merge_strict_findings(findings: &mut Vec<Finding>, strict: &mut Vec<Finding>) {
    for mut vm in strict.drain(..) {
        if let Some(shared) = findings.iter_mut().find(|finding| {
            finding.line == vm.line
                && finding.operation == vm.operation
                && finding.place == vm.place
                && finding.ty == vm.ty
        }) {
            shared.vm_exception = true;
            shared.snapshot = false;
            shared.detached = false;
        } else {
            vm.vm_exception = true;
            findings.push(vm);
        }
    }
    findings.sort_by_key(|finding| finding.line);
}

impl<'a> Verifier<'a> {
    fn scan_body(
        &self,
        mir: &Mir<'a>,
        body: &Body<'a>,
        function: &str,
        locals: &Locals<'a>,
        include_unwind: bool,
        (findings, mut strict): BodyFindings<'_, 'a>,
    ) {
        let mut facts = BlockFacts::default();
        let visitor = self
            .factories
            .as_ref()
            .filter(|factory| factory.visitor(mir, body, &self.owners));
        let origins = visitor
            .filter(|_| !include_unwind)
            .and_then(|factory| factory.origins(mir, body, locals, &self.owners));
        for block in &mir.blocks[body.blocks.clone()] {
            if block.cleanup && !include_unwind {
                continue;
            }
            facts.immediate.clear();
            facts.borrowing.clear();
            let mut box_alias: Option<(&str, &Statement<'_>)> = None;
            let mut check = |statement, facts: &BlockFacts<'a>| {
                let finding = |line, operation: &str, place: &str, ty: &str, vm_exception: bool| {
                    let snapshot = !vm_exception && !explicit_discard(operation) && visitor.is_some();
                    Finding {
                        line,
                        function: function.to_owned(),
                        block: format!("bb{}", block.number),
                        operation: operation.to_owned(),
                        place: place.to_owned(),
                        ty: ty.to_owned(),
                        vm_exception,
                        snapshot,
                        detached: snapshot
                            && origins
                                .as_ref()
                                .and_then(|origins| origins.get(&line))
                                .is_some_and(|roots| detached_place(place, roots)),
                    }
                };
                self.statement(mir, statement, locals, facts, &mut |line, operation, place, ty| {
                    if self.mode != ScanMode::ExplicitDiscards || operation != "drop" {
                        findings.push(finding(line, operation, place, ty, false));
                    }
                });
                if let Some((verifier, findings)) = &mut strict {
                    verifier.statement(mir, statement, locals, facts, &mut |line, operation, place, ty| {
                        findings.push(finding(line, operation, place, ty, true));
                    });
                }
            };
            for statement in &mir.statements[block.statements.clone()] {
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
                    check(pending, &facts);
                    box_alias = None;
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
                check(statement, &facts);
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
    }

    fn statement(
        &self,
        mir: &Mir<'a>,
        statement: &Statement<'a>,
        locals: &Locals<'a>,
        facts: &BlockFacts<'a>,
        emit: &mut impl FnMut(usize, &str, &str, &str),
    ) {
        if self.proven_sites.contains(&statement.line) {
            return;
        }
        let call = if let StatementKind::Terminator { call: Some(index), .. } = statement.kind {
            Some(&mir.calls[index])
        } else {
            None
        };
        if let Some((operation, place, ty)) = discard(mir, statement, locals, call) {
            if self.owners.may_own(&ty, operation == "std::mem::forget") {
                emit(statement.line, operation, &place, &ty);
            }
            return;
        }
        let fallback = call.and_then(|call| eager_default(mir, call, locals));
        if let Some((operation, place, ty)) = &fallback
            && !facts.immediate.contains(place.as_ref())
            && self.owners.may_own(ty, false)
        {
            emit(statement.line, operation, place, ty);
            return;
        }
        if self.mode != ScanMode::VmTransfers && !self.mode.whole_crate() {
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
        if moves.is_empty() {
            return;
        }
        let operation = if let Some(call) = call {
            let destination = place_type(call.destination, locals);
            if self.accepts_call(call.callee, &destination, &moves)
                || binds_native_args(mir, call, locals)
                || (fallback
                    .as_ref()
                    .is_some_and(|(_, place, _)| facts.immediate.contains(place.as_ref()))
                    && ARGS_MAP_OR.is_match(call.callee))
                || self.callees.as_ref().is_some_and(|callees| {
                    callees.forwards_native_pointer(mir, call, &moves, locals)
                        || callees.follows_mapper(mir, call, &destination, &moves, &self.owners, &facts.borrowing)
                        || callees.forwards(mir, call, &destination, &moves, locals, &self.owners)
                })
            {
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
            emit(statement.line, &operation, place, &ty);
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
            || forwards_named_tuple(callee, destination, moves)
            || (OPTION_REPLACE.is_match(callee) && self.owners.may_own(destination, false))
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
                    && result_args(destination).is_some_and(|result| result.1 == source.1)
                {
                    return true;
                }
            }
            return sequence_try_into_array(callee, destination, ty) || self.forwards(callee, ty, destination);
        }
        false
    }

    fn forwards(&self, callee: &str, ty: &str, destination: &str) -> bool {
        if FORWARD.is_match(callee)
            || (PAYLOAD_MAP.is_match(callee)
                && (PAYLOAD_MAPPER.is_match(callee)
                    || INTO_MAPPER
                        .captures(callee)
                        .is_some_and(|convert| convert[1] == convert[2])))
        {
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
        if let Some(method) = RESULT_FORWARD.captures(callee)
            && let Some((_, error)) = result_args(ty)
            && !self.owners.may_own(error, false)
        {
            return if &method[1] == "map_err" {
                result_args(destination).is_some_and(|(ok, _)| self.owners.may_own(ok, false))
            } else {
                self.owners.may_own(destination, false)
            };
        }
        false
    }

    fn stored_operands(&self, rhs: &'a str, destination: &str) -> HashSet<&'a str> {
        let target = destination.split_once('<').map_or(destination, |(target, _)| target);
        let Some(rules) = self.aggregate_storage.get(target) else {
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
        let Some(slots) = rules.get(variant).filter(|_| same_spelling(base, target)) else {
            return HashSet::new();
        };
        let tail = &rhs[aggregate.get(0).expect("whole match").end()..];
        let fields: Vec<_> = match &aggregate[2] {
            "{" => {
                let Some(tail) = tail.strip_suffix('}') else {
                    return HashSet::new();
                };
                let Some(fields) = fields(tail, ",")
                    .map(|field| field.split_once(": "))
                    .collect::<Option<Vec<_>>>()
                else {
                    return HashSet::new();
                };
                fields
                    .into_iter()
                    .map(|(field, value)| (Cow::Borrowed(field), value))
                    .collect()
            }
            "(" => {
                let Some(tail) = tail.strip_suffix(')') else {
                    return HashSet::new();
                };
                fields(tail, ",")
                    .enumerate()
                    .map(|(slot, operand)| (Cow::Owned(slot.to_string()), operand))
                    .collect()
            }
            _ => return HashSet::new(),
        };
        let moved = |value: &'a str| value.strip_prefix("copy ").or_else(|| value.strip_prefix("move "));
        fields
            .iter()
            .filter_map(|(slot, value)| {
                let place = moved(value)?;
                (slots.iter().any(|known| known == slot)
                    && fields.iter().filter(|(_, v)| moved(v) == Some(place)).count() == 1)
                    .then_some(place)
            })
            .collect()
    }
}

fn discard<'a>(
    mir: &Mir<'a>,
    statement: &Statement<'a>,
    locals: &Locals<'a>,
    call: Option<&Call<'a>>,
) -> Option<Candidate<'a>> {
    if let StatementKind::Terminator { operation, .. } = statement.kind
        && let Some(place) = operation
            .strip_prefix("drop(")
            .and_then(|operation| operation.strip_suffix(')'))
    {
        return Some(("drop", Cow::Borrowed(place), place_type(place, locals)));
    }
    let call = call?;
    let operands = &mir.operands[call.operands.clone()];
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
            mir.statements[block.statements.clone()].iter().find_map(|statement| {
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
