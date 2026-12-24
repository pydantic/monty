//! Function call helpers for the VM.
//!
//! This module contains the implementation of call-related opcodes and helper
//! functions for executing function calls. The main entry points are the `exec_*`
//! methods which are called from the VM's main dispatch loop.

use std::mem;

use monty_types::{MontyUuid, OsFunctionCall};
use smallvec::{SmallVec, smallvec};

use super::{
    CallFrame, FrameGlobals, FrameNamespace, MissingNames, VM, attr::PendingLookupEffect, function_namespace,
    recursion::RunReentryGuard,
};
use crate::{
    args::{ArgValues, KwargsValues},
    asyncio::Coroutine,
    builtins::{
        Builtins, BuiltinsFunctions, BuiltinsFunctionsExt,
        base_exception::{builtin_base_exception_init, builtin_base_exception_new},
        object::takes_no_arguments,
    },
    bytecode::FrameExit,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::FrozenFunction,
    function::{ExactPositionalCall, Function},
    heap::{ContainsHeap, DropGuard, DropWithContext, HeapData, HeapId, HeapReader},
    heap_data::CellValue,
    intern::{FunctionId, StaticStrings, StringId},
    modules::dataclasses,
    os_dispatch::{PendingEffect, release_pending_effect},
    py_attrs::AttrDef,
    py_value::PyValue,
    resource_checks::check_estimated_size,
    types::{
        Dict, GenericAlias, Instance, PyTrait, Tuple, Type, TypeRef, descriptor,
        generic_alias::AliasOrigin,
        instance::{InstanceCallee, class_defines, class_lookup, resolve_attribute},
        str::PyStr,
    },
    value::{Marker, PreparedMethod, VALUE_SIZE, Value},
};

/// Result of executing a call or attribute method.
///
/// Used by the `exec_*` methods and `py_call_attr` implementations to communicate
/// what action the VM's main loop should take after the call completes.
///
/// For attribute methods that complete synchronously, use `CallResult::Value`.
/// For operations requiring host involvement (OS calls, external functions, etc.),
/// use the appropriate variant to signal the VM to yield.
pub(crate) enum CallResult {
    /// Call completed synchronously with a return value.
    Value(Value),
    /// A defined function became the VM's current frame.
    /// Propagate or require synchronous completion; dropping this result does not pop the frame.
    FramePushed,
    /// A private continuation finished by restoring its caller without delivering an operand.
    CallerRestored,
    /// External function call requested - VM should pause and return to caller.
    External {
        /// The external function's name, materialized for the host boundary.
        name: String,
        args: ArgValues,
        /// The callee is an async host function, so a supporting host may
        /// start the call without waiting (see [`crate::types::ExtFunction::is_async`]).
        is_async: bool,
    },
    /// OS operation call requested - VM should yield `FrameExit::OsCall` to host.
    ///
    /// The host executes the OS operation and resumes the VM with the result.
    /// The [`OsFunctionCall`] is a tagged enum whose variants carry their own
    /// typed args, so no separate `ArgValues` is needed at this layer.
    OsCall(OsFunctionCall),
    /// Host-routed call requested - VM should yield `FrameExit::MethodCall`
    /// to host: a method call on a host-backed instance, or on a host class
    /// type — a classmethod, or construction, which is spelled `__call__`.
    ///
    /// The receiver is NOT included in `args`: the host routes the call by
    /// `object_id`, the receiver's uuid (stored on the [`HostClass`] /
    /// [`HostClassType`]). The method name is materialized for the host boundary.
    ///
    /// [`HostClass`]: crate::types::HostClass
    /// [`HostClassType`]: crate::types::HostClassType
    MethodCall {
        name: String,
        args: ArgValues,
        object_id: MontyUuid,
    },
    /// Lazy attribute lookup on a host-backed object - VM should yield
    /// `FrameExit::AttrLookup` to host.
    ///
    /// Produced by `obj.attr` (or `Type.attr` when `type_object` is true)
    /// and by `getattr()` / `hasattr()` when `attr` is public and missing
    /// from the eager attrs. `class_name` is captured at suspension so the
    /// resume-undefined AttributeError names the real class without touching
    /// the heap.
    AttrLookup {
        name: String,
        class_name: String,
        object_id: MontyUuid,
        /// True for a lookup on a class type object — selects CPython's
        /// `type object '...' has no attribute ...` message on failure.
        type_object: bool,
        /// How `getattr()` / `hasattr()` consume the answer; `None` for
        /// `obj.attr`. The only heap reference this variant can carry.
        effect: Option<PendingLookupEffect>,
    },
    /// The call returned a value that should be implicitly awaited.
    ///
    /// Used by `asyncio.run()` to execute a coroutine without an explicit `await`.
    /// The VM will push the value onto the stack and execute `exec_get_awaitable`.
    AwaitValue(Value),
    /// OS call whose result must be post-processed on resume via a
    /// [`PendingEffect`] instead of being pushed onto the operand stack raw.
    ///
    /// Used by buffered file reads (`BufferStore`), buffered writes
    /// (`WritePosition`), and `os.listdir` (`ListdirNames`). The effect stays
    /// *in* the value, handed on to `FrameExit::OsCall`, so a call rejected on
    /// the way out cannot corrupt the next OS call's resume.
    OsCallWithEffect {
        call: OsFunctionCall,
        effect: PendingEffect,
    },
}

impl From<Value> for CallResult {
    fn from(value: Value) -> Self {
        Self::Value(value)
    }
}

impl CallResult {
    /// Completes a call at a Rust boundary that cannot yield to the host.
    /// Python frames still run; unsupported suspensions are raised inside them and cleaned up.
    /// Consume immediately after dispatch, before running any of the installed frame's bytecode.
    pub(crate) fn require_synchronous(self, vm: &mut VM<'_>) -> RunResult<Value> {
        if matches!(self, Self::FramePushed) {
            if let Err(error) = vm.enter_run_reentry() {
                // Dispatch already installed this frame, but it has not executed an instruction.
                let instruction_ip = vm.instruction_ip;
                vm.pop_frame();
                vm.instruction_ip = instruction_ip;
                return Err(error.into());
            }
            let mut guard = RunReentryGuard::new(vm);
            self.finish_synchronously(&mut guard)
        } else {
            self.finish_synchronously(vm)
        }
    }

    /// Runs under the caller's native re-entry reservation when a frame needs execution.
    fn finish_synchronously(self, vm: &mut VM<'_>) -> RunResult<Value> {
        match self {
            Self::Value(value) => Ok(value),
            // With no host to answer, `hasattr` and `getattr` see an undefined attribute.
            Self::AttrLookup {
                effect: Some(effect), ..
            } => Ok(effect.apply(None, vm)),
            Self::FramePushed => {
                // Stop both normal returns and exception unwinding before the Rust caller's frame.
                vm.current_frame_mut().should_return = true;
                loop {
                    match vm.run()? {
                        FrameExit::Return(value) => return Ok(value),
                        FrameExit::AttrLookup {
                            effect: Some(effect), ..
                        } => {
                            let value = effect.apply(None, vm);
                            vm.push(value);
                        }
                        exit => {
                            let error = vm.unsupported_frame_exit(exit);
                            if let Some(error) = vm.handle_exception(error) {
                                return Err(error);
                            }
                        }
                    }
                }
            }
            unsupported => Err(vm.unsupported_call_result(unsupported)),
        }
    }
}

impl<C: ContainsHeap> DropWithContext<C> for CallResult {
    fn drop_with(self, heap: &mut C) {
        match self {
            Self::Value(value) | Self::AwaitValue(value) => value.drop_with(heap),
            Self::External { args, .. } | Self::MethodCall { args, .. } => {
                args.drop_with(heap);
            }
            Self::AttrLookup { effect, .. } => effect.drop_with(heap),
            Self::OsCall(call) => drop(call),
            Self::FramePushed | Self::CallerRestored => {}
            Self::OsCallWithEffect { effect, .. } => {
                // Discarded before it ever became a `FrameExit`.
                release_pending_effect(Some(effect), heap);
            }
        }
    }
}

impl<'h> VM<'h> {
    // ========================================================================
    // Call Opcode Executors
    // ========================================================================
    // These methods are called from the VM's main dispatch loop to execute
    // call-related opcodes. They handle stack operations and return a result
    // indicating what the VM should do next.

    /// Executes `CallFunction` opcode.
    ///
    /// Pops the callable and arguments from the stack, calls the function,
    /// and returns the result.
    pub(super) fn exec_call_function(&mut self, arg_count: usize) -> Result<CallResult, RunError> {
        let callable_index = self.stack.len() - arg_count - 1;
        if let Value::DefFunction(func_id) = self.stack[callable_index]
            && let Some(result) = self.try_call_exact_def_function(func_id, callable_index, arg_count)
        {
            result
        } else {
            let args = self.pop_n_args(arg_count);
            let callable = self.pop();
            let this = self;
            defer_drop!(callable, this);
            this.call_function(callable, args)
        }
    }

    /// Executes `CallBuiltinFunction` opcode.
    ///
    /// Calls a builtin function directly without stack manipulation for the callable.
    /// This is an optimization that avoids constant pool lookup and stack manipulation.
    pub(super) fn exec_call_builtin_function(
        &mut self,
        builtin_id: u8,
        arg_count: usize,
    ) -> Result<CallResult, RunError> {
        // Convert u8 to BuiltinsFunctions via FromRepr
        if let Some(builtin) = BuiltinsFunctions::from_repr(builtin_id) {
            let args = self.pop_n_args(arg_count);
            builtin.call(self, args)
        } else {
            Err(RunError::internal("CallBuiltinFunction: invalid builtin_id"))
        }
    }

