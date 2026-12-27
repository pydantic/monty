use std::{
    collections::BTreeMap,
    fmt::{self, Write as _},
    io::ErrorKind,
    mem,
};

use monty_types::{ModuleFile, ModuleStub, TypeCheckingConfig, TypeCheckingFormat};
use ruff_db::{
    Db as _,
    diagnostic::{
        Annotation, Diagnostic, DiagnosticId, DisplayDiagnosticConfig, UnifiedFile,
        render::{
            AzureRenderer, ConciseRenderer, FullRenderer, GithubRenderer, GitlabRenderer, JsonLinesRenderer,
            JsonRenderer, PylintRenderer, RdjsonRenderer, Renderer,
        },
    },
    file_revision::FileRevision,
    files::{File, system_path_to_file},
    system::{DbWithTestSystem as _, DbWithWritableSystem as _, SystemPath, SystemPathBuf},
};
use ruff_python_ast::Stmt;
use ruff_python_parser::parse_module;
use ruff_python_stdlib::identifiers::is_identifier;
use ruff_text_size::{Ranged, TextRange, TextSize};
use salsa::Setter as _;
use ty_python_semantic::{Db as _, check_file_unwrap};

use crate::{
    db::{MemoryDb, SRC_ROOT},
    import_files::package_dir,
};

/// Snippet checked by [`TypeChecker::warm_up`].
const WARM_UP_SOURCE: &str = include_str!("warm_up.py");
/// The hyphen makes it an invalid module name, so checked code cannot import the warm-up snippet.
const WARM_UP_PATH: &str = "monty-warm-up.py";

/// Definition of a source file.
#[derive(Debug, Clone, Copy)]
pub struct SourceFile<'a> {
    /// source code
    pub source_code: &'a str,
    /// file path
    pub path: &'a str,
}

impl<'a> SourceFile<'a> {
    /// Create a new source file.
    #[must_use]
    pub fn new(source_code: &'a str, path: &'a str) -> Self {
        Self { source_code, path }
    }
}

/// Session declarations and imports for [`TypeChecker::run_with`].
#[derive(Debug, Default, Clone, Copy)]
pub struct TypeCheckContext<'a> {
    /// Host stubs and committed snippets, star-imported into the snippet.
    pub stubs: Option<&'a SourceFile<'a>>,
    /// Host module stubs, written as `.pyi` modules or packages and never star-imported.
    pub module_stubs: &'a [ModuleStub],
    /// Committed imports injected before the star import; see [`crate::scan_imports`].
    pub prelude: &'a str,
}

#[derive(Debug, Default)]
pub struct TypeChecker {
    db: MemoryDb,
    next_revision: u128,
    /// Paths of file dependencies installed for the previous check.
    import_paths: Vec<SystemPathBuf>,
}

