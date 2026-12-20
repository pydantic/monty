//! Expression emission: every expression leaves exactly one value.

use oxc_ast::ast::{
    Argument, ArrayExpressionElement, ArrowFunctionBody, ArrowFunctionExpression, AssignmentExpression,
    AssignmentOperator, AssignmentTarget, BinaryOperator, CallExpression, ChainElement, ChainExpression, Expression,
    Function, IdentifierReference, LogicalOperator, MemberExpression, NewExpression, ObjectExpression,
    ObjectPropertyKind, PropertyKey, PropertyKind, RegExpFlags, RegExpLiteral, SimpleAssignmentTarget,
    TaggedTemplateExpression, TemplateLiteral, UnaryOperator, UpdateExpression, UpdateOperator, YieldExpression,
};
use oxc_span::GetSpan;
use oxc_syntax::symbol::{SymbolFlags, SymbolId};

use super::{Compiler, FunctionBody, FunctionSpec, Place, Resolved, scope_of, symbol_of};
use crate::{
    builtins::regexp_error_message,
    bytecode::{JumpLabel, Opcode, super_prop},
    error::CompileError,
    function::FunctionKind,
    intern::{AtomId, FunctionId, StaticAtom},
    parse::{JSX_FACTORY, JSX_FRAGMENT},
    realm::Intrinsic,
    vm::number::number_to_string,
};

/// The object (and key) of a member expression, pushed for the operation that follows.
pub(super) enum Member {
    /// `obj` is on the stack; the property name is this atom.
    Static(AtomId),
    /// `obj key` are on the stack.
    Computed,
    /// `super`'s base, the key and `this` are on the stack, for [`Opcode::SuperProp`].
    Super,
}

impl<'c> Compiler<'c> {
    /// Compiles `expr`, leaving its value.
    pub(super) fn compile_expression(&mut self, expr: &'c Expression<'c>) -> Result<(), CompileError> {
        self.compile_expression_named(expr, None)
    }

    /// Compiles `expr` with the name an anonymous function or arrow receives
    /// (`NamedEvaluation`: `const f = () => {}` names the arrow `f`).
    pub(super) fn compile_expression_named(
        &mut self,
        expr: &'c Expression<'c>,
        name: Option<AtomId>,
    ) -> Result<(), CompileError> {
        self.locate(expr.span());
        match expr {
            Expression::BooleanLiteral(lit) => {
                let op = if lit.value { Opcode::LoadTrue } else { Opcode::LoadFalse };
                self.builder().emit(op)
            }
            Expression::NullLiteral(_) => self.builder().emit(Opcode::LoadNull),
            Expression::NumericLiteral(lit) => self.emit_number(lit.value),
            Expression::StringLiteral(lit) => {
                let atom = self.intern_units(lit.value.encode_utf16());
                self.emit_atom(atom)
            }
            Expression::TemplateLiteral(template) => self.compile_template(template),
            Expression::Identifier(ident) => self.compile_identifier(ident),
            Expression::ThisExpression(_) => self.emit_this(),
            Expression::NewTarget(_) => match self.resolve_new_target()? {
                None => self.builder().emit(Opcode::LoadUndefined),
                Some(Place::Local(slot)) => self.builder().emit_u16(Opcode::LoadLocal, slot),
                Some(Place::Cell(slot)) => self.builder().emit_u16(Opcode::LoadCell, slot),
                Some(Place::Script(_) | Place::Global) => {
                    Err(CompileError::internal("new.target resolved to a global"))
                }
            },
            Expression::ArrayExpression(array) => {
                let plain = !array.elements.iter().any(|element| {
                    matches!(
                        element,
                        ArrayExpressionElement::SpreadElement(_) | ArrayExpressionElement::Elision(_)
                    )
                });
                if plain && u16::try_from(array.elements.len()).is_ok() {
                    for element in &array.elements {
                        self.compile_expression(element.to_expression())?;
                    }
                    let count = u16::try_from(array.elements.len()).map_err(|_| CompileError::TooManyConstants)?;
                    self.builder().emit_u16(Opcode::NewArray, count)
                } else {
                    self.builder().emit_u16(Opcode::NewArray, 0)?;
                    for element in &array.elements {
                        match element {
                            ArrayExpressionElement::SpreadElement(spread) => {
                                self.compile_expression(&spread.argument)?;
                                self.builder().emit(Opcode::ArraySpread)?;
                            }
                            ArrayExpressionElement::Elision(_) => self.builder().emit(Opcode::ArrayPushHole)?,
                            other => {
                                self.compile_expression(other.to_expression())?;
                                self.builder().emit(Opcode::ArrayPush)?;
                            }
                        }
                    }
                    Ok(())
                }
            }
            Expression::ObjectExpression(object) => self.compile_object(object),
            Expression::FunctionExpression(function) => {
                let name = function
                    .id
                    .as_ref()
                    .map(|id| self.intern_str(id.name.as_str()))
                    .or(name)
                    .unwrap_or(StaticAtom::Empty.id());
                let id = self.compile_function_node(function, name)?;
                self.emit_make_closure(id)
            }
            Expression::ArrowFunctionExpression(arrow) => {
                let id = self.compile_arrow(arrow, name.unwrap_or(StaticAtom::Empty.id()))?;
                self.emit_make_closure(id)
            }
            Expression::ParenthesizedExpression(inner) => self.compile_expression_named(&inner.expression, name),
            Expression::SequenceExpression(sequence) => {
                let last = sequence.expressions.len().saturating_sub(1);
                for (index, expr) in sequence.expressions.iter().enumerate() {
                    self.compile_expression(expr)?;
                    if index != last {
                        self.builder().emit(Opcode::Pop)?;
                    }
                }
                Ok(())
            }
            Expression::UnaryExpression(unary) => self.compile_unary(unary.operator, &unary.argument),
            Expression::UpdateExpression(update) => self.compile_update(update),
            Expression::BinaryExpression(binary) => {
                self.compile_expression(&binary.left)?;
                self.compile_expression(&binary.right)?;
                self.locate(binary.span);
                self.builder().emit(binary_opcode(binary.operator))
            }
            Expression::LogicalExpression(logical) => {
                self.compile_expression(&logical.left)?;
                let jump = match logical.operator {
                    LogicalOperator::Or => Opcode::JumpIfTrueKeep,
                    LogicalOperator::And => Opcode::JumpIfFalseKeep,
                    LogicalOperator::Coalesce => Opcode::JumpIfNotNullishKeep,
                };
                let end = self.builder().emit_jump(jump)?;
                self.compile_expression_named(&logical.right, name)?;
                self.builder().patch_jump(end)
            }
            Expression::ConditionalExpression(cond) => {
                self.compile_expression(&cond.test)?;
                let otherwise = self.builder().emit_jump(Opcode::JumpIfFalse)?;
                self.compile_expression_named(&cond.consequent, name)?;
                let end = self.builder().emit_jump(Opcode::Jump)?;
                self.builder().patch_jump(otherwise)?;
                self.compile_expression_named(&cond.alternate, name)?;
                self.builder().patch_jump(end)
            }
            Expression::AssignmentExpression(assignment) => self.compile_assignment(assignment),
            Expression::CallExpression(call) => self.compile_call(call),
            Expression::NewExpression(new) => self.compile_new(new),
            Expression::ChainExpression(chain) => self.compile_chain(chain),
            Expression::StaticMemberExpression(_)
            | Expression::ComputedMemberExpression(_)
            | Expression::PrivateFieldExpression(_) => {
                let member = expr.to_member_expression();
                match self.compile_member_target(member)? {
                    Member::Static(atom) => self.builder().emit_atom(Opcode::GetProp, atom),
                    Member::Computed => self.builder().emit(Opcode::GetElem),
                    Member::Super => self.builder().emit_u8(Opcode::SuperProp, 0),
                }
            }
            Expression::ClassExpression(class) => self.compile_class(class, name),
            Expression::AwaitExpression(await_expr) => {
                self.compile_expression(&await_expr.argument)?;
                self.builder().emit_u8(Opcode::Yield, 2)?;
                self.emit_resume_dispatch()
            }
            Expression::YieldExpression(yield_expr) => self.compile_yield(yield_expr),
            Expression::RegExpLiteral(lit) => self.compile_regexp(lit),
            Expression::BigIntLiteral(_) => Err(CompileError::unsupported("BigInt", Self::span_of(expr))),
            Expression::TaggedTemplateExpression(tagged) => self.compile_tagged_template(tagged),
            Expression::Super(_) => Err(CompileError::syntax(
                "'super' keyword unexpected here",
                Self::span_of(expr),
            )),
            Expression::ImportExpression(import) => {
                self.compile_expression(&import.source)?;
                if let Some(options) = &import.options {
                    // import attributes change nothing for a module read as source
                    self.compile_expression(options)?;
                    self.builder().emit(Opcode::Pop)?;
                }
                self.locate(import.span);
                self.builder().emit(Opcode::ImportDynamic)
            }
            Expression::ImportMeta(_) => Err(CompileError::unsupported("import.meta", Self::span_of(expr))),
            Expression::PrivateInExpression(private_in) => {
                self.emit_private_symbol(private_in.left.name.as_str(), Self::span_of(&private_in.left))?;
                self.compile_expression(&private_in.right)?;
                self.locate(private_in.span);
                self.builder().emit(Opcode::In)
            }
            // a JSX dialect lowers elements to `JSX_FACTORY` calls before compilation
            Expression::JSXElement(_) | Expression::JSXFragment(_) => {
                Err(CompileError::unsupported("JSX", Self::span_of(expr)))
            }
            Expression::V8IntrinsicExpression(_) => {
                Err(CompileError::unsupported("V8 intrinsics", Self::span_of(expr)))
            }
            // the TypeScript transform unwraps these before compilation
            Expression::TSAsExpression(_)
            | Expression::TSSatisfiesExpression(_)
            | Expression::TSTypeAssertion(_)
            | Expression::TSNonNullExpression(_)
            | Expression::TSInstantiationExpression(_) => {
                Err(CompileError::internal("TypeScript syntax survived the transform"))
            }
        }
    }