    /// Executes `CallBuiltinType` opcode.
    ///
    /// Calls a builtin type constructor directly without stack manipulation for the callable.
    /// This is an optimization for type constructors like `list()`, `int()`, `str()`.
    pub(super) fn exec_call_builtin_type(&mut self, type_id: u8, arg_count: usize) -> Result<CallResult, RunError> {
        // Convert u8 to Type via callable_from_u8
        if let Some(t) = Type::callable_from_u8(type_id) {
            let args = self.pop_n_args(arg_count);
            t.call(self, args)
        } else {
            Err(RunError::internal("CallBuiltinType: invalid type_id"))
        }
    }

    /// Executes `CallFunctionKw` opcode.
    ///
    /// Reads `kw_count` keyword name operands from the instruction stream,
    /// pops the keyword values, positional args, and callable from the stack,
    /// builds the appropriate `ArgValues`, and calls the function.
    pub(super) fn exec_call_function_kw(&mut self, pos_count: usize, kw_count: usize) -> Result<CallResult, RunError> {
        // The keyword names follow the instruction inline; read them all before choosing a path.
        let kw_names: SmallVec<[StringId; 8]> = (0..kw_count)
            .map(|_| StringId::from_index(self.current_frame.fetch_u16()))
            .collect();
        let callable_index = self.stack.len() - kw_count - pos_count - 1;
        if let Value::DefFunction(func_id) = self.stack[callable_index]
            && let Some(result) = self.try_call_exact_keyword_function(func_id, callable_index, pos_count, &kw_names)
        {
            return result;
        }

        // Pop keyword values (TOS is last kwarg value)
        let kw_values = self.pop_n(kw_count);

        // Pop positional arguments
        let pos_args = self.pop_n(pos_count);

        // Pop the callable
        let callable = self.pop();
        let this = self;
        defer_drop!(callable, this);

        // Build kwargs directly as Vec<(StringId, Value)>
        let mut kwargs_inline = Vec::with_capacity(kw_count);
        let mut names = kw_names.into_iter();
        for value in kw_values {
            let name_id = names.next().expect("one name per keyword value");
            kwargs_inline.push((name_id, value));
        }

        // Build ArgValues with both positional and keyword args
        let args = if pos_args.is_empty() && kwargs_inline.is_empty() {
            ArgValues::Empty
        } else if pos_args.is_empty() {
            ArgValues::Kwargs(KwargsValues::Inline(kwargs_inline))
        } else {
            ArgValues::ArgsKargs {
                args: pos_args,
                kwargs: KwargsValues::Inline(kwargs_inline),
            }
        };

        this.call_function(callable, args)
    }

    /// Save the target without running a getter or constructing a bound method.
    /// On a miss, leave the receiver on the stack for `prepare_dynamic_call_attr`.
    pub(super) fn try_prepare_call_attr(&mut self, name: StringId) -> bool {
        if let Value::Ref(id) = self.peek() {
            match self.heap.get(*id) {
                // Module attributes don't bind `self`. Save the value now in case an argument reassigns it.
                HeapData::Module(module) => {
                    let name = self.interns.get_str(name);
                    let Some(target) = module.peek_attr(name, self) else {
                        return false;
                    };
                    if matches!(target, Value::Property(_) | Value::LazyImport(_)) {
                        return false;
                    }
                    let target = target.clone_with_heap(self.heap);
                    self.pop().drop_with(self);
                    self.push(Value::Undefined);
                    self.push(target);
                    return true;
                }
                // Instance attributes can shadow methods, even when the name matches a native method.
                HeapData::Instance(_) => return false,
                _ => {}
            }
        }
        if let Some(target) = self.direct_method(name) {
            self.push(target);
            true
        } else {
            false
        }
    }

    /// Save the implicit first argument below the target, even when a getter suspends.
    pub(super) fn prepare_dynamic_call_attr(&mut self, name: StringId) -> RunResult<CallResult> {
        let attr = PyStr::Interned(name);
        let receiver = self.peek();
        // These markers report TextIOWrapper but have no file methods. Fail before evaluating arguments.
        if matches!(
            receiver,
            Value::Marker(Marker(StaticStrings::Stdout | StaticStrings::Stderr))
        ) {
            return Err(ExcType::attribute_error(receiver.py_type_name(self), attr.as_str(self)));
        }
        // A getter can push a frame above the implicit argument slot during lookup.
        let slot = self.stack.len() - 1;
        if let Value::Ref(id) = self.stack[slot]
            && matches!(self.heap.get(id), HeapData::Instance(_))
        {
            let (implicit, result) = resolve_attribute(id, &attr, true, self)?;
            // An ordinary method keeps `self` in place. A class method needs the class instead,
            // and instance attributes and getter results take no implicit argument.
            if implicit != Some(id) {
                let value = implicit.map_or(Value::Undefined, |id| {
                    self.heap.inc_ref(id);
                    Value::Ref(id)
                });
                mem::replace(&mut self.stack[slot], value).drop_with(self);
            }
            return Ok(result);
        }
        let receiver = mem::replace(&mut self.stack[slot], Value::Undefined);
        let mut guard = DropGuard::new(receiver, self);
        let (receiver, vm) = guard.as_parts();
        match receiver.py_getattr(&attr, vm)? {
            // An effect-free host lookup in call position becomes one MethodCall with all the arguments.
            // Lookups with a pending effect must suspend here, before argument evaluation.
            CallResult::AttrLookup { effect: None, .. } => {
                let (receiver, vm) = guard.into_parts();
                // drop-lint: ignore drop value::Value — TODO: triage refcount finding.
                vm.stack[slot] = receiver;
                // A generic alias forwards a public method lookup to its origin.
                while let Some(alias) = vm.stack[slot].get_as::<GenericAlias>(vm.heap) {
                    let origin = alias.origin_value(vm.heap);
                    mem::replace(&mut vm.stack[slot], origin).drop_with(vm);
                }
                Ok(CallResult::Value(Value::Undefined))
            }
            result => Ok(result),
            // drop-lint: ignore drop bytecode::vm::call::CallResult — TODO: triage refcount finding.
        }
    }

    /// Return `None` when lookup must run now, or `Some(Undefined)` when the binding is fixed
    /// but invocation still needs the receiver's by-name dispatch. Exact methods save the handler.
    fn direct_method(&self, name_id: StringId) -> Option<Value> {
        let name = self.interns.static_string(name_id)?;
        let receiver = self.peek();
        let ty = match receiver {
            Value::Builtin(Builtins::Type(ty)) => return class_method_target(*ty, name),
            Value::Ref(id) => match self.heap.get(*id) {
                // These lookups depend on the class, instance or host, not just the native type.
                // In particular, a named tuple field can shadow a tuple method.
                HeapData::Class(_)
                | HeapData::Instance(_)
                | HeapData::HostClass(_)
                | HeapData::HostClassType(_)
                | HeapData::Super(_)
                | HeapData::NamedTuple(_) => return None,
                // `list[int].append` calls the unbound descriptor on `list`. A typing form's
                // origin can instead be a host class whose lookup suspends.
                HeapData::GenericAlias(alias) => match alias.origin() {
                    AliasOrigin::Builtin(origin) => return class_method_target(origin, name),
                    AliasOrigin::Special(_) => return None,
                },
                // `dict`, `defaultdict` and `Counter` share storage but have different method tables.
                HeapData::Dict(dict) => dict.kind_type(),
                data => {
                    // Native context managers can implement these hooks without a method table entry.
                    if matches!(name, StaticStrings::Enter | StaticStrings::Exit)
                        && receiver.py_value(self).py_is_context_manager(self)
                    {
                        return Some(Value::Undefined);
                    }
                    data.py_type().native()?
                }
            },
            // Don't select a TextIOWrapper handler for a stream marker.
            Value::Marker(Marker(StaticStrings::Stdout | StaticStrings::Stderr)) => return None,
            other => other.py_type(self).native()?,
        };
        match ty.lookup_static_attr(name)? {
            (owner, AttrDef::Method(call)) if ty == owner => {
                Some(Value::PreparedMethod(PreparedMethod { owner, name, call }))
            }
            // Inherited methods may need a subtype adapter. Class methods bind the receiver's class.
            (_, AttrDef::Method(_) | AttrDef::ClassMethod(_) | AttrDef::StaticMethod(_)) => Some(Value::Undefined),
            // A value may be callable, but only after its getter has run.
            (_, AttrDef::Value(_) | AttrDef::Accessor(_)) => None,
        }
    }

    /// Older bytecode leaves only the receiver below the arguments.
    fn invoke_stack_attr(&mut self, name: StringId, args: ArgValues, prepared: bool) -> RunResult<CallResult> {
        let target = prepared.then(|| self.pop());
        let receiver = self.pop();
        self.invoke_attr(receiver, target, name, args)
    }

