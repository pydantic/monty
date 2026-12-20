//! Class bodies: the constructor, methods and accessors on the prototype or
//! the constructor, static fields and blocks run at definition time, and
//! instance fields collected into one initializer the constructor runs.

use ahash::AHashMap;
use oxc_ast::ast::{Class, ClassElement, Expression, MethodDefinition, MethodDefinitionKind, PropertyKey, StaticBlock};
use oxc_span::Span;
use oxc_syntax::scope::ScopeId;

use super::{Compiler, PrivateEnv, PrivateName, scope_of, symbol_of};
use crate::{
    bytecode::Opcode,
    error::CompileError,
    function::FunctionKind,
    intern::{AtomId, FunctionId, StaticAtom},
    vm::number::number_to_string,
};

/// `DefineAccessor` flag: the function is a setter.
const ACCESSOR_SETTER: u8 = 1;
/// `DefineAccessor` flag: the property is not enumerable (class accessors).
const ACCESSOR_HIDDEN: u8 = 2;

impl<'c> Compiler<'c> {
    /// Compiles a class, leaving the constructor on the stack. The class's
    /// name binding (the class scope's own for an expression, the enclosing
    /// scope's for a declaration) is initialized before the static elements
    /// run, so they can refer to the class.
    pub(super) fn compile_class(&mut self, class: &'c Class<'c>, name: Option<AtomId>) -> Result<(), CompileError> {
        if !class.decorators.is_empty() {
            return Err(CompileError::unsupported("decorators", Self::span_of(class)));
        }
        let scope = scope_of(&class.scope_id)?;
        let name = class
            .id
            .as_ref()
            .map(|id| self.intern_str(id.name.as_str()))
            .or(name)
            .unwrap_or(StaticAtom::Empty.id());
        self.declare_scope(scope, false)?;
        self.declare_private_names(class)?;
        // heritage, then the constructor, then `MakeClass` joins them
        let parent = class.heritage.as_ref().map(|heritage| &heritage.expression);
        let derived = parent.is_some();
        match parent {
            Some(parent) => self.compile_expression(parent)?,
            None => self.builder().emit(Opcode::LoadHole)?,
        }
        let constructor = class.body.body.iter().find_map(|element| match element {
            ClassElement::MethodDefinition(method) if method.kind == MethodDefinitionKind::Constructor => {
                Some(&**method)
            }
            _ => None,
        });
        let kind = FunctionKind::ClassConstructor { derived };
        let constructor_id = match constructor {
            Some(method) => self.compile_function_as(&method.value, name, kind)?,
            None => self.compile_default_constructor(scope, name, class.span, derived)?,
        };
        self.emit_make_closure(constructor_id)?;
        self.locate(class.span);
        self.builder().emit(Opcode::MakeClass)?;
        // the class's name binding, visible to its methods and static elements
        if let Some(id) = &class.id {
            if class.is_expression() {
                self.self_names.insert(symbol_of(id)?);
            }
            self.builder().emit(Opcode::Dup)?;
            let resolved = self.resolve_symbol(symbol_of(id)?)?;
            self.emit_initialize(resolved)?;
        }
        // methods and accessors, in order
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(method) if method.kind != MethodDefinitionKind::Constructor => {
                    self.locate(method.span);
                    if let PropertyKey::PrivateIdentifier(ident) = &method.key {
                        self.compile_private_method(method, ident.name.as_str())?;
                        continue;
                    }
                    self.push_method_home(method.r#static)?;
                    let key = self.class_key(&method.key, method.computed);
                    let method_name = key.name_hint();
                    let function_kind = FunctionKind::Method;
                    let id = self.compile_function_as(&method.value, method_name, function_kind)?;
                    self.emit_method(id)?;
                    match method.kind {
                        MethodDefinitionKind::Method => match key {
                            ClassKey::Static(atom) => self.builder().emit_atom(Opcode::DefineMethod, atom)?,
                            ClassKey::Index(index) => {
                                self.emit_number(f64::from(index))?;
                                self.builder().emit(Opcode::Swap)?;
                                self.builder().emit(Opcode::DefineMethodElem)?;
                            }
                            ClassKey::Computed(expr) => {
                                self.compile_expression(expr)?;
                                self.builder().emit(Opcode::ToPropertyKey)?;
                                self.builder().emit(Opcode::Swap)?;
                                self.builder().emit(Opcode::DefineMethodElem)?;
                            }
                            ClassKey::Private(_) => unreachable!("private methods compile separately"),
                        },
                        MethodDefinitionKind::Get | MethodDefinitionKind::Set => {
                            match key {
                                ClassKey::Static(atom) => self.emit_atom(atom)?,
                                ClassKey::Index(index) => self.emit_number(f64::from(index))?,
                                ClassKey::Computed(expr) => self.compile_expression(expr)?,
                                ClassKey::Private(_) => unreachable!("private methods compile separately"),
                            }
                            self.builder().emit(Opcode::Swap)?;
                            let mut flags = ACCESSOR_HIDDEN;
                            if method.kind == MethodDefinitionKind::Set {
                                flags |= ACCESSOR_SETTER;
                            }
                            self.builder().emit_u8(Opcode::DefineAccessor, flags)?;
                        }
                        MethodDefinitionKind::Constructor => unreachable!("filtered above"),
                    }
                    // `class proto` → `class`
                    self.builder().emit(Opcode::Pop)?;
                }
                ClassElement::MethodDefinition(_)
                | ClassElement::PropertyDefinition(_)
                | ClassElement::StaticBlock(_) => {}
                ClassElement::AccessorProperty(accessor) => {
                    return Err(CompileError::unsupported(
                        "accessor properties",
                        Self::span_of(&**accessor),
                    ));
                }
                ClassElement::TSIndexSignature(_) => {
                    return Err(CompileError::internal("TypeScript syntax survived the transform"));
                }
            }
        }
        // instance fields: one initializer the constructor runs on each instance
        let fields: Vec<_> = class
            .body
            .body
            .iter()
            .filter_map(|element| match element {
                ClassElement::PropertyDefinition(property) if !property.r#static => Some(&**property),
                _ => None,
            })
            .collect();
        let class_level = self.funcs.len() - 1;
        let private_methods: Vec<PrivateName> = self.private_envs.last().map_or_else(Vec::new, |env| {
            env.names
                .values()
                .filter(|entry| entry.method.is_some() || entry.getter.is_some() || entry.setter.is_some())
                .copied()
                .collect()
        });
        if !fields.is_empty() || !private_methods.is_empty() {
            self.builder().emit(Opcode::Dup)?;
            self.builder().emit_atom(Opcode::GetProp, StaticAtom::Prototype.id())?;
            self.push_function(FunctionKind::Method, scope, StaticAtom::Empty.id(), class.span);
            self.bind_implicit_slots(scope)?;
            // private methods are installed before any field initializer runs
            for entry in private_methods {
                self.emit_install_private_method(class_level, entry)?;
            }
            for field in fields {
                self.locate(field.span);
                self.emit_this()?;
                let key = self.class_key(&field.key, field.computed);
                self.emit_field_value(field.value.as_ref(), &key)?;
                self.emit_define_field(&key)?;
                self.builder().emit(Opcode::Pop)?;
            }
            self.builder().emit(Opcode::ReturnUndefined)?;
            let function = self.pop_function();
            let id = self.publish_function(function)?;
            self.emit_method(id)?;
            // `class proto fn` → `class fn` → `class`
            self.builder().emit(Opcode::Swap)?;
            self.builder().emit(Opcode::Pop)?;
            self.builder().emit(Opcode::SetFieldInitializer)?;
        }
        // static fields and blocks run once the class is complete, so they can construct it
        for element in &class.body.body {
            match element {
                ClassElement::PropertyDefinition(property) if property.r#static => {
                    self.compile_static_field(
                        scope,
                        property.span,
                        &property.key,
                        property.computed,
                        property.value.as_ref(),
                    )?;
                }
                ClassElement::StaticBlock(block) => self.compile_static_block(block)?,
                _ => {}
            }
        }
        self.private_envs.pop();
        Ok(())
    }

    /// Creates the class body's private names, each a fresh symbol in its own
    /// cell, plus cells for the instance methods and accessors every instance
    /// receives. Each evaluation of the class creates new names.
    fn declare_private_names(&mut self, class: &'c Class<'c>) -> Result<(), CompileError> {
        let mut names: AHashMap<AtomId, PrivateName> = AHashMap::new();
        for element in &class.body.body {
            let (key, kind, is_static) = match element {
                ClassElement::PropertyDefinition(property) => (&property.key, None, property.r#static),
                ClassElement::MethodDefinition(method) => (&method.key, Some(method.kind), method.r#static),
                _ => continue,
            };
            let PropertyKey::PrivateIdentifier(ident) = key else {
                continue;
            };
            let atom = self.intern_str(&format!("#{}", ident.name));
            let mut entry = if let Some(entry) = names.get(&atom) {
                *entry
            } else {
                let slot = self.alloc_slot()?;
                self.builder().emit_u16(Opcode::BuildCell, slot)?;
                self.builder().emit_atom(Opcode::PrivateName, atom)?;
                self.builder().emit_u16(Opcode::StoreCell, slot)?;
                PrivateName {
                    symbol: slot,
                    ..PrivateName::default()
                }
            };
            let cell = match kind {
                _ if is_static => None,
                Some(MethodDefinitionKind::Method) => Some(&mut entry.method),
                Some(MethodDefinitionKind::Get) => Some(&mut entry.getter),
                Some(MethodDefinitionKind::Set) => Some(&mut entry.setter),
                _ => None,
            };
            if let Some(cell) = cell
                && cell.is_none()
            {
                let slot = self.alloc_slot()?;
                self.builder().emit_u16(Opcode::BuildCell, slot)?;
                *cell = Some(slot);
            }
            names.insert(atom, entry);
        }
        let level = self.funcs.len() - 1;
        self.private_envs.push(PrivateEnv { level, names });
        Ok(())
    }

    /// `class` → `class`: a private method or accessor. A static one is
    /// defined on the class; an instance one is stored in its cell for the
    /// field initializer to copy onto each instance.
    fn compile_private_method(&mut self, method: &'c MethodDefinition<'c>, name: &str) -> Result<(), CompileError> {
        let atom = self.intern_str(&format!("#{name}"));
        let (level, entry) = self
            .lookup_private(atom)
            .ok_or(CompileError::internal("private method without a declared name"))?;
        self.push_method_home(method.r#static)?;
        let id = self.compile_function_as(&method.value, atom, FunctionKind::Method)?;
        self.emit_method(id)?;
        // `class home fn`
        if method.r#static {
            self.emit_private_cell(level, entry.symbol)?;
            self.builder().emit(Opcode::Swap)?;
            match method.kind {
                MethodDefinitionKind::Get => self.builder().emit_u8(Opcode::DefineAccessor, ACCESSOR_HIDDEN)?,
                MethodDefinitionKind::Set => self
                    .builder()
                    .emit_u8(Opcode::DefineAccessor, ACCESSOR_HIDDEN | ACCESSOR_SETTER)?,
                _ => self.builder().emit(Opcode::DefineMethodElem)?,
            }
        } else {
            let cell = match method.kind {
                MethodDefinitionKind::Get => entry.getter,
                MethodDefinitionKind::Set => entry.setter,
                _ => entry.method,
            }
            .ok_or(CompileError::internal("private method without a cell"))?;
            self.builder().emit_u16(Opcode::StoreCell, cell)?;
        }
        self.builder().emit(Opcode::Pop)
    }

    /// Copies an instance private method or accessor onto `this`.
    fn emit_install_private_method(&mut self, level: usize, entry: PrivateName) -> Result<(), CompileError> {
        self.emit_this()?;
        if let Some(method) = entry.method {
            self.emit_private_cell(level, entry.symbol)?;
            self.emit_private_cell(level, method)?;
            self.builder().emit(Opcode::DefineMethodElem)?;
        }
        for (cell, flags) in [
            (entry.getter, ACCESSOR_HIDDEN),
            (entry.setter, ACCESSOR_HIDDEN | ACCESSOR_SETTER),
        ] {
            if let Some(cell) = cell {
                self.emit_private_cell(level, entry.symbol)?;
                self.emit_private_cell(level, cell)?;
                self.builder().emit_u8(Opcode::DefineAccessor, flags)?;
            }
        }
        self.builder().emit(Opcode::Pop)
    }

    /// The constructor a class without one gets: empty, or forwarding every
    /// argument to `super`.
    fn compile_default_constructor(
        &mut self,
        scope: ScopeId,
        name: AtomId,
        span: Span,
        derived: bool,
    ) -> Result<FunctionId, CompileError> {
        let kind = FunctionKind::ClassConstructor { derived };
        self.push_function(kind, scope, name, span);
        if derived {
            // slot 0 holds the rest array of every argument
            let slot = self.alloc_slot()?;
            self.func().formal_count = 1;
            self.func().has_rest = true;
            self.bind_implicit_slots(scope)?;
            self.builder().emit_u16(Opcode::LoadLocal, slot)?;
            self.builder().emit(Opcode::SuperCallSpread)?;
            self.builder().emit(Opcode::Pop)?;
        } else {
            self.bind_implicit_slots(scope)?;
        }
        self.builder().emit(Opcode::ReturnUndefined)?;
        let function = self.pop_function();
        self.publish_function(function)
    }

    /// Pushes the object a method is defined on: the class for a static
    /// member, else its prototype (`class` → `class home`).
    fn push_method_home(&mut self, is_static: bool) -> Result<(), CompileError> {
        self.builder().emit(Opcode::Dup)?;
        if !is_static {
            self.builder().emit_atom(Opcode::GetProp, StaticAtom::Prototype.id())?;
        }
        Ok(())
    }

    /// A static field: its initializer runs as a method of the class (so
    /// `this` is the class) and defines the property on it.
    fn compile_static_field(
        &mut self,
        scope: ScopeId,
        span: Span,
        key: &'c PropertyKey<'c>,
        computed: bool,
        value: Option<&'c Expression<'c>>,
    ) -> Result<(), CompileError> {
        self.builder().emit(Opcode::Dup)?;
        self.push_function(FunctionKind::Method, scope, StaticAtom::Empty.id(), span);
        self.bind_implicit_slots(scope)?;
        self.locate(span);
        self.emit_this()?;
        let key = self.class_key(key, computed);
        self.emit_field_value(value, &key)?;
        self.emit_define_field(&key)?;
        self.builder().emit(Opcode::Return)?;
        let function = self.pop_function();
        let id = self.publish_function(function)?;
        self.emit_static_init(id)
    }

    /// A `static { … }` block, run as a method of the class.
    fn compile_static_block(&mut self, block: &'c StaticBlock<'c>) -> Result<(), CompileError> {
        let scope = scope_of(&block.scope_id)?;
        self.builder().emit(Opcode::Dup)?;
        self.push_function(FunctionKind::Method, scope, StaticAtom::Empty.id(), block.span);
        self.bind_implicit_slots(scope)?;
        self.declare_scope(scope, true)?;
        self.hoist_functions(&block.body)?;
        self.compile_statements(&block.body)?;
        if !self.builder().is_dead() {
            self.builder().emit(Opcode::ReturnUndefined)?;
        }
        let function = self.pop_function();
        let id = self.publish_function(function)?;
        self.emit_static_init(id)
    }

    /// `class class` → `class`: calls the static initializer `id` with the
    /// class as `this` and the class as its home object.
    fn emit_static_init(&mut self, id: FunctionId) -> Result<(), CompileError> {
        self.emit_method(id)?;
        // `class class fn` → `class fn class` → `class result` → `class`
        self.builder().emit(Opcode::Swap)?;
        self.builder().emit_u8(Opcode::Call, 0)?;
        self.builder().emit(Opcode::Pop)
    }

    /// Pushes a field's value (`undefined` without an initializer), naming an
    /// anonymous function after the field.
    fn emit_field_value(&mut self, value: Option<&'c Expression<'c>>, key: &ClassKey<'c>) -> Result<(), CompileError> {
        match value {
            Some(value) => self.compile_expression_named(value, Some(key.name_hint())),
            None => self.builder().emit(Opcode::LoadUndefined),
        }
    }

    /// `this value` → `this`: defines a field as an own enumerable property.
    fn emit_define_field(&mut self, key: &ClassKey<'c>) -> Result<(), CompileError> {
        match *key {
            ClassKey::Private(atom) => {
                let (level, entry) = self
                    .lookup_private(atom)
                    .ok_or(CompileError::internal("private field without a declared name"))?;
                self.emit_private_cell(level, entry.symbol)?;
                self.builder().emit(Opcode::Swap)?;
                self.builder().emit(Opcode::DefineOwnElem)
            }
            ClassKey::Static(atom) => self.builder().emit_atom(Opcode::DefineOwn, atom),
            ClassKey::Index(index) => {
                self.emit_number(f64::from(index))?;
                self.builder().emit(Opcode::Swap)?;
                self.builder().emit(Opcode::DefineOwnElem)
            }
            ClassKey::Computed(expr) => {
                // evaluated when the field is initialized rather than when the class is defined
                self.compile_expression(expr)?;
                self.builder().emit(Opcode::ToPropertyKey)?;
                self.builder().emit(Opcode::Swap)?;
                self.builder().emit(Opcode::DefineOwnElem)
            }
        }
    }

    /// Classifies a class element's key.
    fn class_key(&mut self, key: &'c PropertyKey<'c>, computed: bool) -> ClassKey<'c> {
        if computed {
            return ClassKey::Computed(key.to_expression());
        }
        let atom = match key {
            PropertyKey::StaticIdentifier(ident) => self.intern_str(ident.name.as_str()),
            PropertyKey::StringLiteral(lit) => self.intern_units(lit.value.encode_utf16()),
            PropertyKey::NumericLiteral(lit) => {
                let text = number_to_string(lit.value);
                self.intern_str(&text)
            }
            PropertyKey::PrivateIdentifier(ident) => {
                return ClassKey::Private(self.intern_str(&format!("#{}", ident.name)));
            }
            other => return ClassKey::Computed(other.to_expression()),
        };
        if let Some(index) = self.interns.atom(atom).as_array_index() {
            return ClassKey::Index(index);
        }
        ClassKey::Static(atom)
    }
}

/// A class element's key.
enum ClassKey<'c> {
    Static(AtomId),
    Index(u32),
    Computed(&'c Expression<'c>),
    /// A private name, `#x`.
    Private(AtomId),
}

impl ClassKey<'_> {
    /// The name a member defined under this key gets.
    fn name_hint(&self) -> AtomId {
        match self {
            Self::Static(atom) | Self::Private(atom) => *atom,
            Self::Index(_) | Self::Computed(_) => StaticAtom::Empty.id(),
        }
    }
}
