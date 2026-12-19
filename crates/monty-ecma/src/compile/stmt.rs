//! Statement emission: control flow, declarations, loops and exceptions.
//!
//! A `finally` body is compiled once. Each way out of its `try` (normal
//! completion, a throw, a `return`, a `break`/`continue` crossing it) stores a
//! completion kind in a frame slot and jumps to the body; a dispatch after
//! the body resumes that exit.

use std::mem;

use oxc_ast::ast::{
    BindingPattern, BlockStatement, ForStatement, ForStatementInit, ForStatementLeft, Program, Statement,
    SwitchStatement, TryStatement, VariableDeclaration, VariableDeclarationKind,
};
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeId;

use super::{CompileTarget, Compiler, Control, atom_operand, scope_of, symbol_of};
use crate::{
    bytecode::{Opcode, Target},
    error::CompileError,
};

/// Completion kinds of a `finally`; a `break`/`continue` is `FINALLY_EXITS`
/// plus its index in the control's `exits`.
const FINALLY_NORMAL: i8 = 0;
const FINALLY_THROW: i8 = 1;
const FINALLY_RETURN: i8 = 2;
const FINALLY_EXITS: i8 = 3;

/// Which statement a `break` or `continue` leaves.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Exit {
    Break,
    Continue,
}

impl<'c> Compiler<'c> {
    /// Compiles the module body, keeping the last top-level expression
    /// statement's value as the feed's completion value.
    pub(super) fn compile_module_statements(&mut self, program: &'c Program<'c>) -> Result<(), CompileError> {
        let completion = self.alloc_slot()?;
        let scope = self.module_scope();
        self.declare_scope(scope, true)?;
        self.declare_imports()?;
        self.emit_local_exports(program)?;
        self.hoist_functions(&program.body)?;
        self.emit_imports(program)?;
        for statement in &program.body {
            if self.builder().is_dead() {
                break;
            }
            if let Statement::ExpressionStatement(expression) = statement {
                self.compile_expression(&expression.expression)?;
                self.builder().emit_u16(Opcode::StoreLocal, completion)?;
            } else {
                self.compile_statement(statement, None)?;
            }
        }
        if !self.builder().is_dead() {
            // a module's value is its namespace, in slot 0
            let result = match self.target {
                CompileTarget::Feed => completion,
                CompileTarget::Module => 0,
            };
            self.builder().emit_u16(Opcode::LoadLocal, result)?;
            self.builder().emit(Opcode::Return)?;
        }
        Ok(())
    }