    /// Call the saved value, or dispatch by name for a native or lazy host method.
    fn invoke_attr(
        &mut self,
        receiver: Value,
        target: Option<Value>,
        name: StringId,
        args: ArgValues,
    ) -> RunResult<CallResult> {
        match target {
            None => self.call_attr(receiver, name, args),
            Some(Value::PreparedMethod(PreparedMethod { call, .. })) => {
                let vm = self;
                defer_drop!(receiver, vm);
                call(&mut receiver.py_value(vm), args, vm)
            }
            Some(Value::Undefined) => {
                // Repeating host lookup here could select an attribute set by an argument.
                if let Some(object_id) = host_method_id(&receiver, self) {
                    receiver.drop_with(self);
                    Ok(CallResult::MethodCall {
                        object_id,
                        name: self.interns.get_str(name).to_owned(),
                        args,
                    })
                } else {
                    self.call_attr(receiver, name, args)
                }
            }
            Some(target) => {
                // Only an unbound method needs an implicit argument. A getter may already have bound it.
                let args = match receiver {
                    Value::Undefined => args,
                    implicit => args.prepend(implicit),
                };
                let vm = self;
                defer_drop!(target, vm);
                vm.call_function(target, args)
            }
        }
    }

    /// Executes `CallAttr` opcode.
    ///
    /// Pops the object and arguments from the stack, calls the attribute,
    /// and returns a `CallResult` which may indicate an OS or external call.
    pub(super) fn exec_call_attr(&mut self, name_id: StringId, arg_count: usize) -> Result<CallResult, RunError> {
        if let Some(result) = self.try_call_instance_attr(name_id, arg_count) {
            return result;
        }
        let args = self.pop_n_args(arg_count);
        let obj = self.pop();
        self.call_attr(obj, name_id, args)
    }

    /// `CallPreparedAttr` shares the inline keyword encoding of `CallAttrKw` from older dumps.
    /// Only the prepared form has a target between the receiver and the arguments.
    pub(super) fn exec_call_attr_kw(
        &mut self,
        name_id: StringId,
        pos_count: usize,
        kw_count: usize,
        prepared: bool,
    ) -> Result<CallResult, RunError> {
        // Prepared positional calls use this opcode too. Keep one or two arguments inline.
        if kw_count == 0 {
            if prepared && let Some(result) = self.try_call_exact_prepared(pos_count) {
                return result;
            }
            let args = self.pop_n_args(pos_count);
            return self.invoke_stack_attr(name_id, args, prepared);
        }
        // Pop keyword values (TOS is last kwarg value)
        let kw_values = self.pop_n(kw_count);

        // Pop positional arguments
        let pos_args = self.pop_n(pos_count);

        // Build kwargs directly as Vec<(StringId, Value)>
        let mut kwargs_inline = Vec::with_capacity(kw_count);
        for value in kw_values {
            let kw_name_id = StringId::from_index(self.current_frame.fetch_u16());
            kwargs_inline.push((kw_name_id, value));
        }

        // Build ArgValues with both positional and keyword args
        let args = if pos_args.is_empty() {
            ArgValues::Kwargs(KwargsValues::Inline(kwargs_inline))
        } else {
            ArgValues::ArgsKargs {
                args: pos_args,
                kwargs: KwargsValues::Inline(kwargs_inline),
            }
        };

        self.invoke_stack_attr(name_id, args, prepared)
    }

    /// Executes `CallFunctionExtended` opcode.
    ///
    /// Handles calls with `*args` and/or `**kwargs` unpacking.
    pub(super) fn exec_call_function_extended(&mut self, has_kwargs: bool) -> Result<CallResult, RunError> {
        // Pop kwargs dict if present
        let kwargs = if has_kwargs { Some(self.pop()) } else { None };

        // Pop args tuple
        let args_tuple = self.pop();

        // Pop callable
        let callable = self.pop();

        // Unpack and call
        self.call_function_extended(callable, args_tuple, kwargs)
    }

    /// Unpack `*args` and `**kwargs` for `CallPreparedAttrExtended` or the older `CallAttrExtended`.
    /// Older dumps have only the receiver below the arguments.
    pub(super) fn exec_call_attr_extended(
        &mut self,
        name_id: StringId,
        has_kwargs: bool,
        prepared: bool,
    ) -> Result<CallResult, RunError> {
        // Pop kwargs dict if present
        let kwargs = if has_kwargs { Some(self.pop()) } else { None };

        // Pop args tuple
        let args_tuple = self.pop();

        let target = prepared.then(|| {
            // Discard the original receiver used only for MethodDictMerge diagnostics.
            self.pop().drop_with(self);
            self.pop()
        });
        let obj = self.pop();
        self.call_attr_extended(obj, name_id, args_tuple, kwargs, target)
    }

    // ========================================================================
    // Internal Call Helpers
    // ========================================================================

    /// Pops n arguments from the stack and wraps them in `ArgValues`.
    fn pop_n_args(&mut self, n: usize) -> ArgValues {
        match n {
            0 => ArgValues::Empty,
            1 => ArgValues::One(self.pop()),
            2 => {
                let b = self.pop();
                let a = self.pop();
                ArgValues::Two(a, b)
            }
            _ => ArgValues::ArgsKargs {
                args: self.pop_n(n),
                kwargs: KwargsValues::Empty,
            },
        }
    }

    /// Calls an attribute on an object.
    ///
    /// Logical dispatch hides interned versus heap storage and preserves suspendable
    /// results for methods requiring host involvement.
    ///
    /// **Dunder dispatch**: before reaching the type-specific dispatcher, this
    /// method intercepts known dunder names (`__enter__`, `__exit__`, …) and
    /// routes them to the corresponding [`PyTrait`] method
    /// (`py_enter` / `py_exit` / …). The default trait impls return
    /// `AttributeError`, so types that don't override the dunder behave
    /// identically to a generic "no such method" lookup; types that *do*
    /// override only need a single trait impl, not parallel `StaticStrings::Foo`
    /// arms in their `py_call_attr` body. New dunder methods plug into the
    /// dispatch table here without touching individual types.
    pub(crate) fn call_attr(&mut self, obj: Value, name_id: StringId, args: ArgValues) -> Result<CallResult, RunError> {
        let this = self;
        let attr = PyStr::Interned(name_id);

        // Centralised dunder dispatch — see `dispatch_dunder`. Wrap `args`
        // in an `Option` so the helper can `take()` it only when it
        // actually matches a dunder; on the fall-through path the
        // original `args` is still owned here and goes into `py_call_attr`.
        let mut args_slot = Some(args);
        if let Value::Ref(heap_id) = obj
            && let Some(result) = dispatch_dunder(name_id, heap_id, this, &mut args_slot)
        {
            defer_drop!(obj, this);
            return result;
        }
        let args = args_slot.expect("dispatch_dunder returned None without taking args");

        defer_drop!(obj, this);
        obj.py_value(this).py_call_attr(this, &attr, args)
        // drop-lint: ignore drop std::option::Option<args::ArgValues> — TODO: triage refcount finding.
    }

    /// Evaluates a function in a synchronous position that cannot suspend to the host.
    ///
    /// User-defined functions run until their frame returns. An unresolved name raises
    /// `NameError`; external, OS, method, and future suspensions raise a variant-specific
    /// `NotImplementedError` because this context cannot preserve and resume its state.
    /// These are raised at the suspension point inside the callee's frames, so the
    /// callee can catch them with an ordinary `try`/`except` like any other exception.
    ///
    /// The nested `self.run()` below recurses on the native Rust stack, so
    /// re-entry is bounded via [`enter_run_reentry`](Self::enter_run_reentry)
    /// at entry — before `call_function`, since a class-valued `__init__` can
    /// recurse back in without ever pushing a frame.
    pub(crate) fn evaluate_function(&mut self, callable: &Value, args: ArgValues) -> Result<Value, RunError> {
        if let Err(e) = self.enter_run_reentry() {
            // Bailing before `call_function` takes ownership of `args`, so
            // reclaim its refcounts here.
            args.drop_with(self);
            return Err(e.into());
        }
        let mut guard = RunReentryGuard::new(self);
        let this = &mut *guard;

        this.call_function(callable, args)?.finish_synchronously(this)
    }

    /// Reserves native stack depth before a synchronous call that may recurse during dispatch.
    pub(crate) fn evaluate_call(&mut self, call: impl FnOnce(&mut Self) -> RunResult<CallResult>) -> RunResult<Value> {
        self.enter_run_reentry()?;
        let mut guard = RunReentryGuard::new(self);
        let vm = &mut *guard;
        call(vm)?.finish_synchronously(vm)
    }

    /// Converts a direct call suspension into a specific synchronous-context error.
    #[cold]
    pub(super) fn unsupported_call_result(&mut self, result: CallResult) -> RunError {
        let error = match &result {
            CallResult::External {
                name: function_name, ..
            } => ExcType::not_implemented_synchronous_call("external function", function_name.as_str()),
            CallResult::OsCall(call) | CallResult::OsCallWithEffect { call, .. } => {
                ExcType::not_implemented_synchronous_call("OS function", call.name())
            }
            CallResult::MethodCall { name, .. } => {
                ExcType::not_implemented_synchronous_call("method call", name.as_str())
            }
            // A lazy attribute lookup cannot suspend in a synchronous nested
            // context; report the attribute as missing rather than a
            // NotImplementedError, matching what an unanswered lookup raises
            // (an `effect` was consumed by the caller before reaching here).
            CallResult::AttrLookup {
                name,
                class_name,
                type_object,
                ..
            } => {
                let error = if *type_object {
                    ExcType::attribute_error_type(class_name, name.as_str())
                } else {
                    ExcType::attribute_error(class_name, name.as_str())
                };
                result.drop_with(self);
                return error;
            }
            CallResult::AwaitValue(_) => ExcType::not_implemented("cannot await a value in this synchronous context"),
            CallResult::Value(_) | CallResult::FramePushed | CallResult::CallerRestored => {
                unreachable!("completed calls are handled above")
            }
        };
        result.drop_with(self);
        error.into()
    }

