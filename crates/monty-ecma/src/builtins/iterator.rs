//! The `Iterator` global and the ES2025 iterator helpers on
//! `Iterator.prototype`: lazy ones (`map`, `filter`, `take`, `drop`,
//! `flatMap`) return an [`IteratorHelper`] object, eager ones consume.

use std::mem;

use super::{NativeFn, arg, install_constructor, install_function, install_tag, raw_object};
use crate::{
    error::RunResult,
    heap::{FunctionObject, HeapId, HelperKind, IteratorHelper, ObjectClass, PropertyKey},
    intern::StaticAtom,
    value::JsValue,
    vm::Vm,
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let iterator_prototype = vm.session.realm.iterator_prototype;
    for native in [
        NativeFn::IteratorProtoMap,
        NativeFn::IteratorProtoFilter,
        NativeFn::IteratorProtoTake,
        NativeFn::IteratorProtoDrop,
        NativeFn::IteratorProtoFlatMap,
        NativeFn::IteratorProtoReduce,
        NativeFn::IteratorProtoToArray,
        NativeFn::IteratorProtoForEach,
        NativeFn::IteratorProtoSome,
        NativeFn::IteratorProtoEvery,
        NativeFn::IteratorProtoFind,
    ] {
        install_function(vm, iterator_prototype, native);
    }
    let iterator = install_constructor(vm, global, NativeFn::Iterator, iterator_prototype);
    install_function(vm, iterator, NativeFn::IteratorFrom);
    vm.session.heap.inc_ref(iterator);
    vm.session.realm.iterator_constructor = iterator;
    // an accessor, as ES2025 specifies, so inspection names iterators by their own class
    let name = vm.session.interns.intern_str(NativeFn::IteratorProtoConstructor.name());
    let getter = vm.new_function_object(FunctionObject::Native(NativeFn::IteratorProtoConstructor), name, 0);
    let constructor_key = PropertyKey::Atom(StaticAtom::Constructor.id());
    vm.define_accessor(iterator_prototype, constructor_key, JsValue::Ref(getter), false, false);
    let helper_prototype = raw_object(vm, Some(iterator_prototype));
    vm.session.realm.iterator_helper_prototype = helper_prototype;
    install_function(vm, helper_prototype, NativeFn::IteratorHelperNext);
    install_function(vm, helper_prototype, NativeFn::IteratorHelperReturn);
    install_tag(vm, helper_prototype, "Iterator Helper");
}

/// `Iterator` is abstract: only a subclass constructs, and a native
/// constructor sees a subclass's `new.target` as `this`.
pub(super) fn constructor(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        Err(vm.type_error("Constructor Iterator requires 'new'"))
    } else if *this == JsValue::Undefined {
        Err(vm.type_error("Abstract class Iterator not directly constructable"))
    } else {
        let prototype = vm.session.realm.iterator_prototype;
        Ok(JsValue::Ref(raw_object(vm, Some(prototype))))
    }
}

pub(super) fn constructor_getter(vm: &mut Vm<'_>, _: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let iterator = vm.session.realm.iterator_constructor;
    vm.session.heap.inc_ref(iterator);
    Ok(JsValue::Ref(iterator))
}

/// `Iterator.from(value)`: an iterator inheriting `Iterator.prototype`, wrapping one that does not.
pub(super) fn from(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let value = arg(args, 0);
    let iterator = if value.is_string() {
        vm.get_iterator(value.clone_with_heap(&vm.session.heap))?
    } else if !value.is_object() {
        return Err(vm.type_error("Iterator.from called on non-object"));
    } else if vm.is_iterable_object(value) {
        vm.get_iterator(value.clone_with_heap(&vm.session.heap))?
    } else {
        value.clone_with_heap(&vm.session.heap)
    };
    let JsValue::Ref(id) = iterator else {
        return Ok(iterator);
    };
    if inherits(vm, id, vm.session.realm.iterator_prototype) {
        Ok(iterator)
    } else {
        Ok(new_helper(vm, HelperKind::Wrap, iterator, JsValue::Undefined, 0.0))
    }
}

pub(super) fn map(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    lazy_with_callback(vm, this, arg(args, 0), HelperKind::Map, "map")
}

pub(super) fn filter(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    lazy_with_callback(vm, this, arg(args, 0), HelperKind::Filter, "filter")
}

pub(super) fn flat_map(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    lazy_with_callback(vm, this, arg(args, 0), HelperKind::FlatMap, "flatMap")
}

pub(super) fn take(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    lazy_with_limit(vm, this, arg(args, 0), HelperKind::Take, "take")
}

pub(super) fn drop(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    lazy_with_limit(vm, this, arg(args, 0), HelperKind::Drop, "drop")
}