    /// Compiles statements in order, stopping at unreachable code.
    pub(super) fn compile_statements(&mut self, statements: &'c [Statement<'c>]) -> Result<(), CompileError> {
        for statement in statements {
            if self.builder().is_dead() {
                break;
            }
            self.compile_statement(statement, None)?;
        }
        Ok(())
    }

    /// Compiles one statement; `label` is the label a `LabeledStatement` gave it.
    fn compile_statement(&mut self, statement: &'c Statement<'c>, label: Option<&'c str>) -> Result<(), CompileError> {
        self.locate(statement.span());
        match statement {
            Statement::ExpressionStatement(expression) => {
                self.compile_expression(&expression.expression)?;
                self.builder().emit(Opcode::Pop)
            }
            Statement::VariableDeclaration(declaration) => self.compile_variable_declaration(declaration),
            Statement::FunctionDeclaration(_) => Ok(()), // hoisted at scope entry
            Statement::BlockStatement(block) => self.compile_block(block),
            Statement::EmptyStatement(_) => Ok(()),
            Statement::DebuggerStatement(_) => Ok(()),
            Statement::IfStatement(statement) => {
                self.compile_expression(&statement.test)?;
                let otherwise = self.builder().emit_jump(Opcode::JumpIfFalse)?;
                self.compile_statement(&statement.consequent, None)?;
                if let Some(alternate) = &statement.alternate {
                    let end = self.builder().emit_jump(Opcode::Jump)?;
                    self.builder().patch_jump(otherwise)?;
                    self.compile_statement(alternate, None)?;
                    self.builder().patch_jump(end)
                } else {
                    self.builder().patch_jump(otherwise)
                }
            }
            Statement::WhileStatement(statement) => {
                let top = self.builder().target()?;
                self.compile_expression(&statement.test)?;
                let exit = self.builder().emit_jump(Opcode::JumpIfFalse)?;
                self.push_loop(label, false);
                self.compile_statement(&statement.body, None)?;
                self.finish_loop_iteration(top)?;
                self.builder().patch_jump(exit)?;
                self.pop_loop()
            }
            Statement::DoWhileStatement(statement) => {
                let top = self.builder().target()?;
                self.push_loop(label, false);
                self.compile_statement(&statement.body, None)?;
                self.patch_continues()?;
                self.compile_expression(&statement.test)?;
                self.builder().emit_jump_to(Opcode::JumpIfTrue, top)?;
                self.pop_loop()
            }
            Statement::ForStatement(statement) => self.compile_for(statement, label),
            Statement::ForOfStatement(statement) => {
                if statement.r#await {
                    return Err(CompileError::unsupported("for await", Self::span_of(&**statement)));
                }
                let scope = scope_of(&statement.scope_id)?;
                self.compile_expression(&statement.right)?;
                // the not-iterable error names the expression, as V8 does
                let text = self.callee_text(&statement.right);
                self.builder().emit_u16(Opcode::GetIterator, atom_operand(text)?)?;
                self.compile_iteration_loop(scope, &statement.left, &statement.body, label)
            }
            Statement::ForInStatement(statement) => {
                let scope = scope_of(&statement.scope_id)?;
                self.compile_expression(&statement.right)?;
                self.builder().emit(Opcode::ForInStart)?;
                self.compile_iteration_loop(scope, &statement.left, &statement.body, label)
            }
            Statement::BreakStatement(statement) => self.compile_exit(
                Exit::Break,
                statement.label.as_ref().map(|l| l.name.as_str()),
                statement.span,
            ),
            Statement::ContinueStatement(statement) => self.compile_exit(
                Exit::Continue,
                statement.label.as_ref().map(|l| l.name.as_str()),
                statement.span,
            ),
            Statement::ReturnStatement(statement) => {
                match &statement.argument {
                    Some(argument) => self.compile_expression(argument)?,
                    None => self.builder().emit(Opcode::LoadUndefined)?,
                }
                self.emit_return()
            }
            Statement::ThrowStatement(statement) => {
                self.compile_expression(&statement.argument)?;
                self.locate(statement.span);
                self.builder().emit(Opcode::Throw)
            }
            Statement::TryStatement(statement) => self.compile_try(statement),
            Statement::SwitchStatement(statement) => self.compile_switch(statement, label),
            Statement::LabeledStatement(statement) => {
                let name = statement.label.name.as_str();
                match &statement.body {
                    Statement::WhileStatement(_)
                    | Statement::DoWhileStatement(_)
                    | Statement::ForStatement(_)
                    | Statement::ForOfStatement(_)
                    | Statement::ForInStatement(_)
                    | Statement::SwitchStatement(_) => self.compile_statement(&statement.body, Some(name)),
                    body => {
                        self.func().controls.push(Control::Label {
                            label: name,
                            breaks: Vec::new(),
                        });
                        self.compile_statement(body, None)?;
                        let Some(Control::Label { breaks, .. }) = self.func().controls.pop() else {
                            return Err(CompileError::internal("label context mismatch"));
                        };
                        for jump in breaks {
                            self.builder().patch_jump(jump)?;
                        }
                        Ok(())
                    }
                }
            }
            Statement::ClassDeclaration(class) => {
                // `compile_class` binds the name itself, before the static elements run
                self.compile_class(class, None)?;
                self.builder().emit(Opcode::Pop)
            }
            Statement::WithStatement(statement) => Err(CompileError::syntax(
                "'with' statements are not allowed in strict mode",
                Self::span_of(&**statement),
            )),
            // imports and re-exports run before the body (`emit_imports`),
            // and `export { … }` was registered when the body started
            Statement::ImportDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::ExportNamedDeclaration(_)
            | Statement::ExportFromDeclaration(_) => Ok(()),
            Statement::ExportDeclaration(export) => self.compile_exported_declaration(&export.declaration),
            Statement::ExportDefaultDeclaration(export) => self.compile_export_default(&export.declaration),
            // the TypeScript transform erases type-only declarations, and
            // `typescript.rs` rejects the rest before it runs
            Statement::TSTypeAliasDeclaration(_)
            | Statement::TSInterfaceDeclaration(_)
            | Statement::TSEnumDeclaration(_)
            | Statement::TSExternalModuleDeclaration(_)
            | Statement::TSNamespaceDeclaration(_)
            | Statement::TSGlobalDeclaration(_)
            | Statement::TSImportEqualsDeclaration(_)
            | Statement::TSExportAssignment(_)
            | Statement::TSNamespaceExportDeclaration(_) => {
                Err(CompileError::internal("TypeScript syntax survived the transform"))
            }
        }
    }

    /// A block: its own lexical scope, functions hoisted to its start.
    fn compile_block(&mut self, block: &'c BlockStatement<'c>) -> Result<(), CompileError> {
        let scope = scope_of(&block.scope_id)?;
        self.declare_scope(scope, false)?;
        self.hoist_functions(&block.body)?;
        self.compile_statements(&block.body)
    }

    pub(super) fn compile_variable_declaration(
        &mut self,
        declaration: &'c VariableDeclaration<'c>,
    ) -> Result<(), CompileError> {
        if matches!(
            declaration.kind,
            VariableDeclarationKind::Using | VariableDeclarationKind::AwaitUsing
        ) {
            return Err(CompileError::unsupported(
                "using declarations",
                Self::span_of(declaration),
            ));
        }
        for declarator in &declaration.declarations {
            if let BindingPattern::BindingIdentifier(ident) = &declarator.id {
                let resolved = self.resolve_symbol(symbol_of(ident)?)?;
                match &declarator.init {
                    Some(init) => self.compile_expression_named(init, Some(resolved.name))?,
                    // `let x;` leaves the dead zone here; `var x;` changes nothing
                    None if declaration.kind == VariableDeclarationKind::Var => continue,
                    None => self.builder().emit(Opcode::LoadUndefined)?,
                }
                self.locate(declarator.span);
                self.emit_initialize(resolved)?;
            } else {
                let init = declarator.init.as_ref().ok_or_else(|| {
                    CompileError::syntax(
                        "Missing initializer in destructuring declaration",
                        Self::span_of(declarator),
                    )
                })?;
                self.compile_expression(init)?;
                self.locate(declarator.span);
                self.bind_pattern(&declarator.id, Some(init))?;
            }
        }
        Ok(())
    }

    // === Loops ===

    fn push_loop(&mut self, label: Option<&'c str>, iterator: bool) {
        self.func().controls.push(Control::Loop {
            label,
            breaks: Vec::new(),
            continues: Vec::new(),
            iterator,
        });
    }

    /// Binds pending `continue`s to the current position.
    fn patch_continues(&mut self) -> Result<(), CompileError> {
        let Some(Control::Loop { continues, .. }) = self.func().controls.last_mut() else {
            return Err(CompileError::internal("continue outside a loop context"));
        };
        let continues = mem::take(continues);
        for jump in continues {
            self.builder().patch_jump(jump)?;
        }
        Ok(())
    }

    /// Ends an iteration: `continue`s land here, then jump back to `top`.
    fn finish_loop_iteration(&mut self, top: Target) -> Result<(), CompileError> {
        self.patch_continues()?;
        if !self.builder().is_dead() {
            self.builder().emit_jump_to(Opcode::Jump, top)?;
        }
        Ok(())
    }

    /// Pops a loop context, binding its `break`s to the current position.
    fn pop_loop(&mut self) -> Result<(), CompileError> {
        let Some(Control::Loop { breaks, .. }) = self.func().controls.pop() else {
            return Err(CompileError::internal("loop context mismatch"));
        };
        for jump in breaks {
            self.builder().patch_jump(jump)?;
        }
        Ok(())
    }

    /// `for (init; test; update) body`, with fresh cells per iteration for
    /// captured `let` bindings.
    fn compile_for(&mut self, statement: &'c ForStatement<'c>, label: Option<&'c str>) -> Result<(), CompileError> {
        let scope = scope_of(&statement.scope_id)?;
        self.declare_scope(scope, false)?;
        match &statement.init {
            Some(ForStatementInit::VariableDeclaration(declaration)) => {
                self.compile_variable_declaration(declaration)?;
            }
            Some(init) => {
                self.compile_expression(init.to_expression())?;
                self.builder().emit(Opcode::Pop)?;
            }
            None => {}
        }
        let per_iteration: Vec<u16> = self.captured_slots(scope)?;
        let top = self.builder().target()?;
        let exit = match &statement.test {
            Some(test) => {
                self.compile_expression(test)?;
                Some(self.builder().emit_jump(Opcode::JumpIfFalse)?)
            }
            None => None,
        };
        self.push_loop(label, false);
        self.compile_statement(&statement.body, None)?;
        self.patch_continues()?;
        if !self.builder().is_dead() {
            for slot in per_iteration {
                self.builder().emit_u16(Opcode::CopyCell, slot)?;
            }
            if let Some(update) = &statement.update {
                self.compile_expression(update)?;
                self.builder().emit(Opcode::Pop)?;
            }
            self.builder().emit_jump_to(Opcode::Jump, top)?;
        }
        if let Some(exit) = exit {
            self.builder().patch_jump(exit)?;
        }
        self.pop_loop()
    }

    /// The cell slots of a scope's captured bindings.
    fn captured_slots(&mut self, scope: ScopeId) -> Result<Vec<u16>, CompileError> {
        let mut slots = Vec::new();
        for symbol in self.scope_symbols(scope) {
            if self.analysis.is_captured(symbol) {
                slots.push(self.declare_symbol(symbol)?.index);
            }
        }
        Ok(slots)
    }

    /// The shared shape of `for…of` and `for…in`: the iterator is on the
    /// stack; each iteration binds the next value and runs the body.
    fn compile_iteration_loop(
        &mut self,
        scope: ScopeId,
        left: &'c ForStatementLeft<'c>,
        body: &'c Statement<'c>,
        label: Option<&'c str>,
    ) -> Result<(), CompileError> {
        let top = self.builder().target()?;
        let exit = self.builder().emit_jump(Opcode::IteratorNext)?;
        // a fresh binding (and cell) per iteration
        self.declare_scope(scope, false)?;
        match left {
            ForStatementLeft::VariableDeclaration(declaration) => {
                let declarator = declaration
                    .declarations
                    .first()
                    .ok_or(CompileError::internal("for-in/of without a declarator"))?;
                self.bind_pattern(&declarator.id, None)?;
            }
            left => self.bind_target(left.to_assignment_target())?,
        }
        self.push_loop(label, true);
        self.compile_statement(body, None)?;
        self.finish_loop_iteration(top)?;
        self.builder().patch_jump(exit)?;
        self.pop_loop()
    }

    // === break / continue / return ===

    /// Leaves enclosing statements up to the target, running `finally`
    /// blocks and releasing iterators on the way.
    fn compile_exit(&mut self, exit: Exit, label: Option<&str>, span: oxc_span::Span) -> Result<(), CompileError> {
        let target = self.find_exit_target(exit, label).ok_or_else(|| {
            let what = if exit == Exit::Break { "break" } else { "continue" };
            CompileError::syntax(format!("Illegal {what} statement"), (span.start, span.end))
        })?;
        self.emit_exit(exit, target)
    }

    /// Jumps to the control at `target`, unwinding what lies between, innermost
    /// first; a `finally` on the way takes over the rest of the exit.
    fn emit_exit(&mut self, exit: Exit, target: usize) -> Result<(), CompileError> {
        for index in (target + 1..self.func().controls.len()).rev() {
            match &mut self.func().controls[index] {
                Control::Finally { exits, .. } => {
                    let position = exits.iter().position(|e| *e == (exit, target)).unwrap_or_else(|| {
                        exits.push((exit, target));
                        exits.len() - 1
                    });
                    let kind = i8::try_from(position)
                        .ok()
                        .and_then(|position| FINALLY_EXITS.checked_add(position))
                        .ok_or(CompileError::CodeTooLarge)?;
                    return self.enter_finally(index, kind);
                }
                Control::Loop { iterator: true, .. } => self.builder().emit(Opcode::IteratorClose)?,
                Control::Switch { .. } => self.builder().emit(Opcode::Pop)?,
                Control::Loop { .. } | Control::Label { .. } => {}
            }
        }
        if exit == Exit::Break && matches!(self.func().controls[target], Control::Loop { iterator: true, .. }) {
            self.builder().emit(Opcode::IteratorClose)?;
        }
        let jump = self.builder().emit_jump(Opcode::Jump)?;
        match (&mut self.func().controls[target], exit) {
            (
                Control::Loop { breaks, .. } | Control::Switch { breaks, .. } | Control::Label { breaks, .. },
                Exit::Break,
            ) => {
                breaks.push(jump);
            }
            (Control::Loop { continues, .. }, Exit::Continue) => continues.push(jump),
            _ => return Err(CompileError::internal("exit target mismatch")),
        }
        Ok(())
    }

    /// The control context a `break`/`continue` targets.
    fn find_exit_target(&self, exit: Exit, label: Option<&str>) -> Option<usize> {
        self.func_ref()
            .controls
            .iter()
            .rposition(|control| match (control, exit) {
                (Control::Loop { label: own, .. }, _) => label.is_none_or(|l| *own == Some(l)),
                (Control::Switch { label: own, .. }, Exit::Break) => label.is_none_or(|l| *own == Some(l)),
                (Control::Label { label: own, .. }, Exit::Break) => label == Some(own),
                _ => false,
            })
    }

    fn func_ref(&self) -> &super::FunctionState<'c> {
        self.funcs.last().expect("a function is being compiled")
    }

    /// Records completion `kind` and jumps to the `finally` body at `index`.
    fn enter_finally(&mut self, index: usize, kind: i8) -> Result<(), CompileError> {
        let Control::Finally { kind: slot, .. } = self.func().controls[index] else {
            return Err(CompileError::internal("entering a non-finally context"));
        };
        self.builder().emit_i8(Opcode::LoadInt, kind)?;
        self.builder().emit_u16(Opcode::StoreLocal, slot)?;
        let jump = self.builder().emit_jump(Opcode::Jump)?;
        let Control::Finally { entries, .. } = &mut self.func().controls[index] else {
            unreachable!("checked above");
        };
        entries.push(jump);
        Ok(())
    }

    /// Returns the top value, running enclosing `finally` blocks first.
    pub(super) fn emit_return(&mut self) -> Result<(), CompileError> {
        for index in (0..self.func().controls.len()).rev() {
            match &mut self.func().controls[index] {
                Control::Finally { value, returns, .. } => {
                    *returns = true;
                    let value = *value;
                    self.builder().emit_u16(Opcode::StoreLocal, value)?;
                    return self.enter_finally(index, FINALLY_RETURN);
                }
                Control::Loop { iterator: true, .. } => {
                    self.builder().emit(Opcode::Swap)?;
                    self.builder().emit(Opcode::IteratorClose)?;
                }
                Control::Switch { .. } => {
                    self.builder().emit(Opcode::Swap)?;
                    self.builder().emit(Opcode::Pop)?;
                }
                Control::Loop { .. } | Control::Label { .. } => {}
            }
        }
        self.builder().emit(Opcode::Return)
    }

    // === try / switch ===

    fn compile_try(&mut self, statement: &'c TryStatement<'c>) -> Result<(), CompileError> {
        let depth = self
            .builder()
            .depth()
            .ok_or(CompileError::internal("try in unreachable code"))?;
        if let Some(finalizer) = &statement.finalizer {
            let kind = self.alloc_slot()?;
            let value = self.alloc_slot()?;
            self.func().controls.push(Control::Finally {
                body: finalizer,
                kind,
                value,
                entries: Vec::new(),
                exits: Vec::new(),
                returns: false,
            });
        }
        let try_start = self.builder().offset();
        self.compile_block(&statement.block)?;
        let try_end = self.builder().offset();
        let mut to_end = Vec::new();
        if !self.builder().is_dead() {
            if statement.finalizer.is_some() {
                let index = self.func().controls.len() - 1;
                self.enter_finally(index, FINALLY_NORMAL)?;
            } else {
                to_end.push(self.builder().emit_jump(Opcode::Jump)?);
            }
        }
        let mut protected = vec![(try_start, try_end)];
        if let Some(handler) = &statement.handler {
            let catch_start = self.builder().offset();
            self.builder().resume_at(depth);
            self.builder().add_handler(try_start, try_end, catch_start, depth)?;
            self.builder().emit(Opcode::PushException)?;
            // the parameter may be bound in the clause's scope or the body block's: declare both first
            let scope = scope_of(&handler.scope_id)?;
            self.declare_scope(scope, false)?;
            let body_scope = scope_of(&handler.body.scope_id)?;
            if body_scope != scope {
                self.declare_scope(body_scope, false)?;
            }
            match &handler.param {
                Some(param) => self.bind_pattern(&param.pattern, None)?,
                None => self.builder().emit(Opcode::Pop)?,
            }
            self.hoist_functions(&handler.body.body)?;
            self.compile_statements(&handler.body.body)?;
            let catch_end = self.builder().offset();
            protected.push((catch_start, catch_end));
            if !self.builder().is_dead() {
                if statement.finalizer.is_some() {
                    let index = self.func().controls.len() - 1;
                    self.enter_finally(index, FINALLY_NORMAL)?;
                } else {
                    to_end.push(self.builder().emit_jump(Opcode::Jump)?);
                }
            }
        }
        if statement.finalizer.is_some() {
            let Some(Control::Finally {
                body,
                kind,
                value,
                entries,
                exits,
                returns,
            }) = self.func().controls.pop()
            else {
                return Err(CompileError::internal("finally context mismatch"));
            };
            // anything thrown in the try or catch enters with the exception
            let handler = self.builder().offset();
            self.builder().resume_at(depth);
            for (start, end) in protected {
                if start != end {
                    self.builder().add_handler(start, end, handler, depth)?;
                }
            }
            self.builder().emit(Opcode::PushException)?;
            self.builder().emit_u16(Opcode::StoreLocal, value)?;
            self.builder().emit_i8(Opcode::LoadInt, FINALLY_THROW)?;
            self.builder().emit_u16(Opcode::StoreLocal, kind)?;
            for entry in entries {
                self.builder().patch_jump(entry)?;
            }
            self.compile_block(body)?;
            if !self.builder().is_dead() {
                self.emit_finally_dispatch(kind, value, &exits, returns)?;
            }
        }
        for jump in to_end {
            self.builder().patch_jump(jump)?;
        }
        Ok(())
    }

    /// After a `finally` body: rethrows, returns or resumes the `break`/`continue`
    /// that entered it, or falls through on normal completion.
    fn emit_finally_dispatch(
        &mut self,
        kind: u16,
        value: u16,
        exits: &[(Exit, usize)],
        returns: bool,
    ) -> Result<(), CompileError> {
        let mut branches = vec![FINALLY_THROW];
        if returns {
            branches.push(FINALLY_RETURN);
        }
        for index in 0..exits.len() {
            // `emit_exit` checked these fit
            branches.push(FINALLY_EXITS + i8::try_from(index).map_err(|_| CompileError::CodeTooLarge)?);
        }
        for branch in branches {
            self.builder().emit_u16(Opcode::LoadLocal, kind)?;
            self.builder().emit_i8(Opcode::LoadInt, branch)?;
            self.builder().emit(Opcode::StrictEq)?;
            let next = self.builder().emit_jump(Opcode::JumpIfFalse)?;
            match branch {
                FINALLY_THROW => {
                    self.builder().emit_u16(Opcode::LoadLocal, value)?;
                    self.builder().emit(Opcode::Throw)?;
                }
                FINALLY_RETURN => {
                    self.builder().emit_u16(Opcode::LoadLocal, value)?;
                    self.emit_return()?;
                }
                _ => {
                    let (exit, target) = exits[usize::from(branch.unsigned_abs() - FINALLY_EXITS.unsigned_abs())];
                    self.emit_exit(exit, target)?;
                }
            }
            self.builder().patch_jump(next)?;
        }
        Ok(())
    }

    /// `switch`: the discriminant stays on the stack while the cases run.
    fn compile_switch(
        &mut self,
        statement: &'c SwitchStatement<'c>,
        label: Option<&'c str>,
    ) -> Result<(), CompileError> {
        self.compile_expression(&statement.discriminant)?;
        let scope = scope_of(&statement.scope_id)?;
        self.declare_scope(scope, false)?;
        // the cases share one scope, so every case's functions hoist before the tests run
        for case in &statement.cases {
            self.hoist_functions(&case.consequent)?;
        }
        let mut tests = Vec::with_capacity(statement.cases.len());
        for case in &statement.cases {
            if let Some(test) = &case.test {
                self.builder().emit(Opcode::Dup)?;
                self.compile_expression(test)?;
                self.builder().emit(Opcode::StrictEq)?;
                tests.push(Some(self.builder().emit_jump(Opcode::JumpIfTrue)?));
            } else {
                tests.push(None);
            }
        }
        let mut to_default = Some(self.builder().emit_jump(Opcode::Jump)?);
        self.func().controls.push(Control::Switch {
            label,
            breaks: Vec::new(),
        });
        for (case, test) in statement.cases.iter().zip(tests) {
            match test {
                Some(jump) => self.builder().patch_jump(jump)?,
                None => {
                    if let Some(jump) = to_default.take() {
                        self.builder().patch_jump(jump)?;
                    }
                }
            }
            self.compile_statements(&case.consequent)?;
        }
        let Some(Control::Switch { breaks, .. }) = self.func().controls.pop() else {
            return Err(CompileError::internal("switch context mismatch"));
        };
        if let Some(jump) = to_default {
            self.builder().patch_jump(jump)?;
        }
        for jump in breaks {
            self.builder().patch_jump(jump)?;
        }
        if !self.builder().is_dead() {
            self.builder().emit(Opcode::Pop)?;
        }
        Ok(())
    }
}
