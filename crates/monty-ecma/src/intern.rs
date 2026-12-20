//! Session-wide tables: interned strings (atoms), symbols and compiled functions.
//!
//! Atoms are the names JavaScript code spells — identifiers, property keys,
//! string literals — deduplicated so property lookup compares ids, not text.
//! The tables are append-only; ids never move, so bytecode can hold them.

use std::{iter, sync::Arc};

use ahash::AHashMap;
use monty_types::ResourceTracker;

use crate::{function::Function, string::JsString};

/// Index of an interned string in [`Interns::atoms`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct AtomId(u32);

impl AtomId {
    /// The raw table index.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// Index of a symbol in [`Interns::symbols`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct SymbolId(u32);

impl SymbolId {
    /// The raw table index.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// Index of a compiled function in [`Interns::functions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct FunctionId(u32);

impl FunctionId {
    /// The raw table index.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The id of table index `index`.
    #[inline]
    pub fn from_index(index: u32) -> Self {
        Self(index)
    }
}

/// A symbol: a unique key with an optional description.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct SymbolInfo {
    /// `Symbol("description")`'s argument, or the well-known name.
    pub description: Option<JsString>,
    /// Whether `Symbol.for` created it, its description being the registry key.
    #[serde(default)]
    pub registered: bool,
    /// A class's private name (`#x`): never listed among an object's keys.
    #[serde(default)]
    pub private: bool,
}

/// Strings the engine itself names, interned at fixed ids when the table is
/// created so builtins and the compiler can refer to them without a lookup.
/// The codes are persisted ids: never change or reuse one.
#[monty_macros::explicit_discriminants(checksum = 0xcd00_7d5c_abb8_372d)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter, strum::IntoStaticStr)]
#[repr(u32)]
#[strum(serialize_all = "camelCase")]
pub(crate) enum StaticAtom {
    #[strum(serialize = "")]
    Empty = 0,
    Length = 1,
    Prototype = 2,
    Constructor = 3,
    Name = 4,
    Message = 5,
    Stack = 6,
    Cause = 7,
    ToString = 8,
    ValueOf = 9,
    Undefined = 10,
    Null = 11,
    True = 12,
    False = 13,
    #[strum(serialize = "NaN")]
    NaN = 14,
    #[strum(serialize = "Infinity")]
    Infinity = 15,
    #[strum(serialize = "Object")]
    Object = 16,
    #[strum(serialize = "Array")]
    Array = 17,
    #[strum(serialize = "Function")]
    Function = 18,
    #[strum(serialize = "String")]
    String = 19,
    #[strum(serialize = "Number")]
    Number = 20,
    #[strum(serialize = "Boolean")]
    Boolean = 21,
    #[strum(serialize = "Symbol")]
    Symbol = 22,
    #[strum(serialize = "Error")]
    Error = 23,
    #[strum(serialize = "TypeError")]
    TypeError = 24,
    #[strum(serialize = "RangeError")]
    RangeError = 25,
    #[strum(serialize = "ReferenceError")]
    ReferenceError = 26,
    #[strum(serialize = "SyntaxError")]
    SyntaxError = 27,
    #[strum(serialize = "EvalError")]
    EvalError = 28,
    #[strum(serialize = "URIError")]
    UriError = 29,
    #[strum(serialize = "AggregateError")]
    AggregateError = 30,
    Console = 31,
    Log = 32,
    Warn = 33,
    Info = 34,
    Debug = 35,
    #[strum(serialize = "error")]
    ErrorMethod = 36,
    GlobalThis = 37,
    Arguments = 38,
    Callee = 39,
    Default = 40,
    Next = 41,
    Done = 42,
    Value = 43,
    Return = 44,
    Throw = 45,
    Get = 46,
    Set = 47,
    Writable = 48,
    Enumerable = 49,
    Configurable = 50,
    Push = 51,
    Join = 52,
    Keys = 53,
    Values = 54,
    Entries = 55,
    Then = 56,
    Catch = 57,
    Finally = 58,
    Anonymous = 59,
    Errors = 60,
}

/// The well-known symbols, at fixed ids: never change or reuse a code.
#[monty_macros::explicit_discriminants(checksum = 0xd6af_b06a_927a_6278)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::EnumIter, strum::IntoStaticStr)]
#[repr(u32)]
#[strum(serialize_all = "camelCase")]
pub(crate) enum WellKnownSymbol {
    Iterator = 0,
    AsyncIterator = 1,
    HasInstance = 2,
    ToPrimitive = 3,
    ToStringTag = 4,
    Species = 5,
    Unscopables = 6,
    IsConcatSpreadable = 7,
    Match = 8,
    MatchAll = 9,
    Replace = 10,
    Search = 11,
    Split = 12,
}

impl WellKnownSymbol {
    /// The symbol's id in every session's table.
    #[inline]
    pub fn id(self) -> SymbolId {
        SymbolId(self as u32)
    }
}

impl StaticAtom {
    /// The atom's id in every session's table.
    #[inline]
    pub fn id(self) -> AtomId {
        AtomId(self as u32)
    }