    /// Converts a nested VM suspension into a specific synchronous-context error.
    #[cold]
    pub(crate) fn unsupported_frame_exit(&mut self, exit: FrameExit) -> RunError {
        let error = match &exit {
            FrameExit::Return(_) => unreachable!("return exits are handled above"),
            FrameExit::ExternalCall { function_name, .. } => {
                ExcType::not_implemented_synchronous_call("external function", function_name.as_str())
            }
            FrameExit::OsCall { function_call, .. } => {
                ExcType::not_implemented_synchronous_call("OS function", function_call.name())
            }
            FrameExit::MethodCall { method_name, .. } => {
                ExcType::not_implemented_synchronous_call("method call", method_name.as_str())
            }
            // Same as the `CallResult::AttrLookup` arm above.
            FrameExit::AttrLookup {
                name,
                class_name,
                type_object,
                ..
            } => {
                let error = if *type_object {
                    ExcType::attribute_error_type(class_name, name.as_str())
                } else {
                    ExcType::attribute_error(class_name, name.as_str())
                };
                exit.drop_with(self);
                return error;
            }
            FrameExit::ResolveFutures(_) => {
                ExcType::not_implemented("cannot resolve async futures in this synchronous context")
            }
            FrameExit::NameLookup { name_id, .. } => ExcType::name_error(self.interns.get_str(*name_id)),
        };
        exit.drop_with(self);
        error.into()
    }

    /// Calls a callable value with the given arguments.
    ///
    /// Dispatches based on the callable type:
    /// - `Value::Builtin`: calls builtin directly, returns `Push`
    /// - `Value::ModuleFunction`: calls module function directly, returns `Push`
    /// - `Value::DefFunction`: pushes a new frame, returns `FramePushed`
    /// - `Value::Ref`: checks for closure/function on heap
    pub(crate) fn call_function(&mut self, callable: &Value, args: ArgValues) -> Result<CallResult, RunError> {
        match callable {
            Value::Builtin(builtin) => builtin.call(self, args),
            Value::NativeMethod(method) => method.call_unbound(args, self),
            Value::ModuleFunction(mf) => mf.call(self, args),
            Value::DefFunction(func_id) => {
                // Defined function without defaults, captured variables or a globals dict
                self.call_def_function(*func_id, &[], &[], None, args)
            }
            Value::Ref(heap_id) => {
                // Could be a closure or function with defaults - check heap
                self.call_heap_callable(*heap_id, args)
            }
            _ => {
                // Coupling check: reaching here means dispatch rejected the value,
                // so `Value::is_callable` must agree it is not callable.
                debug_assert!(
                    !callable.is_callable(self),
                    "Value::is_callable accepts a value call_function rejects — the two drifted"
                );
                args.drop_with(self);
                let ty = callable.py_type_name(self);
                Err(ExcType::type_error(format!("'{ty}' object is not callable")))
            }
        }
    }

    /// Calls a heap value, delegating to the type's own [`PyTrait::py_call`].
    ///
    /// Each callable type owns its dispatch, so this only reads the value and
    /// hands the arguments over — a new callable type is added by implementing
    /// `py_call`, not by extending anything here. The default `py_call` raises
    /// the same `TypeError` the rejected arm used to, so a value that is not
    /// callable is refused without a branch of its own.
    fn call_heap_callable(&mut self, heap_id: HeapId, args: ArgValues) -> Result<CallResult, RunError> {
        PyValue::from_heap(heap_id, self.heap).py_call(args, self)
    }

    /// Calls a function with unpacked args tuple and optional kwargs dict.
    ///
    /// Used for `f(*args)` and `f(**kwargs)` style calls.
    fn call_function_extended(
        &mut self,
        callable: Value,
        args_tuple: Value,
        kwargs: Option<Value>,
    ) -> Result<CallResult, RunError> {
        let this = self;
        defer_drop!(args_tuple, this);
        defer_drop!(callable, this);
        // Building the argument pack is fallible (a refused `*args` clone) and the
        // kwargs are handed on only once it succeeds, so the guard releases them on
        // the error paths in between.
        let mut pending_kwargs = DropGuard::new(kwargs, this);
        let (pending, this) = pending_kwargs.as_parts_mut();

        // Extract positional args from tuple
        let copied_args = this.extract_args_tuple(args_tuple)?;

        // Build ArgValues from positional args and optional kwargs
        let args = if let Some(kwargs_ref) = pending.take() {
            this.build_args_with_kwargs(copied_args, kwargs_ref)?
        } else {
            Self::build_args_positional_only(copied_args)
        };

        // Call the function (args_tuple guard drops at scope exit)
        this.call_function(callable, args)
    }

    /// Calls a method with unpacked args tuple and optional kwargs dict.
    ///
    /// Used for `obj.method(*args)` and `obj.method(**kwargs)` style calls.
    fn call_attr_extended(
        &mut self,
        obj: Value,
        name_id: StringId,
        args_tuple: Value,
        kwargs: Option<Value>,
        target: Option<Value>,
    ) -> Result<CallResult, RunError> {
        let this = self;
        defer_drop!(args_tuple, this);
        // Building the argument pack is fallible (a refused `*args` clone, a kwargs
        // dict that cannot grow) and the receiver and kwargs are handed on only once
        // it succeeds, so the guard releases them on the error paths in between.
        let mut pending = DropGuard::new(((obj, target), kwargs), this);
        let (pending_values, this) = pending.as_parts_mut();

        // Extract positional args from tuple
        let copied_args = this.extract_args_tuple_for_attr(args_tuple)?;

        // Build ArgValues from positional args and optional kwargs
        let args = if let Some(kwargs_ref) = pending_values.1.take() {
            this.build_args_with_kwargs_for_attr(copied_args, kwargs_ref)?
        } else {
            Self::build_args_positional_only(copied_args)
        };

        // Call the method (args_tuple guard drops at scope exit)
        // drop-lint: ignore drop std::option::Option<value::Value> — TODO: triage refcount finding.
        let (((obj, target), _), this) = pending.into_parts();
        this.invoke_attr(obj, target, name_id, args)
    }

    /// Extracts arguments from a tuple for `CallFunctionExtended`.
    ///
    /// # Panics
    /// Panics if `args_tuple` is not a tuple. This indicates a compiler bug since
    /// the compiler always emits `ListToTuple` before `CallFunctionExtended`.
    fn extract_args_tuple(&mut self, args_tuple: &Value) -> RunResult<Vec<Value>> {
        let Some(tuple) = args_tuple.get_as::<Tuple>(self.heap) else {
            unreachable!("CallFunctionExtended: args_tuple must be a Tuple")
        };
        clone_args_from_tuple(tuple.as_slice(), self.heap)
    }

    /// Builds `ArgValues` with kwargs for `CallFunctionExtended`.
    ///
    /// # Panics
    /// Panics if `kwargs_ref` is not a dict. This indicates a compiler bug since
    /// the compiler always emits `BuildDict` before `CallFunctionExtended` with kwargs.
    fn build_args_with_kwargs(&mut self, copied_args: Vec<Value>, kwargs_ref: Value) -> Result<ArgValues, RunError> {
        let this = self;
        defer_drop!(kwargs_ref, this);

        // Extract kwargs dict items
        let Some(dict) = kwargs_ref.get_as::<Dict>(this.heap) else {
            unreachable!("CallFunctionExtended: kwargs must be a Dict")
        };
        let copied_kwargs: Vec<(Value, Value)> = dict
            .iter()
            .map(|(k, v)| (k.clone_with_heap(this), v.clone_with_heap(this)))
            .collect();

        // `copied_args` travels unguarded through this `?`, which is sound only
        // because `from_pairs` cannot fail here: it sizes both dict buffers to the
        // pair count up front so the growth preflight is a no-op, and keys taken out
        // of a dict are already known hashable. Size that dict lazily and this leaks
        // the args.
        let kwargs_values = if copied_kwargs.is_empty() {
            KwargsValues::Empty
        } else {
            let kwargs_dict = Dict::from_pairs(copied_kwargs, this)?;
            KwargsValues::Dict(kwargs_dict)
        };

        Ok(ArgValues::from_parts(copied_args, kwargs_values))
        // drop-lint: ignore drop std::vec::Vec<value::Value> — TODO: triage refcount finding.
    }

    /// Builds `ArgValues` from positional args only.
    fn build_args_positional_only(copied_args: Vec<Value>) -> ArgValues {
        match copied_args.len() {
            0 => ArgValues::Empty,
            1 => ArgValues::One(copied_args.into_iter().next().unwrap()),
            2 => {
                let mut iter = copied_args.into_iter();
                ArgValues::Two(iter.next().unwrap(), iter.next().unwrap())
            }
            _ => ArgValues::ArgsKargs {
                args: copied_args,
                kwargs: KwargsValues::Empty,
            },
        }
    }

    /// Extracts arguments from a tuple for `CallAttrExtended`.
    ///
    /// # Panics
    /// Panics if `args_tuple` is not a tuple. This indicates a compiler bug since
    /// the compiler always emits `ListToTuple` before `CallAttrExtended`.
    fn extract_args_tuple_for_attr(&mut self, args_tuple: &Value) -> RunResult<Vec<Value>> {
        let Some(tuple) = args_tuple.get_as::<Tuple>(self.heap) else {
            unreachable!("CallAttrExtended: args_tuple must be a Tuple")
        };
        clone_args_from_tuple(tuple.as_slice(), self.heap)
    }

