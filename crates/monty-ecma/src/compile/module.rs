//! `import` and `export` declarations.
//!
//! Every import runs before the body (after function hoisting), in source
//! order: `ImportModule` pushes the namespace, then each binding is stored.
//! An imported name's slot (a script binding, in a feed) holds the exporter's
//! namespace and every read goes through `ImportGet`, so the binding is live.
//!
//! A module's own exports are cells, registered on its namespace (slot 0)
//! before anything runs so that a cyclic importer finds them.

use oxc_ast::ast::{
    Declaration, ExportDefaultDeclarationKind, ImportDeclarationSpecifier, ModuleExportName, Program, Statement,
    StringLiteral,
};
use oxc_syntax::symbol::SymbolId;

use super::{CompileTarget, Compiler, Place, symbol_of};
use crate::{
    bytecode::Opcode,
    error::CompileError,
    intern::{AtomId, StaticAtom},
    value::Constant,
};

impl<'c> Compiler<'c> {
    /// Records the import bindings and, in a module, the exported bindings,
    /// which must live in cells.
    pub(super) fn collect_module_items(&mut self, program: &'c Program<'c>) -> Result<(), CompileError> {
        for statement in &program.body {
            match statement {
                Statement::ImportDeclaration(import) => {
                    for specifier in import.specifiers.iter().flatten() {
                        let symbol = symbol_of(specifier.local())?;
                        let imported = match specifier {
                            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                Some(self.export_name(&named.imported))
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => Some(StaticAtom::Default.id()),
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => None,
                        };
                        self.imports.insert(symbol, imported);
                    }
                }
                _ if self.target == CompileTarget::Feed => {}
                Statement::ExportDeclaration(export) => {
                    for symbol in declared_symbols(&export.declaration)? {
                        self.forced_cells.insert(symbol);
                    }
                }
                Statement::ExportNamedDeclaration(export) => {
                    for specifier in &export.specifiers {
                        if let Some(symbol) = self.local_symbol(&specifier.local) {
                            self.forced_cells.insert(symbol);
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(export) => match &export.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                        if let Some(id) = &function.id {
                            self.forced_cells.insert(symbol_of(id)?);
                        }
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                        if let Some(id) = &class.id {
                            self.forced_cells.insert(symbol_of(id)?);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        Ok(())
    }

    /// Gives a module's import bindings their slots (the namespace goes in later).
    pub(super) fn declare_imports(&mut self) -> Result<(), CompileError> {
        if self.target == CompileTarget::Feed {
            return Ok(());
        }
        let mut symbols: Vec<SymbolId> = self.imports.keys().copied().collect();
        symbols.sort_by_key(|symbol| self.scoping().symbol_span(*symbol).start);
        for symbol in symbols {
            let slot = self.declare_symbol(symbol)?;
            if slot.cell {
                self.builder().emit_u16(Opcode::BuildCell, slot.index)?;
            }
        }
        Ok(())
    }

    /// Registers a module's own exports on its namespace.
    pub(super) fn emit_local_exports(&mut self, program: &'c Program<'c>) -> Result<(), CompileError> {
        if self.target == CompileTarget::Feed {
            return Ok(());
        }
        for statement in &program.body {
            match statement {
                Statement::ExportDeclaration(export) => {
                    for symbol in declared_symbols(&export.declaration)? {
                        let name = self.intern_symbol_name(symbol);
                        self.emit_export_cell(symbol, name)?;
                    }
                }
                Statement::ExportNamedDeclaration(export) => {
                    for specifier in &export.specifiers {
                        let exported = self.export_name(&specifier.exported);
                        // a re-exported import is registered once its namespace is in
                        if let Some(symbol) = self.local_symbol(&specifier.local)
                            && !self.imports.contains_key(&symbol)
                        {
                            self.emit_export_cell(symbol, exported)?;
                        }
                    }
                }
                Statement::ExportDefaultDeclaration(export) => {
                    let id = match &export.declaration {
                        ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                            if function.id.is_none() {
                                // an anonymous function is hoisted straight into the export
                                continue;
                            }
                            function.id.as_ref()
                        }
                        ExportDefaultDeclarationKind::ClassDeclaration(class) => class.id.as_ref(),
                        _ => None,
                    };
                    let default = StaticAtom::Default.id();
                    if let Some(id) = id {
                        self.emit_export_cell(symbol_of(id)?, default)?;
                    } else {
                        // the dead zone until the declaration runs
                        self.builder().emit(Opcode::LoadHole)?;
                        self.builder().emit_atom(Opcode::ExportValue, default)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Runs every import and re-export, in source order.
    pub(super) fn emit_imports(&mut self, program: &'c Program<'c>) -> Result<(), CompileError> {
        let module = self.target == CompileTarget::Module;
        for statement in &program.body {
            match statement {
                Statement::ImportDeclaration(import) => {
                    self.locate(import.span);
                    let source = self.emit_import_module(&import.source)?;
                    let specifiers = import.specifiers.iter().flatten();
                    for specifier in specifiers.clone() {
                        if let Some(Some(imported)) = self.imports.get(&symbol_of(specifier.local())?).copied() {
                            let imported = self.builder().atom_operand(imported)?;
                            self.builder().emit_u16_u16(Opcode::ImportCheck, imported, source)?;
                        }
                    }
                    for specifier in specifiers {
                        self.builder().emit(Opcode::Dup)?;
                        let resolved = self.resolve_symbol(symbol_of(specifier.local())?)?;
                        self.emit_initialize(resolved)?;
                    }
                    self.builder().emit(Opcode::Pop)?;
                }
                Statement::ExportFromDeclaration(export) => {
                    self.locate(export.span);
                    let source = self.emit_import_module(&export.source)?;
                    if module {
                        for specifier in &export.specifiers {
                            let local = self.export_name(&specifier.local);
                            let exported = self.export_name(&specifier.exported);
                            let local = self.builder().atom_operand(local)?;
                            let exported = self.builder().atom_operand(exported)?;
                            self.builder().emit_u16_u16(Opcode::ImportCheck, local, source)?;
                            self.builder().emit(Opcode::Dup)?;
                            self.builder().emit_u16_u16(Opcode::ExportFrom, local, exported)?;
                        }
                    }
                    self.builder().emit(Opcode::Pop)?;
                }
                Statement::ExportAllDeclaration(export) => {
                    self.locate(export.span);
                    self.emit_import_module(&export.source)?;
                    match (&export.exported, module) {
                        (_, false) => self.builder().emit(Opcode::Pop)?,
                        (None, true) => self.builder().emit(Opcode::ExportStar)?,
                        (Some(name), true) => {
                            let name = self.export_name(name);
                            self.builder().emit_atom(Opcode::ExportValue, name)?;
                        }
                    }
                }
                _ => {}
            }
        }
        if module {
            self.emit_reexported_imports(program)?;
        }
        Ok(())
    }

    /// `import { a } from './x.js'; export { a }`: the export forwards to `./x.js`.
    fn emit_reexported_imports(&mut self, program: &'c Program<'c>) -> Result<(), CompileError> {
        for statement in &program.body {
            let Statement::ExportNamedDeclaration(export) = statement else {
                continue;
            };
            for specifier in &export.specifiers {
                let Some(symbol) = self.local_symbol(&specifier.local) else {
                    continue;
                };
                let Some(imported) = self.imports.get(&symbol).copied() else {
                    continue;
                };
                let exported = self.export_name(&specifier.exported);
                let mut resolved = self.resolve_symbol(symbol)?;
                resolved.import = None;
                self.emit_load(resolved)?;
                match imported {
                    Some(imported) => {
                        let imported = self.builder().atom_operand(imported)?;
                        let exported = self.builder().atom_operand(exported)?;
                        self.builder().emit_u16_u16(Opcode::ExportFrom, imported, exported)?;
                    }
                    None => self.builder().emit_atom(Opcode::ExportValue, exported)?,
                }
            }
        }
        Ok(())
    }

    /// `ImportModule` for a specifier, returning the specifier's constant.
    fn emit_import_module(&mut self, source: &StringLiteral<'_>) -> Result<u16, CompileError> {
        let specifier = self.intern_units(source.value.encode_utf16());
        let index = self.builder().add_const(Constant::Atom(specifier))?;
        self.builder().emit_u16(Opcode::ImportModule, index)?;
        Ok(index)
    }

    /// Exports the cell of a module-level binding.
    fn emit_export_cell(&mut self, symbol: SymbolId, name: AtomId) -> Result<(), CompileError> {
        let Place::Cell(slot) = self.resolve_symbol(symbol)?.place else {
            return Err(CompileError::internal("an exported binding outside a cell"));
        };
        let name = self.builder().atom_operand(name)?;
        self.builder().emit_u16_u16(Opcode::ExportCell, slot, name)
    }

    /// `export default` at its position in the body.
    pub(super) fn compile_export_default(
        &mut self,
        declaration: &'c ExportDefaultDeclarationKind<'c>,
    ) -> Result<(), CompileError> {
        let default = StaticAtom::Default.id();
        match declaration {
            // hoisted
            ExportDefaultDeclarationKind::FunctionDeclaration(_)
            | ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => return Ok(()),
            ExportDefaultDeclarationKind::ClassDeclaration(class) if class.id.is_some() => {
                self.compile_class(class, None)?;
                return self.builder().emit(Opcode::Pop);
            }
            ExportDefaultDeclarationKind::ClassDeclaration(class) => self.compile_class(class, Some(default))?,
            expression => {
                let expression = expression
                    .as_expression()
                    .ok_or(CompileError::internal("an export default of no expression"))?;
                self.compile_expression_named(expression, Some(default))?;
            }
        }
        match self.target {
            CompileTarget::Module => self.builder().emit_atom(Opcode::ExportValue, default),
            CompileTarget::Feed | CompileTarget::Eval => self.builder().emit(Opcode::Pop),
        }
    }

    /// `export` of a declaration at its position in the body.
    pub(super) fn compile_exported_declaration(
        &mut self,
        declaration: &'c Declaration<'c>,
    ) -> Result<(), CompileError> {
        match declaration {
            Declaration::VariableDeclaration(variables) => self.compile_variable_declaration(variables),
            Declaration::FunctionDeclaration(_) => Ok(()),
            Declaration::ClassDeclaration(class) => {
                self.compile_class(class, None)?;
                self.builder().emit(Opcode::Pop)
            }
            _ => Err(CompileError::internal("TypeScript syntax survived the transform")),
        }
    }

    /// The name a module export name spells.
    fn export_name(&mut self, name: &ModuleExportName<'_>) -> AtomId {
        match name {
            ModuleExportName::StringLiteral(literal) => self.intern_units(literal.value.encode_utf16()),
            other => self.intern_str(other.name().as_str()),
        }
    }

    /// The binding `export { local }` names.
    fn local_symbol(&self, local: &ModuleExportName<'_>) -> Option<SymbolId> {
        let ModuleExportName::IdentifierReference(reference) = local else {
            return None;
        };
        let id = reference.reference_id.get()?;
        self.scoping().get_reference(id).symbol_id()
    }
}

/// The bindings an exported declaration declares.
fn declared_symbols(declaration: &Declaration<'_>) -> Result<Vec<SymbolId>, CompileError> {
    match declaration {
        Declaration::VariableDeclaration(variables) => variables
            .declarations
            .iter()
            .flat_map(|declarator| declarator.id.get_binding_identifiers())
            .map(symbol_of)
            .collect(),
        Declaration::FunctionDeclaration(function) => function.id.iter().map(symbol_of).collect(),
        Declaration::ClassDeclaration(class) => class.id.iter().map(symbol_of).collect(),
        _ => Ok(Vec::new()),
    }
}