fn lazy_with_callback(
    vm: &mut Vm<'_>,
    this: &JsValue,
    callback: &JsValue,
    kind: HelperKind,
    method: &str,
) -> RunResult<JsValue> {
    require_object(vm, this, method)?;
    require_function(vm, callback)?;
    let underlying = this.clone_with_heap(&vm.session.heap);
    let callback = callback.clone_with_heap(&vm.session.heap);
    Ok(new_helper(vm, kind, underlying, callback, 0.0))
}

fn lazy_with_limit(
    vm: &mut Vm<'_>,
    this: &JsValue,
    limit: &JsValue,
    kind: HelperKind,
    method: &str,
) -> RunResult<JsValue> {
    require_object(vm, this, method)?;
    let number = vm.coerce_number(limit)?;
    if number.is_nan() || number < 0.0 {
        let shown = vm.coerce_string(limit)?.to_string_lossy();
        return Err(vm.range_error(&format!("{shown} must be positive")));
    }
    let underlying = this.clone_with_heap(&vm.session.heap);
    Ok(new_helper(vm, kind, underlying, JsValue::Undefined, number.trunc()))
}

fn new_helper(vm: &mut Vm<'_>, kind: HelperKind, underlying: JsValue, callback: JsValue, limit: f64) -> JsValue {
    let helper = IteratorHelper {
        kind,
        underlying,
        callback,
        inner: JsValue::Undefined,
        counter: 0.0,
        limit,
        done: false,
    };
    let prototype = vm.session.realm.iterator_helper_prototype;
    JsValue::Ref(vm.new_class_object(prototype, ObjectClass::IteratorHelper(Box::new(helper))))
}

/// A helper's `next()`.
pub(super) fn helper_next(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_helper(vm, this, "next")?;
    let step = helper_step(vm, id);
    if !matches!(step, Ok(Some(_))) {
        let (underlying, inner) = finish(vm, id);
        vm.drop_all(underlying, vec![inner]);
    }
    step.map(|value| match value {
        Some(value) => vm.iter_result(value, false),
        None => vm.iter_result(JsValue::Undefined, true),
    })
}

/// A helper's `return()`: closes what it pulls from.
pub(super) fn helper_return(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let id = this_helper(vm, this, "return")?;
    let open = state(vm, id).is_some_and(|helper| !helper.done);
    if open {
        let (underlying, inner) = finish(vm, id);
        let closed = vm.iterator_close(&inner).and_then(|()| vm.iterator_close(&underlying));
        vm.drop_all(underlying, vec![inner]);
        closed?;
    }
    Ok(vm.iter_result(JsValue::Undefined, true))
}

/// Pulls the helper's next value, `None` once it is exhausted. An error
/// from a callback closes the underlying iterator first.
fn helper_step(vm: &mut Vm<'_>, id: HeapId) -> RunResult<Option<JsValue>> {
    let Some(helper) = state(vm, id) else {
        return Ok(None);
    };
    if helper.done {
        return Ok(None);
    }
    let kind = helper.kind;
    let underlying = helper.underlying.clone_with_heap(&vm.session.heap);
    let callback = helper.callback.clone_with_heap(&vm.session.heap);
    let outcome = match kind {
        HelperKind::Wrap => vm.iterator_next(&underlying),
        HelperKind::Map => match vm.iterator_next(&underlying) {
            Ok(Some(value)) => {
                let index = bump(vm, id);
                let mapped = vm.call(
                    callback.clone_with_heap(&vm.session.heap),
                    JsValue::Undefined,
                    vec![value, index],
                );
                close_on_error(vm, &underlying, mapped).map(Some)
            }
            other => other,
        },
        HelperKind::Filter => loop {
            match vm.iterator_next(&underlying) {
                Ok(Some(value)) => {
                    let index = bump(vm, id);
                    let args = vec![value.clone_with_heap(&vm.session.heap), index];
                    let verdict = vm.call(callback.clone_with_heap(&vm.session.heap), JsValue::Undefined, args);
                    match close_on_error(vm, &underlying, verdict) {
                        Ok(verdict) => {
                            let keep = vm.to_boolean(&verdict);
                            verdict.drop_with(&mut vm.session.heap);
                            if keep {
                                break Ok(Some(value));
                            }
                            value.drop_with(&mut vm.session.heap);
                        }
                        Err(err) => {
                            value.drop_with(&mut vm.session.heap);
                            break Err(err);
                        }
                    }
                }
                other => break other,
            }
        },
        HelperKind::Take => {
            let remaining = state(vm, id).map_or(0.0, |helper| helper.limit - helper.counter);
            if remaining <= 0.0 {
                vm.iterator_close(&underlying).map(|()| None)
            } else {
                bump(vm, id);
                vm.iterator_next(&underlying)
            }
        }
        HelperKind::Drop => loop {
            let skip = state(vm, id).is_some_and(|helper| helper.counter < helper.limit);
            if !skip {
                break vm.iterator_next(&underlying);
            }
            bump(vm, id);
            match vm.iterator_next(&underlying) {
                Ok(Some(value)) => value.drop_with(&mut vm.session.heap),
                other => break other,
            }
        },
        HelperKind::FlatMap => flat_map_step(vm, id, &underlying, &callback),
    };
    vm.drop_all(underlying, vec![callback]);
    outcome
}