    /// Builds `ArgValues` with kwargs for `CallAttrExtended`.
    ///
    /// # Panics
    /// Panics if `kwargs_ref` is not a dict. This indicates a compiler bug since
    /// the compiler always emits `BuildDict` before `CallAttrExtended` with kwargs.
    fn build_args_with_kwargs_for_attr(
        &mut self,
        copied_args: Vec<Value>,
        kwargs_ref: Value,
    ) -> Result<ArgValues, RunError> {
        let this = self;
        defer_drop!(kwargs_ref, this);

        // Extract kwargs dict items
        let Some(dict) = kwargs_ref.get_as::<Dict>(this.heap) else {
            unreachable!("CallAttrExtended: kwargs must be a Dict")
        };
        let copied_kwargs: Vec<(Value, Value)> = dict
            .iter()
            .map(|(k, v)| (k.clone_with_heap(this), v.clone_with_heap(this)))
            .collect();

        // `copied_args` travels unguarded through this `?`, which is sound only
        // because `from_pairs` cannot fail here: it sizes both dict buffers to the
        // pair count up front so the growth preflight is a no-op, and keys taken out
        // of a dict are already known hashable. Size that dict lazily and this leaks
        // the args.
        let kwargs_values = if copied_kwargs.is_empty() {
            KwargsValues::Empty
        } else {
            let kwargs_dict = Dict::from_pairs(copied_kwargs, this)?;
            KwargsValues::Dict(kwargs_dict)
        };

        Ok(ArgValues::from_parts(copied_args, kwargs_values))
        // drop-lint: ignore drop std::vec::Vec<value::Value> — TODO: triage refcount finding.
    }

    // ========================================================================
    // Frame Setup
    // ========================================================================

    /// Bypasses argument binding when a direct call matches its cached call plan.
    fn try_call_exact_def_function(
        &mut self,
        func_id: FunctionId,
        callable_index: usize,
        arg_count: usize,
    ) -> Option<Result<CallResult, RunError>> {
        let func = self.interns.get_function(func_id);
        match func.exact_positional_call() {
            Some(ExactPositionalCall::Sync(count)) if count == arg_count => {
                Some(self.call_exact_sync_function(func_id, func, callable_index))
            }
            Some(ExactPositionalCall::Async(count)) if count == arg_count => {
                Some(Ok(self.create_exact_coroutine(func_id, func, callable_index)))
            }
            _ => None,
        }
    }

    /// `f(a, b=x, c=y)` to a plain `def` whose keyword arguments name distinct parameters
    /// that the positional arguments left unfilled, so every parameter is supplied exactly
    /// once. Reorders the keyword values on the stack into parameter order and pushes the
    /// frame like a positional call. `None` leaves the stack untouched for the general binder,
    /// which also reports every argument error.
    fn try_call_exact_keyword_function(
        &mut self,
        func_id: FunctionId,
        callable_index: usize,
        pos_count: usize,
        kw_names: &[StringId],
    ) -> Option<Result<CallResult, RunError>> {
        let func = self.interns.get_function(func_id);
        if func.exact_positional_call() != Some(ExactPositionalCall::Sync(pos_count + kw_names.len())) {
            return None;
        }
        // order[j] is the keyword index that fills parameter `pos_count + j`.
        let mut order: SmallVec<[Option<usize>; 8]> = smallvec![None; kw_names.len()];
        for (k, &name) in kw_names.iter().enumerate() {
            let slot = func.signature.keyword_slot(name)?.checked_sub(pos_count)?;
            let entry = order.get_mut(slot)?;
            if entry.replace(k).is_some() {
                return None;
            }
        }
        // Permute in place so parameter j holds keyword value order[j]: follow each cycle with swaps.
        let kw_values = &mut self.stack[callable_index + 1 + pos_count..];
        let mut placed: SmallVec<[bool; 8]> = smallvec![false; order.len()];
        for start in 0..order.len() {
            let mut slot = start;
            while !placed[slot] {
                placed[slot] = true;
                let source = order[slot].expect("every slot is filled");
                if source == start {
                    break;
                }
                kw_values.swap(slot, source);
                slot = source;
            }
        }
        Some(self.call_exact_sync_function(func_id, func, callable_index))
    }

    /// `obj.name(...)` on an instance: the general path for an instance receiver, resolving the
    /// attribute once. A plain `def` taking exactly `self` and these positional arguments runs
    /// with the receiver and arguments already on the stack as its parameters, as
    /// [`Self::try_call_exact_def_function`] does for direct calls. `None` for other receivers.
    fn try_call_instance_attr(&mut self, name_id: StringId, arg_count: usize) -> Option<Result<CallResult, RunError>> {
        let receiver_index = self.stack.len() - arg_count - 1;
        let Value::Ref(id) = self.stack[receiver_index] else {
            return None;
        };
        if !matches!(self.heap.get(id), HeapData::Instance(_)) {
            return None;
        }
        let callee = InstanceCallee::resolve(id, self.interns.get_str(name_id), self);
        Some(match callee {
            InstanceCallee::Method(Value::DefFunction(func_id), receiver)
                if receiver == id
                    && self.interns.get_function(func_id).exact_positional_call()
                        == Some(ExactPositionalCall::Sync(arg_count + 1)) =>
            {
                self.push_exact_sync_frame(func_id, self.interns.get_function(func_id), receiver_index)
            }
            callee => {
                let args = self.pop_n_args(arg_count);
                let obj = self.pop();
                let this = self;
                defer_drop!(obj, this);
                callee.call(id, &PyStr::Interned(name_id), args, this)
            }
        })
        // drop-lint: ignore drop types::instance::InstanceCallee -- only the exact arm leaves it, holding a DefFunction.
    }

    /// A prepared call `[receiver, target, args...]` whose target is a plain `def` taking
    /// exactly the receiver and these positional arguments: dropping the target leaves the
    /// frame's parameters in place. `None` leaves the stack untouched for the general path.
    fn try_call_exact_prepared(&mut self, arg_count: usize) -> Option<Result<CallResult, RunError>> {
        let target_index = self.stack.len() - arg_count - 1;
        let Value::DefFunction(func_id) = self.stack[target_index] else {
            return None;
        };
        if matches!(self.stack[target_index - 1], Value::Undefined) {
            return None;
        }
        let func = self.interns.get_function(func_id);
        match func.exact_positional_call() {
            Some(ExactPositionalCall::Sync(count)) if count == arg_count + 1 => {
                let target = self.stack.remove(target_index);
                debug_assert_exact_callable(&target, func_id);
                Some(self.push_exact_sync_frame(func_id, func, target_index - 1))
                // drop-lint: ignore drop value::Value -- the target is a DefFunction, which holds no heap reference.
            }
            _ => None,
        }
    }

    /// Pushes a simple function frame using arguments already present on the VM stack.
    ///
    /// Removing the immediate callable shifts its arguments into the parameter
    /// slots, avoiding argument wrappers, binding, scratch storage, and a copy.
    fn call_exact_sync_function(
        &mut self,
        func_id: FunctionId,
        func: &'h Function,
        callable_index: usize,
    ) -> Result<CallResult, RunError> {
        let callable = self.stack.remove(callable_index);
        debug_assert_exact_callable(&callable, func_id);
        self.push_exact_sync_frame(func_id, func, callable_index)
        // drop-lint: ignore drop value::Value -- the callable is a DefFunction, which holds no heap reference.
    }

    /// Pushes a frame for `func` whose parameters are the stack values from `locals_base` up.
    fn push_exact_sync_frame(
        &mut self,
        func_id: FunctionId,
        func: &'h Function,
        locals_base: usize,
    ) -> Result<CallResult, RunError> {
        let call_offset = self.current_offset();
        let namespace_size = func.namespace_size;
        let locals_count = u16::try_from(namespace_size).expect("function namespace size exceeds u16");
        let code = &func.code;

        self.stack
            .resize_with(locals_base + namespace_size, || Value::Undefined);

        let exc_stack_base = self.exception_stack.len();
        self.push_frame(CallFrame::new_function(
            code,
            locals_base,
            locals_count,
            exc_stack_base,
            func_id,
            call_offset,
            None,
        ))?;

        Ok(CallResult::FramePushed)
    }

    /// Creates a coroutine by moving exact positional arguments into its namespace.
    fn create_exact_coroutine(&mut self, func_id: FunctionId, func: &Function, callable_index: usize) -> CallResult {
        let mut namespace = self.stack.split_off(callable_index + 1);
        namespace.reserve(func.namespace_size - namespace.len());
        self.install_closure_cells(func, &[], &mut namespace);

        let callable = self.pop();
        debug_assert_exact_callable(&callable, func_id);

        let coroutine = Coroutine::new(func_id, namespace, None);
        CallResult::Value(Value::allocate(coroutine, self.heap))
        // drop-lint: ignore drop value::Value — TODO: triage refcount finding.
    }

    /// Calls an internal function, compiling it on first use.
    /// Implementation frames use a separate depth cap rather than the user's Python recursion budget.
    pub(crate) fn call_frozen_exact<const N: usize>(
        &mut self,
        function: FrozenFunction,
        args: [Value; N],
    ) -> Result<CallResult, RunError> {
        let mut args_guard = DropGuard::new(args, self);
        let (_, vm) = args_guard.as_parts_mut();
        let interns = vm.interns;
        let function_id = function.resolve(interns)?;
        vm.enter_frozen_frame()?;
        let (args, vm) = args_guard.into_parts();
        let func = interns.get_function(function_id);
        assert_eq!(func.signature.exact_positional_count(), Some(N));
        assert!(func.cell_var_slots.is_empty() && func.free_var_slots.is_empty());
        let namespace_size = func.namespace_size;
        let locals_count = u16::try_from(namespace_size).expect("frozen function namespace exceeds u16");
        assert!(namespace_size >= N, "frozen function has too few local slots");
        let stack_base = vm.stack.len();
        vm.stack.extend(args);
        vm.stack.resize_with(stack_base + namespace_size, || Value::Undefined);
        let frame = CallFrame::new_function(
            &func.code,
            stack_base,
            locals_count,
            vm.exception_stack.len(),
            function_id,
            vm.current_offset(),
            None,
        );
        vm.push_admitted_frame(frame);

        Ok(CallResult::FramePushed)
    }

