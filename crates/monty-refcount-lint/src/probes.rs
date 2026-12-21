//! Derive normal-return ownership effects from separately inlined standard-library probes.
//!
//! Each path starts with one variant of the receiver. The trace records calls,
//! drops, and the origins of the returned value. It rejects unknown effects and
//! does not depend on the name of the probed method.

use std::collections::{HashMap, HashSet};

use crate::{
    Body, BodyKind, Call, EdgeKind, Mir, Operand, OperandKind, StatementKind,
    callees::Bindings,
    flow::NormalGraph,
    syntax::{fields, split_top_level},
    types::{Locals, Sum, generic, is_local, locals, same_spelling, signature},
};

/// Ownership summaries from the trusted compiler output of `probes.rs`.
#[derive(Default)]
pub struct AdapterProbes(HashMap<&'static str, HashMap<String, Probe>>);

impl AdapterProbes {
    /// Summarize each probe, rejecting missing inlining or unsupported effects.
    pub fn from_mir(mir: &Mir<'_>) -> Result<Self, String> {
        let mut probes = Self::default();
        let lines: Vec<_> = mir.source.lines().collect();
        for body in &mir.bodies {
            let BodyKind::Function { name, ctfe: false } = body.kind else {
                return Err(format!("unsupported probe body at MIR line {}", body.lines.start));
            };
            let mut targets = lines[body.lines.start - 1..body.lines.end - 1]
                .iter()
                .filter_map(|line| {
                    let (_, rest) = line.trim_start().strip_prefix("scope ")?.split_once(" (inlined ")?;
                    Some(rest.rsplit_once(") {")?.0)
                });
            let target = targets.next().filter(|_| targets.next().is_none());
            let Some(call) = target.and_then(Method::parse) else {
                return Err(format!("probe `{name}` did not inline exactly one supported method"));
            };
            let probe = Probe::trace(mir, body, &call)
                .ok_or_else(|| format!("unsupported ownership effects in probe `{name}`"))?;
            if probes
                .0
                .entry(call.family)
                .or_default()
                .insert(call.name.to_owned(), probe)
                .is_some()
            {
                return Err(format!("duplicate probe for {}::{}", call.family, call.name));
            }
        }
        Ok(probes)
    }

    /// Substitute the caller's types and collect the requirements on every normal path.
    pub(crate) fn requirements<'a>(
        &'a self,
        callee: &'a str,
        source: &'a str,
        destination: &'a str,
        arity: usize,
    ) -> Option<Vec<Requirement<'a>>> {
        let call = Method::parse(callee)?;
        let probe = self.0.get(call.family)?.get(call.name)?;
        let (head, source_arguments) = generic(source)?;
        let sum = Sum::parse(source)?;
        if sum_family(head)? != call.family
            || !(call.qualified || head == call.family)
            || arity != probe.arguments.len()
        {
            return None;
        }
        let mut types = Bindings::new(&probe.variables);
        if !types.list(&probe.receiver, source_arguments, ",")
            || !types.list(&probe.receiver, call.receiver, ",")
            || !types.list(&probe.generics, call.generics, ",")
            || !types.matches(&probe.output, destination)
        {
            return None;
        }
        let mut arguments = vec![source];
        for variable in &probe.arguments[1..] {
            arguments.push(types.get(variable)?);
        }
        let mut requirements = Vec::new();
        for path in &probe.paths {
            path.instantiate(
                sum.arms()[path.arm].1,
                &arguments,
                destination,
                &mut types,
                &mut requirements,
            )?;
        }
        Some(requirements)
    }
}

/// A condition on the instantiated call, with an argument index when it concerns a whole argument.
pub(crate) enum Requirement<'a> {
    Drop(Option<usize>, &'a str),
    Invoke(usize, Mapper<'a>),
}

/// Concrete signature of a callback that a probe invokes.
#[derive(Clone, Copy)]
pub(crate) struct Mapper<'a> {
    pub(crate) input: &'a str,
    pub(crate) output: &'a str,
    pub(crate) ty: &'a str,
}

/// An inherent method and the type arguments printed by rustc.
struct Method<'a> {
    family: &'static str,
    qualified: bool,
    name: &'a str,
    receiver: &'a str,
    generics: &'a str,
}