fn flat_map_step(vm: &mut Vm<'_>, id: HeapId, underlying: &JsValue, callback: &JsValue) -> RunResult<Option<JsValue>> {
    loop {
        let inner = state(vm, id).map_or(JsValue::Undefined, |helper| {
            helper.inner.clone_with_heap(&vm.session.heap)
        });
        if inner != JsValue::Undefined {
            let step = vm.iterator_next(&inner);
            if matches!(step, Ok(Some(_))) || step.is_err() {
                inner.drop_with(&mut vm.session.heap);
                return match step {
                    Err(err) => close_on_error(vm, underlying, Err(err)),
                    ok => ok,
                };
            }
            inner.drop_with(&mut vm.session.heap);
            set_inner(vm, id, JsValue::Undefined);
        }
        let Some(value) = vm.iterator_next(underlying)? else {
            return Ok(None);
        };
        let index = bump(vm, id);
        let mapped = vm.call(
            callback.clone_with_heap(&vm.session.heap),
            JsValue::Undefined,
            vec![value, index],
        );
        let mapped = close_on_error(vm, underlying, mapped)?;
        // strings are rejected: `flatMap` flattens iterables that are objects
        if !mapped.is_object() {
            mapped.drop_with(&mut vm.session.heap);
            let err = vm.type_error("Iterator.prototype.flatMap called on non-object");
            return close_on_error(vm, underlying, Err(err));
        }
        let iterator = if vm.is_iterable_object(&mapped) {
            vm.get_iterator(mapped)
        } else {
            Ok(mapped)
        };
        let iterator = close_on_error(vm, underlying, iterator)?;
        set_inner(vm, id, iterator);
    }
}

/// Closes `iterator` when `result` failed, keeping the original error.
fn close_on_error<T>(vm: &mut Vm<'_>, iterator: &JsValue, result: RunResult<T>) -> RunResult<T> {
    if result.is_err() {
        // the callback's error wins over one from `return()`
        let _ = vm.iterator_close(iterator);
    }
    result
}

/// Marks a helper done, handing back what it held so the caller can close it.
fn finish(vm: &mut Vm<'_>, id: HeapId) -> (JsValue, JsValue) {
    let Some(ObjectClass::IteratorHelper(helper)) = vm.object_mut(id).map(|o| &mut o.class) else {
        return (JsValue::Undefined, JsValue::Undefined);
    };
    helper.done = true;
    let underlying = mem::replace(&mut helper.underlying, JsValue::Undefined);
    let inner = mem::replace(&mut helper.inner, JsValue::Undefined);
    let callback = mem::replace(&mut helper.callback, JsValue::Undefined);
    callback.drop_with(&mut vm.session.heap);
    (underlying, inner)
}

fn state<'a>(vm: &'a Vm<'_>, id: HeapId) -> Option<&'a IteratorHelper> {
    match vm.object(id).map(|o| &o.class) {
        Some(ObjectClass::IteratorHelper(helper)) => Some(helper),
        _ => None,
    }
}

/// Advances the counter, returning its old value (the callback's index).
fn bump(vm: &mut Vm<'_>, id: HeapId) -> JsValue {
    match vm.object_mut(id).map(|o| &mut o.class) {
        Some(ObjectClass::IteratorHelper(helper)) => {
            helper.counter += 1.0;
            JsValue::Number(helper.counter - 1.0)
        }
        _ => JsValue::Number(0.0),
    }
}

fn set_inner(vm: &mut Vm<'_>, id: HeapId, inner: JsValue) {
    let old = match vm.object_mut(id).map(|o| &mut o.class) {
        Some(ObjectClass::IteratorHelper(helper)) => mem::replace(&mut helper.inner, inner),
        _ => inner,
    };
    old.drop_with(&mut vm.session.heap);
}