    /// Calls a defined function by pushing a new frame or creating a coroutine or generator.
    ///
    /// For sync functions: sets up the function's namespace with bound arguments,
    /// cell variables, and free variables, then pushes a new frame.
    ///
    /// For async and generator functions: binds arguments immediately but returns a
    /// Coroutine or Generator instead of pushing a frame. It stores the pre-bound
    /// namespace and runs it when awaited or advanced.
    pub(crate) fn call_def_function(
        &mut self,
        func_id: FunctionId,
        cells: &[HeapId],
        defaults: &[Value],
        globals: Option<HeapId>,
        args: ArgValues,
    ) -> Result<CallResult, RunError> {
        let func = self.interns.get_function(func_id);

        if func.is_generator {
            self.call_generator_function(func_id, func, cells, defaults, globals, args)
        } else if func.is_async {
            self.create_coroutine(func_id, func, cells, defaults, globals, args)
        } else {
            let namespace = function_namespace(globals, &*self.heap);
            self.call_sync_function(func_id, func, cells, defaults, namespace, args)
        }
    }

    /// Calls an `__annotate__` function with `format` (PEP 649).
    ///
    /// A regular `def` runs under [`FrameNamespace::Annotate`]: names resolve through
    /// `classdict` (a borrowed class-namespace copy, for a class's annotations),
    /// then its globals, with `missing` standing in for CPython's "fake globals"
    /// in `FORWARDREF` and `STRING` format. Any other callable runs plainly.
    /// Takes ownership of `missing`.
    pub(crate) fn call_annotate(
        &mut self,
        annotate: &Value,
        format: i64,
        classdict: Option<HeapId>,
        missing: MissingNames,
    ) -> Result<CallResult, RunError> {
        let this = self;
        let args = ArgValues::One(Value::Int(format));
        // The guard releases `missing` on the paths that run without a namespace.
        let mut missing_guard = DropGuard::new(missing, this);
        let (_, this) = missing_guard.as_parts_mut();
        let Some(FunctionParts {
            func_id,
            cells,
            defaults,
            globals,
        }) = this.function_parts(annotate)
        else {
            return this.call_function(annotate, args);
        };
        let func = this.interns.get_function(func_id);
        if func.is_async || func.is_generator {
            defer_drop!(defaults, this);
            return this.call_def_function(func_id, &cells, defaults, globals, args);
        }
        let (missing, this) = missing_guard.into_parts();
        defer_drop!(defaults, this);
        let globals = match globals {
            Some(dict) => {
                this.heap.inc_ref(dict);
                FrameGlobals::Dict(dict)
            }
            None => FrameGlobals::Slots,
        };
        if let Some(dict) = classdict {
            this.heap.inc_ref(dict);
        }
        let namespace = Box::new(FrameNamespace::Annotate {
            globals,
            classdict,
            missing,
        });
        this.call_sync_function(func_id, func, &cells, defaults, Some(namespace), args)
    }

    /// The [`FunctionParts`] of a Python function value; `None` for a callable
    /// that is not a `def` (a builtin, a bound method, ...).
    fn function_parts(&self, value: &Value) -> Option<FunctionParts> {
        let parts = |func_id, cells, defaults: &[Value], globals| FunctionParts {
            func_id,
            cells,
            defaults: defaults.iter().map(|v| v.clone_with_heap(self)).collect(),
            globals,
        };
        match value {
            Value::DefFunction(func_id) => Some(parts(*func_id, Box::default(), &[], None)),
            Value::Ref(id) => match self.heap.get(*id) {
                HeapData::FunctionDefaults(function) => Some(parts(
                    function.func_id,
                    Box::default(),
                    &function.defaults,
                    function.globals,
                )),
                HeapData::Closure(closure) => Some(parts(
                    closure.func_id,
                    closure.cells.clone(),
                    &closure.defaults,
                    closure.globals,
                )),
                _ => None,
            },
            _ => None,
        }
    }

    /// Creates a Coroutine for an async function call.
    ///
    /// The coroutine is executed when awaited via Await.
    fn create_coroutine(
        &mut self,
        func_id: FunctionId,
        func: &Function,
        cells: &[HeapId],
        defaults: &[Value],
        globals: Option<HeapId>,
        args: ArgValues,
    ) -> Result<CallResult, RunError> {
        // 1. Create namespace for the coroutine with bound arguments and captured cells.
        let namespace = Vec::with_capacity(func.namespace_size);
        let mut namespace_guard = DropGuard::new(namespace, self);
        let (namespace, this) = namespace_guard.as_parts_mut();

        // 2. Bind arguments to parameters
        func.signature.bind(args, defaults, this, func.qualname(), namespace)?;

        // 3. Install owned cells and captured free-var cells at their slots.
        this.install_closure_cells(func, cells, namespace);

        // 4. Create Coroutine on heap; it carries its own reference to the globals dict.
        let (namespace, this) = namespace_guard.into_parts();
        if let Some(globals) = globals {
            this.heap.inc_ref(globals);
        }
        Ok(CallResult::Value(Value::allocate(
            Coroutine::new(func_id, namespace, globals),
            this.heap,
        )))
    }

    /// Binds a generator function's arguments into a new [`Generator`](super::Generator).
    ///
    /// Argument errors are raised here, at the call, before any of the body runs.
    fn call_generator_function(
        &mut self,
        func_id: FunctionId,
        func: &Function,
        cells: &[HeapId],
        defaults: &[Value],
        globals: Option<HeapId>,
        args: ArgValues,
    ) -> Result<CallResult, RunError> {
        let mut locals_guard = DropGuard::new(Vec::with_capacity(func.namespace_size), self);
        let (locals, this) = locals_guard.as_parts_mut();
        func.signature.bind(args, defaults, this, func.qualname(), locals)?;
        this.install_closure_cells(func, cells, locals);
        let (locals, this) = locals_guard.into_parts();
        Ok(CallResult::Value(this.create_generator(func_id, locals, globals)))
    }

    /// Installs owned cell variables and captured free-var cells into a frame's
    /// `namespace` at their explicit slots, then fills any remaining slots with
    /// `Undefined`.
    ///
    /// `namespace` enters holding only the bound parameters and leaves with
    /// length `func.namespace_size`. Each owned cell (`cell_var_slots[i]`) is a
    /// freshly allocated `Cell`, seeded from parameter `cell_param_indices[i]`
    /// when that cell is for a captured parameter. Each captured cell
    /// (`cells[i]`, gathered by the caller from the enclosing frame) is inc-ref'd
    /// and installed at `free_var_slots[i]`.
    ///
    /// Slots are addressed explicitly rather than pushed sequentially because a
    /// transitively captured (pass-through) variable is allocated a slot late
    /// during preparation, outside the contiguous param/cell/free region — so a
    /// positional `push` would place it wrong. Shared by sync calls and
    /// coroutine creation, including the exact-positional-call fast path
    /// (which always passes an empty `cells` slice, since it only applies when
    /// `cell_var_slots`/`free_var_slots` are both empty).
    fn install_closure_cells(&mut self, func: &Function, cells: &[HeapId], namespace: &mut Vec<Value>) {
        namespace.resize_with(func.namespace_size, || Value::Undefined);

        for (i, &slot) in func.cell_var_slots.iter().enumerate() {
            let cell_value = match func.cell_param_indices[i] {
                Some(param_idx) => mem::replace(&mut namespace[param_idx], Value::Undefined),
                None => Value::Undefined,
            };
            // drop-lint: ignore drop value::Value — TODO: triage refcount finding.
            namespace[slot.index()] = Value::allocate(CellValue(cell_value), self.heap);
        }

        for (i, &cell_id) in cells.iter().enumerate() {
            self.heap.inc_ref(cell_id);
            // drop-lint: ignore drop value::Value — TODO: triage refcount finding.
            namespace[func.free_var_slots[i].index()] = Value::Ref(cell_id);
        }
    }