impl TypeChecker {
    /// Type check some python source code, checking if it's valid to run with monty.
    ///
    /// # Arguments
    /// * `python_source` - The python source code to type check.
    /// * `stubs_file` - Optional stubs file to use for type checking.
    /// * `config` - Configuration for the type checking diagnostics.
    ///
    /// # Returns
    /// * `Ok(None)` - If there are no typing errors.
    /// * `Ok(Some(string))` - If there are typing errors.
    /// * `Err(String)` - If there was an unexpected/internal error during type checking, or the
    ///   script path names the stubs file.
    pub fn run<'a>(
        &'a mut self,
        python_source: &SourceFile<'_>,
        stubs_file: Option<&SourceFile<'_>>,
        config: TypeCheckingConfig,
    ) -> Result<Option<TypeCheckingDiagnostics<'a>>, String> {
        let context = TypeCheckContext {
            stubs: stubs_file,
            ..TypeCheckContext::default()
        };
        self.run_with(python_source, &context, config)
    }

    /// Type checks a snippet touching every builtin, so the database already holds what any later check resolves.
    ///
    /// Use it to build a checker ahead of a session; it adds roughly 6 MiB to the checker.
    /// The snippet is written under a path no import can name, so it stays invisible to checked code.
    /// `Err` means the snippet no longer type-checks clean against the stubs; the checker is still usable.
    pub fn warm_up(&mut self) -> Result<(), String> {
        let source = SourceFile::new(WARM_UP_SOURCE, WARM_UP_PATH);
        match self.run(&source, None, TypeCheckingConfig::default())? {
            None => Ok(()),
            Some(diagnostics) => Err(diagnostics.to_string()),
        }
    }

    /// [`run`](Self::run) with host module stubs and committed imports.
    /// The prelude precedes the stubs' star import so later bindings shadow imports as at runtime.
    /// Diagnostics use the snippet's original line numbers.
    pub fn run_with<'a>(
        &'a mut self,
        python_source: &SourceFile<'_>,
        context: &TypeCheckContext<'_>,
        config: TypeCheckingConfig,
    ) -> Result<Option<TypeCheckingDiagnostics<'a>>, String> {
        self.run_with_imports(python_source, context, &BTreeMap::new(), config)
    }

    /// Checks the snippet with resolved file modules available for type inference.
    /// `modules` is keyed by dotted module name; imported bodies are not checked separately.
    pub fn run_with_imports<'a>(
        &'a mut self,
        python_source: &SourceFile<'_>,
        context: &TypeCheckContext<'_>,
        modules: &BTreeMap<String, ModuleFile>,
        config: TypeCheckingConfig,
    ) -> Result<Option<TypeCheckingDiagnostics<'a>>, String> {
        let src_root = SystemPathBuf::from(SRC_ROOT);
        let main_path = src_root.join(python_source.path);
        let main_source = python_source.source_code;
        self.install_imports(&src_root, &main_path, modules)?;

        for (path, source) in stub_files(context.module_stubs)? {
            self.write_root_file(&src_root.join(path), source)?;
        }

        // The injected lines would otherwise push the snippet's leading `__future__` imports off the top.
        let (mut prefix, future_end) = leading_future_imports(main_source);
        let future_copy_len = prefix.len();
        prefix.push_str(context.prelude);
        if !prefix.is_empty() && !prefix.ends_with('\n') {
            prefix.push('\n');
        }
        if let Some(stubs_file) = context.stubs {
            let stubs_path = src_root.join(stubs_file.path);
            let stubs = self.write_root_file(&stubs_path, stubs_file.source_code)?;
            // Writing the script over its own stubs would drop them and make it import
            // itself; compare interned files, not strings, since the db normalises paths.
            if system_path_to_file(&self.db, &main_path).is_ok_and(|file| file == stubs) {
                return Err(format!(
                    "script `{}` collides with the type stubs file `{}`",
                    python_source.path, stubs_file.path
                ));
            }
            let stub_stem = stubs_file
                .path
                .split_once('.')
                .map_or(stubs_file.path, |(before, _)| before);
            writeln!(prefix, "from {stub_stem} import *").map_err(to_string)?;
        }
        if prefix.len() == future_copy_len {
            // nothing else is injected, so the snippet's own directives are still first
            prefix.clear();
        }
        // Subtract the injected prefix from diagnostic spans to preserve the original positions.
        let (main_file, code_offset): (File, u32) = if prefix.is_empty() {
            (self.write_root_file(&main_path, main_source)?, 0)
        } else {
            let offset = u32::try_from(prefix.len()).map_err(to_string)?;
            prefix.push_str(main_source);
            (self.write_root_file(&main_path, &prefix)?, offset)
        };

        // Use `check_file_unwrap` (not `check_types` alone) so that parser errors
        // and unsupported-syntax errors are included — otherwise malformed input
        // (e.g. deeply nested parentheses that ruff's parser rejects) would silently
        // type-check clean.
        let mut diagnostics = check_file_unwrap(&self.db, self.db.program_file(main_file));
        diagnostics.retain(filter_diagnostics);
        // Suppress prefix diagnostics: committed imports may have used `# type: ignore`
        // or skipped type checking, and have no position in this snippet.
        let prefix_offset = TextSize::new(code_offset);
        diagnostics.retain(|diagnostic| !starts_in_prefix(diagnostic, main_file, prefix_offset));
        // The prefix carries a copy of the leading `__future__` imports, so the originals are no longer first.
        diagnostics.retain(|diagnostic| {
            !(code_offset > 0
                && matches!(diagnostic.id(), DiagnosticId::InvalidSyntax)
                && diagnostic.headline_message() == "__future__ imports must be at the top of the file"
                && starts_in_prefix(diagnostic, main_file, prefix_offset + future_end))
        });

        if diagnostics.is_empty() {
            Ok(None)
        } else {
            // without all this errors would appear on the wrong line because we injected `from type_stubs import *`

            // if we injected the stubs import, we need to write the actual source back to the file in the database
            self.write_root_file(&main_path, main_source)?;
            // and then adjust each span in the error message to account for the injected stubs import
            if code_offset > 0 {
                let offset = TextSize::new(code_offset);
                let source_len = TextSize::try_from(main_source.len()).map_err(to_string)?;
                for diagnostic in &mut diagnostics {
                    // Adjust spans in main diagnostic annotations (only for spans in the main file)
                    for ann in diagnostic.annotations_mut() {
                        adjust_annotation_span(ann, main_file, offset, source_len);
                    }
                    // Adjust spans in sub-diagnostic annotations (e.g., "info: Function defined here")
                    for sub in diagnostic.sub_diagnostics_mut() {
                        for ann in sub.annotations_mut() {
                            adjust_annotation_span(ann, main_file, offset, source_len);
                        }
                    }
                }
            }
            // Sort diagnostics by line number
            diagnostics.sort_by(|a, b| a.rendering_sort_key(&self.db).cmp(&b.rendering_sort_key(&self.db)));

            Ok(Some(TypeCheckingDiagnostics {
                diagnostics,
                type_checker: self,
                config,
            }))
        }
    }

    /// Replaces the previous check's file imports rather than retaining unresolved modules.
    fn install_imports(
        &mut self,
        root: &SystemPath,
        main: &SystemPath,
        modules: &BTreeMap<String, ModuleFile>,
    ) -> Result<(), String> {
        let paths = modules
            .iter()
            .map(|(name, file)| {
                ModuleStub::validate_module(name).map_err(to_string)?;
                let stem = name.replace('.', "/");
                let extension = if file.is_stub() { "pyi" } else { "py" };
                let path = if package_dir(&file.path).is_some() {
                    root.join(format!("{stem}/__init__.{extension}"))
                } else {
                    root.join(format!("{stem}.{extension}"))
                };
                Ok((path, file.source.as_str()))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        if paths.contains_key(&SystemPath::absolute(main, root)) {
            return Err(format!("script `{main}` collides with an imported module"));
        }
        for path in mem::take(&mut self.import_paths) {
            if !paths.contains_key(&path) {
                self.remove_import(root, &path)?;
            }
        }
        for (path, source) in paths {
            self.write_root_file(&path, source)?;
            self.import_paths.push(path);
        }
        Ok(())
    }

    /// Removes empty ancestor directories so ty cannot resolve a stale namespace package.
    fn remove_import(&mut self, root: &SystemPath, path: &SystemPath) -> Result<(), String> {
        self.db.remove_file(path).map_err(to_string)?;
        let fs = self.db.test_system().memory_file_system();
        let mut ancestor = path.parent();
        while let Some(dir) = ancestor.filter(|dir| *dir != root) {
            match fs.remove_directory(dir) {
                Ok(()) => ancestor = dir.parent(),
                Err(err) if err.kind() == ErrorKind::DirectoryNotEmpty => break,
                Err(err) => return Err(to_string(err)),
            }
        }
        File::sync_path(&mut self.db, path);
        self.bump_revisions(path);
        Ok(())
    }

    /// Write a source file and invalidate cached queries for its path.
    fn write_root_file(&mut self, path: &SystemPathBuf, source: &str) -> Result<File, String> {
        self.db.write_file(path, source).map_err(to_string)?;
        self.bump_revisions(path);

        system_path_to_file(&self.db, path).map_err(to_string)
    }

    /// Force a fresh Salsa revision for `path` and its ancestor directories.
    ///
    /// `write_file` derives the revision from an mtime, and wasm's clock only
    /// ticks once a millisecond, so two writes to one path can share a revision
    /// and the second becomes invisible. Directories need it too — module
    /// resolution keys off them when later feeds add module stubs.
    fn bump_revisions(&mut self, path: &SystemPath) {
        let mut files = Vec::new();
        let mut current = Some(path);
        while let Some(path) = current {
            if let Some(file) = self.db.files().try_system(&self.db, path) {
                files.push(file);
            }
            current = path.parent();
        }
        self.next_revision = self.next_revision.wrapping_add(1);
        for file in files {
            file.set_revision(&mut self.db)
                .to(FileRevision::new(self.next_revision));
        }
    }
}

/// Adjust the span of an annotation by subtracting the given offset.
///
/// This is used when we inject a stub import at the beginning of the source code,
/// and need to adjust all spans to account for the injected code.
/// Only adjusts spans that belong to the main file being type-checked.
///
/// The result is clamped into the source: `TextSize` is a `u32`, so a span
/// inside the injected import would wrap and panic the renderer, killing the
/// session.
fn adjust_annotation_span(ann: &mut Annotation, main_file: File, offset: TextSize, source_len: TextSize) {
    let span = ann.get_span();
    // Only adjust spans for the main file (not stubs or other files)
    if let UnifiedFile::Ty(span_file) = span.file()
        && *span_file == main_file
        && let Some(range) = span.range()
    {
        let shift = |position: TextSize| position.checked_sub(offset).unwrap_or_default().min(source_len);
        let new_range = TextRange::new(shift(range.start()), shift(range.end()));
        let new_span = span.clone().with_range(new_range);
        ann.set_span(new_span);
    }
}

/// The diagnostics of one failed type check, rendered on `Display`.
///
/// Borrows the checker because ty's diagnostics only resolve their spans (file
/// paths, source snippets) against the database that produced them — which is
/// why the format is chosen up front, in [`TypeChecker::run`], and why callers
/// that outlive the checker (anything across a process boundary) must keep the
/// rendered string rather than this.
pub struct TypeCheckingDiagnostics<'a> {
    /// The actual diagnostic message
    diagnostics: Vec<Diagnostic>,
    /// The type checker, the db is needed to display diagnostics.
    type_checker: &'a TypeChecker,
    /// How to format the output and whether to use color.
    config: TypeCheckingConfig,
}