impl<'a> Method<'a> {
    fn parse(callee: &'a str) -> Option<Self> {
        let (head, tail) = callee.split_once("::<")?;
        let family = sum_family(head)?;
        let (receiver, method) = split_top_level(tail, ">")?;
        let (name, generics) = method.strip_prefix("::")?.split_once("::<")?;
        Some(Self {
            family,
            qualified: head == family,
            name,
            receiver,
            generics: generics.strip_suffix('>')?,
        })
    }
}

/// Qualified identities of the standard sums whose variant layouts we know.
fn sum_family(name: &str) -> Option<&'static str> {
    match name {
        "Result" | "std::result::Result" => Some("std::result::Result"),
        "Option" | "std::option::Option" => Some("std::option::Option"),
        _ => None,
    }
}

struct Probe {
    receiver: String,
    generics: String,
    variables: Vec<String>,
    arguments: Vec<String>,
    output: String,
    paths: Vec<Path>,
}

impl Probe {
    fn trace(mir: &Mir<'_>, body: &Body<'_>, call: &Method<'_>) -> Option<Self> {
        let (args, output) = signature(body)?;
        let arguments: Vec<_> = fields(args, ",")
            .map(|field| field.split_once(": "))
            .collect::<Option<_>>()?;
        let &("_1", receiver) = arguments.first()? else {
            return None;
        };
        let (head, parameters) = generic(receiver)?;
        if sum_family(head)? != call.family || parameters != call.receiver {
            return None;
        }
        // Probe type parameters are single capital letters. Reject concrete specializations.
        let variables: Vec<_> = fields(call.receiver, ",").chain(fields(call.generics, ",")).collect();
        if variables.iter().any(|var| !matches!(var.as_bytes(), [b'A'..=b'Z']))
            || arguments[1..].iter().any(|&(_, ty)| !variables.contains(&ty))
        {
            return None;
        }
        let sum = Sum::parse(receiver)?;
        let locals = locals(mir, body)?;
        let graph = NormalGraph::new(mir.view(body))?;
        let paths = sum
            .arms()
            .into_iter()
            .enumerate()
            .map(|(arm, (name, payload))| {
                let input = Value::Variant {
                    name,
                    arm,
                    payload: payload.map(|_| Box::new(Value::Leaf(Origin::Payload))),
                };
                let mut state = Trace {
                    values: arguments
                        .iter()
                        .enumerate()
                        .skip(1)
                        .map(|(index, &(local, _))| (local, Value::Leaf(Origin::Argument(index))))
                        .collect(),
                    arm,
                    effects: Vec::new(),
                };
                state.put("_1", input)?;
                trace_path(mir, &graph, &locals, state)
            })
            .collect::<Option<_>>()?;
        Some(Self {
            receiver: call.receiver.to_owned(),
            generics: call.generics.to_owned(),
            variables: variables.into_iter().map(str::to_owned).collect(),
            arguments: arguments.into_iter().map(|(_, ty)| ty.to_owned()).collect(),
            output: output.to_owned(),
            paths,
        })
    }
}

/// A normal path guarded by the receiver's input variant.
struct Path {
    arm: usize,
    effects: Vec<Effect>,
    result: Value,
}

impl Path {
    /// Resolve each effect using the selected input variant and the destination of the return.
    fn instantiate<'a>(
        &'a self,
        payload: Option<&'a str>,
        arguments: &[&'a str],
        destination: &'a str,
        types: &mut Bindings<'a>,
        requirements: &mut Vec<Requirement<'a>>,
    ) -> Option<()> {
        let mut outputs = HashMap::new();
        check_return(&self.result, destination, arguments, payload, &mut outputs)?;
        for (id, effect) in self.effects.iter().enumerate() {
            match effect {
                Effect::Invoke {
                    callback,
                    input,
                    output,
                } => {
                    let result = outputs.get(&id).copied().or_else(|| types.get(output))?;
                    if !types.matches(output, result) {
                        return None;
                    }
                    outputs.insert(id, result);
                    let (_, input) = origin_type(input, arguments, payload, &outputs)?;
                    let ty = *arguments.get(*callback)?;
                    requirements.push(Requirement::Invoke(
                        *callback,
                        Mapper {
                            input,
                            output: result,
                            ty,
                        },
                    ));
                }
                Effect::Drop(value) => {
                    value.visit_origins(&mut |origin| {
                        let (argument, ty) = origin_type(origin, arguments, payload, &outputs)?;
                        requirements.push(Requirement::Drop(argument, ty));
                        Some(())
                    })?;
                }
            }
        }
        Some(())
    }
}