    /// Reads `this`: `undefined` in module code, the receiver slot otherwise,
    /// checked for the dead zone in a derived constructor.
    pub(super) fn emit_this(&mut self) -> Result<(), CompileError> {
        let derived = self.in_derived_constructor();
        let this_atom = self.intern_str("this");
        let this_atom = self.builder().atom_operand(this_atom)?;
        match self.resolve_this()? {
            None => self.builder().emit(Opcode::LoadUndefined),
            Some(Place::Local(slot)) if derived => {
                self.builder().emit_u16_u16(Opcode::LoadLocalChecked, slot, this_atom)
            }
            Some(Place::Cell(slot)) if derived => self.builder().emit_u16_u16(Opcode::LoadCellChecked, slot, this_atom),
            Some(Place::Local(slot)) => self.builder().emit_u16(Opcode::LoadLocal, slot),
            Some(Place::Cell(slot)) => self.builder().emit_u16(Opcode::LoadCell, slot),
            Some(Place::Script(_) | Place::Global) => Err(CompileError::internal("this resolved to a global")),
        }
    }

    /// Reads a variable: a binding, an implicit `arguments`, or a global.
    fn compile_identifier(&mut self, ident: &'c IdentifierReference<'c>) -> Result<(), CompileError> {
        if let Some(symbol) = self.reference_symbol(ident) {
            let resolved = self.resolve_symbol(symbol)?;
            return self.emit_load(resolved);
        }
        match ident.name.as_str() {
            "undefined" => self.builder().emit(Opcode::LoadUndefined),
            // the names the JSX lowering produces
            JSX_FACTORY => self.builder().emit_u8(Opcode::LoadIntrinsic, Intrinsic::Jsx as u8),
            JSX_FRAGMENT => self.builder().emit_u8(Opcode::LoadIntrinsic, Intrinsic::Fragment as u8),
            "arguments" => match self.resolve_arguments()? {
                Some(Place::Local(slot)) => self.builder().emit_u16(Opcode::LoadLocal, slot),
                Some(Place::Cell(slot)) => self.builder().emit_u16(Opcode::LoadCell, slot),
                Some(Place::Script(_) | Place::Global) => Err(CompileError::internal("arguments resolved to a global")),
                None => self.emit_global_load(ident, false),
            },
            _ => self.emit_global_load(ident, false),
        }
    }

    /// Reads an unbound name: an earlier feed's binding or a `globalThis`
    /// property, which `typeof` tolerates missing.
    fn emit_global_load(&mut self, ident: &IdentifierReference<'c>, tolerant: bool) -> Result<(), CompileError> {
        let resolved = self.resolve_unbound(ident.name.as_str());
        match resolved.place {
            Place::Global if tolerant => self.builder().emit_atom(Opcode::LoadGlobalTypeof, resolved.name),
            _ => self.emit_load(resolved),
        }
    }

    /// Whether an identifier names nothing declared in this feed or an
    /// earlier one: a `globalThis` property, or something the host provides.
    fn is_unbound_global(&mut self, ident: &IdentifierReference<'c>) -> bool {
        self.reference_symbol(ident).is_none()
            && matches!(self.resolve_unbound(ident.name.as_str()).place, Place::Global)
    }

    /// The binding a reference reads; `None` for a global, including a name
    /// TypeScript `declare`s, which describes a value the host provides.
    pub(super) fn reference_symbol(&self, ident: &IdentifierReference<'c>) -> Option<SymbolId> {
        let scoping = self.scoping();
        let symbol = scoping.get_reference(ident.reference_id.get()?).symbol_id()?;
        (!scoping.symbol_flags(symbol).contains(SymbolFlags::Ambient)).then_some(symbol)
    }

    /// Resolves an identifier used as an assignment target.
    pub(super) fn resolve_reference(&mut self, ident: &IdentifierReference<'c>) -> Result<Resolved, CompileError> {
        match self.reference_symbol(ident) {
            Some(symbol) => self.resolve_symbol(symbol),
            None => Ok(self.resolve_unbound(ident.name.as_str())),
        }
    }

    // === Functions ===

    /// Compiles a function declaration or expression.
    pub(super) fn compile_function_node(
        &mut self,
        function: &'c Function<'c>,
        name: AtomId,
    ) -> Result<FunctionId, CompileError> {
        self.compile_function_as(function, name, FunctionKind::Normal)
    }