impl fmt::Display for TypeCheckingDiagnostics<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let config = DisplayDiagnosticConfig::new("monty").color(self.config.color);
        let db = &self.type_checker.db;
        let diagnostics = &self.diagnostics;
        match self.config.format {
            TypeCheckingFormat::Full => FullRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Concise => ConciseRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Azure => AzureRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Json => JsonRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::JsonLines => JsonLinesRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Rdjson => RdjsonRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Pylint => PylintRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Gitlab => GitlabRenderer::new(db, &config).render(f, diagnostics),
            TypeCheckingFormat::Github => GithubRenderer::new(db, &config).render(f, diagnostics),
        }
    }
}

/// Maps stubs to root-relative `.pyi` paths, creating empty ancestor packages as needed.
/// For example, `a.b` produces `a/__init__.pyi` and `a/b.pyi`.
/// Revalidates identifiers because deserialization bypasses `ModuleStub::new`; otherwise
/// path components could otherwise write outside the virtual source root.
fn stub_files(stubs: &[ModuleStub]) -> Result<Vec<(String, &str)>, String> {
    let mut files: Vec<(String, &str)> = Vec::new();
    let is_package = |module: &str| {
        stubs
            .iter()
            .any(|stub| stub.module().starts_with(module) && stub.module()[module.len()..].starts_with('.'))
    };
    for stub in stubs {
        let parts: Vec<&str> = stub.module().split('.').collect();
        if parts.iter().any(|part| !is_identifier(part)) {
            return Err(format!("invalid module name {:?}", stub.module()));
        }
        for depth in 1..parts.len() {
            let ancestor = parts[..depth].join(".");
            if !stubs.iter().any(|other| other.module() == ancestor) {
                let init = format!("{}/__init__.pyi", parts[..depth].join("/"));
                if !files.iter().any(|(path, _)| *path == init) {
                    files.push((init, ""));
                }
            }
        }
        let dir = parts.join("/");
        let path = if is_package(stub.module()) {
            format!("{dir}/__init__.pyi")
        } else {
            format!("{dir}.pyi")
        };
        files.push((path, stub.source()));
    }
    Ok(files)
}