enum Effect {
    Drop(Value),
    Invoke {
        callback: usize,
        input: Origin,
        output: String,
    },
}

#[derive(Clone, Copy)]
enum Origin {
    Argument(usize),
    Payload,
    Invocation(usize),
}

/// A symbolic value carries opaque origins through tuples and known enum variants.
enum Value {
    Leaf(Origin),
    Variant {
        name: &'static str,
        arm: usize,
        payload: Option<Box<Self>>,
    },
    Tuple(Vec<Self>),
    Tag(usize),
}

impl Value {
    fn visit_origins(&self, visit: &mut impl FnMut(&Origin) -> Option<()>) -> Option<()> {
        match self {
            Self::Leaf(origin) => visit(origin),
            Self::Variant {
                payload: Some(payload), ..
            } => payload.visit_origins(visit),
            Self::Tuple(items) => items.iter().try_for_each(|item| item.visit_origins(visit)),
            Self::Variant { payload: None, .. } | Self::Tag(_) => Some(()),
        }
    }
}

/// Match a returned value to the actual destination and locate any returned callback results.
fn check_return<'a>(
    value: &Value,
    ty: &'a str,
    arguments: &[&'a str],
    payload: Option<&'a str>,
    invocations: &mut HashMap<usize, &'a str>,
) -> Option<()> {
    match value {
        Value::Leaf(Origin::Invocation(id)) => invocations.insert(*id, ty).is_none().then_some(()),
        Value::Leaf(origin) => same_spelling(origin_type(origin, arguments, payload, invocations)?.1, ty).then_some(()),
        Value::Variant {
            name,
            arm,
            payload: field,
        } => {
            let (variant, field_type) = Sum::parse(ty)?.arms()[*arm];
            match (variant == *name, field, field_type) {
                (true, Some(field), Some(field_type)) => {
                    check_return(field, field_type, arguments, payload, invocations)
                }
                (true, None, None) => Some(()),
                _ => None,
            }
        }
        Value::Tuple(items) => {
            let mut types = fields(ty.strip_prefix('(')?.strip_suffix(')')?, ",");
            for item in items {
                check_return(item, types.next()?, arguments, payload, invocations)?;
            }
            types.all(str::is_empty).then_some(())
        }
        Value::Tag(_) => None,
    }
}

fn origin_type<'a>(
    origin: &Origin,
    arguments: &[&'a str],
    payload: Option<&'a str>,
    invocations: &HashMap<usize, &'a str>,
) -> Option<(Option<usize>, &'a str)> {
    match *origin {
        Origin::Argument(index) => Some((Some(index), *arguments.get(index)?)),
        Origin::Payload => Some((None, payload?)),
        Origin::Invocation(id) => Some((None, *invocations.get(&id)?)),
    }
}

/// Interpret reachable normal MIR, selecting switches only when the tag is known.
fn trace_path<'a>(
    mir: &Mir<'a>,
    graph: &NormalGraph<'_, 'a>,
    locals: &Locals<'a>,
    mut state: Trace<'a>,
) -> Option<Path> {
    let mut block = 0;
    let mut seen = HashSet::new();
    while seen.insert(block) {
        let (tail, assignments) = graph.rows(block)?.split_last()?;
        for row in assignments {
            let StatementKind::Assign { place, value } = row.kind else {
                return None;
            };
            let value = state.assignment(value, locals.get(place).copied())?;
            state.put(place, value)?;
        }
        if tail.text == "return;" {
            let result = state.values.remove("_0")?;
            // No opaque input or callback result may vanish at the end of a trace.
            for value in state.values.values() {
                value.visit_origins(&mut |_| None)?;
            }
            return Some(Path {
                arm: state.arm,
                effects: state.effects,
                result,
            });
        }
        let StatementKind::Terminator {
            operation, ref edges, ..
        } = tail.kind
        else {
            return None;
        };
        if let Some(flag) = operation.strip_prefix("switchInt(").and_then(|op| op.strip_suffix(')')) {
            let Value::Tag(tag) = state.operand(flag)? else {
                return None;
            };
            let case = tag.to_string();
            let edges = &mir.edges[edges.clone()];
            block = edges
                .iter()
                .find(|edge| edge.kind == EdgeKind::Case(&case))
                .or_else(|| edges.iter().find(|edge| edge.kind == EdgeKind::Otherwise))?
                .target?;
        } else if let Some(callback) = mir.call(tail) {
            state.invoke(callback, mir.arguments(callback), locals)?;
            block = mir.return_target(tail)?;
        } else if let Some(dropped) = tail.dropped() {
            state.effects.push(Effect::Drop(state.values.remove(dropped)?));
            block = mir.return_target(tail)?;
        } else if operation == "goto" {
            let [next] = graph.successors[&block].as_slice() else {
                return None;
            };
            block = *next;
        } else {
            return None;
        }
    }
    None
}