    /// The text the atom spells.
    pub fn text(self) -> &'static str {
        self.into()
    }
}

/// The session's interned strings, symbols, compiled functions and fed sources.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Interns {
    atoms: Vec<JsString>,
    #[serde(skip)]
    atom_ids: AHashMap<JsString, AtomId>,
    symbols: Vec<SymbolInfo>,
    /// `Symbol.for`'s registry, rebuilt from `symbols` after a load.
    #[serde(skip)]
    registry: AHashMap<JsString, SymbolId>,
    /// Shared with the frames running them, so a frame borrows no table that interning may grow.
    functions: Vec<Arc<Function>>,
    /// Every fed snippet, by feed index, for error previews and (later) a
    /// type checker's view of the session as one program. TODO(ts-typecheck)
    sources: Vec<Arc<str>>,
    /// The name each source runs under: a feed's script name or a module's path.
    #[serde(default)]
    source_names: Vec<String>,
    /// Byte offset of each line's start, per source, so locating a frame does
    /// not rescan the source.
    #[serde(skip)]
    line_starts: Vec<Vec<u32>>,
}

impl Interns {
    /// Rebuilds the string lookup a dump leaves out.
    pub fn restore_index(&mut self) {
        self.line_starts = self.sources.iter().map(|source| line_starts(source)).collect();
        self.atom_ids = self
            .atoms
            .iter()
            .enumerate()
            .map(|(index, text)| (text.clone(), AtomId(u32::try_from(index).expect("atom count fits u32"))))
            .collect();
        self.registry = self
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, info)| info.registered)
            .filter_map(|(index, info)| {
                let id = SymbolId(u32::try_from(index).expect("symbol count fits u32"));
                Some((info.description.clone()?, id))
            })
            .collect();
    }

    /// A table holding the static atoms and well-known symbols.
    pub fn new() -> Self {
        let mut this = Self {
            atoms: Vec::new(),
            atom_ids: AHashMap::new(),
            symbols: Vec::new(),
            registry: AHashMap::new(),
            functions: Vec::new(),
            sources: Vec::new(),
            source_names: Vec::new(),
            line_starts: Vec::new(),
        };
        for atom in <StaticAtom as strum::IntoEnumIterator>::iter() {
            let id = this.intern_untracked(JsString::from(atom.text()));
            debug_assert_eq!(id, atom.id(), "static atoms must be interned in declaration order");
        }
        for symbol in <WellKnownSymbol as strum::IntoEnumIterator>::iter() {
            let name: &'static str = symbol.into();
            let id = this.new_symbol(Some(JsString::from(format!("Symbol.{name}").as_str())));
            debug_assert_eq!(
                id,
                symbol.id(),
                "well-known symbols must be created in declaration order"
            );
        }
        this
    }

    /// Interns `text`, charging a new entry to the tracker.
    pub fn intern(&mut self, text: JsString, tracker: &ResourceTracker) -> Result<AtomId, monty_types::ResourceError> {
        if let Some(id) = self.atom_ids.get(&text) {
            return Ok(*id);
        }
        // the string is stored twice (table and lookup map) plus the map entry
        tracker.check_allocation(2 * text.len() * 2 + 64)?;
        Ok(self.intern_untracked(text))
    }

    /// Interns `text` without charging it: the static table and names the
    /// compiler already charged through the source.
    pub fn intern_untracked(&mut self, text: JsString) -> AtomId {
        if let Some(id) = self.atom_ids.get(&text) {
            return *id;
        }
        let id = AtomId(u32::try_from(self.atoms.len()).expect("more than 2**32 atoms"));
        self.atom_ids.insert(text.clone(), id);
        self.atoms.push(text);
        id
    }

    /// Interns Rust text.
    pub fn intern_str(&mut self, text: &str) -> AtomId {
        self.intern_untracked(JsString::from(text))
    }

    /// The text of an atom.
    #[inline]
    pub fn atom(&self, id: AtomId) -> &JsString {
        &self.atoms[id.index()]
    }

    /// Creates a fresh symbol.
    pub fn new_symbol(&mut self, description: Option<JsString>) -> SymbolId {
        let id = SymbolId(u32::try_from(self.symbols.len()).expect("more than 2**32 symbols"));
        self.symbols.push(SymbolInfo {
            description,
            registered: false,
            private: false,
        });
        id
    }

    /// A fresh private name for one evaluation of a class body.
    pub fn new_private_symbol(&mut self, description: JsString) -> SymbolId {
        let id = self.new_symbol(Some(description));
        self.symbols[id.0 as usize].private = true;
        id
    }

    /// Whether `id` is a class's private name.
    pub fn is_private(&self, id: SymbolId) -> bool {
        self.symbols[id.0 as usize].private
    }

    /// `Symbol.for(key)`: the registry's symbol for `key`, created on first use.
    pub fn registered_symbol(&mut self, key: JsString) -> SymbolId {
        if let Some(id) = self.registry.get(&key) {
            return *id;
        }
        let id = self.new_symbol(Some(key.clone()));
        self.symbols[id.index()].registered = true;
        self.registry.insert(key, id);
        id
    }

    /// A symbol's description.
    pub fn symbol(&self, id: SymbolId) -> &SymbolInfo {
        &self.symbols[id.index()]
    }

    /// Publishes a compiled function.
    pub fn add_function(&mut self, mut function: Function) -> FunctionId {
        let id = FunctionId(u32::try_from(self.functions.len()).expect("more than 2**32 functions"));
        function.id = id;
        self.functions.push(Arc::new(function));
        id
    }

    /// A compiled function.
    #[inline]
    pub fn function(&self, id: FunctionId) -> &Arc<Function> {
        &self.functions[id.index()]
    }

    /// How many functions are published; the next id a compilation assigns.
    pub fn function_count(&self) -> usize {
        self.functions.len()
    }

    /// Records a fed snippet or module and the name it runs under; its index
    /// is the source number function spans carry.
    pub fn add_source(&mut self, source: &str, name: &str) -> usize {
        self.sources.push(Arc::from(source));
        self.source_names.push(name.to_owned());
        self.line_starts.push(line_starts(source));
        self.sources.len() - 1
    }

    /// The name a source runs under.
    pub fn source_name(&self, index: usize) -> Option<&str> {
        self.source_names.get(index).map(String::as_str)
    }

    /// A fed snippet's text.
    pub fn source(&self, index: usize) -> Option<&Arc<str>> {
        self.sources.get(index)
    }

    /// Source `index` with its line table, for locating offsets in it.
    pub fn source_lines(&self, index: usize) -> Option<SourceLines<'_>> {
        Some(SourceLines {
            source: self.sources.get(index)?,
            starts: self.line_starts.get(index)?,
        })
    }
}

