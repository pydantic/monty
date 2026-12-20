//! Calls and construction: frames for compiled functions, dispatch to
//! natives, bound functions and closure creation.

use std::{fmt::Write, mem, sync::Arc};

use monty_types::ResourceError;

use super::{Completion, Construct, Frame, MAX_REENTRANCY, Step, Vm};
use crate::{
    builtins::{
        NativeFn,
        array::{call_on_proxy, proto_method},
        dispatch,
    },
    error::{RunResult, Throw},
    function::{Function, FunctionKind},
    heap::{FunctionObject, Heap, HeapId, JsHeapData, ObjectClass, PropFlags, PropertyKey},
    intern::{AtomId, FunctionId, StaticAtom, WellKnownSymbol},
    realm::ErrorKind,
    string::JsString,
    value::JsValue,
};

/// How a frame is entered: its receiver, `new.target` and what `new` does
/// with the return value.
pub(super) struct Invocation {
    pub this: JsValue,
    pub new_target: JsValue,
    pub construct: Construct,
}

impl Invocation {
    /// An ordinary call with `this`.
    pub fn call(this: JsValue) -> Self {
        Self {
            this,
            new_target: JsValue::Undefined,
            construct: Construct::Call,
        }
    }
}

/// What a function object is made of, copied out of the heap for a call.
pub(super) enum Callable {
    Closure {
        function: Arc<Function>,
        cells: Vec<HeapId>,
    },
    Native(NativeFn),
    /// A host function; calling it suspends the feed.
    External(AtomId),
    Bound {
        target: HeapId,
        this: JsValue,
        args: Vec<JsValue>,
    },
    /// A callable `Proxy`.
    Proxy(HeapId),
}