    /// Compiles a function with an explicit kind: a method, getter, setter or
    /// class constructor.
    pub(super) fn compile_function_as(
        &mut self,
        function: &'c Function<'c>,
        name: AtomId,
        kind: FunctionKind,
    ) -> Result<FunctionId, CompileError> {
        if function.r#async && function.generator {
            return Err(CompileError::unsupported("async generators", Self::span_of(function)));
        }
        let kind = if function.generator {
            FunctionKind::Generator {
                method: kind == FunctionKind::Method,
            }
        } else if function.r#async {
            FunctionKind::Async {
                arrow: false,
                method: kind == FunctionKind::Method,
            }
        } else {
            kind
        };
        // overload signatures and `declare` functions have no body; the TypeScript transform removes them
        let body = function
            .body
            .as_ref()
            .ok_or_else(|| CompileError::internal("TypeScript syntax survived the transform"))?;
        let scope = scope_of(&function.scope_id)?;
        let self_symbol = match (function.is_expression(), &function.id) {
            (true, Some(id)) => Some(symbol_of(id)?),
            _ => None,
        };
        self.compile_function(FunctionSpec {
            kind,
            scope,
            name,
            span: function.span,
            params: &function.params,
            body: FunctionBody::Block(&body.statements),
            self_symbol,
        })
    }

    fn compile_arrow(
        &mut self,
        arrow: &'c ArrowFunctionExpression<'c>,
        name: AtomId,
    ) -> Result<FunctionId, CompileError> {
        let kind = if arrow.r#async {
            FunctionKind::Async {
                arrow: true,
                method: false,
            }
        } else {
            FunctionKind::Arrow
        };
        let scope = scope_of(&arrow.scope_id)?;
        let body = match &arrow.body {
            ArrowFunctionBody::FunctionBody(body) => FunctionBody::Block(&body.statements),
            other => FunctionBody::Expression(other.to_expression()),
        };
        self.compile_function(FunctionSpec {
            kind,
            scope,
            name,
            span: arrow.span,
            params: &arrow.params,
            body,
            self_symbol: None,
        })
    }

    // === Members and calls ===

    /// Pushes a member expression's object (and computed key).
    pub(super) fn compile_member_target(&mut self, member: &'c MemberExpression<'c>) -> Result<Member, CompileError> {
        if matches!(member.object(), Expression::Super(_)) {
            self.compile_member_object(member.object())?;
            match member {
                MemberExpression::StaticMemberExpression(member) => {
                    let atom = self.intern_str(member.property.name.as_str());
                    self.emit_atom(atom)?;
                }
                MemberExpression::ComputedMemberExpression(member) => self.compile_expression(&member.expression)?,
                MemberExpression::PrivateFieldExpression(member) => {
                    return Err(CompileError::syntax(
                        "Unexpected private field",
                        Self::span_of(&member.field),
                    ));
                }
            }
            self.emit_this()?;
            self.locate(member.span());
            return Ok(Member::Super);
        }
        match member {
            MemberExpression::StaticMemberExpression(member) => {
                self.compile_member_object(&member.object)?;
                self.emit_optional_link(member.optional, 1)?;
                self.locate(member.span);
                let atom = self.intern_str(member.property.name.as_str());
                Ok(Member::Static(atom))
            }
            MemberExpression::ComputedMemberExpression(member) => {
                self.compile_member_object(&member.object)?;
                self.emit_optional_link(member.optional, 1)?;
                self.compile_expression(&member.expression)?;
                self.locate(member.span);
                Ok(Member::Computed)
            }
            MemberExpression::PrivateFieldExpression(member) => {
                // the private name's symbol is the key; the VM's element opcodes give it private semantics
                self.compile_member_object(&member.object)?;
                self.emit_optional_link(member.optional, 1)?;
                self.emit_private_symbol(member.field.name.as_str(), Self::span_of(&member.field))?;
                self.locate(member.span);
                Ok(Member::Computed)
            }
        }
    }

    /// The object of a member expression; `super.x` reads from the home
    /// object's prototype.
    fn compile_member_object(&mut self, object: &'c Expression<'c>) -> Result<(), CompileError> {
        if let Expression::Super(_) = object {
            if !self.in_method() {
                return Err(CompileError::syntax(
                    "'super' keyword unexpected here",
                    Self::span_of(object),
                ));
            }
            return self.builder().emit(Opcode::LoadSuperBase);
        }
        self.compile_expression(object)
    }

    /// `callee this args… Call n`, with the receiver of a method call.
    fn compile_call(&mut self, call: &'c CallExpression<'c>) -> Result<(), CompileError> {
        if self.is_jsx_factory_call(call) {
            // a lowered element: `JsxElement` calls a component from bytecode
            for argument in &call.arguments {
                self.compile_expression(argument.to_expression())?;
            }
            self.locate(call.span);
            let children = u8::try_from(call.arguments.len() - 2).expect("checked by is_jsx_factory_call");
            return self.builder().emit_u8(Opcode::JsxElement, children);
        }
        if matches!(call.callee.without_parentheses(), Expression::Super(_)) {
            return self.compile_super_call(call);
        }
        self.compile_callee(&call.callee, call.optional)?;
        self.locate(call.span);
        let callee = self.callee_text(&call.callee);
        if has_spread(&call.arguments) {
            self.compile_spread_arguments(&call.arguments)?;
            self.builder().set_callee(callee);
            self.builder().emit(Opcode::CallSpread)
        } else {
            let count = self.compile_arguments(&call.arguments)?;
            self.builder().set_callee(callee);
            self.builder().emit_u8(Opcode::Call, count)
        }
    }

    /// Pushes `callee this` for a call, with the receiver of a method call.
    fn compile_callee(&mut self, callee: &'c Expression<'c>, optional: bool) -> Result<(), CompileError> {
        // `(o.f)()` still calls with `o` as `this`
        match callee.without_parentheses() {
            callee @ (Expression::StaticMemberExpression(_)
            | Expression::ComputedMemberExpression(_)
            | Expression::PrivateFieldExpression(_)) => {
                let member = callee.to_member_expression();
                let on_super = matches!(member.object(), Expression::Super(_));
                let member_kind = self.compile_member_target(member)?;
                match member_kind {
                    Member::Static(atom) => self.builder().emit_atom(Opcode::GetPropKeep, atom)?,
                    Member::Computed => self.builder().emit(Opcode::GetElemKeep)?,
                    Member::Super => self.builder().emit_u8(Opcode::SuperProp, 0)?,
                }
                // `o.m?.()` tests the method, above the operands kept for the call
                let kept = match member_kind {
                    Member::Super => 1,
                    Member::Static(_) => 2,
                    Member::Computed => 3,
                };
                self.emit_optional_link(optional, kept)?;
                if on_super {
                    // `super.m(...)` runs with the current `this`
                    self.emit_this()?;
                } else if matches!(member_kind, Member::Computed) {
                    // `obj key fn` → `fn obj key` → `fn obj`
                    self.builder().emit(Opcode::Rot3)?;
                    self.builder().emit(Opcode::Pop)?;
                } else {
                    // `obj fn` → `fn obj`
                    self.builder().emit(Opcode::Swap)?;
                }
            }
            Expression::Super(_) => unreachable!("super calls compile separately"),
            Expression::Identifier(ident) if ident.name.as_str() == JSX_FACTORY && self.is_unbound_global(ident) => {
                // a lowered JSX element: the realm's `jsx`, whatever `jsx` the script declares
                self.builder().emit_u8(Opcode::LoadIntrinsic, Intrinsic::Jsx as u8)?;
                self.emit_optional_link(optional, 1)?;
                self.builder().emit(Opcode::LoadUndefined)?;
            }
            Expression::Identifier(ident) if self.is_unbound_global(ident) => {
                // an undeclared name that is called becomes a host function
                let resolved = self.resolve_unbound(ident.name.as_str());
                self.builder().emit_atom(Opcode::LoadGlobalCallable, resolved.name)?;
                self.emit_optional_link(optional, 1)?;
                self.builder().emit(Opcode::LoadUndefined)?;
            }
            callee => {
                self.compile_expression(callee)?;
                self.emit_optional_link(optional, 1)?;
                self.builder().emit(Opcode::LoadUndefined)?;
            }
        }
        Ok(())
    }

    /// `tag`a${x}b``: calls `tag(strings, x)`, where `strings` is a frozen
    /// array of the cooked parts with their raw text as `strings.raw`.
    fn compile_tagged_template(&mut self, tagged: &'c TaggedTemplateExpression<'c>) -> Result<(), CompileError> {
        let span = Self::span_of(tagged);
        let quasis = &tagged.quasi.quasis;
        let parts = u16::try_from(quasis.len()).map_err(|_| CompileError::unsupported("a template this long", span))?;
        let count = u8::try_from(tagged.quasi.expressions.len() + 1)
            .ok()
            .filter(|count| *count < u8::MAX)
            .ok_or_else(|| CompileError::unsupported("more than 253 template substitutions", span))?;
        self.compile_callee(&tagged.tag, false)?;
        self.builder()
            .emit_u8(Opcode::LoadIntrinsic, Intrinsic::TemplateObject as u8)?;
        self.builder().emit(Opcode::LoadUndefined)?;
        for quasi in quasis {
            match quasi.value.cooked {
                Some(cooked) => {
                    let atom = self.intern_units(cooked.encode_utf16());
                    self.emit_atom(atom)?;
                }
                // an invalid escape is allowed in a tagged template and cooks to `undefined`
                None => self.builder().emit(Opcode::LoadUndefined)?,
            }
        }
        self.builder().emit_u16(Opcode::NewArray, parts)?;
        for quasi in quasis {
            let atom = self.intern_units(quasi.value.raw.encode_utf16());
            self.emit_atom(atom)?;
        }
        self.builder().emit_u16(Opcode::NewArray, parts)?;
        // the site: the feed and the template's offset in it
        #[expect(clippy::cast_precision_loss, reason = "exact below 2^53, ~2 million feeds")]
        let site = (u64::from(self.feed) << 32 | u64::from(tagged.span.start)) as f64;
        self.emit_number(site)?;
        self.builder().emit_u8(Opcode::Call, 3)?;
        for expr in &tagged.quasi.expressions {
            self.compile_expression(expr)?;
        }
        self.locate(tagged.span);
        let callee = self.callee_text(&tagged.tag);
        self.builder().set_callee(callee);
        self.builder().emit_u8(Opcode::Call, count)
    }

    /// Whether a call is the JSX lowering's `__monty_jsx(type, props, ...children)`
    /// in the shape `Opcode::JsxElement` takes; other shapes call the intrinsic.
    fn is_jsx_factory_call(&mut self, call: &CallExpression<'c>) -> bool {
        let Expression::Identifier(ident) = &call.callee else {
            return false;
        };
        ident.name.as_str() == JSX_FACTORY
            && !call.optional
            && !has_spread(&call.arguments)
            && (2..=257).contains(&call.arguments.len())
            && self.is_unbound_global(ident)
    }

    /// `super(...)` in a derived constructor: constructs the parent and
    /// initializes `this`.
    fn compile_super_call(&mut self, call: &'c CallExpression<'c>) -> Result<(), CompileError> {
        let direct = self
            .funcs
            .last()
            .is_some_and(|state| state.kind.is_derived_constructor());
        if !self.in_derived_constructor() {
            return Err(CompileError::syntax(
                "'super' keyword unexpected here",
                Self::span_of(call),
            ));
        }
        if !direct {
            return Err(CompileError::unsupported(
                "super() inside an arrow function",
                Self::span_of(call),
            ));
        }
        self.locate(call.span);
        if has_spread(&call.arguments) {
            self.compile_spread_arguments(&call.arguments)?;
            self.builder().emit(Opcode::SuperCallSpread)
        } else {
            let count = self.compile_arguments(&call.arguments)?;
            self.builder().emit_u8(Opcode::SuperCall, count)
        }
    }

    fn compile_new(&mut self, new: &'c NewExpression<'c>) -> Result<(), CompileError> {
        self.compile_expression(&new.callee)?;
        self.locate(new.span);
        let callee = self.callee_text(&new.callee);
        if has_spread(&new.arguments) {
            self.compile_spread_arguments(&new.arguments)?;
            self.builder().set_callee(callee);
            self.builder().emit(Opcode::NewSpread)
        } else {
            let count = self.compile_arguments(&new.arguments)?;
            self.builder().set_callee(callee);
            self.builder().emit_u8(Opcode::New, count)
        }
    }

    /// How V8 names a callee in `x is not a function`: identifiers and member
    /// chains by their text, literals re-rendered, anything else as
    /// `(intermediate value)`.
    pub(super) fn callee_text(&mut self, callee: &Expression<'c>) -> AtomId {
        let text = render_callee(callee);
        self.intern_str(&text)
    }

    /// Pushes plain arguments, returning their count.
    fn compile_arguments(&mut self, arguments: &'c [Argument<'c>]) -> Result<u8, CompileError> {
        let count = u8::try_from(arguments.len())
            .map_err(|_| CompileError::syntax("too many arguments (at most 255)", (0, 0)))?;
        for argument in arguments {
            self.compile_expression(argument.to_expression())?;
        }
        Ok(count)
    }

    /// Pushes arguments containing a spread as one array.
    fn compile_spread_arguments(&mut self, arguments: &'c [Argument<'c>]) -> Result<(), CompileError> {
        self.builder().emit_u16(Opcode::NewArray, 0)?;
        for argument in arguments {
            match argument {
                Argument::SpreadElement(spread) => {
                    self.compile_expression(&spread.argument)?;
                    self.builder().emit(Opcode::ArraySpread)?;
                }
                other => {
                    self.compile_expression(other.to_expression())?;
                    self.builder().emit(Opcode::ArrayPush)?;
                }
            }
        }
        Ok(())
    }

    /// An optional chain: `a?.b.c` short-circuits to `undefined` the moment a
    /// link's object is nullish.
    fn compile_chain(&mut self, chain: &'c ChainExpression<'c>) -> Result<(), CompileError> {
        self.func().chains.push(Vec::new());
        let result = match &chain.expression {
            ChainElement::CallExpression(call) => self.compile_call(call),
            ChainElement::TSNonNullExpression(_) => {
                Err(CompileError::internal("TypeScript syntax survived the transform"))
            }
            member => {
                let member = member.to_member_expression();
                match self.compile_member_target(member)? {
                    Member::Static(atom) => self.builder().emit_atom(Opcode::GetProp, atom),
                    Member::Computed => self.builder().emit(Opcode::GetElem),
                    Member::Super => self.builder().emit_u8(Opcode::SuperProp, 0),
                }
            }
        };
        let exits = self.func().chains.pop().expect("chain pushed above");
        result?;
        self.finish_chain(exits, Opcode::LoadUndefined)
    }

    /// Deletes a member: `true` unless the property is non-configurable.
    fn compile_delete(&mut self, member: &'c MemberExpression<'c>) -> Result<(), CompileError> {
        match self.compile_member_target(member)? {
            Member::Static(atom) => self.builder().emit_atom(Opcode::DeleteProp, atom),
            Member::Computed => self.builder().emit(Opcode::DeleteElem),
            Member::Super => self.builder().emit_u8(Opcode::SuperProp, super_prop::DELETE),
        }
    }

    /// Ends an optional chain: each short-circuit exit drops what it kept and
    /// pushes `short`'s value (`undefined`, or `true` for `delete`).
    fn finish_chain(&mut self, exits: Vec<(JumpLabel, u16)>, short: Opcode) -> Result<(), CompileError> {
        if exits.is_empty() {
            return Ok(());
        }
        let done = self.builder().emit_jump(Opcode::Jump)?;
        // group the exits by how much they leave on the stack
        let mut pops: Vec<u16> = exits.iter().map(|(_, pops)| *pops).collect();
        pops.sort_unstable();
        pops.dedup();
        let mut exits = exits;
        let mut to_done = vec![done];
        for count in pops {
            let (here, rest): (Vec<_>, Vec<_>) = exits.into_iter().partition(|(_, p)| *p == count);
            exits = rest;
            for (label, _) in here {
                self.builder().patch_jump(label)?;
            }
            for _ in 0..count {
                self.builder().emit(Opcode::Pop)?;
            }
            self.builder().emit(short)?;
            to_done.push(self.builder().emit_jump(Opcode::Jump)?);
        }
        for label in to_done {
            self.builder().patch_jump(label)?;
        }
        Ok(())
    }

    /// Emits the nullish check of an optional link, leaving `pops` operands
    /// for the chain's exit to discard.
    fn emit_optional_link(&mut self, optional: bool, pops: u16) -> Result<(), CompileError> {
        if !optional {
            return Ok(());
        }
        let label = self.builder().emit_jump(Opcode::JumpIfNullishKeep)?;
        self.func()
            .chains
            .last_mut()
            .ok_or(CompileError::internal("optional link outside a chain"))?
            .push((label, pops));
        Ok(())
    }

    // === Assignment ===

    fn compile_assignment(&mut self, assignment: &'c AssignmentExpression<'c>) -> Result<(), CompileError> {
        let name = match &assignment.left {
            AssignmentTarget::AssignmentTargetIdentifier(ident) => Some(self.intern_str(ident.name.as_str())),
            _ => None,
        };
        match &assignment.left {
            AssignmentTarget::AssignmentTargetIdentifier(ident) => {
                let resolved = self.resolve_reference(ident)?;
                match assignment.operator {
                    AssignmentOperator::Assign => {
                        self.compile_expression_named(&assignment.right, name)?;
                    }
                    AssignmentOperator::LogicalOr
                    | AssignmentOperator::LogicalAnd
                    | AssignmentOperator::LogicalNullish => {
                        self.emit_load(resolved)?;
                        let end = self.builder().emit_jump(logical_assignment_jump(assignment.operator))?;
                        self.compile_expression_named(&assignment.right, name)?;
                        self.builder().emit(Opcode::Dup)?;
                        self.locate(assignment.span);
                        self.emit_store(resolved)?;
                        return self.builder().patch_jump(end);
                    }
                    operator => {
                        self.emit_load(resolved)?;
                        self.compile_expression(&assignment.right)?;
                        self.locate(assignment.span);
                        self.builder().emit(compound_opcode(operator))?;
                    }
                }
                self.builder().emit(Opcode::Dup)?;
                self.locate(assignment.span);
                self.emit_store(resolved)
            }
            AssignmentTarget::StaticMemberExpression(_)
            | AssignmentTarget::ComputedMemberExpression(_)
            | AssignmentTarget::PrivateFieldExpression(_) => {
                let member = assignment.left.to_member_expression();
                let target = self.compile_member_target(member)?;
                let (get_keep, set) = match target {
                    Member::Static(_) => (Opcode::GetPropKeep, Opcode::SetProp),
                    Member::Computed => (Opcode::GetElemKeep, Opcode::SetElem),
                    Member::Super => (Opcode::SuperProp, Opcode::SuperProp),
                };
                let (atom, get_flags, set_flags) = match target {
                    Member::Static(atom) => (atom, 0, 0),
                    Member::Computed => (StaticAtom::Empty.id(), 0, 0),
                    Member::Super => (StaticAtom::Empty.id(), super_prop::KEEP, super_prop::SET),
                };
                // `obj [key]` on the stack
                match assignment.operator {
                    AssignmentOperator::Assign => {
                        self.compile_expression(&assignment.right)?;
                    }
                    AssignmentOperator::LogicalOr
                    | AssignmentOperator::LogicalAnd
                    | AssignmentOperator::LogicalNullish => {
                        self.emit_member_op(get_keep, atom, get_flags)?;
                        // `obj [key] value`: keep the value and jump, or drop it and assign
                        let short = self.builder().emit_jump(logical_assignment_jump(assignment.operator))?;
                        self.compile_expression(&assignment.right)?;
                        self.locate(assignment.span);
                        self.emit_member_op(set, atom, set_flags)?;
                        let done = self.builder().emit_jump(Opcode::Jump)?;
                        self.builder().patch_jump(short)?;
                        // drop the object (and key) under the kept value
                        match target {
                            Member::Computed => {
                                // `obj key value` → `value obj key`
                                self.builder().emit(Opcode::Rot3)?;
                                self.builder().emit(Opcode::Pop)?;
                            }
                            Member::Super => {
                                // `base key this value` → `value base key this`
                                self.builder().emit(Opcode::Rot4)?;
                                self.builder().emit(Opcode::Pop)?;
                                self.builder().emit(Opcode::Pop)?;
                            }
                            Member::Static(_) => self.builder().emit(Opcode::Swap)?,
                        }
                        self.builder().emit(Opcode::Pop)?;
                        return self.builder().patch_jump(done);
                    }
                    operator => {
                        self.emit_member_op(get_keep, atom, get_flags)?;
                        self.compile_expression(&assignment.right)?;
                        self.locate(assignment.span);
                        self.builder().emit(compound_opcode(operator))?;
                    }
                }
                self.locate(assignment.span);
                self.emit_member_op(set, atom, set_flags)
            }
            AssignmentTarget::ArrayAssignmentTarget(_) | AssignmentTarget::ObjectAssignmentTarget(_) => {
                if assignment.operator != AssignmentOperator::Assign {
                    return Err(CompileError::syntax(
                        "Invalid left-hand side in assignment",
                        Self::span_of(&assignment.left),
                    ));
                }
                self.compile_expression(&assignment.right)?;
                self.builder().emit(Opcode::Dup)?;
                self.bind_target(&assignment.left)
            }
            AssignmentTarget::TSAsExpression(_)
            | AssignmentTarget::TSSatisfiesExpression(_)
            | AssignmentTarget::TSNonNullExpression(_)
            | AssignmentTarget::TSTypeAssertion(_) => Err(CompileError::unsupported(
                "TypeScript syntax",
                Self::span_of(&assignment.left),
            )),
        }
    }

    /// Emits a property opcode with its operand: the atom of a named
    /// property, or the flags of [`Opcode::SuperProp`].
    fn emit_member_op(&mut self, op: Opcode, atom: AtomId, flags: u8) -> Result<(), CompileError> {
        match op {
            Opcode::GetPropKeep | Opcode::SetProp | Opcode::GetProp | Opcode::DeleteProp => {
                self.builder().emit_atom(op, atom)
            }
            Opcode::SuperProp => self.builder().emit_u8(op, flags),
            _ => self.builder().emit(op),
        }
    }

    /// `++x`, `x--`, `obj.p++`, …
    fn compile_update(&mut self, update: &'c UpdateExpression<'c>) -> Result<(), CompileError> {
        let delta: i8 = match update.operator {
            UpdateOperator::Increment => 1,
            UpdateOperator::Decrement => -1,
        };
        match &update.argument {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(ident) => {
                let resolved = self.resolve_reference(ident)?;
                self.emit_load(resolved)?;
                if update.prefix {
                    self.builder().emit_i8(Opcode::IncDec, delta)?;
                    self.builder().emit(Opcode::Dup)?;
                } else {
                    self.builder().emit(Opcode::Plus)?;
                    self.builder().emit(Opcode::Dup)?;
                    self.builder().emit_i8(Opcode::IncDec, delta)?;
                }
                self.locate(update.span);
                self.emit_store(resolved)
            }
            SimpleAssignmentTarget::StaticMemberExpression(_)
            | SimpleAssignmentTarget::ComputedMemberExpression(_)
            | SimpleAssignmentTarget::PrivateFieldExpression(_) => {
                let member = update.argument.to_member_expression();
                let target = self.compile_member_target(member)?;
                if matches!(target, Member::Super) {
                    // `base key this old` → the new value, or the old one with `UNDER`
                    self.builder().emit_u8(Opcode::SuperProp, super_prop::KEEP)?;
                    let flags = if update.prefix {
                        self.builder().emit_i8(Opcode::IncDec, delta)?;
                        super_prop::SET
                    } else {
                        self.builder().emit(Opcode::Plus)?;
                        self.builder().emit(Opcode::Dup)?;
                        self.builder().emit_i8(Opcode::IncDec, delta)?;
                        super_prop::SET | super_prop::UNDER
                    };
                    self.locate(update.span);
                    return self.builder().emit_u8(Opcode::SuperProp, flags);
                }
                let (get_keep, set, rot, atom) = match target {
                    Member::Static(atom) => (Opcode::GetPropKeep, Opcode::SetProp, Opcode::Rot3, atom),
                    Member::Computed | Member::Super => (
                        Opcode::GetElemKeep,
                        Opcode::SetElem,
                        Opcode::Rot4,
                        StaticAtom::Empty.id(),
                    ),
                };
                self.emit_member_op(get_keep, atom, 0)?;
                // `obj [key] value` → `result obj [key] new`
                if update.prefix {
                    self.builder().emit_i8(Opcode::IncDec, delta)?;
                    self.builder().emit(Opcode::Dup)?;
                    self.builder().emit(rot)?;
                } else {
                    self.builder().emit(Opcode::Plus)?;
                    self.builder().emit(Opcode::Dup)?;
                    self.builder().emit(rot)?;
                    self.builder().emit_i8(Opcode::IncDec, delta)?;
                }
                self.locate(update.span);
                self.emit_member_op(set, atom, 0)?;
                self.builder().emit(Opcode::Pop)
            }
            SimpleAssignmentTarget::TSAsExpression(_)
            | SimpleAssignmentTarget::TSSatisfiesExpression(_)
            | SimpleAssignmentTarget::TSNonNullExpression(_)
            | SimpleAssignmentTarget::TSTypeAssertion(_) => Err(CompileError::unsupported(
                "TypeScript syntax",
                Self::span_of(&update.argument),
            )),
        }
    }

    // === Operators ===

    fn compile_unary(&mut self, operator: UnaryOperator, argument: &'c Expression<'c>) -> Result<(), CompileError> {
        match operator {
            UnaryOperator::Typeof => {
                if let Expression::Identifier(ident) = argument
                    && self.reference_symbol(ident).is_none()
                    && !matches!(ident.name.as_str(), "undefined" | "arguments")
                {
                    self.emit_global_load(ident, true)?;
                } else {
                    self.compile_expression(argument)?;
                }
                self.builder().emit(Opcode::TypeOf)
            }
            UnaryOperator::Void => {
                self.compile_expression(argument)?;
                self.builder().emit(Opcode::Pop)?;
                self.builder().emit(Opcode::LoadUndefined)
            }
            UnaryOperator::Delete => match argument.without_parentheses() {
                argument @ (Expression::StaticMemberExpression(_)
                | Expression::ComputedMemberExpression(_)
                | Expression::PrivateFieldExpression(_)) => self.compile_delete(argument.to_member_expression()),
                Expression::ChainExpression(chain) if chain.expression.is_member_expression() => {
                    // `delete o?.p` is `true` when `o` is nullish
                    self.func().chains.push(Vec::new());
                    let result = self.compile_delete(chain.expression.to_member_expression());
                    let exits = self.func().chains.pop().expect("chain pushed above");
                    result?;
                    self.finish_chain(exits, Opcode::LoadTrue)
                }
                other => {
                    // deleting anything but a property evaluates it and yields `true`
                    self.compile_expression(other)?;
                    self.builder().emit(Opcode::Pop)?;
                    self.builder().emit(Opcode::LoadTrue)
                }
            },
            UnaryOperator::UnaryPlus
            | UnaryOperator::UnaryNegation
            | UnaryOperator::LogicalNot
            | UnaryOperator::BitwiseNot => {
                self.compile_expression(argument)?;
                let op = match operator {
                    UnaryOperator::UnaryPlus => Opcode::Plus,
                    UnaryOperator::UnaryNegation => Opcode::Neg,
                    UnaryOperator::LogicalNot => Opcode::Not,
                    _ => Opcode::BitNot,
                };
                self.builder().emit(op)
            }
        }
    }

    // === Literals ===

    fn compile_template(&mut self, template: &'c TemplateLiteral<'c>) -> Result<(), CompileError> {
        let mut pending: u8 = 0;
        let mut pushed_any = false;
        for (index, quasi) in template.quasis.iter().enumerate() {
            let cooked = quasi.value.cooked.ok_or_else(|| {
                CompileError::syntax("invalid escape sequence in template literal", Self::span_of(quasi))
            })?;
            if cooked.len_utf16() > 0 {
                let atom = self.intern_units(cooked.encode_utf16());
                self.emit_atom(atom)?;
                pending = self.bump_template(pending)?;
                pushed_any = true;
            }
            if let Some(expr) = template.expressions.get(index) {
                self.compile_expression(expr)?;
                pending = self.bump_template(pending)?;
                pushed_any = true;
            }
        }
        if !pushed_any {
            return self.emit_atom(StaticAtom::Empty.id());
        }
        self.builder().emit_u8(Opcode::TemplateConcat, pending)
    }

    /// Counts a pushed template piece, folding the pieces so far when the
    /// operand would overflow (concatenation is associative).
    fn bump_template(&mut self, pending: u8) -> Result<u8, CompileError> {
        if pending == u8::MAX {
            // the pieces after the first fold into one, leaving two
            self.builder().emit_u8(Opcode::TemplateConcat, u8::MAX)?;
            Ok(2)
        } else {
            Ok(pending + 1)
        }
    }

    /// A regular expression literal: validated here so an invalid pattern is
    /// the early `SyntaxError` it is in Node, then built afresh on every
    /// evaluation (each evaluation of a literal is a new object).
    fn compile_regexp(&mut self, lit: &'c RegExpLiteral<'c>) -> Result<(), CompileError> {
        let pattern = lit.regex.pattern.text.as_str();
        let flags: String = [
            (RegExpFlags::D, 'd'),
            (RegExpFlags::G, 'g'),
            (RegExpFlags::I, 'i'),
            (RegExpFlags::M, 'm'),
            (RegExpFlags::S, 's'),
            (RegExpFlags::U, 'u'),
            (RegExpFlags::V, 'v'),
            (RegExpFlags::Y, 'y'),
        ]
        .into_iter()
        .filter(|(flag, _)| lit.regex.flags.contains(*flag))
        .map(|(_, letter)| letter)
        .collect();
        let pattern_units: Vec<u16> = pattern.encode_utf16().collect();
        let flag_units: Vec<u16> = flags.encode_utf16().collect();
        if let Err(error) = oxide_regexp::compile(&pattern_units, &flag_units) {
            let message = regexp_error_message(pattern, &flags, &error);
            return Err(CompileError::syntax(message, (lit.span.start, lit.span.end)));
        }
        let pattern = self.intern_units(pattern_units.into_iter());
        let pattern = self.builder().atom_operand(pattern)?;
        let flags = self.intern_str(&flags);
        let flags = self.builder().atom_operand(flags)?;
        self.builder().emit_u16_u16(Opcode::MakeRegExp, pattern, flags)
    }

    /// `yield value`: suspends with the value, then dispatches on how the
    /// generator was resumed. `yield* iterable` loops a [`Opcode::DelegateStep`]
    /// that forwards each resumption to the inner iterator and yields its
    /// results unwrapped. (`await` is the same suspension with operand 2.)
    fn compile_yield(&mut self, yield_expr: &'c YieldExpression<'c>) -> Result<(), CompileError> {
        match &yield_expr.argument {
            Some(argument) => self.compile_expression(argument)?,
            None => self.builder().emit(Opcode::LoadUndefined)?,
        }
        if yield_expr.delegate {
            self.builder().emit_atom(Opcode::GetIterator, StaticAtom::Empty.id())?;
            self.builder().emit(Opcode::LoadUndefined)?;
            self.builder().emit_i8(Opcode::LoadInt, 0)?;
            let top = self.builder().target()?;
            let done = self.builder().emit_jump(Opcode::DelegateStep)?;
            self.builder().emit_u8(Opcode::Yield, 1)?;
            self.builder().emit_jump_to(Opcode::Jump, top)?;
            self.builder().patch_jump(done)?;
        } else {
            self.builder().emit_u8(Opcode::Yield, 0)?;
        }
        self.emit_resume_dispatch()
    }

    /// After a suspension point (`sent mode` on the stack): continue with
    /// `sent` on `next`, or run the enclosing `finally` blocks and return it
    /// on `return` (`throw` is raised by the instruction itself).
    pub(super) fn emit_resume_dispatch(&mut self) -> Result<(), CompileError> {
        let next = self.builder().emit_jump(Opcode::ResumeGenerator)?;
        self.emit_return()?;
        self.builder().patch_jump(next)
    }

    fn compile_object(&mut self, object: &'c ObjectExpression<'c>) -> Result<(), CompileError> {
        self.builder().emit(Opcode::NewObject)?;
        for property in &object.properties {
            match property {
                ObjectPropertyKind::SpreadProperty(spread) => {
                    self.compile_expression(&spread.argument)?;
                    self.builder().emit(Opcode::CopyDataProperties)?;
                }
                ObjectPropertyKind::ObjectProperty(property) => {
                    self.locate(property.span);
                    let proto_key = match &property.key {
                        PropertyKey::StaticIdentifier(id) => id.name.as_str() == "__proto__",
                        PropertyKey::StringLiteral(lit) => lit.value.as_str() == Some("__proto__"),
                        _ => false,
                    };
                    let is_proto = proto_key
                        && !property.computed
                        && !property.method
                        && !property.shorthand
                        && property.kind == PropertyKind::Init;
                    if is_proto {
                        self.compile_expression(&property.value)?;
                        self.builder().emit(Opcode::SetPrototype)?;
                        continue;
                    }
                    let key = self.literal_key(&property.key, property.computed)?;
                    match property.kind {
                        PropertyKind::Init if property.method => {
                            let function = method_function(&property.value)?;
                            let name = key.name_hint();
                            let id = self.compile_function_as(function, name, FunctionKind::Method)?;
                            self.emit_method(id)?;
                            match key {
                                LiteralKey::Static(atom) => self.builder().emit_atom(Opcode::DefineOwn, atom)?,
                                LiteralKey::Index(index) => {
                                    self.emit_number(f64::from(index))?;
                                    self.builder().emit(Opcode::Swap)?;
                                    self.builder().emit(Opcode::DefineOwnElem)?;
                                }
                                LiteralKey::Computed(expr) => {
                                    self.compile_expression(expr)?;
                                    self.builder().emit(Opcode::Swap)?;
                                    self.builder().emit(Opcode::DefineOwnElem)?;
                                }
                            }
                        }
                        PropertyKind::Init => match key {
                            LiteralKey::Static(atom) => {
                                self.compile_expression_named(&property.value, Some(atom))?;
                                self.builder().emit_atom(Opcode::DefineOwn, atom)?;
                            }
                            LiteralKey::Index(index) => {
                                self.emit_number(f64::from(index))?;
                                self.compile_expression(&property.value)?;
                                self.builder().emit(Opcode::DefineOwnElem)?;
                            }
                            LiteralKey::Computed(expr) => {
                                self.compile_expression(expr)?;
                                self.builder().emit(Opcode::ToPropertyKey)?;
                                self.compile_expression(&property.value)?;
                                self.builder().emit(Opcode::DefineOwnElem)?;
                            }
                        },
                        PropertyKind::Get | PropertyKind::Set => {
                            let function = method_function(&property.value)?;
                            let name = key.name_hint();
                            let id = self.compile_function_as(function, name, FunctionKind::Method)?;
                            self.emit_method(id)?;
                            match key {
                                LiteralKey::Static(atom) => self.emit_atom(atom)?,
                                LiteralKey::Index(index) => self.emit_number(f64::from(index))?,
                                LiteralKey::Computed(expr) => self.compile_expression(expr)?,
                            }
                            self.builder().emit(Opcode::Swap)?;
                            let which = u8::from(property.kind == PropertyKind::Set);
                            self.builder().emit_u8(Opcode::DefineAccessor, which)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `MakeMethod` on the object at the top of the stack.
    pub(super) fn emit_method(&mut self, id: FunctionId) -> Result<(), CompileError> {
        let operand = self.builder().function_operand(id)?;
        self.builder().emit_u16(Opcode::MakeMethod, operand)
    }

    /// Classifies a literal's property key.
    fn literal_key(&mut self, key: &'c PropertyKey<'c>, computed: bool) -> Result<LiteralKey<'c>, CompileError> {
        if computed {
            return Ok(LiteralKey::Computed(key.to_expression()));
        }
        let atom = match key {
            PropertyKey::StaticIdentifier(ident) => self.intern_str(ident.name.as_str()),
            PropertyKey::StringLiteral(lit) => self.intern_units(lit.value.encode_utf16()),
            PropertyKey::NumericLiteral(lit) => {
                let text = number_to_string(lit.value);
                self.intern_str(&text)
            }
            PropertyKey::PrivateIdentifier(_) => {
                return Err(CompileError::unsupported("private fields", Self::span_of(key)));
            }
            other => return Ok(LiteralKey::Computed(other.to_expression())),
        };
        // `{ 1: x }` and `{ '1': x }` are the array index 1, which orders before string keys
        if let Some(index) = self.interns.atom(atom).as_array_index() {
            return Ok(LiteralKey::Index(index));
        }
        Ok(LiteralKey::Static(atom))
    }
}

/// A literal's property key: a known name, a canonical array index, or an
/// expression to evaluate.
enum LiteralKey<'c> {
    Static(AtomId),
    Index(u32),
    Computed(&'c Expression<'c>),
}

impl LiteralKey<'_> {
    /// The name a method or accessor defined under this key gets.
    fn name_hint(&self) -> AtomId {
        match self {
            Self::Static(atom) => *atom,
            Self::Index(_) | Self::Computed(_) => StaticAtom::Empty.id(),
        }
    }
}

/// The function of a method or accessor property, which the parser always
/// produces as a function expression.
fn method_function<'c>(value: &'c Expression<'c>) -> Result<&'c Function<'c>, CompileError> {
    match value {
        Expression::FunctionExpression(function) => Ok(function),
        _ => Err(CompileError::internal("method value is not a function")),
    }
}

/// The text V8's error messages use for a callee expression.
fn render_callee(expr: &Expression<'_>) -> String {
    match expr {
        Expression::Identifier(ident) => ident.name.to_string(),
        Expression::ThisExpression(_) => "this".to_owned(),
        Expression::Super(_) => "super".to_owned(),
        Expression::NullLiteral(_) => "null".to_owned(),
        Expression::BooleanLiteral(lit) => lit.value.to_string(),
        Expression::NumericLiteral(lit) => number_to_string(lit.value),
        Expression::StringLiteral(lit) => format!("\"{}\"", lit.value.as_str().unwrap_or_default()),
        Expression::ParenthesizedExpression(inner) => render_callee(&inner.expression),
        Expression::StaticMemberExpression(member) => {
            format!("{}.{}", render_callee(&member.object), member.property.name)
        }
        Expression::ComputedMemberExpression(member) => {
            let key = match &member.expression {
                key @ (Expression::Identifier(_) | Expression::StringLiteral(_) | Expression::NumericLiteral(_)) => {
                    render_callee(key)
                }
                _ => "...".to_owned(),
            };
            format!("{}[{key}]", render_callee(&member.object))
        }
        Expression::CallExpression(call) => format!("{}(...)", render_callee(&call.callee)),
        Expression::ObjectExpression(object) if object.properties.is_empty() => "{}".to_owned(),
        _ => "(intermediate value)".to_owned(),
    }
}

fn has_spread(arguments: &[Argument<'_>]) -> bool {
    arguments.iter().any(|a| matches!(a, Argument::SpreadElement(_)))
}

fn binary_opcode(operator: BinaryOperator) -> Opcode {
    match operator {
        BinaryOperator::Equality => Opcode::Eq,
        BinaryOperator::Inequality => Opcode::Ne,
        BinaryOperator::StrictEquality => Opcode::StrictEq,
        BinaryOperator::StrictInequality => Opcode::StrictNe,
        BinaryOperator::LessThan => Opcode::Lt,
        BinaryOperator::LessEqualThan => Opcode::Le,
        BinaryOperator::GreaterThan => Opcode::Gt,
        BinaryOperator::GreaterEqualThan => Opcode::Ge,
        BinaryOperator::Addition => Opcode::Add,
        BinaryOperator::Subtraction => Opcode::Sub,
        BinaryOperator::Multiplication => Opcode::Mul,
        BinaryOperator::Division => Opcode::Div,
        BinaryOperator::Remainder => Opcode::Mod,
        BinaryOperator::Exponential => Opcode::Exp,
        BinaryOperator::ShiftLeft => Opcode::Shl,
        BinaryOperator::ShiftRight => Opcode::Shr,
        BinaryOperator::ShiftRightZeroFill => Opcode::UShr,
        BinaryOperator::BitwiseOR => Opcode::BitOr,
        BinaryOperator::BitwiseXOR => Opcode::BitXor,
        BinaryOperator::BitwiseAnd => Opcode::BitAnd,
        BinaryOperator::In => Opcode::In,
        BinaryOperator::Instanceof => Opcode::InstanceOf,
    }
}

/// The arithmetic opcode of a compound assignment operator.
fn compound_opcode(operator: AssignmentOperator) -> Opcode {
    match operator {
        AssignmentOperator::Addition => Opcode::Add,
        AssignmentOperator::Subtraction => Opcode::Sub,
        AssignmentOperator::Multiplication => Opcode::Mul,
        AssignmentOperator::Division => Opcode::Div,
        AssignmentOperator::Remainder => Opcode::Mod,
        AssignmentOperator::Exponential => Opcode::Exp,
        AssignmentOperator::ShiftLeft => Opcode::Shl,
        AssignmentOperator::ShiftRight => Opcode::Shr,
        AssignmentOperator::ShiftRightZeroFill => Opcode::UShr,
        AssignmentOperator::BitwiseOR => Opcode::BitOr,
        AssignmentOperator::BitwiseXOR => Opcode::BitXor,
        AssignmentOperator::BitwiseAnd => Opcode::BitAnd,
        AssignmentOperator::Assign
        | AssignmentOperator::LogicalOr
        | AssignmentOperator::LogicalAnd
        | AssignmentOperator::LogicalNullish => unreachable!("not a compound arithmetic assignment"),
    }
}

/// The short-circuit jump of a logical assignment.
fn logical_assignment_jump(operator: AssignmentOperator) -> Opcode {
    match operator {
        AssignmentOperator::LogicalOr => Opcode::JumpIfTrueKeep,
        AssignmentOperator::LogicalAnd => Opcode::JumpIfFalseKeep,
        _ => Opcode::JumpIfNotNullishKeep,
    }
}