fn this_helper(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<HeapId> {
    match this {
        JsValue::Ref(id) if state(vm, *id).is_some() => Ok(*id),
        _ => {
            let shown = vm.inspect_short(this)?;
            Err(vm.type_error(&format!(
                "Method Iterator Helper.prototype.{method} called on incompatible receiver {shown}"
            )))
        }
    }
}

// === Eager methods ===

pub(super) fn to_array(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    require_object(vm, this, "toArray")?;
    let mut items = Vec::new();
    let outcome = each(vm, this, |vm, value, _| {
        vm.tracker().check_growth(items.len(), items.capacity(), 16)?;
        items.push(value);
        Ok(true)
    });
    match outcome {
        Ok(()) => vm.new_array(items),
        Err(err) => {
            for item in items {
                item.drop_with(&mut vm.session.heap);
            }
            Err(err)
        }
    }
}

pub(super) fn for_each(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let callback = checked_callback(vm, this, args, "forEach")?;
    each(vm, this, |vm, value, index| {
        let result = vm.call(
            callback.clone_with_heap(&vm.session.heap),
            JsValue::Undefined,
            vec![value, index],
        )?;
        result.drop_with(&mut vm.session.heap);
        Ok(true)
    })?;
    Ok(JsValue::Undefined)
}

pub(super) fn some(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let callback = checked_callback(vm, this, args, "some")?;
    let mut found = false;
    each(vm, this, |vm, value, index| {
        found = test(vm, callback, value, index)?;
        Ok(!found)
    })?;
    Ok(JsValue::Bool(found))
}

pub(super) fn every(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let callback = checked_callback(vm, this, args, "every")?;
    let mut all = true;
    each(vm, this, |vm, value, index| {
        all = test(vm, callback, value, index)?;
        Ok(all)
    })?;
    Ok(JsValue::Bool(all))
}

pub(super) fn find(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let callback = checked_callback(vm, this, args, "find")?;
    let mut found = JsValue::Undefined;
    each(vm, this, |vm, value, index| {
        if test(vm, callback, value.clone_with_heap(&vm.session.heap), index)? {
            found = value;
            Ok(false)
        } else {
            value.drop_with(&mut vm.session.heap);
            Ok(true)
        }
    })?;
    Ok(found)
}

pub(super) fn reduce(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let callback = checked_callback(vm, this, args, "reduce")?;
    let mut accumulator = args.get(1).map(|initial| initial.clone_with_heap(&vm.session.heap));
    let outcome = each(vm, this, |vm, value, index| {
        let next = match accumulator.take() {
            None => value,
            Some(previous) => vm.call(
                callback.clone_with_heap(&vm.session.heap),
                JsValue::Undefined,
                vec![previous, value, index],
            )?,
        };
        accumulator = Some(next);
        Ok(true)
    });
    match (outcome, accumulator) {
        (Ok(()), Some(value)) => Ok(value),
        (Ok(()), None) => Err(vm.type_error("Reduce of a done iterator with no initial value")),
        (Err(err), accumulator) => {
            if let Some(value) = accumulator {
                value.drop_with(&mut vm.session.heap);
            }
            Err(err)
        }
    }
}

/// Feeds each value and its index to `visit`, which owns the value; when
/// it returns false or fails, the iterator is closed.
fn each(
    vm: &mut Vm<'_>,
    iterator: &JsValue,
    mut visit: impl FnMut(&mut Vm<'_>, JsValue, JsValue) -> RunResult<bool>,
) -> RunResult<()> {
    let mut index = 0.0;
    loop {
        let Some(value) = vm.iterator_next(iterator)? else {
            return Ok(());
        };
        match visit(vm, value, JsValue::Number(index)) {
            Ok(true) => index += 1.0,
            Ok(false) => return vm.iterator_close(iterator),
            Err(err) => return close_on_error(vm, iterator, Err(err)),
        }
    }
}

/// Calls a predicate and coerces its answer.
fn test(vm: &mut Vm<'_>, callback: &JsValue, value: JsValue, index: JsValue) -> RunResult<bool> {
    let verdict = vm.call(
        callback.clone_with_heap(&vm.session.heap),
        JsValue::Undefined,
        vec![value, index],
    )?;
    let truthy = vm.to_boolean(&verdict);
    verdict.drop_with(&mut vm.session.heap);
    Ok(truthy)
}

fn checked_callback<'a>(vm: &mut Vm<'_>, this: &JsValue, args: &'a [JsValue], method: &str) -> RunResult<&'a JsValue> {
    require_object(vm, this, method)?;
    let callback = arg(args, 0);
    require_function(vm, callback)?;
    Ok(callback)
}

fn require_object(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<()> {
    if this.is_object() {
        Ok(())
    } else {
        Err(vm.type_error(&format!("Iterator.prototype.{method} called on non-object")))
    }
}

/// V8's message names the value's type: `number 1 is not a function`.
fn require_function(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<()> {
    if vm.is_callable(value) {
        Ok(())
    } else {
        let shown = vm.inspect_short(value)?;
        let type_name = vm.type_of(value);
        Err(vm.type_error(&format!("{type_name} {shown} is not a function")))
    }
}

/// Whether `prototype` is on `id`'s prototype chain.
fn inherits(vm: &Vm<'_>, id: HeapId, prototype: HeapId) -> bool {
    let mut current = vm.get_prototype(id);
    while let Some(next) = current {
        if next == prototype {
            return true;
        }
        current = vm.get_prototype(next);
    }
    false
}
