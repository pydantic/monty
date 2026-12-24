#![doc = include_str!("../README.md")]

mod db;
mod import_files;
mod imports;
mod type_check;

pub use crate::{
    import_files::{ImportFiles, ImportSearch, MAX_IMPORT_MODULES, MAX_IMPORT_SOURCE_BYTES, resolve_import_files},
    imports::{ImportedModule, SnippetImports, scan_imports, top_level_names},
    type_check::{SourceFile, TypeCheckContext, TypeChecker, TypeCheckingDiagnostics},
};