/// The snippet's leading `from __future__ import` statements, one per line, and where the last one ends.
/// Only a docstring may precede them; the copy is empty when the snippet has none or does not parse.
fn leading_future_imports(source: &str) -> (String, TextSize) {
    let mut copy = String::new();
    let mut end = TextSize::new(0);
    if let Ok(parsed) = parse_module(source) {
        let body = &parsed.syntax().body;
        let docstring = body
            .first()
            .is_some_and(|stmt| matches!(stmt, Stmt::Expr(expr) if expr.value.is_string_literal_expr()));
        for stmt in body.iter().skip(usize::from(docstring)) {
            match stmt {
                Stmt::ImportFrom(import) if import.level == 0 && import.module.as_deref() == Some("__future__") => {
                    copy.push_str(&source[import.range()]);
                    copy.push('\n');
                    end = import.end();
                }
                _ => break,
            }
        }
    }
    (copy, end)
}

/// Whether the primary span starts in the injected prelude or star import.
fn starts_in_prefix(diagnostic: &Diagnostic, main_file: File, offset: TextSize) -> bool {
    diagnostic.primary_span().is_some_and(|span| {
        matches!(span.file(), UnifiedFile::Ty(file) if *file == main_file)
            && span.range().is_some_and(|range| range.start() < offset)
    })
}

/// Whether a diagnostic is passed on to the caller.
///
/// `await` placement and `return` outside a function are rejected by Monty's own
/// parser with CPython's `SyntaxError`s, so ty's syntax diagnostics for them are
/// dropped here instead of surfacing as typing errors. Should only be necessary
/// until <https://github.com/astral-sh/ty/issues/2599> is fixed.
fn filter_diagnostics(d: &Diagnostic) -> bool {
    !(matches!(d.id(), DiagnosticId::InvalidSyntax)
        && matches!(
            d.headline_message(),
            "`await` statement outside of a function"
                | "`await` outside of an asynchronous function"
                | "`return` statement outside of a function"
        ))
}

/// Convert a displayable error into the string type used throughout type checking.
pub(crate) fn to_string(err: impl fmt::Display) -> String {
    err.to_string()
}