    /// Calls a sync function by pushing a new frame.
    ///
    /// Sets up the function's namespace with bound arguments, cell variables,
    /// and free variables (captured from enclosing scope for closures), and
    /// installs `frame_namespace` (owned; released here if binding fails).
    ///
    /// Locals are built in the reusable `namespace_scratch` buffer (under a
    /// [`DropGuard`] for cleanup on error) and moved onto the VM stack, where
    /// `stack_base` points to the start of the locals region.
    fn call_sync_function(
        &mut self,
        func_id: FunctionId,
        func: &'h Function,
        cells: &[HeapId],
        defaults: &[Value],
        frame_namespace: Option<Box<FrameNamespace>>,
        args: ArgValues,
    ) -> Result<CallResult, RunError> {
        let call_offset = self.current_offset();
        let stack_base = self.stack.len();

        let namespace_size = func.namespace_size;
        let locals_count = u16::try_from(namespace_size).expect("function namespace size exceeds u16");

        let mut frame_namespace_guard = DropGuard::new(frame_namespace, self);
        let (_, this) = frame_namespace_guard.as_parts_mut();

        // 1. Build the namespace in the reusable scratch buffer to avoid a
        //    per-call allocation. On error `DropGuard` drops the buffer, so the
        //    pool just restarts empty next call.
        let mut namespace = mem::take(&mut this.namespace_scratch);
        namespace.reserve(namespace_size);
        let mut namespace_guard = DropGuard::new(namespace, this);
        let (namespace, this) = namespace_guard.as_parts_mut();

        // 2. Bind arguments to parameters
        func.signature.bind(args, defaults, this, func.qualname(), namespace)?;

        // 3. Install owned cells and captured free-var cells at their slots.
        this.install_closure_cells(func, cells, namespace);

        // 4. Commit the guards (no rollback) and push the frame. The operand
        // stack starts immediately above the locals region — comprehensions
        // emit their own push/pop bytecode, so no frame-level region is
        // reserved here. `append` empties the buffer (keeping its allocation)
        // so it can return to the pool.
        let (mut namespace, this) = namespace_guard.into_parts();
        this.stack.append(&mut namespace);
        // drop-lint: ignore drop std::vec::Vec<value::Value> — TODO: triage refcount finding.
        this.namespace_scratch = namespace;
        let (frame_namespace, this) = frame_namespace_guard.into_parts();

        let exc_stack_base = this.exception_stack.len();
        this.push_frame(CallFrame::new_function(
            &func.code,
            stack_base,
            locals_count,
            exc_stack_base,
            func_id,
            call_offset,
            frame_namespace,
        ))?;

        Ok(CallResult::FramePushed)
    }

    /// Constructs an instance of a user-defined class — the `Foo(...)` path.
    ///
    /// Allocates the instance with an empty `__dict__`, then:
    /// - **No `__init__`:** rejects any arguments (like `object()`), returns the
    ///   instance directly.
    /// - **`__init__` is a plain sync function** (the normal case): pushes the
    ///   instance onto the operand stack as the pending result, runs
    ///   `__init__(self, *args)` as a real (suspendable) frame, and marks that
    ///   frame `is_initializer`. When the initializer frame returns, the
    ///   [`ReturnValue`](crate::bytecode::Opcode::ReturnValue) handler enforces the
    ///   `None` return and leaves the already-pushed instance as the result — so
    ///   `Foo(a)` evaluates to the new instance, not `__init__`'s return.
    /// - **Any other `__init__`** (builtin, class, `async def`, non-callable, ...):
    ///   runs it to completion synchronously via
    ///   [`evaluate_function`](Self::evaluate_function) and enforces CPython's
    ///   contract that it returns `None`. This path cannot suspend, and must NOT
    ///   go through the frame-marking path: a class-valued `__init__` recurses
    ///   into `instantiate_class`, which pushes its own pending instance —
    ///   blindly marking the resulting frame would corrupt the operand stack.
    ///
    /// Because a plain-function `__init__` runs as a normal frame, it may suspend
    /// on external/OS calls; the `is_initializer` flag is threaded through frame
    /// serialization so a suspended initializer resumes correctly.
    pub(crate) fn instantiate_class(&mut self, class_id: HeapId, args: ArgValues) -> Result<CallResult, RunError> {
        if let Some(new_func) = class_lookup(class_id, "__new__", self.heap, self.interns) {
            let new_func = new_func.clone_with_heap(self.heap);
            return self.instantiate_with_new(class_id, new_func, args);
        }
        if TypeRef::Class(class_id).nearest_exc_type(self.heap).is_some() {
            let mut args = DropGuard::new(args, self);
            let (args_ref, this) = args.as_parts();
            if class_lookup(class_id, "__init__", this.heap, this.interns).is_some() {
                this.heap
                    .tracker()
                    .check_allocation(args_ref.count().saturating_mul(VALUE_SIZE))?;
                let init_args = args_ref.clone_with_heap(this.heap);
                let (args, this) = args.into_parts();
                let mut init_args = DropGuard::new(init_args, this);
                let this = init_args.ctx();
                this.heap.inc_ref(class_id);
                let instance = builtin_base_exception_new(this, args.prepend(Value::Ref(class_id)))?;
                let (init_args, this) = init_args.into_parts();
                let instance_id = instance.into_ref_id().expect("exception is a heap value");
                return this.initialize_instance(class_id, instance_id, init_args);
            }
            this.heap.inc_ref(class_id);
            let instance = builtin_base_exception_new(this, ArgValues::One(Value::Ref(class_id)))?;
            let (args, this) = args.into_parts();
            let instance_id = instance.into_ref_id().expect("exception is a heap value");
            return this.initialize_instance(class_id, instance_id, args);
        }
        let instance_id = self
            .heap
            .allocate(HeapData::Instance(Box::new(Instance::new(class_id, Dict::new()))));
        // The instance now owns a reference to its class object.
        self.heap.inc_ref(class_id);
        self.initialize_instance(class_id, instance_id, args)
    }

    /// Runs `__new__` to completion with `cls` as its first argument.
    /// If the result has ordinary instance storage and its class is `cls` or a
    /// subclass, `initialize_instance` runs `__init__` on it. The VM returns all
    /// other results directly.
    fn instantiate_with_new(&mut self, class_id: HeapId, new_func: Value, args: ArgValues) -> RunResult<CallResult> {
        let this = self;
        defer_drop!(new_func, this);
        let init_args = args.clone_with_heap(this.heap);
        let mut init_args = DropGuard::new(init_args, this);
        let this = init_args.ctx();
        this.heap.inc_ref(class_id);
        let instance = this.evaluate_function(new_func, args.prepend(Value::Ref(class_id)))?;
        let (init_args, this) = init_args.into_parts();
        let is_class_storage = matches!(
            instance,
            Value::Ref(id) if matches!(this.heap.get(id), HeapData::Instance(_) | HeapData::Exception(_))
        );
        let instance_class = match instance.py_type(this) {
            TypeRef::Class(actual)
                if is_class_storage && TypeRef::Class(actual).is_subclass_of(TypeRef::Class(class_id), this.heap) =>
            {
                actual
            }
            _ => {
                init_args.drop_with(this);
                return Ok(CallResult::Value(instance));
            }
        };
        // `initialize_instance` takes over the reference `__new__` returned.
        let instance_id = instance.into_ref_id().expect("class instances are heap values");
        this.initialize_instance(instance_class, instance_id, init_args)
    }

    /// Runs `__init__` on a freshly built instance of `class_id`, taking its
    /// reference: the instance is the result, or is released on error.
    fn initialize_instance(&mut self, class_id: HeapId, instance_id: HeapId, args: ArgValues) -> RunResult<CallResult> {
        // Look up `__init__` through the MRO (cloned out to release the borrow).
        let init = class_lookup(class_id, "__init__", self.heap, self.interns).map(|v| v.clone_with_heap(self));

        match init {
            None if TypeRef::Class(class_id).nearest_exc_type(self.heap).is_some() => {
                let this = self;
                this.heap.inc_ref(instance_id);
                match builtin_base_exception_init(this, args.prepend(Value::Ref(instance_id))) {
                    Ok(res) => {
                        res.drop_with(this);
                        Ok(CallResult::Value(Value::Ref(instance_id)))
                    }
                    Err(err) => {
                        Value::Ref(instance_id).drop_with(this);
                        Err(err)
                    }
                }
            }
            None if matches!(args, ArgValues::Empty) => Ok(CallResult::Value(Value::Ref(instance_id))),
            // `object.__init__` ignores extra arguments when `__new__` is overridden.
            None if class_defines(class_id, "__new__", self) => {
                args.drop_with(self);
                Ok(CallResult::Value(Value::Ref(instance_id)))
            }
            None => {
                args.drop_with(self);
                let err = takes_no_arguments(class_id, self);
                Value::Ref(instance_id).drop_with(self);
                Err(err)
            }
            // A `@dataclass`-generated `__init__` binds its fields natively,
            // with no generated bytecode; holding `init_func` keeps its plan
            // alive while factories run.
            Some(init_func) if dataclasses::is_generated_init(&init_func, self) => {
                let this = self;
                defer_drop!(init_func, this);
                dataclasses::run_init(this, init_func, Value::Ref(instance_id), args).map(CallResult::Value)
            }
            Some(init_func) => {
                let this = self;
                defer_drop!(init_func, this);
                if descriptor::has_get(init_func, this) {
                    this.push(Value::Ref(instance_id));
                    match descriptor::call_member(init_func, instance_id, args, this)? {
                        CallResult::FramePushed => {
                            this.current_frame_mut().is_initializer = true;
                            return Ok(CallResult::FramePushed);
                        }
                        _ => unreachable!("descriptor call installs a continuation"),
                    }
                }
                // CPython's `type.__call__` looks up `__init__` with descriptor
                // binding: only plain functions bind the new instance as `self`.
                // Bound methods already carry their own receiver, and builtins,
                // classes and other values are called with the constructor
                // arguments unchanged.
                let init_args = if this.is_function_value(init_func) {
                    this.heap.inc_ref(instance_id);
                    args.prepend(Value::Ref(instance_id))
                } else {
                    args
                };
                if this.is_plain_sync_function(init_func) {
                    // Push the instance as the pending result (transferring the
                    // allocation's reference), then run __init__ as a real
                    // (suspendable) frame.
                    this.push(Value::Ref(instance_id));
                    match this.call_function(init_func, init_args)? {
                        CallResult::FramePushed => {
                            // Mark the just-pushed frame so its return value is
                            // discarded (after the `None` check in the ReturnValue
                            // handler) and the pending instance becomes the result.
                            this.current_frame_mut().is_initializer = true;
                            Ok(CallResult::FramePushed)
                        }
                        other => {
                            // Defensive: `is_plain_sync_function` guarantees a frame push.
                            other.drop_with(this);
                            this.pop().drop_with(this);
                            Err(ExcType::type_error("__init__() must be a regular function"))
                        }
                    }
                } else {
                    // Exotic `__init__` (builtin, class, `async def`, non-callable,
                    // ...): run to completion synchronously — no pending instance is
                    // pushed — and enforce CPython's `None`-return contract.
                    match this.evaluate_function(init_func, init_args) {
                        Ok(Value::None) => Ok(CallResult::Value(Value::Ref(instance_id))),
                        Ok(result) => {
                            let type_name = result.py_type_name(this);
                            result.drop_with(this);
                            Value::Ref(instance_id).drop_with(this);
                            Err(ExcType::type_error_init_return(type_name))
                        }
                        Err(e) => {
                            Value::Ref(instance_id).drop_with(this);
                            Err(e)
                        }
                    }
                }
            }
        }
    }