impl Vm<'_> {
    /// `Call n` from bytecode: a compiled callee gets a frame and the loop
    /// continues into it; a native runs now and its result is pushed.
    pub(super) fn call_from_bytecode(&mut self, callee: JsValue, this: JsValue, args: Vec<JsValue>) -> RunResult<Step> {
        match self.callable(&callee) {
            Some(Callable::Closure { function, .. }) if function.kind.is_class_constructor() => {
                self.drop_all(this, args);
                callee.drop_with(&mut self.session.heap);
                Err(self.class_without_new(&function))
            }
            Some(Callable::Closure { function, cells }) => {
                let is_async = function.kind.is_async();
                self.push_closure_frame(function, &cells, callee, args, Invocation::call(this))?;
                if is_async {
                    self.start_coroutine();
                }
                Ok(Step::Continue)
            }
            Some(Callable::External(name)) => {
                this.drop_with(&mut self.session.heap);
                callee.drop_with(&mut self.session.heap);
                self.external_call(name, args)
            }
            Some(Callable::Native(native)) => {
                callee.drop_with(&mut self.session.heap);
                let result = self.call_native(native, this, args, false);
                self.native_step(result)
            }
            None => {
                self.drop_all(this, args);
                callee.drop_with(&mut self.session.heap);
                let text = self.callee_text();
                Err(self.type_error(&format!("{text} is not a function")))
            }
            Some(Callable::Bound {
                this: bound_this,
                args: bound_args,
                ..
            }) => {
                // `call` re-reads the binding itself; release this probe's clones
                self.drop_all(bound_this, bound_args);
                let result = self.call(callee, this, args)?;
                self.stack.push(result);
                Ok(Step::Continue)
            }
            Some(Callable::Proxy(_)) => {
                let result = self.call(callee, this, args)?;
                self.stack.push(result);
                Ok(Step::Continue)
            }
        }
    }

    /// `New n` from bytecode.
    pub(super) fn construct_from_bytecode(&mut self, callee: JsValue, args: Vec<JsValue>) -> RunResult<Step> {
        match self.callable(&callee) {
            Some(Callable::Closure { function, cells }) if function.kind.is_constructor() => {
                let new_target = callee.clone_with_heap(&self.session.heap);
                self.push_construct_frame(function, &cells, callee, args, new_target)?;
                Ok(Step::Continue)
            }
            Some(Callable::Native(native)) if native.is_constructor() => {
                let result = self.construct(callee, args);
                self.native_step(result)
            }
            Some(Callable::Bound {
                this: bound_this,
                args: bound_args,
                ..
            }) => {
                // `construct` re-reads the binding itself; release this probe's clones
                self.drop_all(bound_this, bound_args);
                let result = self.construct(callee, args)?;
                self.stack.push(result);
                Ok(Step::Continue)
            }
            Some(Callable::Proxy(_)) if self.is_constructor_value(&callee) => {
                let result = self.construct(callee, args)?;
                self.stack.push(result);
                Ok(Step::Continue)
            }
            _ => {
                self.drop_all(JsValue::Undefined, args);
                callee.drop_with(&mut self.session.heap);
                let text = self.callee_text();
                Err(self.type_error(&format!("{text} is not a constructor")))
            }
        }
    }

    /// Calls any value as a function, running compiled code to completion.
    /// Consumes `callee`, `this` and `args`.
    pub fn call(&mut self, callee: JsValue, this: JsValue, args: Vec<JsValue>) -> RunResult<JsValue> {
        match self.callable(&callee) {
            None => {
                self.drop_all(this, args);
                let shown = self.inspect_callee(&callee)?;
                callee.drop_with(&mut self.session.heap);
                Err(self.type_error(&format!("{shown} is not a function")))
            }
            Some(Callable::Native(native)) => {
                callee.drop_with(&mut self.session.heap);
                let result = self.call_native(native, this, args, false);
                self.native_value(result)
            }
            Some(Callable::External(name)) => {
                self.drop_all(this, args);
                callee.drop_with(&mut self.session.heap);
                let name = self.session.interns.atom(name).to_string_lossy();
                Err(self.type_error(&format!(
                    "Host function '{name}' cannot be called from a callback run by a builtin"
                )))
            }
            Some(Callable::Bound {
                target,
                this: bound_this,
                args: bound_args,
            }) => {
                // the callee may be the target's only owner: take a reference before releasing it
                self.session.heap.inc_ref(target);
                callee.drop_with(&mut self.session.heap);
                this.drop_with(&mut self.session.heap);
                let mut all = bound_args;
                all.extend(args);
                self.call(JsValue::Ref(target), bound_this, all)
            }
            Some(Callable::Proxy(id)) => {
                let result = self.proxy_call(id, this, args);
                callee.drop_with(&mut self.session.heap);
                result
            }
            Some(Callable::Closure { function, .. }) if function.kind.is_class_constructor() => {
                self.drop_all(this, args);
                callee.drop_with(&mut self.session.heap);
                Err(self.class_without_new(&function))
            }
            Some(Callable::Closure { .. }) if self.reentrancy >= MAX_REENTRANCY => {
                self.drop_all(this, args);
                callee.drop_with(&mut self.session.heap);
                Err(self.nested_overflow())
            }
            Some(Callable::Closure { function, cells }) => self.enter_nested(|vm| {
                let depth = vm.frames.len();
                let is_async = function.kind.is_async();
                vm.push_closure_frame(function, &cells, callee, args, Invocation::call(this))?;
                if is_async {
                    vm.start_coroutine();
                }
                vm.run_to_return(depth)
            }),
        }
    }

    /// `new callee(...args)`, consuming both.
    pub fn construct(&mut self, callee: JsValue, args: Vec<JsValue>) -> RunResult<JsValue> {
        let new_target = callee.clone_with_heap(&self.session.heap);
        self.construct_with(callee, args, new_target)
    }

    /// Constructs `callee` for `new_target` (the class `new` named, which
    /// decides the instance's prototype through a `super()` chain).
    pub fn construct_with(&mut self, callee: JsValue, args: Vec<JsValue>, new_target: JsValue) -> RunResult<JsValue> {
        match self.callable(&callee) {
            Some(Callable::Closure { function, .. })
                if function.kind.is_constructor() && self.reentrancy >= MAX_REENTRANCY =>
            {
                self.drop_all(callee, args);
                new_target.drop_with(&mut self.session.heap);
                Err(self.nested_overflow())
            }
            Some(Callable::Closure { function, cells }) if function.kind.is_constructor() => self.enter_nested(|vm| {
                let depth = vm.frames.len();
                vm.push_construct_frame(function, &cells, callee, args, new_target)?;
                vm.run_to_return(depth)
            }),
            Some(Callable::Native(native)) if native.is_constructor() => {
                let subclassed = new_target != callee;
                callee.drop_with(&mut self.session.heap);
                // a subclassed native sees `new.target` as `this`; a direct `new` sees `undefined`
                let this = if subclassed {
                    new_target.clone_with_heap(&self.session.heap)
                } else {
                    JsValue::Undefined
                };
                let result = self.call_native(native, this, args, true);
                if !subclassed {
                    new_target.drop_with(&mut self.session.heap);
                    return result;
                }
                let result = self.native_value(result);
                // `class X extends Error`: the native built the instance; give it the subclass's prototype
                let result = result?;
                let prototype = self.get_atom(&new_target, StaticAtom::Prototype.id());
                new_target.drop_with(&mut self.session.heap);
                let prototype = prototype?;
                if let (JsValue::Ref(instance), JsValue::Ref(proto)) = (&result, &prototype) {
                    self.set_prototype(*instance, Some(*proto));
                }
                prototype.drop_with(&mut self.session.heap);
                Ok(result)
            }
            Some(Callable::Proxy(id)) if self.is_constructor_value(&callee) => {
                let result = self.proxy_construct(id, args, new_target);
                callee.drop_with(&mut self.session.heap);
                result
            }
            Some(Callable::Bound {
                target,
                args: bound_args,
                this,
            }) => {
                self.session.heap.inc_ref(target);
                callee.drop_with(&mut self.session.heap);
                this.drop_with(&mut self.session.heap);
                let mut all = bound_args;
                all.extend(args);
                // a bound function's new.target is the target when it was the constructor
                let new_target = if let JsValue::Ref(id) = &new_target
                    && self
                        .object(*id)
                        .is_some_and(|o| matches!(o.class, ObjectClass::Function(FunctionObject::Bound { .. })))
                {
                    new_target.drop_with(&mut self.session.heap);
                    self.session.heap.inc_ref(target);
                    JsValue::Ref(target)
                } else {
                    new_target
                };
                self.construct_with(JsValue::Ref(target), all, new_target)
            }
            _ => {
                self.drop_all(JsValue::Undefined, args);
                new_target.drop_with(&mut self.session.heap);
                let shown = self.inspect_callee(&callee)?;
                callee.drop_with(&mut self.session.heap);
                Err(self.type_error(&format!("{shown} is not a constructor")))
            }
        }
    }

    /// The `TypeError` for calling a class constructor without `new`.
    fn class_without_new(&mut self, function: &Function) -> Throw {
        let name = self.session.interns.atom(function.name).to_string_lossy();
        self.type_error(&format!("Class constructor {name} cannot be invoked without 'new'"))
    }

    /// Pushes the frame of a `new` call: a base constructor gets its instance
    /// up front (and runs its field initializer), a derived one waits for
    /// `super()`.
    fn push_construct_frame(
        &mut self,
        function: Arc<Function>,
        cells: &[HeapId],
        callee: JsValue,
        args: Vec<JsValue>,
        new_target: JsValue,
    ) -> RunResult<()> {
        if function.kind.is_derived_constructor() {
            return self.push_closure_frame(
                function,
                cells,
                callee,
                args,
                Invocation {
                    this: JsValue::Hole,
                    new_target,
                    construct: Construct::Derived,
                },
            );
        }
        let this = match self.construct_this(&new_target) {
            Ok(this) => this,
            Err(err) => {
                self.drop_all(callee, args);
                new_target.drop_with(&mut self.session.heap);
                return Err(err);
            }
        };
        if let JsValue::Ref(class) = &callee
            && let Err(err) = self.run_field_initializer(*class, &this)
        {
            self.drop_all(callee, args);
            this.drop_with(&mut self.session.heap);
            new_target.drop_with(&mut self.session.heap);
            return Err(err);
        }
        let invocation = Invocation {
            construct: Construct::Base(this.clone_with_heap(&self.session.heap)),
            this,
            new_target,
        };
        self.push_closure_frame(function, cells, callee, args, invocation)
    }

    /// Runs a class's instance field initializer on a new instance.
    fn run_field_initializer(&mut self, class: HeapId, this: &JsValue) -> RunResult<()> {
        let initializer = match self.object(class).map(|o| &o.class) {
            Some(ObjectClass::Function(FunctionObject::Closure {
                fields: Some(fields), ..
            })) => *fields,
            _ => return Ok(()),
        };
        self.session.heap.inc_ref(initializer);
        let result = self.call(
            JsValue::Ref(initializer),
            this.clone_with_heap(&self.session.heap),
            Vec::new(),
        )?;
        result.drop_with(&mut self.session.heap);
        Ok(())
    }

    /// `super(...args)`: constructs the parent class for the running
    /// constructor's `new.target`, binds the result as `this` and runs this
    /// class's field initializer.
    pub(super) fn super_call(&mut self, args: Vec<JsValue>) -> RunResult<JsValue> {
        let frame = self.frames.last().expect("frame");
        let Some(class) = frame.callee else {
            self.drop_all(JsValue::Undefined, args);
            return Err(self.internal_error("super() outside a class constructor"));
        };
        let new_target = frame.new_target.clone_with_heap(&self.session.heap);
        let parent = self.get_prototype(class);
        let parent_callable = parent.is_some_and(|parent| {
            self.object(parent).is_some_and(|o| match &o.class {
                ObjectClass::Function(FunctionObject::Closure { func, .. }) => {
                    self.session.interns.function(*func).kind.is_constructor()
                }
                ObjectClass::Function(FunctionObject::Native(native)) => native.is_constructor(),
                ObjectClass::Function(FunctionObject::Bound { .. }) => true,
                _ => false,
            })
        });
        let Some(parent) = parent.filter(|_| parent_callable) else {
            self.drop_all(new_target, args);
            let shown = match parent {
                Some(parent) => self.inspect_short(&JsValue::Ref(parent))?,
                None => "null".to_owned(),
            };
            let name = self
                .session
                .interns
                .atom(self.frames.last().expect("frame").function.name)
                .to_string_lossy();
            let class_name = if name.is_empty() {
                "anonymous class".to_owned()
            } else {
                name
            };
            return Err(self.type_error(&format!(
                "Super constructor {shown} of {class_name} is not a constructor"
            )));
        };
        self.session.heap.inc_ref(parent);
        let this = self.construct_with(JsValue::Ref(parent), args, new_target)?;
        let result = this.clone_with_heap(&self.session.heap);
        let bound = self
            .set_derived_this(this)
            .and_then(|()| self.run_field_initializer(class, &result));
        match bound {
            Ok(()) => Ok(result),
            Err(err) => {
                result.drop_with(&mut self.session.heap);
                Err(err)
            }
        }
    }

    /// The home object of the running function: its own, or for an arrow, the
    /// one it inherited from the method it was created in.
    fn current_home_object(&self) -> Option<HeapId> {
        let callee = self.frames.last()?.callee?;
        match self.object(callee).map(|o| &o.class) {
            Some(ObjectClass::Function(FunctionObject::Closure { home_object, .. })) => *home_object,
            _ => None,
        }
    }

    /// `super.x`: the prototype of the running method's home object.
    pub(super) fn super_base(&mut self) -> RunResult<JsValue> {
        let Some(home) = self.current_home_object() else {
            return Err(self.syntax_error("'super' keyword unexpected here"));
        };
        Ok(match self.get_prototype(home) {
            Some(proto) => {
                self.session.heap.inc_ref(proto);
                JsValue::Ref(proto)
            }
            None => JsValue::Null,
        })
    }

    /// `MakeClass`: links a constructor to its parent and creates its
    /// prototype object. `parent` is the hole for a class without `extends`.
    pub(super) fn make_class(&mut self, constructor: JsValue, parent: JsValue) -> RunResult<JsValue> {
        let JsValue::Ref(class) = &constructor else {
            parent.drop_with(&mut self.session.heap);
            return Err(self.internal_error("MakeClass without a constructor"));
        };
        let class = *class;
        let (proto_parent, constructor_parent) = match &parent {
            JsValue::Hole => (
                Some(self.session.realm.object_prototype),
                self.session.realm.function_prototype,
            ),
            JsValue::Null => (None, self.session.realm.function_prototype),
            JsValue::Ref(id) if self.is_constructor_value(&parent) => {
                let prototype = self.get_atom(&parent, StaticAtom::Prototype.id())?;
                let proto_parent = match prototype {
                    JsValue::Ref(proto) => Some(proto),
                    JsValue::Null => None,
                    other => {
                        let shown = self.inspect_short(&other)?;
                        self.drop_all(other, vec![parent, constructor]);
                        return Err(self.type_error(&format!(
                            "Class extends value does not have valid prototype property {shown}"
                        )));
                    }
                };
                (proto_parent, *id)
            }
            other => {
                let shown = self.inspect(other)?;
                self.drop_all(parent, vec![constructor]);
                return Err(self.type_error(&format!("Class extends value {shown} is not a constructor or null")));
            }
        };
        let prototype = self.new_object_with_proto(proto_parent);
        let JsValue::Ref(prototype_id) = &prototype else {
            unreachable!()
        };
        if let Some(proto_parent) = proto_parent {
            // `get_atom` lent us a reference to the parent's prototype
            self.session.heap.dec_ref(proto_parent);
        }
        // the constructor's `super.x` reads the parent prototype, through its own
        if let Some(ObjectClass::Function(FunctionObject::Closure { home_object, .. })) =
            self.object_mut(class).map(|o| &mut o.class)
            && home_object.is_none()
        {
            *home_object = Some(*prototype_id);
            self.session.heap.inc_ref(*prototype_id);
        }
        self.session.heap.inc_ref(class);
        self.define_with_flags(
            *prototype_id,
            PropertyKey::Atom(StaticAtom::Constructor.id()),
            JsValue::Ref(class),
            PropFlags::HIDDEN,
        );
        self.define_with_flags(
            class,
            PropertyKey::Atom(StaticAtom::Prototype.id()),
            prototype,
            PropFlags::NONE,
        );
        self.set_prototype(class, Some(constructor_parent));
        parent.drop_with(&mut self.session.heap);
        Ok(constructor)
    }

    /// Whether `new` may be applied to the value.
    pub(crate) fn is_constructor_value(&self, value: &JsValue) -> bool {
        let JsValue::Ref(id) = value else {
            return false;
        };
        self.object(*id).is_some_and(|o| match &o.class {
            ObjectClass::Function(FunctionObject::Closure { func, .. }) => {
                self.session.interns.function(*func).kind.is_constructor()
            }
            ObjectClass::Function(FunctionObject::Native(native)) => native.is_constructor(),
            ObjectClass::Function(FunctionObject::Bound { .. }) => true,
            ObjectClass::Proxy(data) => data.constructor,
            _ => false,
        })
    }

    /// `SetFieldInitializer`: records a class's instance field initializer.
    pub(super) fn set_field_initializer(&mut self, class: HeapId, initializer: JsValue) -> RunResult<()> {
        let JsValue::Ref(id) = initializer else {
            initializer.drop_with(&mut self.session.heap);
            return Err(self.internal_error("field initializer is not a function"));
        };
        if let Some(ObjectClass::Function(FunctionObject::Closure { fields, .. })) =
            self.object_mut(class).map(|o| &mut o.class)
        {
            let old = fields.replace(id);
            if let Some(old) = old {
                self.session.heap.dec_ref(old);
            }
            Ok(())
        } else {
            self.session.heap.dec_ref(id);
            Err(self.internal_error("SetFieldInitializer on a non-class"))
        }
    }

    /// The source text of the callee of the call instruction being executed.
    fn callee_text(&self) -> String {
        let frame = self.frames.last().expect("a frame is running");
        frame.function.code.callee(frame.op_start).map_or_else(
            || "(intermediate value)".to_owned(),
            |atom| self.session.interns.atom(atom).to_string_lossy(),
        )
    }

    /// Runs a nested dispatch loop for a call made from Rust, bounding how
    /// deep natives and compiled code may alternate.
    /// Callers check `reentrancy` first so they can release what `body` would consume.
    pub(super) fn enter_nested<T>(&mut self, body: impl FnOnce(&mut Self) -> RunResult<T>) -> RunResult<T> {
        if self.reentrancy >= MAX_REENTRANCY {
            return Err(self.nested_overflow());
        }
        self.reentrancy += 1;
        let result = body(self);
        self.reentrancy -= 1;
        result
    }

    /// The error for nesting Rust-initiated calls past `MAX_REENTRANCY`.
    pub(super) fn nested_overflow(&mut self) -> Throw {
        self.range_error("Maximum call stack size exceeded")
    }

    /// The object a constructor call creates: `callee.prototype`, or
    /// `Object.prototype` when that is not an object.
    fn construct_this(&mut self, callee: &JsValue) -> RunResult<JsValue> {
        let prototype = self.get_atom(callee, StaticAtom::Prototype.id())?;
        let proto = match &prototype {
            JsValue::Ref(id) => *id,
            _ => self.session.realm.object_prototype,
        };
        let this = self.new_object_with_proto(Some(proto));
        prototype.drop_with(&mut self.session.heap);
        Ok(this)
    }

    /// What `value` is as a function, with owned copies of its parts.
    pub(super) fn callable(&self, value: &JsValue) -> Option<Callable> {
        let JsValue::Ref(id) = value else {
            return None;
        };
        let object = self.object(*id)?;
        let function = match &object.class {
            ObjectClass::Function(function) => function,
            ObjectClass::Proxy(data) if data.callable => return Some(Callable::Proxy(*id)),
            _ => return None,
        };
        Some(match function {
            FunctionObject::Closure { func, cells, .. } => Callable::Closure {
                function: Arc::clone(self.session.interns.function(*func)),
                cells: cells.to_vec(),
            },
            FunctionObject::Native(native) => Callable::Native(*native),
            FunctionObject::External(name) => Callable::External(*name),
            FunctionObject::Bound { target, this, args } => Callable::Bound {
                target: *target,
                this: this.clone_with_heap(&self.session.heap),
                args: args.iter().map(|a| a.clone_with_heap(&self.session.heap)).collect(),
            },
        })
    }

    /// Pushes a frame for a closure: the callee's captured cells, then the
    /// frame's own setup.
    pub(super) fn push_closure_frame(
        &mut self,
        function: Arc<Function>,
        cells: &[HeapId],
        callee: JsValue,
        args: Vec<JsValue>,
        invocation: Invocation,
    ) -> RunResult<()> {
        let result = self.push_frame(function, Some((&callee, cells)), args, invocation);
        callee.drop_with(&mut self.session.heap);
        result
    }

    /// Sets up a frame: locals start as `undefined`, parameters take their
    /// arguments (extras into the rest array), implicit slots are filled and
    /// captured bindings wrapped in cells.
    pub(super) fn push_frame(
        &mut self,
        function: Arc<Function>,
        closure: Option<(&JsValue, &[HeapId])>,
        args: Vec<JsValue>,
        invocation: Invocation,
    ) -> RunResult<()> {
        let Invocation {
            this,
            new_target,
            construct,
        } = invocation;
        if let Err(err) = self.tracker().check_recursion_depth(self.frames.len() + 1) {
            self.drop_all(this, args);
            new_target.drop_with(&mut self.session.heap);
            if let Construct::Base(this) = construct {
                this.drop_with(&mut self.session.heap);
            }
            return Err(match err {
                ResourceError::Recursion { .. } => self.range_error("Maximum call stack size exceeded"),
                other => Throw::Resource(other),
            });
        }
        let base = self.stack.len();
        let locals = usize::from(function.locals);
        self.tracker()
            .check_allocation((locals + usize::from(function.code.max_stack)) * 16)?;
        self.stack.resize_with(base + locals, || JsValue::Undefined);
        // parameters
        let formals = usize::from(function.formal_count);
        let fixed = if function.has_rest { formals - 1 } else { formals };
        let passed = args.len();
        let mut args = args.into_iter();
        for slot in 0..fixed {
            if let Some(arg) = args.next() {
                self.stack[base + slot] = arg;
            }
        }
        let rest: Vec<JsValue> = args.collect();
        if let Some(slot) = function.arguments_slot {
            // `arguments` sees every argument; fixed ones are copied, not aliased (strict mode)
            let mut all: Vec<JsValue> = (0..fixed.min(passed))
                .map(|i| self.stack[base + i].clone_with_heap(&self.session.heap))
                .collect();
            all.extend(rest.iter().map(|value| value.clone_with_heap(&self.session.heap)));
            let arguments = self.new_arguments(all)?;
            self.stack[base + usize::from(slot)] = arguments;
        }
        if function.has_rest {
            let array = self.new_array(rest)?;
            self.stack[base + fixed] = array;
        } else {
            for value in rest {
                value.drop_with(&mut self.session.heap);
            }
        }
        if let Some((_, cells)) = closure {
            place_cells(&mut self.stack, &self.session.heap, &function, base, cells);
        }
        let invocation = Invocation {
            this,
            new_target,
            construct,
        };
        self.enter_frame(function, closure.map(|(callee, _)| callee), base, invocation);
        Ok(())
    }

    /// `Call n` to a plain closure, the common case, without collecting the
    /// arguments: they stay on the operand stack and become the frame's first
    /// locals. Returns `false`, touching nothing, when the call needs the
    /// general path (natives, rest parameters, `arguments`, limits reached).
    pub(super) fn call_closure_in_place(&mut self, count: usize) -> bool {
        let args_start = self.stack.len() - count;
        let JsValue::Ref(callee_id) = self.stack[args_start - 2] else {
            return false;
        };
        let JsHeapData::Object(object) = self.session.heap.get(callee_id) else {
            return false;
        };
        let ObjectClass::Function(FunctionObject::Closure { func, .. }) = &object.class else {
            return false;
        };
        let function = self.session.interns.function(*func);
        let plain = matches!(
            function.kind,
            FunctionKind::Normal | FunctionKind::Arrow | FunctionKind::Method
        );
        if !plain
            || function.has_rest
            || function.arguments_slot.is_some()
            || self.tracker().check_recursion_depth(self.frames.len() + 1).is_err()
            || self
                .tracker()
                .check_allocation((usize::from(function.locals) + usize::from(function.code.max_stack)) * 16)
                .is_err()
        {
            return false;
        }
        let function = Arc::clone(function);
        let base = args_start - 2;
        let mut receiver = self.stack.drain(base..args_start);
        let (callee, this) = (receiver.next().expect("callee"), receiver.next().expect("this"));
        drop(receiver);
        let fixed = usize::from(function.formal_count);
        if count > fixed {
            for extra in self.stack.drain(base + fixed..) {
                extra.drop_with(&mut self.session.heap);
            }
        }
        self.stack
            .resize_with(base + usize::from(function.locals), || JsValue::Undefined);
        let JsHeapData::Object(object) = self.session.heap.get(callee_id) else {
            unreachable!("checked above")
        };
        if let ObjectClass::Function(FunctionObject::Closure { cells, .. }) = &object.class {
            place_cells(&mut self.stack, &self.session.heap, &function, base, cells);
        }
        self.enter_frame(function, Some(&callee), base, Invocation::call(this));
        callee.drop_with(&mut self.session.heap);
        true
    }

    /// Fills a frame's implicit slots (`this`, the function itself,
    /// `new.target`), wraps its captured own bindings in cells and pushes it.
    fn enter_frame(&mut self, function: Arc<Function>, callee: Option<&JsValue>, base: usize, invocation: Invocation) {
        let Invocation {
            this,
            new_target,
            construct,
        } = invocation;
        match function.this_slot {
            Some(slot) if function.sloppy_this && this.is_nullish() => {
                let global = self.session.realm.global;
                self.session.heap.inc_ref(global);
                self.stack[base + usize::from(slot)] = JsValue::Ref(global);
            }
            Some(slot) => self.stack[base + usize::from(slot)] = this,
            None => this.drop_with(&mut self.session.heap),
        }
        if let (Some(slot), Some(callee)) = (function.self_slot, callee) {
            self.stack[base + usize::from(slot)] = callee.clone_with_heap(&self.session.heap);
        }
        if let Some(slot) = function.new_target_slot {
            self.stack[base + usize::from(slot)] = new_target.clone_with_heap(&self.session.heap);
        }
        for entry in &function.entry_cells {
            let index = base + usize::from(entry.slot);
            let seed = mem::replace(&mut self.stack[index], JsValue::Undefined);
            let cell = self.session.heap.allocate(JsHeapData::Cell(seed));
            self.stack[index] = JsValue::Ref(cell);
        }
        let callee = callee.and_then(JsValue::heap_id);
        if let Some(callee) = callee {
            self.session.heap.inc_ref(callee);
        }
        let locals = usize::from(function.locals);
        self.frames.push(Frame {
            function,
            ip: 0,
            op_start: 0,
            base,
            operands: base + locals,
            callee,
            new_target,
            construct,
            generator: None,
            completion: Completion::Deliver,
        });
    }

    /// Creates a closure of `id`, copying the current frame's cells it captures.
    pub(super) fn make_closure(&mut self, id: FunctionId, home_object: Option<HeapId>) -> RunResult<JsValue> {
        let function = Arc::clone(self.session.interns.function(id));
        // an arrow's `super` is its enclosing method's
        let home_object =
            home_object.or_else(|| function.kind.is_arrow().then(|| self.current_home_object()).flatten());
        let base = self.frames.last().expect("frame").base;
        let mut cells = Vec::with_capacity(function.captures.len());
        for slot in &function.captures {
            let JsValue::Ref(cell) = &self.stack[base + usize::from(*slot)] else {
                return Err(self.internal_error("captured slot holds no cell"));
            };
            self.session.heap.inc_ref(*cell);
            cells.push(*cell);
        }
        if let Some(home) = home_object {
            self.session.heap.inc_ref(home);
        }
        let callable = FunctionObject::Closure {
            func: id,
            cells: cells.into_boxed_slice(),
            home_object,
            fields: None,
        };
        let object = self.new_function_object(callable, function.name, function.param_count);
        if function.kind.is_async() {
            let function_proto = self.session.realm.async_function_prototype;
            self.set_prototype(object, Some(function_proto));
        }
        if function.kind.is_generator() {
            // a generator function inherits from %GeneratorFunction.prototype% and
            // carries a fresh `prototype` for its generators, without a `constructor`
            let function_proto = self.session.realm.generator_function_prototype;
            self.set_prototype(object, Some(function_proto));
            let generator_proto = self.session.realm.generator_prototype;
            let prototype = self.new_object_with_proto(Some(generator_proto));
            self.define_with_flags(
                object,
                PropertyKey::Atom(StaticAtom::Prototype.id()),
                prototype,
                PropFlags::WRITABLE,
            );
        }
        if function.kind == FunctionKind::Normal {
            // a constructible function carries a fresh `prototype` whose `constructor` is the function
            let prototype = self.new_object();
            let JsValue::Ref(prototype_id) = &prototype else {
                unreachable!()
            };
            self.session.heap.inc_ref(object);
            self.define_with_flags(
                *prototype_id,
                PropertyKey::Atom(StaticAtom::Constructor.id()),
                JsValue::Ref(object),
                PropFlags::HIDDEN,
            );
            self.define_with_flags(
                object,
                PropertyKey::Atom(StaticAtom::Prototype.id()),
                prototype,
                PropFlags::WRITABLE,
            );
        }
        Ok(JsValue::Ref(object))
    }

    /// Allocates a function object with its `name` and `length`.
    pub fn new_function_object(&mut self, callable: FunctionObject, name: AtomId, length: u16) -> HeapId {
        let proto = self.session.realm.function_prototype;
        let id = self.new_class_object(proto, ObjectClass::Function(callable));
        self.define_with_flags(
            id,
            PropertyKey::Atom(StaticAtom::Length.id()),
            JsValue::Number(f64::from(length)),
            PropFlags::CONFIGURABLE,
        );
        self.define_with_flags(
            id,
            PropertyKey::Atom(StaticAtom::Name.id()),
            JsValue::Atom(name),
            PropFlags::CONFIGURABLE,
        );
        id
    }

    /// The `arguments` object of a call.
    fn new_arguments(&mut self, items: Vec<JsValue>) -> RunResult<JsValue> {
        self.tracker().check_allocation(items.len() * 16)?;
        let proto = self.session.realm.object_prototype;
        let id = self.new_class_object(proto, ObjectClass::Arguments);
        self.object_mut(id).expect("arguments").elements = items;
        let values = self.session.realm.array_values;
        self.session.heap.inc_ref(values);
        self.define_with_flags(
            id,
            PropertyKey::Symbol(WellKnownSymbol::Iterator.id()),
            JsValue::Ref(values),
            PropFlags::HIDDEN,
        );
        Ok(JsValue::Ref(id))
    }

    /// Runs a native, releasing its arguments afterwards.
    fn call_native(
        &mut self,
        native: NativeFn,
        this: JsValue,
        args: Vec<JsValue>,
        construct: bool,
    ) -> RunResult<JsValue> {
        if self.native_depth >= MAX_REENTRANCY {
            self.drop_all(this, args);
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_calls = self.native_calls.wrapping_add(1);
        if let Err(err) = self.tracker().check_time_every(self.native_calls) {
            self.drop_all(this, args);
            return Err(err.into());
        }
        self.native_depth += 1;
        let result = match (proto_method(native), &this) {
            (Some(mutating), JsValue::Ref(id)) if self.is_proxy(*id) => {
                call_on_proxy(self, native, mutating, &this, &args)
            }
            _ => dispatch(self, native, &this, &args, construct),
        };
        self.native_depth -= 1;
        self.drop_all(this, args);
        result
    }

    /// A builtin's result as seen from bytecode: a suspension is let through
    /// when the dispatch loop itself made the call, else it is an error.
    fn native_step(&mut self, result: RunResult<JsValue>) -> RunResult<Step> {
        match result {
            Ok(value) => {
                self.stack.push(value);
                Ok(Step::Continue)
            }
            Err(Throw::Suspend(request)) if self.reentrancy == 0 => Ok(Step::Suspend(*request)),
            Err(Throw::Suspend(request)) => Err(self.suspend_blocked(&request)),
            Err(err) => Err(err),
        }
    }

    /// A builtin's result from a Rust caller, where no suspension is possible.
    pub(super) fn native_value(&mut self, result: RunResult<JsValue>) -> RunResult<JsValue> {
        match result {
            Err(Throw::Suspend(request)) => Err(self.suspend_blocked(&request)),
            other => other,
        }
    }

    /// Releases a receiver and arguments that will not be used.
    pub fn drop_all(&mut self, this: JsValue, args: Vec<JsValue>) {
        this.drop_with(&mut self.session.heap);
        for arg in args {
            arg.drop_with(&mut self.session.heap);
        }
    }

    /// Allocates an error object of `kind` with `message`, capturing the
    /// current frames as its `stack`.
    pub fn new_error(&mut self, kind: ErrorKind, message: &str) -> JsValue {
        let proto = self.session.realm.error_prototype(kind);
        self.new_error_with_proto(proto, kind.name(), message)
    }

    /// Allocates an error with an explicit prototype (subclass construction).
    pub fn new_error_with_proto(&mut self, proto: HeapId, name: &str, message: &str) -> JsValue {
        let id = self.new_class_object(proto, ObjectClass::Error);
        if let Ok(message_value) = self.alloc_string(JsString::from(message)) {
            self.define_with_flags(
                id,
                PropertyKey::Atom(StaticAtom::Message.id()),
                message_value,
                PropFlags::HIDDEN,
            );
        }
        let stack = self.capture_stack(name, message);
        if let Ok(stack_value) = self.alloc_string(JsString::from(stack.as_str())) {
            self.define_with_flags(
                id,
                PropertyKey::Atom(StaticAtom::Stack.id()),
                stack_value,
                PropFlags::HIDDEN,
            );
        }
        JsValue::Ref(id)
    }

    /// V8-style `stack` text: the header line then one `at` line per frame.
    fn capture_stack(&self, name: &str, message: &str) -> String {
        let mut text = if message.is_empty() {
            name.to_owned()
        } else {
            format!("{name}: {message}")
        };
        for frame in self.frames.iter().rev().take(10) {
            let function = &frame.function;
            let (start, _) = function
                .code
                .location(frame.op_start)
                .unwrap_or((function.span.start, 0));
            let (line, column) =
                self.session
                    .interns
                    .source_lines(function.span.feed as usize)
                    .map_or((1, 1), |lines| {
                        let (line, column, _) = lines.locate(start);
                        (line + 1, column + 1)
                    });
            let fn_name = self.session.interns.atom(function.name).to_string_lossy();
            let file = self
                .session
                .interns
                .source_name(function.span.feed as usize)
                .unwrap_or(&self.session.script_name);
            let location = format!("{file}:{line}:{column}");
            let _ = if fn_name.is_empty() {
                write!(text, "\n    at {location}")
            } else {
                write!(text, "\n    at {fn_name} ({location})")
            };
        }
        text
    }
}

/// Puts a closure's captured cells into the free-variable slots of a frame at `base`.
fn place_cells(stack: &mut [JsValue], heap: &Heap, function: &Function, base: usize, cells: &[HeapId]) {
    for (cell, slot) in cells.iter().zip(&function.free_slots) {
        heap.inc_ref(*cell);
        stack[base + usize::from(*slot)] = JsValue::Ref(*cell);
    }
}