impl Default for Interns {
    fn default() -> Self {
        Self::new()
    }
}

/// The byte offset of each line's start in `source`.
pub(crate) fn line_starts(source: &str) -> Vec<u32> {
    let newlines = source.bytes().enumerate().filter(|(_, b)| *b == b'\n');
    iter::once(0)
        .chain(newlines.map(|(i, _)| u32::try_from(i + 1).unwrap_or(u32::MAX)))
        .collect()
}

/// A source with its line table.
#[derive(Clone, Copy)]
pub(crate) struct SourceLines<'a> {
    pub source: &'a str,
    pub starts: &'a [u32],
}

impl<'a> SourceLines<'a> {
    /// The zero-based line and character column of a byte offset, with the
    /// text of its line; an offset past the end lands on the last line.
    pub fn locate(&self, offset: u32) -> (usize, usize, &'a str) {
        let offset = (offset as usize).min(self.source.len());
        let line = self
            .starts
            .partition_point(|start| *start as usize <= offset)
            .saturating_sub(1);
        let line_start = self.starts.get(line).map_or(0, |start| *start as usize);
        let line_end = self
            .starts
            .get(line + 1)
            .map_or(self.source.len(), |next| *next as usize - 1);
        let column = self.source[line_start..offset].chars().count();
        (line, column, &self.source[line_start..line_end])
    }
}