    /// Whether `value` is a plain Python function object (`def`, closure, or
    /// function-with-defaults — sync or async): the kinds that act as descriptors
    /// in CPython and therefore bind an instance when looked up as a class member.
    fn is_function_value(&self, value: &Value) -> bool {
        match value {
            Value::DefFunction(_)
            | Value::Builtin(Builtins::Function(
                BuiltinsFunctions::BaseExceptionInit | BuiltinsFunctions::ObjectInit,
            )) => true,
            Value::Ref(id) => matches!(
                self.heap.get(*id),
                HeapData::Closure(_) | HeapData::FunctionDefaults(_) | HeapData::DataclassMethod(_)
            ),
            _ => false,
        }
    }

    /// Whether calling `value` would push a regular synchronous frame
    /// (`CallResult::FramePushed`): a plain `def`, closure, function-with-defaults,
    /// or a bound method wrapping one — but not an `async def` or generator
    /// function, whose call creates a coroutine or generator instead. Used by
    /// [`instantiate_class`](Self::instantiate_class) to decide whether `__init__`
    /// can run as a suspendable initializer frame.
    fn is_plain_sync_function(&self, value: &Value) -> bool {
        let pushes_frame = |func_id| {
            let func = self.interns.get_function(func_id);
            !func.is_async && !func.is_generator
        };
        match value {
            Value::DefFunction(func_id) => pushes_frame(*func_id),
            Value::Ref(id) => match self.heap.get(*id) {
                HeapData::Closure(closure) => pushes_frame(closure.func_id),
                HeapData::FunctionDefaults(fd) => pushes_frame(fd.func_id),
                // Bound methods never wrap another bound method, so this
                // recursion is at most one level deep.
                HeapData::BoundMethod(bm) => self.is_plain_sync_function(&bm.func),
                _ => false,
            },
            _ => false,
        }
    }
}

/// Clones a `*args` tuple's contents into the owned buffer a call needs.
///
/// The clone is one allocation the size of the whole tuple, so it is preflighted:
/// past the allocator's hard-limit headroom that single allocation kills the worker
/// rather than raising `MemoryError`.
fn clone_args_from_tuple(items: &[Value], heap: &HeapReader<'_>) -> RunResult<Vec<Value>> {
    // One spare slot so `ArgValues::prepend` can put `self` in front of a bound
    // method's arguments without reallocating; that insert has no preflight of its own.
    let slots = items.len().saturating_add(1);
    check_estimated_size(slots.saturating_mul(VALUE_SIZE), heap.tracker())?;
    let mut args = Vec::with_capacity(slots);
    args.extend(items.iter().map(|v| v.clone_with_heap(heap)));
    Ok(args)
}

/// Asserts a callable popped off the stack by an exact-positional-call fast
/// path is the function that fast path was chosen for.
///
/// Shared by [`VM::call_exact_sync_function`] and [`VM::create_exact_coroutine`],
/// which both remove their callable from the stack after already having
/// dispatched on its `FunctionId` in [`VM::try_call_exact_def_function`].
fn debug_assert_exact_callable(callable: &Value, func_id: FunctionId) {
    debug_assert!(matches!(callable, Value::DefFunction(id) if *id == func_id));
}

/// Centralised dunder dispatch for `__enter__` / `__exit__` (and, when added,
/// any other dunder that maps to a [`PyTrait`] method).
///
/// Returns `Some(result)` when `name_id` names a recognised dunder — `args`
/// is taken out of the slot and consumed. Returns `None` when it isn't —
/// `args` is left untouched in the slot so the caller can hand it off to
/// the regular `py_call_attr` dispatch.
///
/// The `&mut Option<ArgValues>` shape is what keeps "all the recognition
/// and dispatch logic in one function" honest: `args` is non-`Copy` and
/// has a `Drop` impl that panics on stray `Ref` values, so it can only be
/// passed by value once we know we'll consume it.
///
/// Adding a new dunder is just a new arm in the inner `match`; type
/// implementations only need to override the corresponding `PyTrait`
/// method, never a `StaticStrings::Foo` arm in their `py_call_attr`.
fn dispatch_dunder(
    name_id: StringId,
    heap_id: HeapId,
    vm: &mut VM<'_>,
    args: &mut Option<ArgValues>,
) -> Option<Result<CallResult, RunError>> {
    let static_str = vm.interns.static_string(name_id)?;
    // User-defined instances are never intercepted: an explicit
    // `obj.__enter__()` / `obj.__exit__(a, b, c)` on an instance is an
    // ordinary method call in CPython — the instance `__dict__` can shadow
    // the class method and the arguments must reach the user function
    // verbatim (the trait hooks reduce them to an `Option<HeapId>`, which
    // is lossy). The `with` statement still uses the trait hooks via the
    // `BeforeWith`/`WithExit`/`WithExceptStart` opcodes, which perform the
    // CPython type-level (class-only) lookup.
    if matches!(vm.heap.get(heap_id), HeapData::Instance(_)) {
        return None;
    }
    Some(match static_str {
        StaticStrings::Enter => {
            let args = args.take().expect("dispatch_dunder called with empty args slot");
            args.check_zero_args("__enter__", vm.heap)
                .and_then(|()| PyValue::from_heap(heap_id, vm.heap).py_enter(vm))
        }
        StaticStrings::Exit => {
            let args = args.take().expect("dispatch_dunder called with empty args slot");
            dispatch_exit(heap_id, vm, args)
        }
        _ => return None,
    })
}

/// A type or generic alias calls instance descriptors unbound, not on the class itself.
fn class_method_target(ty: Type, name: StaticStrings) -> Option<Value> {
    // `call_on_class` implements `__class_getitem__` for subscriptable types outside the method table.
    (name == StaticStrings::ClassGetitem && ty.has_class_getitem()
        || matches!(
            ty.lookup_static_attr(name),
            Some((
                _,
                AttrDef::Method(_) | AttrDef::ClassMethod(_) | AttrDef::StaticMethod(_)
            ))
        ))
    .then_some(Value::Undefined)
}

/// Lazy calls use the saved receiver's ID even if an argument has since set the attribute.
fn host_method_id(receiver: &Value, vm: &VM<'_>) -> Option<MontyUuid> {
    let Value::Ref(id) = receiver else { return None };
    match vm.heap.get(*id) {
        HeapData::HostClass(object) => Some(object.instance_id()),
        HeapData::HostClassType(class) => Some(class.type_id()),
        _ => None,
    }
}

/// Direct `obj.__exit__(typ, val, tb)` invocation.
///
/// Validates that exactly three positional arguments are passed (CPython
/// raises `TypeError` for any other arity) and forwards `val` to
/// [`PyTrait::py_exit`] as `Option<HeapId>`:
///
/// - `val is None` → `None`, treated as the "normal exit" path.
/// - `val is a heap-allocated value` → `Some(heap_id)`. For built-in context
///   managers this is the exception instance, matching the `with`-statement
///   call shape.
/// - `val is a scalar (Int, Bool, …)` → `None`. The trait abstraction can
///   only carry `HeapId`s, so non-Ref values cannot be forwarded; in
///   practice no supported context manager inspects a non-exception `val`,
///   and CPython's behavior for such calls is implementation-defined per
///   the user-provided `__exit__`.
///
/// `typ` and `tb` are discarded: every implementation we have re-derives the
/// type from `val` and Monty has no traceback objects (see
/// `limitations/with.md`).
fn dispatch_exit(heap_id: HeapId, vm: &mut VM<'_>, args: ArgValues) -> Result<CallResult, RunError> {
    let positional = args.into_pos_only("__exit__", vm.heap)?;
    defer_drop!(positional, vm);
    let [typ, val, tb] = positional.as_slice() else {
        return Err(ExcType::type_error_arg_count("__exit__", 3, positional.len()));
    };
    let _ = (typ, tb);
    let exc = match val {
        Value::Ref(id) => Some(*id),
        _ => None,
    };
    PyValue::from_heap(heap_id, vm.heap).py_exit(vm, exc)
}

/// What a Python function value is called with: its id, captured cells, owned
/// clones of its defaults and its exec globals, as [`VM::function_parts`] unpacks them.
struct FunctionParts {
    func_id: FunctionId,
    cells: Box<[HeapId]>,
    /// OWNED clones, released by the caller.
    defaults: Vec<Value>,
    globals: Option<HeapId>,
}