struct Trace<'a> {
    values: HashMap<&'a str, Value>,
    arm: usize,
    effects: Vec<Effect>,
}

impl<'a> Trace<'a> {
    fn put(&mut self, place: &'a str, value: Value) -> Option<()> {
        (is_local(place) && self.values.insert(place, value).is_none()).then_some(())
    }

    /// Consume a callback and its argument tuple, keeping the opaque result as a new origin.
    fn invoke(&mut self, call: &Call<'a>, arguments: &[Operand<'a>], locals: &Locals<'a>) -> Option<()> {
        let [callback, args] = arguments else { return None };
        let ty = locals.get(callback.text)?;
        let args_ty = locals.get(args.text)?;
        let method = call.callee.strip_prefix(&format!("<{ty} as "))?;
        if method.strip_prefix("std::ops::").unwrap_or(method) != format!("FnOnce<{args_ty}>>::call_once")
            || callback.kind != OperandKind::Move
            || args.kind != OperandKind::Move
        {
            return None;
        }
        let Value::Leaf(Origin::Argument(callback)) = self.values.remove(callback.text)? else {
            return None;
        };
        let Value::Tuple(items) = self.values.remove(args.text)? else {
            return None;
        };
        let [Value::Leaf(input)] = items.as_slice() else {
            return None;
        };
        let output = locals.get(call.destination)?.to_string();
        self.put(call.destination, Value::Leaf(Origin::Invocation(self.effects.len())))?;
        self.effects.push(Effect::Invoke {
            callback,
            input: *input,
            output,
        });
        Some(())
    }

    fn operand(&mut self, value: &str) -> Option<Value> {
        // rustc emits `copy` even when forwarding a non-Copy generic payload. Treat it as a single use.
        let place = value.strip_prefix("move ").or_else(|| value.strip_prefix("copy "))?;
        if is_local(place) {
            self.values.remove(place)
        } else {
            let (field, _) = split_top_level(place.strip_prefix('(')?.strip_suffix(')')?, ": ")?;
            let (local, variant) = split_top_level(field.strip_suffix(").0")?.strip_prefix('(')?, " as ")?;
            match self.values.remove(local)? {
                Value::Variant {
                    name,
                    payload: Some(payload),
                    ..
                } if name == variant => Some(*payload),
                _ => None,
            }
        }
    }

    fn assignment(&mut self, value: &str, ty: Option<&str>) -> Option<Value> {
        if let Some(local) = value
            .strip_prefix("discriminant(")
            .and_then(|value| value.strip_suffix(')'))
        {
            let Value::Variant { arm, .. } = self.values.get(local)? else {
                return None;
            };
            Some(Value::Tag(*arm))
        } else if value.starts_with("copy ") || value.starts_with("move ") {
            self.operand(value)
        } else if let Some(tuple) = value.strip_prefix('(').and_then(|value| value.strip_suffix(')')) {
            fields(tuple, ",")
                .filter(|item| !item.is_empty())
                .map(|item| self.operand(item))
                .collect::<Option<_>>()
                .map(Value::Tuple)
        } else {
            let ty = ty?;
            let (ty_name, ty_args) = generic(ty)?;
            let (head, operand) = if let Some((head, tail)) = split_top_level(value, "(") {
                (head, Some(tail.strip_suffix(')')?))
            } else {
                (value, None)
            };
            let (receiver, variant) = head.rsplit_once(">::")?;
            let (name, arguments) = receiver.split_once("::<")?;
            if sum_family(name)? != sum_family(ty_name)? || arguments != ty_args {
                return None;
            }
            let (arm, (name, field)) = Sum::parse(ty)?
                .arms()
                .into_iter()
                .enumerate()
                .find(|(_, (name, _))| *name == variant)?;
            let payload = match (field, operand) {
                (Some(_), Some(operand)) => Some(Box::new(self.operand(operand)?)),
                (None, None) => None,
                _ => return None,
            };
            Some(Value::Variant { name, arm, payload })
        }
    }
}
