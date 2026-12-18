use std::{borrow::Cow, cmp::Ordering, fmt, iter, mem};

use ahash::AHashSet;
use monty_types::{FormatComplex, FormatFloat, MontyException, StackFrame, StringRepr, bytes_repr};
use num_bigint::BigInt;
use num_traits::{Num, ToPrimitive};
use ruff_python_ast::{
    self as ast, BoolOp, CmpOp, ConversionFlag as RuffConversionFlag, ElifElseClause, Expr as AstExpr,
    InterpolatedStringElement, Keyword, Number, Operator as AstOperator, ParameterWithDefault, Pattern as AstPattern,
    Singleton, Stmt, UnaryOp,
    name::Name,
    token::{TokenKind, Tokens},
    visitor::{Visitor, walk_expr},
};
use ruff_python_parser::{Mode, parse_expression_range};
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::{
    args::{ArgExprs, CallArg, CallKwarg, Kwarg},
    exception_private::{ExcType, ExcTypeExt, ExceptionRaise, RunError, SimpleException},
    expressions::{
        AssignTarget, Callable, CmpOperator, Comprehension, DictItem, Expr, ExprLoc, Identifier, ImportName, Literal,
        MatchCase, Node, Operator, Pattern, SequenceItem, Submodule, UnpackTarget,
    },
    fstring::{ConversionFlag, FStringPart, FormatSpec, ParsedFormatSpec, encode_format_spec},
    intern::{CompileInterns, StringId},
    source_map::{SourceMap, StackFrameExt},
    source_nesting::{ast_depth_exceeded, ast_too_deep, nesting_bound_exceeded, parse_shallow},
    stringize::stringize_annotation,
    types::long_int::{INT_MAX_STR_DIGITS, bigint_cmp_f64, check_bigint_str_digits_limit},
};

/// Maximum nesting depth for AST structures during parsing.
/// Matches CPython's limit of ~200 for nested parentheses.
/// This prevents stack overflow from deeply nested structures like `((((x,),),),)`.
///
/// ruff itself no longer limits recursion, so this is Monty's single limit:
/// enforced approximately by the pre-parse scan (`source_nesting`) on sources
/// over `CompileOptions::source_scan_threshold`, and exactly by this converter.
#[cfg(not(debug_assertions))]
pub const MAX_NESTING_DEPTH: u16 = 200;
/// In debug builds, we use a lower limit because stack frames are much larger
/// (no inlining, debug info, etc.). The limit is set conservatively to prevent
/// stack overflow while still catching the error before the recursion limit.
#[cfg(debug_assertions)]
pub const MAX_NESTING_DEPTH: u16 = 30;

/// Caps dotted-import components to bound quadratic storage for interned path prefixes.
pub const MAX_IMPORT_COMPONENTS: usize = 32;

/// `from __future__ import ...` features Monty accepts.
///
/// All but the last are inert in CPython too, having become mandatory by 3.7.
/// `annotations` binds nothing either, but is recorded on the module's code so
/// `typing.get_type_hints()` applies PEP 563's namespace rules.
const SUPPORTED_FUTURES: [&str; 9] = [
    "nested_scopes",
    "generators",
    "division",
    "absolute_import",
    "with_statement",
    "print_function",
    "unicode_literals",
    "generator_stop",
    "annotations",
];

/// `from __future__ import ...` features Monty does not implement, rejected
/// rather than silently ignored. `barry_as_FLUFL` (PEP 401) makes `<>` the
/// inequality operator and `!=` a `SyntaxError`; Monty parses neither
/// differently. With [`SUPPORTED_FUTURES`] this must cover CPython's
/// `all_feature_names` — a name in neither is reported as undefined.
const UNSUPPORTED_FUTURES: [&str; 1] = ["barry_as_FLUFL"];

/// A parameter in a function signature with optional default value.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ParsedParam {
    /// The parameter name.
    pub name: StringId,
    /// The default value expression (evaluated at definition time).
    pub default: Option<ExprLoc>,
}

/// A parsed function signature with all parameter types.
///
/// This intermediate representation captures the structure of Python function
/// parameters before name resolution. Default value expressions are stored
/// as unevaluated AST and will be evaluated during the prepare phase.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ParsedSignature {
    /// Positional-only parameters (before `/`).
    pub pos_args: Vec<ParsedParam>,
    /// Positional-or-keyword parameters.
    pub args: Vec<ParsedParam>,
    /// Variable positional parameter (`*args`).
    pub var_args: Option<StringId>,
    /// Keyword-only parameters (after `*` or `*args`).
    pub kwargs: Vec<ParsedParam>,
    /// Variable keyword parameter (`**kwargs`).
    pub var_kwargs: Option<StringId>,
}

impl ParsedSignature {
    /// Returns an iterator over all parameter names in the signature.
    ///
    /// Order: pos_args, args, var_args, kwargs, var_kwargs
    pub fn param_names(&self) -> impl Iterator<Item = StringId> + '_ {
        self.pos_args
            .iter()
            .map(|p| p.name)
            .chain(self.args.iter().map(|p| p.name))
            .chain(self.var_args.iter().copied())
            .chain(self.kwargs.iter().map(|p| p.name))
            .chain(self.var_kwargs.iter().copied())
    }

    /// Returns an iterator over every default-value expression in the signature.
    ///
    /// Defaults are evaluated at *definition* time in the **enclosing** scope,
    /// not inside the function being defined. Closure analysis relies on this:
    /// a name referenced by a default (e.g. `def inner(b=a)`) is a capture of
    /// the enclosing scope, so the cell-var pre-pass must scan these as well as
    /// the body (see `collect_cell_vars_from_node`). `*args`/`**kwargs` never
    /// carry defaults, so they are not included.
    pub fn default_exprs(&self) -> impl Iterator<Item = &ExprLoc> + '_ {
        self.pos_args
            .iter()
            .chain(self.args.iter())
            .chain(self.kwargs.iter())
            .filter_map(|p| p.default.as_ref())
    }
}

/// A raw (unprepared) function definition from the parser.
///
/// Contains the function name, signature, and body as parsed AST nodes.
/// During the prepare phase, this is transformed into `PreparedFunctionDef`
/// with resolved names and scope information.
#[derive(Debug, Clone)]
pub struct RawFunctionDef {
    /// The function name identifier (not yet resolved to a namespace index).
    pub name: Identifier,
    /// The parsed function signature with parameter names and default expressions.
    pub signature: ParsedSignature,
    /// The unprepared function body (names not yet resolved).
    pub body: Vec<ParseNode>,
    /// Whether this is an async function (`async def`).
    pub is_async: bool,
    /// Whether the body contains `yield` in its own scope, making a call create a generator.
    pub is_generator: bool,
    /// The `__annotate__(format)` function of an annotated `def` (PEP 649), built by
    /// [`Parser::synthesize_annotate`]; `None` when nothing is annotated.
    pub annotate: Option<Box<Self>>,
    /// Whether this is a synthesized `__annotate__`: every name but the `format`
    /// parameter resolves by name at run time and nothing is captured as a cell.
    pub is_annotate: bool,
    /// What precedes the name in the `__qualname__`; `None` when the qualname is the name.
    pub qualname_prefix: Option<StringId>,
    /// The cleaned docstring, `__doc__`.
    pub doc: Option<StringId>,
}

/// Type alias for parsed AST nodes (output of the parser).
///
/// This uses `Node<RawFunctionDef>` where function definitions contain their
/// full unprepared body. After the prepare phase, this becomes `PreparedNode`
/// (aka `Node<PreparedFunctionDef>`).
pub type ParseNode = Node<RawFunctionDef>;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Try<N> {
    pub body: Vec<N>,
    pub handlers: Vec<ExceptHandler<N>>,
    pub or_else: Vec<N>,
    pub finally: Vec<N>,
}

/// A parsed exception handler (except clause).
///
/// Represents `except ExcType as name:` or bare `except:` clauses.
/// The exception type and variable binding are both optional.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExceptHandler<N> {
    /// Exception type(s) to catch. None = bare except (catches all).
    pub exc_type: Option<ExprLoc>,
    /// Variable name for `except X as e:`. None = no binding.
    pub name: Option<Identifier>,
    /// Handler body statements.
    pub body: Vec<N>,
}

/// The `SyntaxError` an `eval()` / `exec()` snippet raises at runtime:
/// `msg (<string>, line N)`, as CPython's `SyntaxError.__str__` renders it.
pub(crate) fn syntax_error_in_snippet(msg: &str, position: CodeRange, source: &str) -> RunError {
    let (start, _, _) = SourceMap::new(source).resolve_range(position);
    SimpleException::new_msg(ExcType::SyntaxError, format!("{msg} (<string>, line {})", start.line)).into()
}

/// Builds a [`CodeRange`] from an interned filename and a ruff range.
///
/// Free rather than a `Parser` method so a syntax error raised before the parser
/// exists can be located the same way [`Parser::convert_range`] does.
fn code_range(filename: StringId, range: TextRange) -> CodeRange {
    CodeRange {
        filename,
        start_byte: range.start().into(),
        end_byte: range.end().into(),
    }
}

/// A parsed module body.
pub(crate) struct ParsedModule {
    pub nodes: Vec<ParseNode>,
    /// Whether the module runs under `from __future__ import annotations`,
    /// inherited or imported; the compiler stamps it on every `Code`.
    pub future_annotations: bool,
}

/// Parses code into a private interner overlay, discarded if any compilation stage fails.
/// `future_annotations` is the flag inherited from an earlier REPL feed.
pub(crate) fn parse_with_interner(
    code: &str,
    filename: &str,
    interner: &mut CompileInterns<'_>,
    future_annotations: bool,
) -> Result<ParsedModule, ParseError> {
    // Interned up front so a syntax error can be located without a `Parser`,
    // leaving the parser to be built once, fully populated, after parsing.
    let filename_id = interner.intern(filename);
    // Module sources are scanned for nesting by their entry points
    // (`MontyRun::new`, the REPL feeds), not here.
    parse_module_with_filename_id(code, filename_id, interner, usize::MAX, future_annotations)
}

/// [`parse_with_interner`] for a filename already interned — an `exec()`
/// snippet, whose `<string>` id is fresh per call so tracebacks can tell the
/// snippets apart, and which inherits its caller's `future_annotations`.
pub(crate) fn parse_module_with_filename_id(
    code: &str,
    filename_id: StringId,
    interner: &mut CompileInterns<'_>,
    source_scan_threshold: usize,
    future_annotations: bool,
) -> Result<ParsedModule, ParseError> {
    check_source_nesting(code, Mode::Module, filename_id, source_scan_threshold)?;
    // Not `parse_module`, which drops the AST itself on a syntax error, however deep.
    let parsed = parse_shallow(code, Mode::Module)
        .map_err(|range| ParseError::too_deeply_nested(code_range(filename_id, range)))?;
    if let Some(e) = parsed.errors().first() {
        return Err(ParseError::syntax(
            e.error.to_string(),
            code_range(filename_id, e.range()),
        ));
    }
    let parsed = parsed.try_into_module().expect("module mode parses to a module");
    // Harvested before `into_syntax` drops the token stream.
    let class_keyword_offsets = parsed
        .tokens()
        .iter()
        .filter(|token| token.kind() == TokenKind::Class)
        .map(Ranged::start)
        .collect();
    let mut parser = Parser::new(code, filename_id, interner, class_keyword_offsets, future_annotations);
    let nodes = parser.parse_statements(parsed.into_syntax().body)?;
    Ok(ParsedModule {
        nodes,
        future_annotations: parser.future_annotations,
    })
}

/// Parses `code` as a single expression, as `eval()` does.
///
/// Leading spaces and tabs are skipped, as CPython's `eval()` strips them, but
/// parsing starts at that offset in the full source so every position in the
/// result and in any error stays relative to what the caller passed.
/// `filename_id` is the snippet's fresh `<string>` id (see
/// [`parse_module_with_filename_id`]).
pub(crate) fn parse_expression_with_interner(
    code: &str,
    filename_id: StringId,
    interner: &mut CompileInterns<'_>,
    source_scan_threshold: usize,
) -> Result<ExprLoc, ParseError> {
    check_source_nesting(code, Mode::Expression, filename_id, source_scan_threshold)?;
    // ruff's lexer asserts the same `u32` bound on every source it parses.
    let end = TextSize::try_from(code.len()).expect("eval source exceeds u32 offsets");
    let start = end - TextSize::of(code.trim_start_matches([' ', '\t']));
    reject_leading_bom(code, start, filename_id)?;
    // `parse_expression_range` drops the AST itself on a syntax error, so a
    // source long enough to nest one too deep for that is measured first.
    if let Some(range) = ast_too_deep(&code[start.to_usize()..], Mode::Expression) {
        return Err(ParseError::too_deeply_nested(code_range(filename_id, range + start)));
    }
    let parsed = parse_expression_range(code, TextRange::new(start, end))
        .map_err(|e| ParseError::syntax(e.error.to_string(), code_range(filename_id, e.range())))?;
    if let Some(range) = trailing_indent(code, parsed.tokens()) {
        return Err(ParseError::syntax(
            "Unexpected indentation",
            code_range(filename_id, range),
        ));
    }
    // No `class` keywords can occur in a bare expression.
    // An expression holds no annotations, so the `__future__` state is moot.
    let mut parser = Parser::new(code, filename_id, interner, Vec::new(), false);
    parser.parse_expression(*parsed.into_syntax().body)
}

/// Rejects a byte-order mark at `start`, where an `eval()` or `exec()` snippet's
/// code begins, with CPython's `SyntaxError`.
///
/// ruff skips a BOM at offset 0, which suits a module read from a file, but
/// CPython treats one in a `str` snippet as an invalid character.
pub(crate) fn reject_leading_bom(code: &str, start: TextSize, filename_id: StringId) -> Result<(), ParseError> {
    if code[start.to_usize()..].starts_with('\u{feff}') {
        Err(ParseError::syntax(
            "invalid non-printable character U+FEFF",
            code_range(filename_id, TextRange::at(start, TextSize::of('\u{feff}'))),
        ))
    } else {
        Ok(())
    }
}

/// Finds a final indentation-only line in an `eval()` or `literal_eval()` input.
/// CPython raises an unexpected-indentation error for that line. Ruff accepts it.
///
/// A final line with no newline after it is not blank to CPython, so its
/// indentation counts. A form feed resets the column, as in CPython, and a line
/// continued by a backslash is not a new line at all.
pub(crate) fn trailing_indent(code: &str, tokens: &Tokens) -> Option<TextRange> {
    let line_start = code.rfind(['\n', '\r'])? + 1;
    let line = &code[line_start..];
    let column = line.chars().try_fold(0usize, |column, c| match c {
        ' ' => Some(column + 1),
        '\t' => Some(column / 8 * 8 + 8),
        '\x0c' => Some(0),
        _ => None,
    })?;
    if column == 0 {
        return None;
    }
    let start = TextSize::try_from(line_start).expect("eval source exceeds u32 offsets");
    // Ruff emits a newline token even after a comment, but skips an escaped newline.
    let newline = tokens.before(start).last()?;
    (newline.end() == start && matches!(newline.kind(), TokenKind::Newline | TokenKind::NonLogicalNewline))
        .then(|| TextRange::at(start, TextSize::of(line)))
}

/// [`check_source_nesting`] for a host vetting a snippet before compiling it,
/// producing the `SyntaxError` the compile would raise.
pub(crate) fn source_nesting_exception(
    code: &str,
    script_name: &str,
    source_scan_threshold: usize,
) -> Result<(), MontyException> {
    // The filename id is a compiler concern; the exception names the file itself.
    check_source_nesting(code, Mode::Module, StringId::default(), source_scan_threshold)
        .map_err(|e| e.into_python_exc(script_name, code))
}

/// [`source_nesting_exception`] for a source about to be type-checked, which
/// also rejects any expression nested deeper than [`MAX_NESTING_DEPTH`].
///
/// The compiler bounds expression depth itself, but ty walks the whole AST
/// first — annotations the compiler drops included — and a flat source such
/// as `1+1+...` builds one deep enough to overflow the stack.
///
/// # Errors
/// A located `SyntaxError` if source exceeds `u32::MAX` UTF-8 bytes or its nesting/depth limit.
pub fn type_check_nesting_exception(
    code: &str,
    script_name: &str,
    source_scan_threshold: usize,
) -> Result<(), MontyException> {
    source_nesting_exception(code, script_name, source_scan_threshold)?;
    match ast_depth_exceeded(code, MAX_NESTING_DEPTH) {
        Some(range) => {
            Err(ParseError::too_deeply_nested(code_range(StringId::default(), range))
                .into_python_exc(script_name, code))
        }
        None => Ok(()),
    }
}

/// Rejects source lengths that Ruff's 32-bit offsets cannot represent.
pub(crate) fn check_source_length(byte_len: usize, filename_id: StringId) -> Result<(), ParseError> {
    u32::try_from(byte_len).map(|_| ()).map_err(|_| {
        ParseError::syntax(
            "source exceeds maximum length of 4294967295 bytes",
            CodeRange {
                filename: filename_id,
                ..CodeRange::default()
            },
        )
    })
}

/// Rejects source above `u32::MAX` bytes regardless of `source_scan_threshold`.
/// Sources above `source_scan_threshold` also get a nesting check against [`MAX_NESTING_DEPTH`].
fn check_source_nesting(
    code: &str,
    mode: Mode,
    filename_id: StringId,
    source_scan_threshold: usize,
) -> Result<(), ParseError> {
    check_source_length(code.len(), filename_id)?;

    if code.len() > source_scan_threshold
        && let Some(range) = nesting_bound_exceeded(code, mode, MAX_NESTING_DEPTH)
    {
        Err(ParseError::too_deeply_nested(code_range(filename_id, range)))
    } else {
        Ok(())
    }
}

/// Parser for converting ruff AST to Monty's intermediate ParseNode representation.
///
/// Holds references to the source code and the caller's string interner for names.
/// The filename is interned once at construction and reused for all CodeRanges.
pub struct Parser<'a, 'i> {
    code: &'a str,
    /// Interned filename ID, used for all CodeRanges created by this parser.
    filename_id: StringId,
    /// Intern table for names (variables, functions, etc).
    interner: &'a mut CompileInterns<'i>,
    /// Remaining nesting depth budget for recursive structures.
    /// Starts at MAX_NESTING_DEPTH and decrements on each nested level.
    /// When it reaches zero, we return a "Source is too deeply nested" syntax error.
    depth_remaining: u16,
    /// Ascending source offsets of every `class` keyword, taken from the lexer.
    ///
    /// Ruff's AST is abstract — a `StmtClassDef` *is* a class statement, so it
    /// never records where `class` sat, and its range starts at the first
    /// decorator. CPython locates a statement at its keyword, so a decorated
    /// class's traceback frame needs the concrete position. Read only by
    /// [`Parser::class_keyword_range`].
    class_keyword_offsets: Vec<TextSize>,
    /// Whether the module runs under `from __future__ import annotations`:
    /// inherited by an `exec()` snippet or REPL feed, or set by the import.
    future_annotations: bool,
    /// Whether a `__future__` import may still appear: only a docstring and
    /// other `__future__` imports precede one, at module level.
    future_allowed: bool,
    in_try: bool,
    /// Where a `yield` parsed now would bind; see [`YieldScope`].
    yield_scope: YieldScope,
    comprehension: ComprehensionContext,
    /// The scopes enclosing the current position, outermost first, which qualify the `__qualname__`
    /// of a function defined here; empty at module level.
    qualname_scopes: Vec<QualnameScope>,
    /// Bytes of qualname prefixes interned so far, limited by [`Parser::qualname_budget`].
    qualname_bytes: usize,
    /// Names the current scope has declared `global`: a `def` or `class` of one is qualified by its name alone.
    global_names: AHashSet<StringId>,
}

/// One scope enclosing a definition, as its `__qualname__` names it.
#[derive(Debug, Clone, Copy)]
struct QualnameScope {
    /// The function, class, `<lambda>` or `<genexpr>` that opens the scope.
    name: StringId,
    /// Whether definitions inside are its locals (`f.<locals>.`) rather than members (`C.`).
    locals: bool,
    /// The interned prefix through this scope, once a definition inside has needed it.
    prefix: Option<StringId>,
}

impl QualnameScope {
    fn separator(self) -> &'static str {
        if self.locals { ".<locals>." } else { "." }
    }
}

/// The parser state [`Parser::enter_qualname_scope`] replaced, for [`Parser::exit_qualname_scope`].
struct OuterQualnameScope {
    /// The whole chain, when a `global` definition started a new one.
    replaced: Option<Vec<QualnameScope>>,
    depth: usize,
    global_names: AHashSet<StringId>,
}

/// Qualname prefix bytes a parse may intern per source byte, plus [`QUALNAME_BYTES_BASE`].
const QUALNAME_BYTES_PER_SOURCE_BYTE: usize = 4;

/// Qualname prefix bytes every parse may intern, whatever its size.
const QUALNAME_BYTES_BASE: usize = 1 << 20;

/// Syntax restrictions inherited through nested comprehensions.
#[derive(Default)]
struct ComprehensionContext {
    /// Assignment expressions are forbidden here, even in nested scopes.
    in_iterable: bool,
    /// An `await` here would make a generator expression asynchronous.
    in_generator: bool,
}

/// The scope a `yield` would belong to, tracked so the enclosing `def` or `lambda`
/// learns it is a generator and misplaced yields get CPython's `SyntaxError`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YieldScope {
    /// Module or class body, where `yield` is an error.
    Outside,
    /// A `def` or `lambda` body; `yields` records whether one has been seen, and
    /// `is_async` rejects `yield from`.
    Function {
        yields: bool,
        is_async: bool,
    },
    /// A comprehension's own scope, named for the error message. Its first
    /// iterable is evaluated in the enclosing scope, so it is not in here.
    Comprehension(&'static str),
    GeneratorExpression,
}

impl<'a, 'i> Parser<'a, 'i> {
    fn new(
        code: &'a str,
        filename_id: StringId,
        interner: &'a mut CompileInterns<'i>,
        class_keyword_offsets: Vec<TextSize>,
        future_annotations: bool,
    ) -> Self {
        Self {
            code,
            filename_id,
            interner,
            depth_remaining: MAX_NESTING_DEPTH,
            class_keyword_offsets,
            future_annotations,
            future_allowed: true,
            in_try: false,
            yield_scope: YieldScope::Outside,
            comprehension: ComprehensionContext::default(),
            qualname_scopes: Vec::new(),
            qualname_bytes: 0,
            global_names: AHashSet::new(),
        }
    }

    fn parse_statements(
        &mut self,
        statements: impl IntoIterator<Item = Stmt, IntoIter: ExactSizeIterator>,
    ) -> Result<Vec<ParseNode>, ParseError> {
        // Explicit pre-allocation matters here — `.map(..).collect::<Result<Vec<_>, _>>()`
        // does NOT pre-size the output. Collecting into `Result<Vec<_>, _>` runs the
        // iterator through `iter::try_process`'s `Shunt` adapter (so an `Err` can
        // short-circuit), and `Shunt`'s `size_hint` lower bound is 0 — which loses
        // the `TrustedLen` specialization that would otherwise forward the source
        // iterator's length. Each `Stmt` maps to exactly one `ParseNode`.
        //
        // Accepting `IntoIterator<Item = Stmt, IntoIter: ExactSizeIterator>` lets callers
        // pass either `Vec<Stmt>` or ruff's `ThinVec<Stmt>` without an intermediate copy.
        let iter = statements.into_iter();
        let mut out = Vec::with_capacity(iter.len());
        for (index, stmt) in iter.enumerate() {
            // Any other statement, including one whose body this is, ends the
            // stretch of the file where `__future__` imports are allowed.
            if self.future_allowed && !(is_future_import(&stmt) || (index == 0 && is_docstring(&stmt))) {
                self.future_allowed = false;
            }
            out.push(self.parse_statement(stmt)?);
        }
        Ok(out)
    }

    /// Folds Ruff's flat clauses into right-nested `Node::If` nodes.
    /// Charge every enclosing `elif` before parsing the tail of the chain.
    fn parse_elif_else_clauses(&mut self, clauses: Vec<ElifElseClause>) -> Result<Vec<ParseNode>, ParseError> {
        for test in clauses.iter().filter_map(|clause| clause.test.as_ref()) {
            self.decr_depth_remaining(|| test.range())?;
        }
        let mut tail: Vec<ParseNode> = Vec::new();
        for clause in clauses.into_iter().rev() {
            match clause.test {
                Some(test) => {
                    let test = self.parse_expression(test)?;
                    let body = self.parse_statements(clause.body)?;
                    let or_else = tail;
                    tail = vec![Node::If { test, body, or_else }];
                    self.depth_remaining += 1;
                }
                None => {
                    tail = self.parse_statements(clause.body)?;
                }
            }
        }
        Ok(tail)
    }

    /// Parses an exception handler (except clause).
    ///
    /// Handles `except:`, `except ExcType:`, and `except ExcType as name:` forms.
    fn parse_except_handler(
        &mut self,
        handler: ruff_python_ast::ExceptHandler,
    ) -> Result<ExceptHandler<ParseNode>, ParseError> {
        let ruff_python_ast::ExceptHandler::ExceptHandler(h) = handler;
        let exc_type = match h.type_ {
            Some(expr) => Some(self.parse_expression(*expr)?),
            None => None,
        };
        let name = h.name.map(|n| self.identifier(&n.id, n.range));
        let body = self.parse_statements(h.body)?;
        Ok(ExceptHandler { exc_type, name, body })
    }

    /// Parses `match SUBJECT:` and its `case` clauses into [`Node::Match`].
    fn parse_match(&mut self, m: ast::StmtMatch) -> Result<ParseNode, ParseError> {
        let position = self.convert_range(m.range);
        let subject = self.parse_expression(*m.subject)?;
        let cases = m
            .cases
            .into_iter()
            .map(|case| self.parse_match_case(case))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Node::Match {
            subject,
            cases,
            position,
        })
    }

    /// Parses one `case PATTERN [if GUARD]:` clause.
    fn parse_match_case(&mut self, case: ast::MatchCase) -> Result<MatchCase<ParseNode>, ParseError> {
        let position = self.convert_range(case.pattern.range());
        let pattern = self.parse_pattern(case.pattern)?;
        let guard = match case.guard {
            Some(guard) => Some(self.parse_expression(*guard)?),
            None => None,
        };
        let body = self.parse_statements(case.body)?;
        Ok(MatchCase {
            pattern,
            guard,
            body,
            position,
        })
    }

    /// Parses a pattern, charging each nesting level against the depth budget
    /// like [`Self::parse_expression`], so a deeply nested pattern cannot
    /// overflow the host stack in the prepare and compile passes.
    fn parse_pattern(&mut self, pattern: AstPattern) -> Result<Pattern, ParseError> {
        self.decr_depth_remaining(|| pattern.range())?;
        let result = self.parse_pattern_impl(pattern);
        self.depth_remaining += 1;
        result
    }

    /// Converts one Ruff pattern, raising the shape errors CPython's compiler
    /// raises: two starred names, duplicate constant mapping keys and repeated
    /// class attributes. Context-dependent errors (duplicate captures,
    /// unreachable irrefutable patterns, mismatched alternatives) belong to the
    /// bytecode compiler.
    fn parse_pattern_impl(&mut self, pattern: AstPattern) -> Result<Pattern, ParseError> {
        match pattern {
            AstPattern::MatchValue(p) => Ok(Pattern::Value(self.parse_expression(*p.value)?)),
            AstPattern::MatchSingleton(p) => {
                let literal = match p.value {
                    Singleton::None => Literal::None,
                    Singleton::True => Literal::Bool(true),
                    Singleton::False => Literal::Bool(false),
                };
                let position = self.convert_range(p.range);
                Ok(Pattern::Singleton(ExprLoc::new(position, Expr::Literal(literal))))
            }
            AstPattern::MatchSequence(p) => {
                let position = self.convert_range(p.range);
                let patterns = self.parse_patterns(p.patterns)?;
                let stars = patterns.iter().filter(|p| matches!(p, Pattern::Star { .. })).count();
                if stars > 1 {
                    Err(ParseError::syntax(
                        "multiple starred names in sequence pattern",
                        position,
                    ))
                } else {
                    Ok(Pattern::Sequence { patterns, position })
                }
            }
            AstPattern::MatchMapping(p) => {
                let position = self.convert_range(p.range);
                check_subpattern_count(p.keys.len(), "mapping", position)?;
                let keys = p
                    .keys
                    .into_iter()
                    .map(|key| self.parse_expression(key))
                    .collect::<Result<Vec<_>, _>>()?;
                self.check_duplicate_mapping_keys(&keys, position)?;
                let patterns = self.parse_patterns(p.patterns)?;
                let rest = p.rest.map(|name| self.identifier(&name.id, name.range));
                Ok(Pattern::Mapping {
                    keys,
                    patterns,
                    rest,
                    position,
                })
            }
            AstPattern::MatchClass(p) => {
                let position = self.convert_range(p.range);
                check_subpattern_count(
                    p.arguments.patterns.len() + p.arguments.keywords.len(),
                    "class",
                    position,
                )?;
                let cls = self.parse_expression(*p.cls)?;
                let patterns = self.parse_patterns(p.arguments.patterns)?;
                let mut kwd_attrs: Vec<StringId> = Vec::with_capacity(p.arguments.keywords.len());
                let mut kwd_patterns = Vec::with_capacity(p.arguments.keywords.len());
                for keyword in p.arguments.keywords {
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    let attr = self.interner.intern(&keyword.attr.id);
                    let pattern = self.parse_pattern(keyword.pattern)?;
                    // CPython anchors the diagnostic on the repeated keyword's sub-pattern.
                    if kwd_attrs.contains(&attr) {
                        return Err(ParseError::syntax(
                            format!("attribute name repeated in class pattern: {}", keyword.attr.id),
                            pattern.position(),
                        ));
                    }
                    kwd_attrs.push(attr);
                    kwd_patterns.push(pattern);
                }
                Ok(Pattern::Class {
                    cls,
                    patterns,
                    kwd_attrs,
                    kwd_patterns,
                    position,
                })
            }
            AstPattern::MatchStar(p) => Ok(Pattern::Star {
                name: p.name.map(|name| self.identifier(&name.id, name.range)),
                position: self.convert_range(p.range),
            }),
            AstPattern::MatchAs(p) => {
                let position = self.convert_range(p.range);
                let pattern = match p.pattern {
                    Some(inner) => Some(Box::new(self.parse_pattern(*inner)?)),
                    None => None,
                };
                let name = p.name.map(|name| self.identifier(&name.id, name.range));
                Ok(Pattern::As {
                    pattern,
                    name,
                    position,
                })
            }
            AstPattern::MatchOr(p) => Ok(Pattern::Or {
                patterns: self.parse_patterns(p.patterns)?,
                position: self.convert_range(p.range),
            }),
        }
    }

    fn parse_patterns(&mut self, patterns: impl IntoIterator<Item = AstPattern>) -> Result<Vec<Pattern>, ParseError> {
        patterns.into_iter().map(|p| self.parse_pattern(p)).collect()
    }

    /// Rejects a mapping pattern that checks one constant key twice (`{1: a, 1: b}`),
    /// as CPython's compiler does. Keys compare by Python equality, so `1`, `1.0`
    /// and `True` collide; dotted-name keys are runtime values and are not checked.
    /// The pairwise scan is bounded by [`check_subpattern_count`]; each key is
    /// folded once beforehand, so it never re-clones a big integer per pair.
    fn check_duplicate_mapping_keys(&self, keys: &[ExprLoc], position: CodeRange) -> Result<(), ParseError> {
        let folded: Vec<FoldedKey<'_>> = keys
            .iter()
            .filter_map(|key| ConstantKey::of(key, self.interner))
            .map(|key| FoldedKey {
                key,
                number: key.number(self.interner),
            })
            .collect();
        for (i, constant) in folded.iter().enumerate() {
            if folded[..i].iter().any(|seen| seen.py_eq(constant)) {
                let constant = constant.key;
                // CPython's compiler raises `ValueError` formatting a key past the digit limit.
                let msg = match constant.repr(self.interner) {
                    Some(repr) => format!("mapping pattern checks duplicate key ({repr})"),
                    None => format!(
                        "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion; use \
                         sys.set_int_max_str_digits() to increase the limit"
                    ),
                };
                return Err(ParseError::syntax(msg, position));
            }
        }
        Ok(())
    }

    fn parse_statement(&mut self, statement: Stmt) -> Result<ParseNode, ParseError> {
        self.decr_depth_remaining(|| statement.range())?;
        let result = self.parse_statement_impl(statement);
        self.depth_remaining += 1;
        result
    }

    fn parse_statement_impl(&mut self, statement: Stmt) -> Result<ParseNode, ParseError> {
        match statement {
            Stmt::FunctionDef(function) => {
                let (def, decorators) = self.parse_function_def(function)?;
                Ok(Node::FunctionDef { def, decorators })
            }
            Stmt::ClassDef(c) => self.parse_class_def(c),
            Stmt::Return(ast::StmtReturn { value, .. }) => Ok(Node::Return(match value {
                Some(value) => Some(self.parse_expression(*value)?),
                None => None,
            })),
            Stmt::Delete(d) => self.parse_delete(d.targets),
            Stmt::TypeAlias(t) => Err(ParseError::not_implemented("type aliases", self.convert_range(t.range))),
            Stmt::Assign(ast::StmtAssign {
                mut targets,
                value,
                range,
                ..
            }) => {
                // Ruff represents chained assignments (`a = b = 1`) as a single
                // `StmtAssign` with multiple targets. For the common single-target
                // case we produce the existing per-shape nodes so the hot path stays
                // flat; only chained assignments are lowered into `Node::ChainAssign`.
                match targets.len() {
                    0 => Err(ParseError::syntax(
                        "Assignment with no targets".to_string(),
                        self.convert_range(range),
                    )),
                    1 => {
                        let target = targets.pop().expect("len == 1");
                        self.parse_assignment(target, *value)
                    }
                    _ => self.parse_chained_assignment(targets, *value),
                }
            }
            Stmt::AugAssign(ast::StmtAugAssign { target, op, value, .. }) => {
                let op = convert_op(op);
                let value = self.parse_expression(*value)?;
                match *target {
                    AstExpr::Subscript(ast::ExprSubscript {
                        value: object,
                        slice,
                        range,
                        ..
                    }) => Ok(Node::SubscriptOpAssign {
                        target: self.parse_expression(*object)?,
                        index: self.parse_expression(*slice)?,
                        op,
                        value,
                        target_position: self.convert_range(range),
                    }),
                    AstExpr::Attribute(ast::ExprAttribute {
                        value: object,
                        attr,
                        range,
                        ..
                    }) => Ok(Node::AttrOpAssign {
                        object: self.parse_expression(*object)?,
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        attr: self.interner.intern(attr.id()),
                        op,
                        value,
                        target_position: self.convert_range(range),
                    }),
                    other => Ok(Node::OpAssign {
                        target: self.parse_identifier(other)?,
                        op,
                        value,
                    }),
                }
            }
            Stmt::AnnAssign(ast::StmtAnnAssign {
                target,
                annotation,
                value,
                ..
            }) => {
                self.check_annotation(&annotation)?;
                match value {
                    Some(value) => self.parse_assignment(*target, *value),
                    None => Ok(Node::Pass),
                }
            }
            Stmt::For(ast::StmtFor {
                is_async,
                target,
                iter,
                body,
                orelse,
                range,
                ..
            }) => {
                if is_async {
                    return Err(ParseError::not_implemented(
                        "async for loops",
                        self.convert_range(range),
                    ));
                }
                Ok(Node::For {
                    target: self.parse_unpack_target_root(*target)?,
                    iter: self.parse_expression(*iter)?,
                    body: self.parse_statements(body)?,
                    or_else: self.parse_statements(orelse)?,
                })
            }
            Stmt::While(ast::StmtWhile { test, body, orelse, .. }) => Ok(Node::While {
                test: self.parse_expression(*test)?,
                body: self.parse_statements(body)?,
                or_else: self.parse_statements(orelse)?,
            }),
            Stmt::If(ast::StmtIf {
                test,
                body,
                elif_else_clauses,
                ..
            }) => {
                let test = self.parse_expression(*test)?;
                let body = self.parse_statements(body)?;
                let or_else = self.parse_elif_else_clauses(elif_else_clauses)?;
                Ok(Node::If { test, body, or_else })
            }
            Stmt::With(ast::StmtWith {
                is_async,
                items,
                body,
                range,
                ..
            }) => {
                if is_async {
                    return Err(ParseError::not_implemented(
                        "async context managers (async with)",
                        self.convert_range(range),
                    ));
                }
                if items.is_empty() {
                    return Err(ParseError::syntax(
                        "with statement requires at least one context manager",
                        self.convert_range(range),
                    ));
                }
                // Multi-item `with a() as x, b() as y:` is desugared into nested
                // `with` blocks at parse time: the outer `with` runs `a()` and
                // wraps an inner `with` running `b()`, which wraps the user body.
                // CPython evaluates context exprs left-to-right and exits them
                // right-to-left, which is exactly the nested-block semantics —
                // so the lowering is faithful and avoids needing multi-context
                // support in the compiler / VM.
                let position = self.convert_range(range);
                let outer_budget = self.depth_remaining;
                // The body sits beneath every synthetic `With` node.
                for _ in 1..items.len() {
                    self.decr_depth_remaining(|| range)?;
                }
                let item_budgets = (self.depth_remaining..=outer_budget).rev();
                let body = self.parse_statements(body)?;
                let mut parsed_items: Vec<(ExprLoc, Option<UnpackTarget>)> = items
                    .into_iter()
                    .zip(item_budgets)
                    .map(|(item, item_budget)| -> Result<_, ParseError> {
                        self.depth_remaining = item_budget;
                        let context = self.parse_expression(item.context_expr)?;
                        let target = match item.optional_vars {
                            Some(expr) => Some(self.parse_unpack_target_root(*expr)?),
                            None => None,
                        };
                        Ok((context, target))
                    })
                    .collect::<Result<_, _>>()?;
                self.depth_remaining = outer_budget;

                // Fold from the body out to the first context manager.
                let (last_context, last_target) = parsed_items.pop().expect("checked non-empty above");
                let mut node = Node::With {
                    context: last_context,
                    target: last_target,
                    body,
                    position,
                };
                while let Some((context, target)) = parsed_items.pop() {
                    node = Node::With {
                        context,
                        target,
                        body: vec![node],
                        position,
                    };
                }
                Ok(node)
            }
            Stmt::Match(m) => self.parse_match(m),
            Stmt::Raise(ast::StmtRaise { exc, cause, .. }) => {
                let exc = match exc {
                    Some(expr) => Some(self.parse_expression(*expr)?),
                    None => None,
                };
                let cause = match cause {
                    Some(expr) => Some(self.parse_expression(*expr)?),
                    None => None,
                };
                Ok(Node::Raise { exc, cause })
            }
            Stmt::Try(ast::StmtTry {
                body,
                handlers,
                orelse,
                finalbody,
                is_star,
                range,
                ..
            }) => {
                if is_star {
                    Err(ParseError::not_implemented(
                        "exception groups (try*/except*)",
                        self.convert_range(range),
                    ))
                } else {
                    let outer_try = mem::replace(&mut self.in_try, true);
                    let body = self.parse_statements(body)?;
                    let handlers = handlers
                        .into_iter()
                        .map(|h| self.parse_except_handler(h))
                        .collect::<Result<Vec<_>, _>>()?;
                    let or_else = self.parse_statements(orelse)?;
                    let finally = self.parse_statements(finalbody)?;
                    self.in_try = outer_try;
                    Ok(Node::Try(Try {
                        body,
                        handlers,
                        or_else,
                        finally,
                    }))
                }
            }
            Stmt::Assert(ast::StmtAssert { test, msg, .. }) => {
                let test = self.parse_expression(*test)?;
                let msg = match msg {
                    Some(m) => Some(self.parse_expression(*m)?),
                    None => None,
                };
                Ok(Node::Assert { test, msg })
            }
            Stmt::Import(ast::StmtImport {
                names, is_lazy, range, ..
            }) => {
                let position = self.convert_range(range);
                if is_lazy {
                    self.check_lazy_import_scope(range, "lazy import")?;
                }
                let import_names = names
                    .iter()
                    .map(|alias_node| {
                        let (module_name, submodules) = self.import_path("", &alias_node.name, position)?;
                        // `import a.b` loads `a.b` but binds `a`; an alias binds `a.b` itself.
                        let binds_top_level = alias_node.asname.is_none() && !submodules.is_empty();
                        // The binding name is the alias if present, otherwise the module
                        // name (or its top-level package when dotted).
                        let binding_name = alias_node
                            .asname
                            .as_ref()
                            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                            .map_or(module_name, |n| self.interner.intern(&n.id));
                        let binding = Identifier::new(binding_name, position);
                        Ok(ImportName {
                            module_name,
                            submodules,
                            binds_top_level,
                            binding,
                        })
                    })
                    .collect::<Result<_, ParseError>>()?;
                Ok(Node::Import {
                    names: import_names,
                    lazy: is_lazy,
                })
            }
            Stmt::ImportFrom(ast::StmtImportFrom {
                module,
                names,
                level,
                range,
                is_lazy,
                ..
            }) => {
                let position = self.convert_range(range);
                if is_lazy {
                    if level == 0 && module.as_ref().is_some_and(|m| m.as_str() == "__future__") {
                        return Err(ParseError::syntax(
                            "lazy from __future__ import is not allowed",
                            self.lazy_keyword_range(range),
                        ));
                    }
                    self.check_lazy_import_scope(range, "lazy from ... import")?;
                }
                // Compiler directives, not real imports: they bind nothing and lower
                // to a no-op, so real-world modules import cleanly. Anything Monty
                // does not implement is rejected rather than quietly failing to do
                // what it says. `level == 0` keeps `from .__future__ import x` an
                // ordinary relative import.
                if level == 0 && module.as_ref().is_some_and(|m| m.as_str() == "__future__") {
                    if !self.future_allowed {
                        return Err(ParseError::syntax(
                            "from __future__ imports must occur at the beginning of the file",
                            position,
                        ));
                    }
                    return match names
                        .iter()
                        .find(|a| a.asname.is_some() || !SUPPORTED_FUTURES.contains(&a.name.id.as_str()))
                    {
                        Some(alias) if UNSUPPORTED_FUTURES.contains(&alias.name.id.as_str()) => {
                            Err(ParseError::not_implemented(
                                format!("the '{}' future feature", alias.name.id),
                                self.convert_range(alias.range),
                            ))
                        }
                        // Name checks come first so an aliased unknown feature is
                        // reported as undefined, as CPython does.
                        Some(alias) if !SUPPORTED_FUTURES.contains(&alias.name.id.as_str()) => Err(ParseError::syntax(
                            format!("future feature {} is not defined", alias.name.id),
                            self.convert_range(alias.range),
                        )),
                        // A known feature, so the alias is what selected it. An
                        // alias asks to bind a name and a no-op binds nothing, so
                        // accepting it would fail exactly the way this branch
                        // exists to prevent — the `NameError` would surface later,
                        // far from the import.
                        Some(alias) => Err(ParseError::not_implemented(
                            "aliasing a `__future__` feature",
                            self.convert_range(alias.range),
                        )),
                        None => {
                            if names.iter().any(|a| a.name.id.as_str() == "annotations") {
                                self.future_annotations = true;
                            }
                            Ok(Node::Pass)
                        }
                    };
                }
                // For `..pkg.mod`, the VM resolves `..` against the importing module's `__package__`.
                let dots = ".".repeat(level as usize);
                let module = module.as_ref().map_or("", |m| m.as_str());
                let (module_name, submodules) = self.import_path(&dots, module, position)?;
                // The grammar only allows `*` as the sole imported name.
                if let [alias] = names.as_slice()
                    && alias.name.as_str() == "*"
                {
                    if is_lazy {
                        return Err(ParseError::syntax("lazy from ... import * is not allowed", position));
                    }
                    return Ok(Node::ImportStar {
                        module_name,
                        submodules,
                        position,
                        star_position: self.convert_range(alias.range),
                    });
                }
                // Parse the imported names
                let names = names
                    .iter()
                    .map(|alias| {
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        let name = self.interner.intern(&alias.name);
                        // The binding name is the alias if provided, otherwise the import name
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        let binding_name = alias.asname.as_ref().map_or(name, |n| self.interner.intern(&n.id));
                        // Create an unresolved identifier (namespace slot will be set during prepare)
                        let binding = Identifier::new(binding_name, position);
                        Ok((name, binding))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Node::ImportFrom {
                    module_name,
                    submodules,
                    names,
                    lazy: is_lazy,
                    position,
                })
            }
            Stmt::Global(ast::StmtGlobal { names, range, .. }) => {
                let names: Vec<StringId> = names
                    .iter()
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    .map(|id| self.interner.intern(&self.code[id.range]))
                    .collect();
                self.global_names.extend(&names);
                Ok(Node::Global {
                    position: self.convert_range(range),
                    names,
                })
            }
            Stmt::Nonlocal(ast::StmtNonlocal { names, range, .. }) => {
                let names = names
                    .iter()
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    .map(|id| self.interner.intern(&self.code[id.range]))
                    .collect();
                Ok(Node::Nonlocal {
                    position: self.convert_range(range),
                    names,
                })
            }
            Stmt::Expr(ast::StmtExpr { value, .. }) => self.parse_expression(*value).map(Node::Expr),
            Stmt::Pass(_) => Ok(Node::Pass),
            Stmt::Break(b) => Ok(Node::Break {
                position: self.convert_range(b.range),
            }),
            Stmt::Continue(c) => Ok(Node::Continue {
                position: self.convert_range(c.range),
            }),
            Stmt::IpyEscapeCommand(i) => Err(ParseError::not_implemented(
                "IPython escape commands",
                self.convert_range(i.range),
            )),
        }
    }

    /// Parses a `def` into a [`RawFunctionDef`] plus its decorators.
    ///
    /// Shared by the top-level `Stmt::FunctionDef` arm and by class-body method
    /// parsing in [`parse_class_def`](Self::parse_class_def). The decorators are
    /// returned separately because they belong to the statement, not the function
    /// (see [`Node::FunctionDef`]). Class-body methods use the same decorator path.
    fn parse_function_def(
        &mut self,
        mut function: ast::StmtFunctionDef,
    ) -> Result<(RawFunctionDef, Vec<ExprLoc>), ParseError> {
        let decorators = self.parse_decorators(function.decorator_list)?;
        let annotations = self.take_function_annotations(&mut function.parameters, function.returns.take());

        let params = &function.parameters;

        // Parse positional-only parameters (before /)
        let pos_args = self.parse_params_with_defaults(&params.posonlyargs)?;

        // Parse positional-or-keyword parameters
        let args = self.parse_params_with_defaults(&params.args)?;

        // Parse *args
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let var_args = params.vararg.as_ref().map(|p| self.interner.intern(&p.name.id));

        // Parse keyword-only parameters (after * or *args)
        let kwargs = self.parse_params_with_defaults(&params.kwonlyargs)?;

        // Parse **kwargs
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let var_kwargs = params.kwarg.as_ref().map(|p| self.interner.intern(&p.name.id));

        let signature = ParsedSignature {
            pos_args,
            args,
            var_args,
            kwargs,
            var_kwargs,
        };

        let name = self.identifier(&function.name.id, function.name.range);
        let qualname_prefix = self.qualname_prefix(name.name_id, name.position)?;
        let doc = self.docstring(&function.body);
        let annotate = if annotations.is_empty() {
            None
        } else {
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            let annotate_id = self.interner.intern("__annotate__");
            Some(Box::new(self.synthesize_annotate(
                annotations,
                annotate_id,
                name.name_id,
                name.position,
            )?))
        };
        // Parse function body recursively, recording whether its own scope yields.
        let is_async = function.is_async;
        let (body, is_generator) = self.in_qualname_scope(name.name_id, true, |parser| {
            parser.in_function_scope(is_async, |parser| parser.parse_statements(function.body))
        })?;
        if is_async && is_generator {
            return Err(ParseError::not_implemented(
                "async generator functions",
                self.convert_range(function.range),
            ));
        }

        Ok((
            RawFunctionDef {
                name,
                signature,
                body,
                is_async,
                is_generator,
                annotate,
                is_annotate: false,
                qualname_prefix,
                doc,
            },
            decorators,
        ))
    }

    /// The `__qualname__` prefix of a `def` or `class` named `name_id` in the current scope:
    /// `None` at module level or when the scope declared the name `global`.
    fn qualname_prefix(&mut self, name_id: StringId, position: CodeRange) -> Result<Option<StringId>, ParseError> {
        if self.global_names.contains(&name_id) {
            Ok(None)
        } else {
            self.current_qualname_prefix(position)
        }
    }

    /// Interns the prefix the current scopes give a definition, once per scope and only when
    /// something defined there needs it, so siblings share one string.
    ///
    /// Each prefix repeats every enclosing name, so the total is limited to
    /// [`Self::qualname_budget`] to keep hostile source from multiplying memory.
    fn current_qualname_prefix(&mut self, position: CodeRange) -> Result<Option<StringId>, ParseError> {
        let Some(innermost) = self.qualname_scopes.last() else {
            return Ok(None);
        };
        if let Some(prefix) = innermost.prefix {
            return Ok(Some(prefix));
        }
        let len: usize = self
            .qualname_scopes
            .iter()
            .map(|scope| self.interner.get_str(scope.name).len() + scope.separator().len())
            .sum();
        self.qualname_bytes += len;
        if self.qualname_bytes > self.qualname_budget() {
            return Err(ParseError::syntax(
                "qualified names are too long: nested definitions repeat enclosing names too often",
                position,
            ));
        }
        let mut text = String::with_capacity(len);
        for scope in &self.qualname_scopes {
            text.push_str(self.interner.get_str(scope.name));
            text.push_str(scope.separator());
        }
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let prefix = self.interner.intern(&text);
        if let Some(innermost) = self.qualname_scopes.last_mut() {
            innermost.prefix = Some(prefix);
        }
        Ok(Some(prefix))
    }

    /// The most qualname prefix bytes a parse may intern: generous for real code, whose
    /// prefixes total well under its own size, but linear in the source.
    fn qualname_budget(&self) -> usize {
        self.code.len().saturating_mul(QUALNAME_BYTES_PER_SOURCE_BYTE) + QUALNAME_BYTES_BASE
    }

    /// Runs `parse` in the scope of the definition `name_id`, which qualifies the definitions
    /// inside it by `name.<locals>.` when `locals` (a function) or `name.` (a class or generator
    /// expression). A `global` definition starts a new chain, as its qualname is its name.
    fn in_qualname_scope<T>(&mut self, name_id: StringId, locals: bool, parse: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.enter_qualname_scope(name_id, locals);
        let result = parse(self);
        self.exit_qualname_scope(outer);
        result
    }

    /// Opens the scope [`Self::in_qualname_scope`] runs in; pass the result to [`Self::exit_qualname_scope`].
    fn enter_qualname_scope(&mut self, name_id: StringId, locals: bool) -> OuterQualnameScope {
        let replaced = self
            .global_names
            .contains(&name_id)
            .then(|| mem::take(&mut self.qualname_scopes));
        let depth = self.qualname_scopes.len();
        self.qualname_scopes.push(QualnameScope {
            name: name_id,
            locals,
            prefix: None,
        });
        OuterQualnameScope {
            replaced,
            depth,
            global_names: mem::take(&mut self.global_names),
        }
    }

    /// Restores the scopes [`Self::enter_qualname_scope`] replaced.
    fn exit_qualname_scope(&mut self, outer: OuterQualnameScope) {
        self.global_names = outer.global_names;
        match outer.replaced {
            Some(scopes) => self.qualname_scopes = scopes,
            None => self.qualname_scopes.truncate(outer.depth),
        }
    }

    /// Interns the cleaned docstring when `body` starts with a string literal.
    fn docstring(&mut self, body: &[Stmt]) -> Option<StringId> {
        match body.first() {
            Some(Stmt::Expr(ast::StmtExpr { value, .. })) => match &**value {
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                AstExpr::StringLiteral(literal) => Some(self.interner.intern(&clean_doc(literal.value.to_str()))),
                _ => None,
            },
            _ => None,
        }
    }

    /// Takes a `def`'s parameter and return annotations out of the signature in source order.
    fn take_function_annotations(
        &mut self,
        params: &mut ast::Parameters,
        returns: Option<Box<AstExpr>>,
    ) -> Vec<(StringId, Box<AstExpr>)> {
        let ast::Parameters {
            posonlyargs,
            args,
            vararg,
            kwonlyargs,
            kwarg,
            ..
        } = params;
        let mut annotations: Vec<(StringId, Box<AstExpr>)> = posonlyargs
            .iter_mut()
            .chain(args.iter_mut())
            .map(|p| &mut p.parameter)
            .chain(vararg.as_deref_mut())
            .chain(kwonlyargs.iter_mut().map(|p| &mut p.parameter))
            .chain(kwarg.as_deref_mut())
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            .filter_map(|p| Some((self.interner.intern(&p.name.id), p.annotation.take()?)))
            .collect();
        if let Some(returns) = returns {
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            annotations.push((self.interner.intern("return"), returns));
        }
        annotations
    }

    /// Builds the `__annotate__(format)` function CPython's compiler emits for an
    /// annotated `def` or class body (PEP 649):
    ///
    /// ```python test="skip"
    /// def __annotate__(format):
    ///     if format > 2:
    ///         raise NotImplementedError
    ///     return {'x': <annotation>, ...}
    /// ```
    ///
    /// Under `from __future__ import annotations` the dict holds the stringized
    /// text instead, so `__annotations__` reads as PEP 563 strings.
    ///
    /// `owner` names the annotated `def` or class, whose qualname prefixes `.__annotate__`.
    fn synthesize_annotate(
        &mut self,
        annotations: Vec<(StringId, Box<AstExpr>)>,
        name_id: StringId,
        owner: StringId,
        position: CodeRange,
    ) -> Result<RawFunctionDef, ParseError> {
        let qualname_prefix =
            self.in_qualname_scope(owner, false, |parser| parser.current_qualname_prefix(position))?;
        let items = self.annotation_items(annotations, position)?;
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let format_id = self.interner.intern("format");
        let name = |parser: &mut Self, text: &str| {
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            let id = parser.interner.intern(text);
            ExprLoc::new(position, Expr::Name(Identifier::new(id, position)))
        };
        let test = ExprLoc::new(
            position,
            Expr::CmpOp {
                left: Box::new(name(self, "format")),
                op: CmpOperator::Gt,
                right: Box::new(ExprLoc::new(position, Expr::Literal(Literal::Int(2)))),
            },
        );
        let raise = Node::Raise {
            exc: Some(name(self, "NotImplementedError")),
            cause: None,
        };
        let body = vec![
            Node::If {
                test,
                body: vec![raise],
                or_else: Vec::new(),
            },
            Node::Return(Some(ExprLoc::new(position, Expr::Dict(items)))),
        ];
        Ok(RawFunctionDef {
            name: Identifier::new(name_id, position),
            signature: ParsedSignature {
                args: vec![ParsedParam {
                    name: format_id,
                    default: None,
                }],
                ..ParsedSignature::default()
            },
            body,
            is_async: false,
            is_generator: false,
            annotate: None,
            is_annotate: true,
            qualname_prefix,
            doc: None,
        })
    }

    /// The `'name': annotation` pairs of an `__annotations__` dict: each
    /// annotation parsed as an expression, or under `from __future__ import
    /// annotations` stringized to the text CPython would store.
    ///
    /// A stringized annotation never reaches [`Parser::parse_expression`], so
    /// the depth check guarding stringization's recursive passes is made here.
    fn annotation_items(
        &mut self,
        annotations: Vec<(StringId, Box<AstExpr>)>,
        position: CodeRange,
    ) -> Result<Vec<DictItem>, ParseError> {
        let mut items = Vec::with_capacity(annotations.len());
        for (name, annotation) in annotations {
            let key = ExprLoc::new(position, Expr::Literal(Literal::Str(name)));
            items.push(DictItem::Pair(key, self.parse_annotation(*annotation)?));
        }
        Ok(items)
    }

    /// Parses an annotation or stringizes it under `from __future__ import annotations`.
    fn parse_annotation(&mut self, mut annotation: AstExpr) -> Result<ExprLoc, ParseError> {
        self.check_annotation(&annotation)?;
        if self.future_annotations {
            let range = self.convert_range(annotation.range());
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            let text_id = self.interner.intern(&stringize_annotation(&mut annotation));
            Ok(ExprLoc::new(range, Expr::Literal(Literal::Str(text_id))))
        } else {
            self.parse_expression(annotation)
        }
    }

    /// Parses decorator expressions in source order.
    ///
    /// They are ordinary expressions evaluated in the enclosing scope; the
    /// compiler emits the applying calls after building the decorated value.
    /// Shared by [`parse_function_def`](Self::parse_function_def) and
    /// [`parse_class_def`](Self::parse_class_def).
    fn parse_decorators(
        &mut self,
        decorators: impl IntoIterator<Item = ast::Decorator>,
    ) -> Result<Vec<ExprLoc>, ParseError> {
        decorators
            .into_iter()
            .map(|d| self.parse_expression(d.expression))
            .collect()
    }

    /// Parses a `class Foo: ...` definition into a [`Node::ClassDef`].
    ///
    /// The class body is modelled as a synthetic zero-argument function (like
    /// CPython's class-body code object): the class statements are collected in
    /// source order into a [`RawFunctionDef`] that, when prepared and compiled,
    /// runs in its own scope and returns the namespace `Dict` that
    /// `type(name, bases, dict, **kw)` turns into the class. Methods become nested
    /// `FunctionDef`s, nested classes become `ClassDef`s, and class variables become
    /// `Assign`s with arbitrary expressions (`name = <expr>` / `name: T = <expr>`).
    /// Every member name is collected during preparation for namespace assembly.
    ///
    /// `pass` and `...` are ignored; a leading docstring becomes a `__doc__`
    /// member, and annotated names the class's `__annotate__` function. Class
    /// decorators and base classes are supported (enclosing scope, applied bottom-up);
    /// unsupported class-body statements are rejected during parsing.
    fn parse_class_def(&mut self, class: ast::StmtClassDef) -> Result<ParseNode, ParseError> {
        let position = self.class_keyword_range(&class);
        let decorators = self.parse_decorators(class.decorator_list)?;
        let mut bases = Vec::new();
        let mut keywords = Vec::new();
        // `class.arguments` carries base classes and kwargs.
        if let Some(arguments) = &class.arguments {
            // CPython rejects the repeat before it would consider the metaclass.
            self.check_repeated_keywords(&arguments.keywords)?;
            for keyword in &arguments.keywords {
                let Some(arg) = &keyword.arg else {
                    return Err(ParseError::not_implemented(
                        "**kwargs unpacking in class definition",
                        self.convert_range(keyword.range),
                    ));
                };
                let key = self.identifier(&arg.id, arg.range);
                let value = self.parse_expression(keyword.value.clone())?;
                keywords.push(Kwarg { key, value });
            }

            for base_expr in &arguments.args {
                bases.push(self.parse_sequence_item(base_expr.clone())?);
            }
        }

        let name = self.identifier(&class.name.id, class.name.range);
        let mut body = Vec::new();
        // CPython's SETUP_ANNOTATIONS creates this dict before any class-body statement.
        let future_annotations_target =
            (self.future_annotations && class.body.iter().any(|stmt| matches!(stmt, Stmt::AnnAssign(_)))).then(|| {
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let target = Identifier::new(self.interner.intern("__annotations__"), position);
                body.push(Node::Assign {
                    target,
                    object: ExprLoc::new(position, Expr::Dict(Vec::new())),
                });
                target
            });
        let mut annotations = Vec::new();

        // CPython stores the class docstring as a real `__doc__` entry in the
        // class dict (`None` when absent), so synthesize a `__doc__ = <docstring
        // or None>` binding as the first class-body statement — `Foo.__doc__` and
        // `obj.__doc__` then work through ordinary namespace lookup. An explicit
        // `__doc__ = ...` later in the body overwrites it, as in CPython.
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let doc_target = Identifier::new(self.interner.intern("__doc__"), self.convert_range(class.name.range));
        let mut doc_value = ExprLoc::new(self.convert_range(class.name.range), Expr::Literal(Literal::None));
        // Prepare only borrows the interner. Intern `__class__` here because a
        // `super` reference can capture it even if no method names it explicitly.
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        self.interner.intern("__class__");

        // A class body cannot yield, even inside a function; methods open their own scope
        // and are qualified by the class. Not restored on error, which abandons the whole parse.
        let outer_yield_scope = mem::replace(&mut self.yield_scope, YieldScope::Outside);
        let outer_qualname_scope = self.enter_qualname_scope(name.name_id, false);
        for (i, stmt) in class.body.into_iter().enumerate() {
            match stmt {
                Stmt::FunctionDef(function) => {
                    // Defaults and decorators run in class-body scope; a walrus there
                    // would bind a class member. Walruses in method bodies remain local.
                    for param in function.parameters.iter_non_variadic_params() {
                        if let Some(default) = &param.default {
                            self.reject_class_body_walrus(default)?;
                        }
                    }
                    for decorator in &function.decorator_list {
                        self.reject_class_body_walrus(&decorator.expression)?;
                    }
                    let (method, decorators) = self.parse_function_def(function)?;
                    body.push(Node::FunctionDef {
                        def: method,
                        decorators,
                    });
                }
                Stmt::ClassDef(inner_class) => {
                    // Decorators, bases, and keyword arguments run in the enclosing
                    // class-body scope; a walrus there would bind an outer class member.
                    for decorator in &inner_class.decorator_list {
                        self.reject_class_body_walrus(&decorator.expression)?;
                    }
                    if let Some(arguments) = &inner_class.arguments {
                        for base_expr in &arguments.args {
                            self.reject_class_body_walrus(base_expr)?;
                        }
                        for keyword in &arguments.keywords {
                            self.reject_class_body_walrus(&keyword.value)?;
                        }
                    }
                    let inner_range = inner_class.range;
                    self.decr_depth_remaining(|| inner_range)?;
                    let parsed = self.parse_class_def(inner_class);
                    self.depth_remaining += 1;
                    body.push(parsed?);
                }
                // `name = <expr>` — a class-level variable.
                Stmt::Assign(ast::StmtAssign {
                    targets, value, range, ..
                }) => {
                    let [
                        AstExpr::Name(ast::ExprName {
                            id, range: name_range, ..
                        }),
                    ] = targets.as_slice()
                    else {
                        return Err(ParseError::not_implemented(
                            "complex class variable targets (only `name = <expr>` is allowed)",
                            self.convert_range(range),
                        ));
                    };
                    let ident = self.identifier(id, *name_range);
                    self.parse_class_var(ident, *value, &mut body)?;
                }
                Stmt::AnnAssign(ast::StmtAnnAssign {
                    target,
                    annotation,
                    value,
                    range,
                    simple,
                    ..
                }) => {
                    if let AstExpr::Name(ast::ExprName {
                        id, range: name_range, ..
                    }) = *target
                    {
                        let ident = self.identifier(&id, name_range);
                        if let Some(value) = value {
                            self.parse_class_var(ident, *value, &mut body)?;
                        }
                        if let Some(target) = future_annotations_target {
                            if simple {
                                let target_position = self.convert_range(range);
                                let target = Identifier::new(target.name_id, target_position);
                                let value = self.parse_annotation(*annotation)?;
                                body.push(Node::SubscriptAssign {
                                    target: ExprLoc::new(target_position, Expr::Name(target)),
                                    index: ExprLoc::new(ident.position, Expr::Literal(Literal::Str(ident.name_id))),
                                    value,
                                    target_position,
                                });
                            } else {
                                self.check_annotation(&annotation)?;
                            }
                        } else {
                            annotations.push((ident.name_id, annotation));
                        }
                    } else if value.is_some() {
                        // Complex target with a value (`x.y: T = v`) is unsupported;
                        // a bare complex annotation (`x.y: T`) stores nothing in
                        // CPython either, so it is ignored. CPython does still
                        // evaluate the target expression (`undefined.attr: T` raises
                        // `NameError`) where Monty drops it — see
                        // `limitations/typing.md`.
                        return Err(ParseError::not_implemented(
                            "complex class variable targets (only `name = <expr>` is allowed)",
                            self.convert_range(range),
                        ));
                    }
                }
                Stmt::Delete(d) => {
                    for target in &d.targets {
                        self.reject_class_body_walrus(target)?;
                    }
                    body.push(self.parse_delete(d.targets)?);
                }
                // `pass` and `...` (the common `class C: ...` stub idiom) are
                // no-ops. A leading string literal is the class docstring and
                // becomes the synthesized `__doc__` value; later bare string
                // literals are no-ops.
                Stmt::Pass(_) => {}
                Stmt::Expr(ast::StmtExpr { value, .. })
                    if matches!(*value, AstExpr::StringLiteral(_) | AstExpr::EllipsisLiteral(_)) =>
                {
                    if i == 0
                        && let AstExpr::StringLiteral(literal) = *value
                    {
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        let doc = self.interner.intern(&clean_doc(literal.value.to_str()));
                        doc_value = ExprLoc::new(self.convert_range(literal.range), Expr::Literal(Literal::Str(doc)));
                    }
                }
                Stmt::Import(ast::StmtImport { is_lazy: true, .. })
                | Stmt::ImportFrom(ast::StmtImportFrom { is_lazy: true, .. }) => {
                    self.parse_statement(stmt)?;
                    unreachable!("lazy imports are invalid in class bodies");
                }
                // CPython's own error comes before Monty's class-body restriction.
                Stmt::ImportFrom(ast::StmtImportFrom { names, .. })
                    if names.iter().any(|alias| alias.name.as_str() == "*") =>
                {
                    let star = names
                        .iter()
                        .find(|alias| alias.name.as_str() == "*")
                        .expect("checked above");
                    return Err(ParseError::syntax(
                        "import * only allowed at module level",
                        self.convert_range(star.range),
                    ));
                }
                other => {
                    return Err(ParseError::not_implemented(
                        "class bodies containing anything other than methods and simple class variables",
                        self.convert_range(other.range()),
                    ));
                }
            }
        }
        self.yield_scope = outer_yield_scope;
        self.exit_qualname_scope(outer_qualname_scope);

        body.insert(
            usize::from(future_annotations_target.is_some()),
            Node::Assign {
                target: doc_target,
                object: doc_value,
            },
        );

        if !annotations.is_empty() {
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            let annotate_id = self.interner.intern("__annotate_func__");
            let def = self.synthesize_annotate(annotations, annotate_id, name.name_id, position)?;
            body.push(Node::FunctionDef {
                def,
                decorators: Vec::new(),
            });
        }

        // Wrap the body statements in a synthetic zero-arg function. The class
        // name's `name_id` is reused for nicer tracebacks; this function is never
        // registered in any scope (`prepare_class_def` prepares it directly,
        // without binding a function name).
        let body = RawFunctionDef {
            name,
            signature: ParsedSignature::default(),
            body,
            is_async: false,
            is_generator: false,
            annotate: None,
            is_annotate: false,
            qualname_prefix: None,
            doc: None,
        };

        Ok(Node::ClassDef {
            name,
            bases,
            keywords,
            body,
            members: Vec::new(),
            decorators,
            position,
        })
    }

    /// The range of a `class` statement from the `class` keyword, excluding
    /// decorators: ruff's `StmtClassDef::range` starts at the first decorator
    /// where CPython starts at the keyword, which would otherwise show decorator
    /// lines in a class-body traceback frame.
    ///
    /// The keyword is located from the lexer's tokens rather than by searching the
    /// source text, so a `class` inside a comment or a decorator's string argument
    /// cannot be mistaken for it. Offsets are ascending, so this class's keyword is
    /// simply the first one at or after its final decorator.
    fn class_keyword_range(&self, class: &ast::StmtClassDef) -> CodeRange {
        let start = match class.decorator_list.last() {
            // Undecorated: ruff's range already starts at the keyword.
            None => class.range.start().into(),
            Some(last_decorator) => {
                let after_decorators = last_decorator.range.end();
                let index = self.class_keyword_offsets.partition_point(|&o| o < after_decorators);
                // Bounded by the name so a malformed lookup cannot borrow a later
                // class's keyword; the fallback is unreachable (a decorated class
                // always has a keyword in this window) but avoids a panic path.
                self.class_keyword_offsets
                    .get(index)
                    .filter(|&&offset| offset < class.name.range.start())
                    .map_or_else(|| class.range.start().into(), |&offset| offset.into())
            }
        };
        CodeRange {
            filename: self.filename_id,
            start_byte: start,
            end_byte: class.range.end().into(),
        }
    }

    /// Parses a class-variable assignment, rejecting class-scope walrus.
    fn parse_class_var(
        &mut self,
        ident: Identifier,
        value: AstExpr,
        body: &mut Vec<ParseNode>,
    ) -> Result<(), ParseError> {
        self.reject_class_body_walrus(&value)?;
        let object = self.parse_expression(value)?;
        body.push(Node::Assign { target: ident, object });
        Ok(())
    }

    /// Rejects `:=` that binds in a class-body scope (in class-variable values
    /// and method parameter defaults).
    ///
    /// A walrus target in such an expression binds in the class body, so in
    /// CPython it becomes a class member (`class C: x = (y := 5)` gives `C.y`).
    /// Monty's namespace assembly only records directly-assigned names, so the
    /// binding would be silently dropped — reject the syntax until class-scope
    /// walrus is implemented. A walrus inside a lambda *body* binds in the
    /// lambda's own scope and is allowed (see [`contains_class_scope_walrus`]).
    /// The depth check comes first: the search recurses over the raw ruff AST,
    /// which `parse_expression` has not yet bounded.
    fn reject_class_body_walrus(&self, expr: &AstExpr) -> Result<(), ParseError> {
        self.check_expression_depth(expr)?;
        if contains_class_scope_walrus(expr) {
            Err(ParseError::not_implemented(
                "assignment expressions (`:=`) in class bodies",
                self.convert_range(expr.range()),
            ))
        } else {
            Ok(())
        }
    }

    /// Depth-checks an annotation and rejects what CPython's compiler refuses in
    /// one: a walrus, `yield` or `await` evaluated in the annotation's own scope.
    fn check_annotation(&self, annotation: &AstExpr) -> Result<(), ParseError> {
        self.check_expression_depth(annotation)?;
        match forbidden_in_annotation(annotation) {
            Some((kind, range)) => Err(ParseError::syntax(
                format!("{kind} cannot be used within an annotation"),
                self.convert_range(range),
            )),
            None => Ok(()),
        }
    }

    /// `lhs = rhs` — parses a single-target assignment into the appropriate `Node` variant.
    ///
    /// Dispatches on the shape of `lhs` by delegating to `parse_assign_target`, then wraps
    /// the resulting `AssignTarget` together with the parsed RHS into one of the flat
    /// per-shape node variants (`Assign`/`SubscriptAssign`/`AttrAssign`/`UnpackAssign`).
    /// Handles simple assignments (`x = value`), subscript assignments (`dict[key] = value`),
    /// attribute assignments (`obj.attr = value`), and tuple/list unpacking (`a, b = value`).
    fn parse_assignment(&mut self, lhs: AstExpr, rhs: AstExpr) -> Result<ParseNode, ParseError> {
        // Parse the target first so sub-expression evaluation order (container, index, ...)
        // stays consistent with per-shape parsing done before the refactor.
        let target = self.parse_assign_target(lhs)?;
        let rhs = self.parse_expression(rhs)?;
        let node = match target {
            AssignTarget::Name(target) => Node::Assign { target, object: rhs },
            AssignTarget::Subscript {
                target,
                index,
                target_position,
            } => Node::SubscriptAssign {
                target,
                index,
                value: rhs,
                target_position,
            },
            AssignTarget::Attr {
                object,
                attr,
                target_position,
            } => Node::AttrAssign {
                object,
                attr,
                target_position,
                value: rhs,
            },
            AssignTarget::Unpack {
                targets,
                targets_position,
            } => Node::UnpackAssign {
                targets,
                targets_position,
                object: rhs,
            },
        };
        Ok(node)
    }

    /// Parses a chained assignment like `a = b = c = value` into a `Node::ChainAssign`.
    ///
    /// The right-hand side `rhs` is evaluated once, and each entry in `targets` receives
    /// the resulting value in left-to-right order. Each target may be any valid assignment
    /// LHS — a name, subscript, attribute, or unpack pattern — mirroring the shapes handled
    /// by `parse_assignment`.
    fn parse_chained_assignment(&mut self, targets: Vec<AstExpr>, rhs: AstExpr) -> Result<ParseNode, ParseError> {
        let parsed_targets = targets
            .into_iter()
            .map(|t| self.parse_assign_target(t))
            .collect::<Result<Vec<_>, _>>()?;
        let object = self.parse_expression(rhs)?;
        Ok(Node::ChainAssign {
            targets: parsed_targets,
            object,
        })
    }

    /// Parses a single assignment target expression into an `AssignTarget`.
    ///
    /// Central dispatch for assignment-target shapes, shared by `parse_assignment`
    /// (for single-target and annotation-driven assignments) and
    /// `parse_chained_assignment` (for `a = b = value`). Keeping shape dispatch in one
    /// place means adding a new target form only requires updating this function and
    /// its downstream consumers (prepare and compiler).
    fn parse_assign_target(&mut self, lhs: AstExpr) -> Result<AssignTarget, ParseError> {
        match lhs {
            AstExpr::Subscript(ast::ExprSubscript {
                value, slice, range, ..
            }) => Ok(AssignTarget::Subscript {
                target: self.parse_expression(*value)?,
                index: self.parse_expression(*slice)?,
                target_position: self.convert_range(range),
            }),
            AstExpr::Attribute(ast::ExprAttribute { value, attr, range, .. }) => Ok(AssignTarget::Attr {
                object: self.parse_expression(*value)?,
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                attr: self.interner.intern(attr.id()),
                target_position: self.convert_range(range),
            }),
            AstExpr::Tuple(ast::ExprTuple { elts, range, .. }) | AstExpr::List(ast::ExprList { elts, range, .. }) => {
                let targets_position = self.convert_range(range);
                let targets = elts
                    .into_iter()
                    .map(|e| self.parse_unpack_target(e))
                    .collect::<Result<Vec<_>, _>>()?;
                check_single_starred(&targets, targets_position)?;
                Ok(AssignTarget::Unpack {
                    targets,
                    targets_position,
                })
            }
            AstExpr::Starred(ast::ExprStarred { range, .. }) => Err(starred_root_target(self.convert_range(range))),
            other => Ok(AssignTarget::Name(self.parse_identifier(other)?)),
        }
    }

    /// Parses an expression from the ruff AST into Monty's ExprLoc representation.
    ///
    /// Includes depth tracking to prevent stack overflow from deeply nested structures.
    /// Matches CPython's limit of 200 for nested parentheses.
    fn parse_expression(&mut self, expression: AstExpr) -> Result<ExprLoc, ParseError> {
        self.decr_depth_remaining(|| expression.range())?;
        let result = self.parse_expression_impl(expression);
        self.depth_remaining += 1;
        result
    }

    fn parse_expression_impl(&mut self, expression: AstExpr) -> Result<ExprLoc, ParseError> {
        match expression {
            AstExpr::BoolOp(ast::ExprBoolOp { op, values, range, .. }) => {
                // Handle chained boolean operations like `a and b and c` by right-folding
                // into nested binary operations: `a and (b and c)`.
                //
                // Ruff hands the operands over as a flat `Vec`, but the fold
                // produces a right-nested `Expr::Op` tree that the prepare and
                // compile phases walk recursively. Count each fold step against
                // the same depth budget that bounds explicitly nested source so
                // a long flat chain cannot overflow the host's native stack
                // downstream. The budget is restored once the fold completes.
                let rust_op = convert_bool_op(op);
                let position = self.convert_range(range);
                let mut values_iter = values.into_iter().rev();

                // Start with the rightmost value
                let last_value = values_iter.next().expect("Expected at least one value in boolean op");
                let mut result = self.parse_expression(last_value)?;

                // Fold from right to left
                let mut levels: u16 = 0;
                for value in values_iter {
                    self.decr_depth_remaining(|| value.range())?;
                    levels += 1;
                    let left = Box::new(self.parse_expression(value)?);
                    result = ExprLoc::new(
                        position,
                        Expr::Op {
                            left,
                            op: rust_op.clone(),
                            right: Box::new(result),
                        },
                    );
                }
                self.depth_remaining += levels;
                Ok(result)
            }
            AstExpr::Named(ast::ExprNamed {
                target, value, range, ..
            }) => {
                if self.comprehension.in_iterable {
                    return Err(ParseError::syntax(
                        "assignment expression cannot be used in a comprehension iterable expression",
                        self.convert_range(range),
                    ));
                }
                let target_ident = self.parse_identifier(*target)?;
                let value_expr = self.parse_expression(*value)?;
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::Named {
                        target: target_ident,
                        value: Box::new(value_expr),
                    },
                ))
            }
            AstExpr::BinOp(ast::ExprBinOp {
                left, op, right, range, ..
            }) => {
                let left = Box::new(self.parse_expression(*left)?);
                let right = Box::new(self.parse_expression(*right)?);
                Ok(ExprLoc {
                    position: self.convert_range(range),
                    expr: Expr::Op {
                        left,
                        op: convert_op(op),
                        right,
                    },
                })
            }
            AstExpr::UnaryOp(ast::ExprUnaryOp { op, operand, range, .. }) => match op {
                UnaryOp::Not => {
                    let operand = Box::new(self.parse_expression(*operand)?);
                    Ok(ExprLoc::new(self.convert_range(range), Expr::Not(operand)))
                }
                UnaryOp::USub => {
                    let operand = Box::new(self.parse_expression(*operand)?);
                    Ok(ExprLoc::new(self.convert_range(range), Expr::UnaryMinus(operand)))
                }
                UnaryOp::UAdd => {
                    let operand = Box::new(self.parse_expression(*operand)?);
                    Ok(ExprLoc::new(self.convert_range(range), Expr::UnaryPlus(operand)))
                }
                UnaryOp::Invert => {
                    let operand = Box::new(self.parse_expression(*operand)?);
                    Ok(ExprLoc::new(self.convert_range(range), Expr::UnaryInvert(operand)))
                }
            },
            AstExpr::Lambda(ast::ExprLambda {
                parameters,
                body,
                range,
                ..
            }) => {
                let position = self.convert_range(range);

                // Intern the lambda name
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let name_id = self.interner.intern("<lambda>");

                // Parse lambda parameters (similar to function parameters)
                let signature = if let Some(params) = parameters {
                    // Parse positional-only parameters (before /)
                    let pos_args = self.parse_params_with_defaults(&params.posonlyargs)?;

                    // Parse positional-or-keyword parameters
                    let args = self.parse_params_with_defaults(&params.args)?;

                    // Parse *args
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    let var_args = params.vararg.as_ref().map(|p| self.interner.intern(&p.name.id));

                    // Parse keyword-only parameters (after * or *args)
                    let kwargs = self.parse_params_with_defaults(&params.kwonlyargs)?;

                    // Parse **kwargs
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    let var_kwargs = params.kwarg.as_ref().map(|p| self.interner.intern(&p.name.id));

                    ParsedSignature {
                        pos_args,
                        args,
                        var_args,
                        kwargs,
                        var_kwargs,
                    }
                } else {
                    // No parameters (e.g., `lambda: 42`)
                    ParsedSignature::default()
                };

                // Parse the body expression; `lambda: (yield)` is a generator.
                let qualname_prefix = self.current_qualname_prefix(position)?;
                let (body, is_generator) = self.in_qualname_scope(name_id, true, |parser| {
                    parser.in_function_scope(false, |parser| parser.parse_expression(*body))
                })?;

                Ok(ExprLoc::new(
                    position,
                    Expr::LambdaRaw {
                        name_id,
                        qualname_prefix,
                        signature,
                        body: Box::new(body),
                        is_generator,
                    },
                ))
            }
            AstExpr::If(ast::ExprIf {
                test,
                body,
                orelse,
                range,
                ..
            }) => Ok(ExprLoc::new(
                self.convert_range(range),
                Expr::IfElse {
                    test: Box::new(self.parse_expression(*test)?),
                    body: Box::new(self.parse_expression(*body)?),
                    orelse: Box::new(self.parse_expression(*orelse)?),
                },
            )),
            AstExpr::Dict(ast::ExprDict { items, range, .. }) => {
                let position = self.convert_range(range);
                let mut dict_items = Vec::new();
                for ast::DictItem { key, value } in items {
                    // key is Option<Expr> - None represents ** unpacking (PEP 448)
                    if let Some(key_expr_ast) = key {
                        let key_expr = self.parse_expression(key_expr_ast)?;
                        let value_expr = self.parse_expression(value)?;
                        dict_items.push(DictItem::Pair(key_expr, value_expr));
                    } else {
                        // **expr unpack in a dict literal: later keys silently win
                        let unpack_expr = self.parse_expression(value)?;
                        dict_items.push(DictItem::Unpack(unpack_expr));
                    }
                }
                Ok(ExprLoc::new(position, Expr::Dict(dict_items)))
            }
            AstExpr::Set(ast::ExprSet { elts, range, .. }) => {
                let mut items = Vec::new();
                for e in elts {
                    items.push(self.parse_sequence_item(e)?);
                }
                Ok(ExprLoc::new(self.convert_range(range), Expr::Set(items)))
            }
            AstExpr::ListComp(ast::ExprListComp {
                elt, generators, range, ..
            }) => {
                self.reject_starred_comprehension(&elt)?;
                let scope = YieldScope::Comprehension("list comprehension");
                let elt = Box::new(self.in_yield_scope(scope, |parser| parser.parse_expression(*elt))?);
                let generators = self.parse_comprehension_generators(generators, scope)?;
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::ListComp {
                        elt,
                        generators,
                        captured_slots: Vec::new(),
                    },
                ))
            }
            AstExpr::SetComp(ast::ExprSetComp {
                elt, generators, range, ..
            }) => {
                self.reject_starred_comprehension(&elt)?;
                let scope = YieldScope::Comprehension("set comprehension");
                let elt = Box::new(self.in_yield_scope(scope, |parser| parser.parse_expression(*elt))?);
                let generators = self.parse_comprehension_generators(generators, scope)?;
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::SetComp {
                        elt,
                        generators,
                        captured_slots: Vec::new(),
                    },
                ))
            }
            AstExpr::DictComp(ast::ExprDictComp {
                key,
                value,
                generators,
                range,
                ..
            }) => {
                let key = key.ok_or_else(|| {
                    ParseError::not_implemented("unpacking in comprehensions", self.convert_range(range))
                })?;
                let scope = YieldScope::Comprehension("dict comprehension");
                let (key, value) = self.in_yield_scope(scope, |parser| {
                    Ok((parser.parse_expression(*key)?, parser.parse_expression(*value)?))
                })?;
                let (key, value) = (Box::new(key), Box::new(value));
                let generators = self.parse_comprehension_generators(generators, scope)?;
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::DictComp {
                        key,
                        value,
                        generators,
                        captured_slots: Vec::new(),
                    },
                ))
            }
            AstExpr::Generator(ast::ExprGenerator {
                elt, generators, range, ..
            }) => {
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let name_id = self.interner.intern("<genexpr>");
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                self.interner.intern(".0");
                self.reject_starred_comprehension(&elt)?;
                let qualname_prefix = self.current_qualname_prefix(self.convert_range(range))?;
                let scope = YieldScope::GeneratorExpression;
                let elt = Box::new(self.in_yield_scope(scope, |parser| parser.parse_expression(*elt))?);
                let generators = self.parse_comprehension_generators(generators, scope)?;
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::GeneratorRaw {
                        name_id,
                        qualname_prefix,
                        elt,
                        generators,
                    },
                ))
            }
            AstExpr::Await(a) => {
                if self.comprehension.in_generator {
                    return Err(ParseError::not_implemented(
                        "async generator expressions",
                        self.convert_range(a.range),
                    ));
                }
                let value = self.parse_expression(*a.value)?;
                Ok(ExprLoc::new(self.convert_range(a.range), Expr::Await(Box::new(value))))
            }
            AstExpr::Yield(y) => {
                let position = self.mark_generator_scope(y.range, "yield")?;
                let value = match y.value {
                    Some(value) => self.parse_expression(*value)?,
                    None => ExprLoc::new(position, Expr::Literal(Literal::None)),
                };
                Ok(ExprLoc::new(position, Expr::Yield(Box::new(value))))
            }
            AstExpr::YieldFrom(y) => {
                let position = self.mark_generator_scope(y.range, "yield from")?;
                let value = self.parse_expression(*y.value)?;
                Ok(ExprLoc::new(position, Expr::YieldFrom(Box::new(value))))
            }
            AstExpr::Compare(ast::ExprCompare {
                ops, operands, range, ..
            }) => {
                let position = self.convert_range(range);
                let ops_vec = ops.into_vec();
                // `operands` holds every operand in source order, leftmost first.
                let mut operands = operands.into_vec().into_iter();
                let left = operands.next().expect("a comparison has a left operand");
                let comparators_vec: Vec<AstExpr> = operands.collect();

                // Simple case: single comparison (most common)
                if ops_vec.len() == 1 {
                    return Ok(ExprLoc::new(
                        position,
                        Expr::CmpOp {
                            left: Box::new(self.parse_expression(left)?),
                            op: convert_compare_op(ops_vec.into_iter().next().unwrap()),
                            right: Box::new(self.parse_expression(comparators_vec.into_iter().next().unwrap())?),
                        },
                    ));
                }

                // Chain comparison: transform to nested And expressions
                self.parse_chain_comparison(left, ops_vec, comparators_vec, position)
            }
            AstExpr::Call(call) => {
                let position = self.convert_range(call.range());
                let ast::ExprCall { func, arguments, .. } = call;
                let ast::Arguments { args, keywords, .. } = arguments;
                let keywords_vec: Vec<_> = keywords.into_iter().collect();
                self.check_repeated_keywords(&keywords_vec)?;

                // Detect whether we need the generalized path (PEP 448):
                // - multiple *args unpacks, OR
                // - positional argument after *args, OR
                // - multiple **kwargs unpacks
                let needs_generalized = Self::needs_generalized_call(&args, &keywords_vec);

                let args = if needs_generalized {
                    self.parse_generalized_call_args(args, keywords_vec)?
                } else {
                    self.parse_simple_call_args(args, keywords_vec)?
                };
                match *func {
                    AstExpr::Name(ast::ExprName { id, range, .. }) => {
                        // Always create Callable::Name — builtin resolution happens in
                        // the prepare phase with scope awareness, so local assignments
                        // can shadow builtins.
                        let ident = self.identifier(&id, range);
                        let callable = Callable::Name(ident);
                        Ok(ExprLoc::new(
                            position,
                            Expr::Call {
                                callable,
                                args: Box::new(args),
                            },
                        ))
                    }
                    AstExpr::Attribute(ast::ExprAttribute { value, attr, .. }) => {
                        let object = Box::new(self.parse_expression(*value)?);
                        Ok(ExprLoc::new(
                            position,
                            Expr::AttrCall {
                                object,
                                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                                attr: self.interner.intern(attr.id()),
                                args: Box::new(args),
                            },
                        ))
                    }
                    other => {
                        // Handle arbitrary expression as callable (e.g., lambda calls)
                        let callable = Box::new(self.parse_expression(other)?);
                        Ok(ExprLoc::new(
                            position,
                            Expr::IndirectCall {
                                callable,
                                args: Box::new(args),
                            },
                        ))
                    }
                }
            }
            AstExpr::FString(ast::ExprFString { value, range, .. }) => self.parse_fstring(&value, range),
            AstExpr::TString(t) => Err(ParseError::not_implemented(
                "template strings (t-strings)",
                self.convert_range(t.range),
            )),
            AstExpr::StringLiteral(ast::ExprStringLiteral { value, range, .. }) => {
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let string_id = self.interner.intern(&value.to_string());
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::Literal(Literal::Str(string_id)),
                ))
            }
            AstExpr::BytesLiteral(ast::ExprBytesLiteral { value, range, .. }) => {
                let bytes: Cow<'_, [u8]> = Cow::from(&value);
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let bytes_id = self.interner.intern_bytes(&bytes);
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::Literal(Literal::Bytes(bytes_id)),
                ))
            }
            AstExpr::NumberLiteral(ast::ExprNumberLiteral { value, range, .. }) => {
                let position = self.convert_range(range);
                let const_value = match value {
                    Number::Int(i) => {
                        if let Some(i) = i.as_i64() {
                            Literal::Int(i)
                        } else {
                            // Integer too large for i64, parse string representation as BigInt.
                            // Handles radix prefixes (0x, 0o, 0b) and underscores.
                            let bi =
                                parse_int_literal(&i.to_string()).map_err(|msg| ParseError::syntax(msg, position))?;
                            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                            let long_int_id = self.interner.intern_long_int(bi);
                            Literal::LongInt(long_int_id)
                        }
                    }
                    Number::Float(f) => Literal::Float(f),
                    // An imaginary literal has no real part; `1+2j` is a `BinOp`.
                    Number::Complex { imag, .. } => Literal::Complex(imag),
                };
                Ok(ExprLoc::new(position, Expr::Literal(const_value)))
            }
            AstExpr::BooleanLiteral(ast::ExprBooleanLiteral { value, range, .. }) => Ok(ExprLoc::new(
                self.convert_range(range),
                Expr::Literal(Literal::Bool(value)),
            )),
            AstExpr::NoneLiteral(ast::ExprNoneLiteral { range, .. }) => {
                Ok(ExprLoc::new(self.convert_range(range), Expr::Literal(Literal::None)))
            }
            AstExpr::EllipsisLiteral(ast::ExprEllipsisLiteral { range, .. }) => Ok(ExprLoc::new(
                self.convert_range(range),
                Expr::Literal(Literal::Ellipsis),
            )),
            AstExpr::Attribute(ast::ExprAttribute { value, attr, range, .. }) => {
                let object = Box::new(self.parse_expression(*value)?);
                let position = self.convert_range(range);
                Ok(ExprLoc::new(
                    position,
                    Expr::AttrGet {
                        object,
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        attr: self.interner.intern(attr.id()),
                    },
                ))
            }
            AstExpr::Subscript(ast::ExprSubscript {
                value, slice, range, ..
            }) => {
                let object = Box::new(self.parse_expression(*value)?);
                let index = Box::new(self.parse_expression(*slice)?);
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::Subscript { object, index },
                ))
            }
            AstExpr::Starred(s) => Err(ParseError::not_implemented(
                "starred expressions (*expr)",
                self.convert_range(s.range),
            )),
            AstExpr::Name(ast::ExprName { id, range, .. }) => {
                let position = self.convert_range(range);
                // Always create Expr::Name — builtin resolution happens in the prepare
                // phase with scope awareness, so local assignments can shadow builtins.
                let expr = Expr::Name(self.identifier(&id, range));
                Ok(ExprLoc::new(position, expr))
            }
            AstExpr::List(ast::ExprList { elts, range, .. }) => {
                let mut items = Vec::new();
                for e in elts {
                    items.push(self.parse_sequence_item(e)?);
                }
                Ok(ExprLoc::new(self.convert_range(range), Expr::List(items)))
            }
            AstExpr::Tuple(ast::ExprTuple { elts, range, .. }) => {
                let mut items = Vec::new();
                for e in elts {
                    items.push(self.parse_sequence_item(e)?);
                }
                Ok(ExprLoc::new(self.convert_range(range), Expr::Tuple(items)))
            }
            AstExpr::Slice(ast::ExprSlice {
                lower,
                upper,
                step,
                range,
                ..
            }) => {
                let lower = lower.map(|e| self.parse_expression(*e)).transpose()?;
                let upper = upper.map(|e| self.parse_expression(*e)).transpose()?;
                let step = step.map(|e| self.parse_expression(*e)).transpose()?;
                Ok(ExprLoc::new(
                    self.convert_range(range),
                    Expr::Slice {
                        lower: lower.map(Box::new),
                        upper: upper.map(Box::new),
                        step: step.map(Box::new),
                    },
                ))
            }
            AstExpr::IpyEscapeCommand(i) => Err(ParseError::not_implemented(
                "IPython escape commands",
                self.convert_range(i.range),
            )),
        }
    }

    /// Converts an AST expression into a `SequenceItem` for list/tuple/set literals.
    ///
    /// A `Starred` node becomes `SequenceItem::Unpack`; all other expressions
    /// become `SequenceItem::Value`. This is the entry point for PEP 448 unpack
    /// handling in collection literals.
    fn parse_sequence_item(&mut self, expr: AstExpr) -> Result<SequenceItem, ParseError> {
        if let AstExpr::Starred(ast::ExprStarred { value, .. }) = expr {
            Ok(SequenceItem::Unpack(self.parse_expression(*value)?))
        } else {
            Ok(SequenceItem::Value(self.parse_expression(expr)?))
        }
    }

    /// Detects whether a function call needs the generalized `GeneralizedCall` path.
    ///
    /// Returns `true` when the call has:
    /// - More than one `*unpack` among positional args, OR
    /// - A plain positional arg following a `*unpack`, OR
    /// - More than one `**unpack` among keyword args.
    ///
    /// In all these cases the simple `ArgsKargs` representation is insufficient
    /// and `parse_generalized_call_args` must be used instead.
    fn needs_generalized_call(args: &[AstExpr], keywords: &[Keyword]) -> bool {
        let mut seen_star = false;
        for arg in args {
            match arg {
                AstExpr::Starred(_) => {
                    if seen_star {
                        return true; // second *unpack
                    }
                    seen_star = true;
                }
                _ => {
                    if seen_star {
                        return true; // positional after *unpack
                    }
                }
            }
        }
        // Multiple **kwargs unpacks?
        keywords.iter().filter(|k| k.arg.is_none()).count() > 1
    }

    /// Parses function call args for the simple case (at most one * and one **).
    ///
    /// Returns `ArgExprs::new_with_var_kwargs(...)` as before, preserving the
    /// fast path for the vast majority of function calls.
    fn parse_simple_call_args(
        &mut self,
        args: impl IntoIterator<Item = AstExpr>,
        keywords_vec: Vec<Keyword>,
    ) -> Result<ArgExprs, ParseError> {
        let mut positional_args = Vec::new();
        let mut var_args_expr: Option<ExprLoc> = None;

        for arg_expr in args {
            match arg_expr {
                AstExpr::Starred(ast::ExprStarred { value, .. }) => {
                    var_args_expr = Some(self.parse_expression(*value)?);
                }
                other => {
                    positional_args.push(self.parse_expression(other)?);
                }
            }
        }
        let (kwargs, var_kwargs) = self.parse_keywords(keywords_vec)?;
        Ok(ArgExprs::new_with_var_kwargs(
            positional_args,
            var_args_expr,
            kwargs,
            var_kwargs,
        ))
    }

    /// Parses function call args for the PEP 448 generalized case.
    ///
    /// Builds `Vec<CallArg>` and `Vec<CallKwarg>` preserving the full order of
    /// positional and keyword arguments so the compiler can emit correct
    /// `ListAppend`/`ListExtend`/`DictMerge` sequences.
    fn parse_generalized_call_args(
        &mut self,
        args: impl IntoIterator<Item = AstExpr>,
        keywords_vec: Vec<Keyword>,
    ) -> Result<ArgExprs, ParseError> {
        let mut call_args = Vec::new();
        for arg_expr in args {
            match arg_expr {
                AstExpr::Starred(ast::ExprStarred { value, .. }) => {
                    call_args.push(CallArg::Unpack(self.parse_expression(*value)?));
                }
                other => {
                    call_args.push(CallArg::Value(self.parse_expression(other)?));
                }
            }
        }

        let mut call_kwargs = Vec::new();
        for kwarg in keywords_vec {
            if let Some(key) = kwarg.arg {
                let key_ident = self.identifier(&key.id, key.range);
                let value = self.parse_expression(kwarg.value)?;
                call_kwargs.push(CallKwarg::Named(Kwarg { key: key_ident, value }));
            } else {
                let unpack_expr = self.parse_expression(kwarg.value)?;
                call_kwargs.push(CallKwarg::Unpack(unpack_expr));
            }
        }

        Ok(ArgExprs::new_generalized(call_args, call_kwargs))
    }

    /// Rejects `f(x=1, x=2)` as CPython's compiler does, pointing at the repeat.
    ///
    /// ruff reports this from its semantic checker, which Monty does not run, so
    /// the parser alone would accept the call.
    fn check_repeated_keywords(&self, keywords: &[Keyword]) -> Result<(), ParseError> {
        let mut seen = AHashSet::with_capacity(keywords.len());
        keywords
            .iter()
            .filter_map(|keyword| keyword.arg.as_ref().map(|arg| (arg.id.as_str(), keyword.range())))
            .find(|(name, _)| !seen.insert(*name))
            .map_or(Ok(()), |(name, range)| {
                Err(ParseError::syntax(
                    format!("keyword argument repeated: {name}"),
                    self.convert_range(range),
                ))
            })
    }

    /// Parses keyword arguments, separating regular kwargs from var_kwargs (`**expr`).
    ///
    /// Returns `(kwargs, var_kwargs)` where kwargs is a vec of named keyword arguments
    /// and var_kwargs is an optional expression for `**expr` unpacking.
    fn parse_keywords(&mut self, keywords: Vec<Keyword>) -> Result<(Vec<Kwarg>, Option<ExprLoc>), ParseError> {
        let mut kwargs = Vec::new();
        let mut var_kwargs = None;

        for kwarg in keywords {
            if let Some(key) = kwarg.arg {
                // Regular kwarg: key=value
                let key = self.identifier(&key.id, key.range);
                let value = self.parse_expression(kwarg.value)?;
                kwargs.push(Kwarg { key, value });
            } else {
                // Var kwargs: **expr
                if var_kwargs.is_some() {
                    return Err(ParseError::not_implemented(
                        "multiple **kwargs unpacking",
                        self.convert_range(kwarg.range),
                    ));
                }
                var_kwargs = Some(self.parse_expression(kwarg.value)?);
            }
        }

        Ok((kwargs, var_kwargs))
    }

    fn parse_identifier(&mut self, ast: AstExpr) -> Result<Identifier, ParseError> {
        match ast {
            AstExpr::Name(ast::ExprName { id, range, .. }) => Ok(self.identifier(&id, range)),
            other => Err(ParseError::syntax(
                format!("Expected name, got {}", describe_expr_kind(&other)),
                self.convert_range(other.range()),
            )),
        }
    }

    /// Parses a chain comparison expression like `a < b < c < d`.
    ///
    /// Chain comparisons evaluate each intermediate value only once and short-circuit
    /// on the first false result. This creates an `Expr::ChainCmp` node which is
    /// compiled to bytecode using stack manipulation (Dup, Rot) rather than
    /// temporary variables, avoiding namespace pollution.
    fn parse_chain_comparison(
        &mut self,
        left: AstExpr,
        ops: Vec<CmpOp>,
        comparators: Vec<AstExpr>,
        position: CodeRange,
    ) -> Result<ExprLoc, ParseError> {
        let left_expr = self.parse_expression(left)?;
        let comparisons = ops
            .into_iter()
            .zip(comparators)
            .map(|(op, cmp)| Ok((convert_compare_op(op), self.parse_expression(cmp)?)))
            .collect::<Result<Vec<_>, ParseError>>()?;

        Ok(ExprLoc::new(
            position,
            Expr::ChainCmp {
                left: Box::new(left_expr),
                comparisons,
            },
        ))
    }

    /// Parses the outermost target of a `for`, `with ... as` or comprehension.
    ///
    /// A bare `*a` is only valid inside a tuple/list target, so it is rejected
    /// here before [`Self::parse_unpack_target`] recurses into the elements.
    fn parse_unpack_target_root(&mut self, ast: AstExpr) -> Result<UnpackTarget, ParseError> {
        match ast {
            AstExpr::Starred(ast::ExprStarred { range, .. }) => Err(starred_root_target(self.convert_range(range))),
            other => self.parse_unpack_target(other),
        }
    }

    /// Parses a deletion using the same target shapes as unpacking, without stars.
    fn parse_delete(&mut self, targets: Vec<AstExpr>) -> Result<ParseNode, ParseError> {
        let targets = targets
            .into_iter()
            .map(|target| self.parse_target(target, true))
            .collect::<Result<_, _>>()?;
        Ok(Node::Delete(targets))
    }

    /// Parses an unpack target - either a single identifier or a nested tuple.
    ///
    /// Handles patterns like `a` (single variable), `a, b` (flat tuple), or `(a, b), c` (nested).
    /// Includes depth tracking to prevent stack overflow from deeply nested structures.
    fn parse_unpack_target(&mut self, ast: AstExpr) -> Result<UnpackTarget, ParseError> {
        self.parse_target(ast, false)
    }

    fn parse_target(&mut self, ast: AstExpr, deleting: bool) -> Result<UnpackTarget, ParseError> {
        self.decr_depth_remaining(|| ast.range())?;
        let result = self.parse_target_impl(ast, deleting);
        self.depth_remaining += 1;
        result
    }

    fn parse_target_impl(&mut self, ast: AstExpr, deleting: bool) -> Result<UnpackTarget, ParseError> {
        match ast {
            AstExpr::Name(ast::ExprName { id, range, .. }) => {
                if deleting && id.as_str() == "__debug__" {
                    Err(ParseError::syntax("cannot delete __debug__", self.convert_range(range)))
                } else {
                    Ok(UnpackTarget::Name(self.identifier(&id, range)))
                }
            }
            AstExpr::Tuple(ast::ExprTuple { elts, range, .. }) => {
                let position = self.convert_range(range);
                let targets = elts
                    .into_iter()
                    .map(|e| self.parse_target(e, deleting))
                    .collect::<Result<Vec<_>, _>>()?;
                if !deleting {
                    if targets.is_empty() {
                        return Err(ParseError::syntax("empty tuple in unpack target", position));
                    }
                    check_single_starred(&targets, position)?;
                }
                Ok(UnpackTarget::Tuple { targets, position })
            }
            AstExpr::Starred(ast::ExprStarred { range, .. }) if deleting => {
                Err(ParseError::syntax("cannot delete starred", self.convert_range(range)))
            }
            AstExpr::Starred(ast::ExprStarred { value, .. }) => {
                // `*rest` captures into a list, which is then stored like any
                // other target: `*a`, `*obj.x`, `*d[k]` and `*(a, b)` all work.
                Ok(UnpackTarget::Starred(Box::new(self.parse_unpack_target(*value)?)))
            }
            AstExpr::List(ast::ExprList { elts, range, .. }) => {
                // List unpacking target [a, b, *rest] - same as tuple
                let position = self.convert_range(range);
                let targets = elts
                    .into_iter()
                    .map(|e| self.parse_target(e, deleting))
                    .collect::<Result<Vec<_>, _>>()?;
                if !deleting {
                    if targets.is_empty() {
                        return Err(ParseError::syntax("empty list in unpack target", position));
                    }
                    check_single_starred(&targets, position)?;
                }
                Ok(UnpackTarget::Tuple { targets, position })
            }
            AstExpr::Attribute(ast::ExprAttribute { attr, range, .. }) if deleting && attr.as_str() == "__debug__" => {
                Err(ParseError::syntax("cannot delete __debug__", self.convert_range(range)))
            }
            AstExpr::Attribute(ast::ExprAttribute { value, attr, range, .. }) => Ok(UnpackTarget::Attr {
                object: Box::new(self.parse_expression(*value)?),
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                attr: self.interner.intern(attr.id()),
                position: self.convert_range(range),
            }),
            AstExpr::Subscript(ast::ExprSubscript {
                value, slice, range, ..
            }) => Ok(UnpackTarget::Subscript {
                container: Box::new(self.parse_expression(*value)?),
                index: Box::new(self.parse_expression(*slice)?),
                position: self.convert_range(range),
            }),
            other if deleting => Err(ParseError::syntax(
                format!("cannot delete {}", describe_expr_kind(&other)),
                self.convert_range(other.range()),
            )),
            other => Err(ParseError::syntax(
                format!("invalid unpacking target: {}", describe_expr_kind(&other)),
                self.convert_range(other.range()),
            )),
        }
    }

    fn identifier(&mut self, id: &Name, range: TextRange) -> Identifier {
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let string_id = self.interner.intern(id);
        Identifier::new(string_id, self.convert_range(range))
    }

    /// Parses function parameters with optional default values.
    ///
    /// Handles parameters like `a`, `b=10`, `c=None` by extracting the parameter
    /// name and parsing any default expression. Default expressions are stored
    /// as unevaluated AST and will be evaluated during the prepare phase.
    fn parse_params_with_defaults(&mut self, params: &[ParameterWithDefault]) -> Result<Vec<ParsedParam>, ParseError> {
        params
            .iter()
            .map(|p| {
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let name = self.interner.intern(&p.parameter.name.id);
                let default = match &p.default {
                    Some(expr) => Some(self.parse_expression((**expr).clone())?),
                    None => None,
                };
                Ok(ParsedParam { name, default })
            })
            .collect()
    }

    /// Rejects the iterable-unpacking form of a comprehension or generator expression.
    fn reject_starred_comprehension(&self, elt: &AstExpr) -> Result<(), ParseError> {
        if let AstExpr::Starred(starred) = elt {
            Err(ParseError::not_implemented(
                "unpacking in comprehensions",
                self.convert_range(starred.range),
            ))
        } else {
            Ok(())
        }
    }

    /// Parses the `for` clauses of a comprehension, including their `if` filters.
    /// Multiple clauses create nested iteration; only the first iterable is outside `scope`.
    fn parse_comprehension_generators(
        &mut self,
        generators: impl IntoIterator<Item = ast::Comprehension>,
        scope: YieldScope,
    ) -> Result<Vec<Comprehension>, ParseError> {
        generators
            .into_iter()
            .enumerate()
            .map(|(index, comp)| {
                if comp.is_async {
                    return Err(ParseError::not_implemented(
                        "async comprehensions",
                        self.convert_range(comp.range),
                    ));
                }
                let target = self.parse_unpack_target_root(comp.target)?;
                // The first iterable is evaluated in the enclosing scope.
                let was_in_iterable = mem::replace(&mut self.comprehension.in_iterable, true);
                let iter = if index == 0 {
                    self.parse_expression(comp.iter)
                } else {
                    self.in_yield_scope(scope, |parser| parser.parse_expression(comp.iter))
                };
                self.comprehension.in_iterable = was_in_iterable;
                let iter = iter?;
                let ifs = self.in_yield_scope(scope, |parser| {
                    comp.ifs
                        .into_iter()
                        .map(|cond| parser.parse_expression(cond))
                        .collect::<Result<Vec<_>, _>>()
                })?;
                Ok(Comprehension { target, iter, ifs })
            })
            .collect()
    }

    /// Parses an f-string value into expression parts.
    ///
    /// F-strings in ruff AST are represented as `FStringValue`, whose parts are
    /// either literal strings or `FString` interpolated sections. Each `FString`
    /// contains `InterpolatedStringElements`.
    fn parse_fstring(&mut self, value: &ast::FStringValue, range: TextRange) -> Result<ExprLoc, ParseError> {
        let mut parts = Vec::new();

        for fstring_part in value {
            match fstring_part {
                ast::FStringPartRef::Literal(lit) => {
                    // Literal string segment - intern for use at runtime
                    let processed = lit.value.to_string();
                    if !processed.is_empty() {
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        let string_id = self.interner.intern(&processed);
                        parts.push(FStringPart::Literal(string_id));
                    }
                }
                ast::FStringPartRef::FString(fstring) => {
                    // Interpolated f-string section
                    for element in &fstring.elements {
                        let part = self.parse_fstring_element(element)?;
                        parts.push(part);
                    }
                }
            }
        }

        // Optimization: if only one literal part, return as simple string literal
        if parts.len() == 1
            && let FStringPart::Literal(string_id) = parts[0]
        {
            return Ok(ExprLoc::new(
                self.convert_range(range),
                Expr::Literal(Literal::Str(string_id)),
            ));
        }

        Ok(ExprLoc::new(self.convert_range(range), Expr::FString(parts)))
    }

    /// Parses a single f-string element (literal or interpolation).
    fn parse_fstring_element(&mut self, element: &InterpolatedStringElement) -> Result<FStringPart, ParseError> {
        match element {
            InterpolatedStringElement::Literal(lit) => {
                // Intern the literal string for use at runtime
                let processed = lit.value.to_string();
                // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                let string_id = self.interner.intern(&processed);
                Ok(FStringPart::Literal(string_id))
            }
            InterpolatedStringElement::Interpolation(interp) => {
                let expr = Box::new(self.parse_expression((*interp.expression).clone())?);
                let format_spec = match &interp.format_spec {
                    Some(spec) => self.parse_format_spec(spec)?,
                    None => None,
                };
                let mut conversion = convert_conversion_flag(interp.conversion);
                // An explicit empty spec (`f"{x=:}"`) collapses to `None` in
                // `parse_format_spec`, but — unlike the bare debug form
                // (`f"{x=}"`), which defaults to `repr` — it must format with
                // `str`. Mark the conversion `Str` so the compiler's repr
                // default for debug forms is suppressed; this is exact because
                // `format(x, "")` equals `str(x)` for builtins (the same
                // equivalence the empty-spec collapse already relies on).
                if interp.debug_text.is_some()
                    && matches!(conversion, ConversionFlag::None)
                    && interp.format_spec.is_some()
                    && format_spec.is_none()
                {
                    conversion = ConversionFlag::Str;
                }
                // Extract debug prefix for `=` specifier (e.g., f'{a=}' -> "a=")
                let debug_prefix = interp.debug_text.as_ref().map(|dt| {
                    let expr_text = &self.code[interp.expression.range()];
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    self.interner
                        .intern(&format!("{}{}{}", dt.leading(), expr_text, dt.trailing()))
                });
                Ok(FStringPart::Interpolation {
                    expr,
                    conversion,
                    format_spec,
                    debug_prefix,
                })
            }
        }
    }

    /// Parses a format specification, which may contain nested interpolations.
    ///
    /// Specs with no interpolations take the fast path: their literal text is
    /// concatenated, parsed, and bit-packed into a single `u64` carried inside
    /// `FormatSpec::Static`. The compiler then drops this straight into the
    /// constant pool with no further work, and no per-segment interning is
    /// performed (the parsed spec is the only thing the bytecode needs).
    ///
    /// Two cases force a `FormatSpec::Dynamic`:
    /// 1. Any nested interpolation (e.g. `f"{x:{width}}"`) — the spec must be
    ///    materialized at runtime.
    /// 2. Valid but extreme specs whose width or precision exceed the compact
    ///    encoding (e.g. `f"{x:>1048576}"`). The concatenated literal text is
    ///    interned and emitted as a single-literal dynamic spec so the VM
    ///    re-parses it at runtime.
    fn parse_format_spec(
        &mut self,
        spec: &ast::InterpolatedStringFormatSpec,
    ) -> Result<Option<FormatSpec>, ParseError> {
        let has_interpolation = spec
            .elements
            .iter()
            .any(|e| matches!(e, InterpolatedStringElement::Interpolation(_)));

        if has_interpolation {
            let mut parts = Vec::with_capacity(spec.elements.len());
            for element in &spec.elements {
                match element {
                    InterpolatedStringElement::Literal(lit) => {
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        let string_id = self.interner.intern(&lit.value);
                        parts.push(FStringPart::Literal(string_id));
                    }
                    InterpolatedStringElement::Interpolation(interp) => {
                        let expr = Box::new(self.parse_expression((*interp.expression).clone())?);
                        let conversion = convert_conversion_flag(interp.conversion);
                        // Format specs within format specs are not allowed in Python,
                        // and debug_prefix doesn't apply to nested interpolations
                        parts.push(FStringPart::Interpolation {
                            expr,
                            conversion,
                            format_spec: None,
                            debug_prefix: None,
                        });
                    }
                }
            }
            Ok(Some(FormatSpec::Dynamic(parts)))
        } else {
            let static_spec: String = spec
                .elements
                .iter()
                .filter_map(|e| match e {
                    InterpolatedStringElement::Literal(lit) => Some(&*lit.value),
                    InterpolatedStringElement::Interpolation(_) => None,
                })
                .collect();
            // An empty spec (`f"{x:}"`) is identical to no spec (`f"{x}"`) for
            // every builtin type — `format(x, "")` is `str(x)`. Emit no spec so
            // the value takes the plain `str()` path rather than the default
            // formatter, which diverges for some types (e.g. a bare float would
            // otherwise go through `g`: `f"{1234567.0:}"` must be `"1234567.0"`,
            // not `"1.23457e+06"`; a bool must be `"True"`, not `"1"`).
            if static_spec.is_empty() {
                return Ok(None);
            }
            match static_spec.parse::<ParsedFormatSpec>() {
                Ok(parsed) => {
                    // A spec that does not round-trip stays text: `Decimal` parses its
                    // own grammar from `to_spec_string`, which would see `0<5` for `<05`.
                    if let Some(encoded) = encode_format_spec(&parsed)
                        && parsed.to_spec_string() == static_spec
                    {
                        Ok(Some(FormatSpec::Static(encoded)))
                    } else {
                        // Valid but too large for the compact encoding, or not in
                        // canonical form — re-parse the literal at runtime.
                        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                        let string_id = self.interner.intern(&static_spec);
                        Ok(Some(FormatSpec::Dynamic(vec![FStringPart::Literal(string_id)])))
                    }
                }
                // Two kinds of failing spec are deferred to the dynamic
                // (runtime) path rather than rejected here:
                //  - one containing `%`, which may be a `strftime` string for a
                //    date/datetime value (only resolvable once the type is known);
                //  - one whose error CPython raises as a *runtime* `ValueError`
                //    with type-dependent or format-time wording (`Unknown format
                //    code`, grouping conflicts, missing precision) — see
                //    [`ParseFormatSpecError::defer_to_runtime`]. The VM re-parses
                //    the literal and raises the matching error.
                // Genuinely-malformed specs and `usize` overflow still fail at
                // compile time.
                Err(err) if static_spec.contains('%') || err.defer_to_runtime() => {
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    let string_id = self.interner.intern(&static_spec);
                    Ok(Some(FormatSpec::Dynamic(vec![FStringPart::Literal(string_id)])))
                }
                Err(err) => Err(ParseError::syntax(err.to_string(), self.convert_range(spec.range))),
            }
        }
    }

    /// Interns dotted-import components and prefixes; rejects more than [`MAX_IMPORT_COMPONENTS`].
    /// A relative import (non-empty `dots`) loads the package its dots name, then each
    /// component of `dotted`, whose paths keep the dots (`..pkg`, `..pkg.mod`).
    fn import_path(
        &mut self,
        dots: &str,
        dotted: &str,
        position: CodeRange,
    ) -> Result<(StringId, Vec<Submodule>), ParseError> {
        if dotted.split('.').nth(MAX_IMPORT_COMPONENTS).is_some() {
            return Err(ParseError::syntax(
                format!("dotted import has more than {MAX_IMPORT_COMPONENTS} components"),
                position,
            ));
        }
        let path = format!("{dots}{dotted}");
        let mut end = if dots.is_empty() {
            dotted.find('.').unwrap_or(dotted.len())
        } else {
            dots.len()
        };
        // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
        let module_name = self.interner.intern(&path[..end]);
        // `.b.c` after an absolute head, `pkg.mod` after a relative one.
        let (rest, mut separator) = match path[end..].strip_prefix('.') {
            Some(rest) => (rest, 1),
            None => (&path[end..], 0),
        };
        let submodules = rest
            .split('.')
            .filter(|part| !part.is_empty())
            .map(|part| {
                end += separator + part.len();
                separator = 1;
                Submodule {
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    name: self.interner.intern(part),
                    // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
                    path: self.interner.intern(&path[..end]),
                }
            })
            .collect();
        Ok((module_name, submodules))
    }

    fn convert_range(&self, range: TextRange) -> CodeRange {
        code_range(self.filename_id, range)
    }

    /// Checks the lexical restrictions on explicit lazy imports.
    fn check_lazy_import_scope(&self, range: TextRange, statement: &str) -> Result<(), ParseError> {
        let scope = match self.qualname_scopes.last() {
            Some(scope) if scope.locals => "functions",
            Some(_) => "classes",
            None if self.in_try => "try/except blocks",
            None => return Ok(()),
        };
        Err(ParseError::syntax(
            format!("{statement} not allowed inside {scope}"),
            self.convert_range(range),
        ))
    }

    /// The range CPython reports for a lazy `__future__` import.
    fn lazy_keyword_range(&self, range: TextRange) -> CodeRange {
        self.convert_range(TextRange::at(range.start(), TextSize::new(4)))
    }

    /// Parses a `def` or `lambda` body in its own yield scope, returning whether it yields.
    fn in_function_scope<T>(
        &mut self,
        is_async: bool,
        parse: impl FnOnce(&mut Self) -> Result<T, ParseError>,
    ) -> Result<(T, bool), ParseError> {
        let scope = YieldScope::Function {
            yields: false,
            is_async,
        };
        let outer = mem::replace(&mut self.yield_scope, scope);
        let was_in_generator = mem::take(&mut self.comprehension.in_generator);
        let result = parse(self);
        self.comprehension.in_generator = was_in_generator;
        let inner = mem::replace(&mut self.yield_scope, outer);
        result.map(|parsed| (parsed, matches!(inner, YieldScope::Function { yields: true, .. })))
    }

    /// Parses part of a class body or comprehension, where a `yield` is an error.
    fn in_yield_scope<T>(
        &mut self,
        scope: YieldScope,
        parse: impl FnOnce(&mut Self) -> Result<T, ParseError>,
    ) -> Result<T, ParseError> {
        let outer = mem::replace(&mut self.yield_scope, scope);
        let was_in_generator = self.comprehension.in_generator;
        self.comprehension.in_generator |= scope == YieldScope::GeneratorExpression;
        // A generator expression is a scope of its own; inlined comprehensions are not.
        let result = if scope == YieldScope::GeneratorExpression {
            // drop-lint: ignore call &mut intern::compile::CompileInterns<'_> — TODO: triage refcount finding.
            let genexpr_id = self.interner.intern("<genexpr>");
            self.in_qualname_scope(genexpr_id, false, parse)
        } else {
            parse(self)
        };
        self.comprehension.in_generator = was_in_generator;
        self.yield_scope = outer;
        result
    }

    /// Marks the innermost function as a generator, or rejects a `yield` it cannot own.
    /// `keyword` is `yield` or `yield from`, which CPython names only outside a function.
    fn mark_generator_scope(&mut self, range: TextRange, keyword: &str) -> Result<CodeRange, ParseError> {
        let position = self.convert_range(range);
        match &mut self.yield_scope {
            YieldScope::Function { is_async: true, .. } if keyword == "yield from" => {
                Err(ParseError::syntax("'yield from' inside async function", position))
            }
            YieldScope::Function { yields, .. } => {
                *yields = true;
                Ok(position)
            }
            YieldScope::Outside => Err(ParseError::syntax(format!("'{keyword}' outside function"), position)),
            YieldScope::Comprehension(kind) => Err(ParseError::syntax(format!("'yield' inside {kind}"), position)),
            YieldScope::GeneratorExpression => Err(ParseError::syntax("'yield' inside generator expression", position)),
        }
    }

    /// Decrements the depth remaining for nested parentheses.
    /// Returns an error if the depth remaining goes to zero.
    fn decr_depth_remaining(&mut self, get_range: impl FnOnce() -> TextRange) -> Result<(), ParseError> {
        if let Some(depth_remaining) = self.depth_remaining.checked_sub(1) {
            self.depth_remaining = depth_remaining;
            Ok(())
        } else {
            Err(ParseError::too_deeply_nested(self.convert_range(get_range())))
        }
    }

    /// Rejects an expression nested deeper than the remaining budget, without
    /// consuming any of it — for callers that walk a raw ruff expression
    /// recursively *before* [`Parser::parse_expression`] can bound it.
    ///
    /// Ruff builds deeply nested ASTs from flat source (long attribute chains)
    /// without recursing itself, so such a walk can overflow the host stack at
    /// compile time. The check stops descending once the budget is exhausted, so
    /// its own depth is bounded by [`MAX_NESTING_DEPTH`].
    fn check_expression_depth(&self, expr: &AstExpr) -> Result<(), ParseError> {
        /// Expression visitor that reports whether the walk ever ran out of budget.
        struct DepthCheck {
            remaining: u16,
            too_deep: bool,
        }
        impl<'a> Visitor<'a> for DepthCheck {
            fn visit_expr(&mut self, expr: &'a AstExpr) {
                // Nothing is pruned (not even lambda bodies): the guarded walks
                // reach everywhere, so the bound must too.
                match self.remaining.checked_sub(1) {
                    _ if self.too_deep => {}
                    None => self.too_deep = true,
                    Some(remaining) => {
                        self.remaining = remaining;
                        walk_expr(self, expr);
                        self.remaining += 1;
                    }
                }
            }
        }

        let mut check = DepthCheck {
            remaining: self.depth_remaining,
            too_deep: false,
        };
        check.visit_expr(expr);
        if check.too_deep {
            Err(ParseError::too_deeply_nested(self.convert_range(expr.range())))
        } else {
            Ok(())
        }
    }
}

fn convert_op(op: AstOperator) -> Operator {
    match op {
        AstOperator::Add => Operator::Add,
        AstOperator::Sub => Operator::Sub,
        AstOperator::Mult => Operator::Mult,
        AstOperator::MatMult => Operator::MatMult,
        AstOperator::Div => Operator::Div,
        AstOperator::Mod => Operator::Mod,
        AstOperator::Pow => Operator::Pow,
        AstOperator::LShift => Operator::LShift,
        AstOperator::RShift => Operator::RShift,
        AstOperator::BitOr => Operator::BitOr,
        AstOperator::BitXor => Operator::BitXor,
        AstOperator::BitAnd => Operator::BitAnd,
        AstOperator::FloorDiv => Operator::FloorDiv,
    }
}

fn convert_bool_op(op: BoolOp) -> Operator {
    match op {
        BoolOp::And => Operator::And,
        BoolOp::Or => Operator::Or,
    }
}

fn convert_compare_op(op: CmpOp) -> CmpOperator {
    match op {
        CmpOp::Eq => CmpOperator::Eq,
        CmpOp::NotEq => CmpOperator::NotEq,
        CmpOp::Lt => CmpOperator::Lt,
        CmpOp::LtE => CmpOperator::LtE,
        CmpOp::Gt => CmpOperator::Gt,
        CmpOp::GtE => CmpOperator::GtE,
        CmpOp::Is => CmpOperator::Is,
        CmpOp::IsNot => CmpOperator::IsNot,
        CmpOp::In => CmpOperator::In,
        CmpOp::NotIn => CmpOperator::NotIn,
    }
}

/// Converts ruff's ConversionFlag to our ConversionFlag.
fn convert_conversion_flag(flag: RuffConversionFlag) -> ConversionFlag {
    match flag {
        RuffConversionFlag::None => ConversionFlag::None,
        RuffConversionFlag::Str => ConversionFlag::Str,
        RuffConversionFlag::Repr => ConversionFlag::Repr,
        RuffConversionFlag::Ascii => ConversionFlag::Ascii,
    }
}

/// Whether `stmt` is a `from __future__ import ...` directive; a relative
/// `from .__future__` is an ordinary import and ends the stretch like any other.
fn is_future_import(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::ImportFrom(ast::StmtImportFrom { module: Some(module), level: 0, .. }) if module.as_str() == "__future__")
}

/// Whether `stmt` is a bare string literal, the docstring when it comes first.
fn is_docstring(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Expr(ast::StmtExpr { value, .. }) if matches!(**value, AstExpr::StringLiteral(_)))
}

/// Strips a docstring's indentation as CPython's compiler does (`_PyCompile_CleanDoc`).
///
/// Tabs expand to 8 columns, the first line loses its leading spaces and the others their
/// common leading spaces. Unlike `inspect.cleandoc`, blank lines are kept.
fn clean_doc(doc: &str) -> String {
    let doc = expand_tabs(doc);
    let margin = doc
        .split('\n')
        .skip(1)
        .filter_map(|line| {
            let indent = line.len() - line.trim_start_matches(' ').len();
            (indent < line.len()).then_some(indent)
        })
        .min()
        .unwrap_or(0);
    let mut lines = doc.split('\n');
    let first = lines.next().unwrap_or_default().trim_start_matches(' ');
    let mut cleaned = String::with_capacity(doc.len());
    cleaned.push_str(first);
    for line in lines {
        cleaned.push('\n');
        let indent = line.len() - line.trim_start_matches(' ').len();
        cleaned.push_str(&line[indent.min(margin)..]);
    }
    cleaned
}

/// `str.expandtabs()` with its default tab size of 8.
fn expand_tabs(text: &str) -> Cow<'_, str> {
    if text.contains('\t') {
        let mut expanded = String::with_capacity(text.len());
        let mut column = 0;
        for c in text.chars() {
            match c {
                '\t' => {
                    let width = 8 - column % 8;
                    expanded.extend(iter::repeat_n(' ', width));
                    column += width;
                }
                '\n' | '\r' => {
                    expanded.push(c);
                    column = 0;
                }
                _ => {
                    expanded.push(c);
                    column += 1;
                }
            }
        }
        Cow::Owned(expanded)
    } else {
        Cow::Borrowed(text)
    }
}

/// Does `expr` contain a `:=` that binds in the enclosing (class-body) scope?
///
/// Like ruff's `any_over_expr`, but scope-aware for lambdas: a walrus inside a
/// lambda *body* binds in the lambda's own scope (legal CPython, e.g.
/// `class C: f = lambda: (z := 1)`) and is skipped, while lambda parameter
/// *defaults* evaluate in the enclosing scope and are still searched.
/// Comprehensions ARE descended into: CPython also rejects an assignment
/// expression within a comprehension in a class body (as a `SyntaxError`).
fn contains_class_scope_walrus(expr: &AstExpr) -> bool {
    /// Expression visitor that records whether a class-scope-binding walrus
    /// was seen, pruning lambda bodies from the walk.
    struct Finder {
        found: bool,
    }
    impl<'a> Visitor<'a> for Finder {
        fn visit_expr(&mut self, expr: &'a AstExpr) {
            match expr {
                _ if self.found => {}
                AstExpr::Named(_) => self.found = true,
                AstExpr::Lambda(lambda) => {
                    // Only the parameter defaults evaluate in the enclosing scope.
                    for param in lambda.parameters.iter().flat_map(|p| p.iter_non_variadic_params()) {
                        if let Some(default) = param.default.as_deref() {
                            self.visit_expr(default);
                        }
                    }
                }
                _ => walk_expr(self, expr),
            }
        }
    }

    let mut finder = Finder { found: false };
    finder.visit_expr(expr);
    finder.found
}

/// The first expression CPython rejects in an annotation, in source order, as
/// its error's noun and range. Lambda bodies and comprehensions are their own
/// scopes, so only lambda defaults and a comprehension's first iterable are checked.
fn forbidden_in_annotation(annotation: &AstExpr) -> Option<(&'static str, TextRange)> {
    /// Expression visitor recording the first forbidden expression.
    struct Finder {
        found: Option<(&'static str, TextRange)>,
    }
    impl Finder {
        /// Visits a comprehension's first iterable, the only part evaluated in the annotation's scope.
        fn visit_first_iter(&mut self, generators: &[ast::Comprehension]) {
            if let Some(first) = generators.first() {
                self.visit_expr(&first.iter);
            }
        }
    }
    impl<'a> Visitor<'a> for Finder {
        fn visit_expr(&mut self, expr: &'a AstExpr) {
            match expr {
                _ if self.found.is_some() => {}
                AstExpr::Named(e) => self.found = Some(("named expression", e.range)),
                AstExpr::Yield(ast::ExprYield { range, .. }) | AstExpr::YieldFrom(ast::ExprYieldFrom { range, .. }) => {
                    self.found = Some(("yield expression", *range));
                }
                AstExpr::Await(e) => self.found = Some(("await expression", e.range)),
                // Defaults are evaluated in the annotation's scope, the body is not.
                AstExpr::Lambda(lambda) => {
                    for param in lambda
                        .parameters
                        .iter()
                        .flat_map(|params| params.iter_non_variadic_params())
                    {
                        if let Some(default) = &param.default {
                            self.visit_expr(default);
                        }
                    }
                }
                AstExpr::ListComp(ast::ExprListComp { generators, .. })
                | AstExpr::SetComp(ast::ExprSetComp { generators, .. })
                | AstExpr::Generator(ast::ExprGenerator { generators, .. }) => self.visit_first_iter(generators),
                AstExpr::DictComp(ast::ExprDictComp { generators, .. }) => self.visit_first_iter(generators),
                _ => walk_expr(self, expr),
            }
        }
    }

    let mut finder = Finder { found: None };
    finder.visit_expr(annotation);
    finder.found
}

/// The CPython error for a `*target` that is not an element of a tuple or list.
fn starred_root_target(position: CodeRange) -> ParseError {
    ParseError::syntax("starred assignment target must be in a list or tuple", position)
}

/// Rejects a second `*target` at one unpacking level, as CPython does.
///
/// `UnpackEx` encodes one starred slot as "n before, m after", so a second star
/// has nowhere to go: without this check `a, *b, *c = xs` would bind silently
/// wrong values instead of raising.
fn check_single_starred(targets: &[UnpackTarget], position: CodeRange) -> Result<(), ParseError> {
    if targets.iter().filter(|t| matches!(t, UnpackTarget::Starred(_))).count() > 1 {
        Err(ParseError::syntax(
            "multiple starred expressions in assignment",
            position,
        ))
    } else {
        Ok(())
    }
}

/// Short human-readable name for an `AstExpr` variant, for use in
/// user-facing parse errors. Avoids the Rust `Debug` formatting of the
/// node, which would leak internal field names, ranges, and struct
/// layout of `ruff_python_ast` into the error message.
fn describe_expr_kind(expr: &AstExpr) -> &'static str {
    match expr {
        AstExpr::Name(_) => "name",
        AstExpr::Starred(_) => "starred expression",
        AstExpr::Attribute(_) => "attribute",
        AstExpr::Subscript(_) => "subscript",
        AstExpr::Call(_) => "function call",
        AstExpr::Tuple(_) => "tuple",
        AstExpr::List(_) => "list",
        AstExpr::Set(_) => "set",
        AstExpr::Dict(_) => "dict",
        AstExpr::NumberLiteral(_) => "number literal",
        AstExpr::StringLiteral(_) => "string literal",
        AstExpr::BytesLiteral(_) => "bytes literal",
        AstExpr::BooleanLiteral(_) => "boolean literal",
        AstExpr::NoneLiteral(_) => "None",
        AstExpr::EllipsisLiteral(_) => "...",
        AstExpr::FString(_) => "f-string",
        AstExpr::TString(_) => "t-string",
        AstExpr::Lambda(_) => "lambda",
        AstExpr::If(_) => "conditional expression",
        AstExpr::BoolOp(_) => "boolean expression",
        AstExpr::BinOp(_) => "binary expression",
        AstExpr::UnaryOp(_) => "unary expression",
        AstExpr::Compare(_) => "comparison",
        AstExpr::Named(_) => "named expression",
        AstExpr::Yield(_) => "yield expression",
        AstExpr::YieldFrom(_) => "yield from expression",
        AstExpr::Await(_) => "await expression",
        AstExpr::ListComp(_) => "list comprehension",
        AstExpr::SetComp(_) => "set comprehension",
        AstExpr::DictComp(_) => "dict comprehension",
        AstExpr::Generator(_) => "generator expression",
        AstExpr::Slice(_) => "slice",
        AstExpr::IpyEscapeCommand(_) => "IPython escape command",
    }
}

/// Source code location for a parsed node, stored as raw byte offsets.
///
/// `CodeRange` is written by the parser for every AST node and must therefore
/// be cheap to construct. Storing just byte offsets (matching ruff's native
/// `TextRange` representation) means producing a `CodeRange` is a single
/// struct assignment — no line/column resolution, no UTF-8 char iteration,
/// no line-index lookup.
///
/// When a diagnostic (traceback, syntax error) actually needs human-readable
/// line/column positions or a source preview line, a [`SourceMap`] is built
/// over the source text once at the diagnostic boundary and used to resolve
/// byte offsets lazily. This keeps the parse hot path O(1) per node while
/// preserving exact CPython-compatible column semantics (`chars().count()`
/// on the relevant line only) at diagnostic time.
#[derive(Clone, Copy, Default, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CodeRange {
    /// Filename identity, resolved by `Interns::get_filename`.
    #[serde(rename = "F")]
    pub filename: StringId,
    /// Byte offset of the range start within the source text.
    #[serde(rename = "S")]
    pub start_byte: u32,
    /// Byte offset of the range end (exclusive) within the source text.
    #[serde(rename = "E")]
    pub end_byte: u32,
}

/// Custom Debug implementation to keep AST-printing output compact.
impl fmt::Debug for CodeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CodeRange{{filename: {:?}, start_byte: {}, end_byte: {}}}",
            self.filename, self.start_byte, self.end_byte
        )
    }
}

/// Errors that can occur during parsing or preparation of Python code.
#[derive(Debug, Clone)]
pub enum ParseError {
    /// Error in syntax
    Syntax {
        msg: Cow<'static, str>,
        position: CodeRange,
    },
    /// Missing feature from Monty, we hope to implement in the future.
    /// Message gets prefixed with "The monty syntax parser does not yet support ".
    NotImplemented {
        msg: Cow<'static, str>,
        position: CodeRange,
    },
}

impl ParseError {
    pub(crate) fn not_implemented(msg: impl Into<Cow<'static, str>>, position: CodeRange) -> Self {
        Self::NotImplemented {
            msg: msg.into(),
            position,
        }
    }

    pub(crate) fn syntax(msg: impl Into<Cow<'static, str>>, position: CodeRange) -> Self {
        Self::Syntax {
            msg: msg.into(),
            position,
        }
    }

    /// The `SyntaxError` for source nested past [`MAX_NESTING_DEPTH`], or
    /// parsed to an AST too deep to drop.
    pub(crate) fn too_deeply_nested(position: CodeRange) -> Self {
        Self::syntax("Source is too deeply nested", position)
    }
}

impl ParseError {
    /// Converts to the exception an `eval()` / `exec()` call raises for its
    /// snippet: the same type and message as [`into_python_exc`](Self::into_python_exc),
    /// with a `SyntaxError` carrying CPython's `(<string>, line N)` suffix.
    /// Non-syntax errors keep a resolved snippet location, independent of the
    /// rejected compilation's intern IDs; propagation adds the caller's frames.
    pub(crate) fn into_run_error(self, source: &str) -> RunError {
        match self {
            Self::Syntax { msg, position } => syntax_error_in_snippet(&msg, position, source),
            Self::NotImplemented { msg, position } => {
                ExcType::not_implemented(format!("The monty syntax parser does not yet support {msg}"))
                    .with_snippet_position(position, source)
                    .into()
            }
        }
    }

    /// Converts an imported file's compile error: the file is the innermost
    /// traceback frame, under an `import` line shown without carets, as CPython does.
    pub(crate) fn into_file_run_error(self, path: &str, source: &str) -> RunError {
        let (exc_type, msg, frame) = self.into_parts(path, source);
        RunError::Exc(ExceptionRaise {
            exc: SimpleException::new_msg(exc_type, msg),
            frame: None,
            snippet_frame: Some(Box::new(frame)),
            hide_caret: true,
        })
    }

    pub fn into_python_exc(self, filename: &str, source: &str) -> MontyException {
        let (exc_type, msg, frame) = self.into_parts(filename, source);
        MontyException::with_traceback(exc_type, Some(msg), vec![frame])
    }

    /// The exception type, message and the frame locating the error in `filename`.
    fn into_parts(self, filename: &str, source: &str) -> (ExcType, String, StackFrame) {
        let mut source_map = SourceMap::new(source);
        match self {
            Self::Syntax { msg, position } => (
                ExcType::SyntaxError,
                msg.into_owned(),
                StackFrame::from_position_syntax_error(position, filename, &mut source_map),
            ),
            Self::NotImplemented { msg, position } => (
                ExcType::NotImplementedError,
                format!("The monty syntax parser does not yet support {msg}"),
                StackFrame::from_position(position, filename, &mut source_map),
            ),
        }
    }
}

/// Parses an integer literal string into a `BigInt`, handling radix prefixes and underscores.
///
/// Supports Python integer literal formats:
/// - Decimal: `123`, `1_000_000`
/// - Hexadecimal: `0x1a2b`, `0X1A2B`
/// - Octal: `0o777`, `0O777`
/// - Binary: `0b1010`, `0B1010`
///
/// Check digit limit before the expensive O(n^2) decimal BigInt parse.
/// Only decimal is limited — hex/octal/binary use O(n) algorithms and are handled above.
///
pub(crate) fn parse_int_literal(s: &str) -> Result<BigInt, String> {
    // Remove underscores (Python allows them as digit separators)
    let cleaned: String = s.chars().filter(|c| *c != '_').collect();
    let cleaned = cleaned.as_str();

    // Detect radix from prefix
    if cleaned.len() >= 2 {
        let prefix = &cleaned[..2];
        let digits = &cleaned[2..];

        let from_radix = |radix: u32| {
            BigInt::from_str_radix(digits, radix).map_err(|e| format!("invalid integer literal: {s:?}, error: {e}"))
        };

        match prefix.to_ascii_lowercase().as_str() {
            "0x" => return from_radix(16),
            "0o" => return from_radix(8),
            "0b" => return from_radix(2),
            _ => {}
        }
    }

    // Default to decimal
    check_decimal_literal_digits(cleaned.bytes().filter(u8::is_ascii_digit).count())?;
    cleaned
        .parse::<BigInt>()
        .map_err(|e| format!("invalid integer literal {s:?}, error: {e}"))
}

/// Checks the decimal limit for a Python integer literal.
pub(crate) fn check_decimal_literal_digits(digit_count: usize) -> Result<(), String> {
    if digit_count > INT_MAX_STR_DIGITS {
        Err(format!(
            "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion: \
             value has {digit_count} digits; consider hexadecimal for large integer literals"
        ))
    } else {
        Ok(())
    }
}

/// The widest pattern the bytecode can encode: sub-pattern counts and attribute
/// indexes are `u8` operands. Checked before any pairwise scan over a pattern's
/// parts so untrusted source cannot buy quadratic parse time with a wide pattern.
const MAX_SUBPATTERNS: usize = u8::MAX as usize;

/// `SyntaxError: too many sub-patterns in <kind> pattern` past [`MAX_SUBPATTERNS`].
fn check_subpattern_count(count: usize, kind: &str, position: CodeRange) -> Result<(), ParseError> {
    if count > MAX_SUBPATTERNS {
        Err(ParseError::syntax(
            format!("too many sub-patterns in {kind} pattern"),
            position,
        ))
    } else {
        Ok(())
    }
}

/// A mapping-pattern key the parser can evaluate: a literal, optionally negated,
/// or a `real ± imag j` complex number.
///
/// Mirrors the constant folding CPython applies before its duplicate-key check,
/// so `-1` and `1+2j` are constant keys while `Color.RED` is not.
#[derive(Clone, Copy)]
enum ConstantKey<'a> {
    Literal {
        literal: &'a Literal,
        negated: bool,
    },
    /// `1+2j`, folded as CPython does: `complex(real) ± complex(0, imag)`.
    Complex {
        real: f64,
        imag: f64,
    },
}

impl<'a> ConstantKey<'a> {
    fn of(key: &'a ExprLoc, interner: &CompileInterns<'_>) -> Option<Self> {
        match &key.expr {
            Expr::Literal(literal) => Some(Self::Literal {
                literal,
                negated: false,
            }),
            Expr::UnaryMinus(inner) => match &inner.expr {
                Expr::Literal(
                    literal @ (Literal::Int(_) | Literal::Float(_) | Literal::LongInt(_) | Literal::Complex(_)),
                ) => Some(Self::Literal { literal, negated: true }),
                _ => None,
            },
            // The grammar only allows a signed real on the left and an
            // imaginary literal on the right.
            Expr::Op { left, op, right } => {
                let Expr::Literal(Literal::Complex(imag)) = right.expr else {
                    return None;
                };
                let real = match Self::of(left, interner)?.number(interner)? {
                    ConstantNumber::Int(i) => i.to_f64().filter(|f| f.is_finite())?,
                    ConstantNumber::Float(f) => f,
                    ConstantNumber::Complex { .. } => return None,
                };
                match op {
                    Operator::Add => Some(Self::Complex {
                        real: real + 0.0,
                        imag: 0.0 + imag,
                    }),
                    Operator::Sub => Some(Self::Complex {
                        real: real - 0.0,
                        imag: 0.0 - imag,
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The key as an exact number (`bool` included), with its sign applied.
    fn number(self, interner: &CompileInterns<'_>) -> Option<ConstantNumber> {
        let (literal, negated) = match self {
            Self::Literal { literal, negated } => (literal, negated),
            Self::Complex { real, imag } => return Some(ConstantNumber::Complex { real, imag }),
        };
        let number = match literal {
            Literal::Bool(b) => ConstantNumber::Int(BigInt::from(u8::from(*b))),
            Literal::Int(i) => ConstantNumber::Int(BigInt::from(*i)),
            Literal::LongInt(id) => ConstantNumber::Int(interner.get_long_int(*id).clone()),
            Literal::Float(f) => ConstantNumber::Float(*f),
            Literal::Complex(imag) => ConstantNumber::Complex { real: 0.0, imag: *imag },
            _ => return None,
        };
        Some(if negated { number.neg() } else { number })
    }

    /// The key's `repr`, for the duplicate-key diagnostic, or `None` for an
    /// integer (e.g. a long hex literal) past the decimal digit limit.
    fn repr(self, interner: &CompileInterns<'_>) -> Option<String> {
        let (literal, negated) = match self {
            Self::Literal { literal, negated } => (literal, negated),
            Self::Complex { real, imag } => return Some(FormatComplex { real, imag }.to_string()),
        };
        let sign = if negated { "-" } else { "" };
        let repr = match literal {
            Literal::None => "None".to_owned(),
            Literal::Bool(true) => "True".to_owned(),
            Literal::Bool(false) => "False".to_owned(),
            Literal::Int(i) => format!("{sign}{i}"),
            Literal::Float(f) => format!("{sign}{}", FormatFloat(*f)),
            Literal::Str(id) => StringRepr(interner.get_str(*id)).to_string(),
            Literal::Bytes(id) => bytes_repr(interner.get_bytes(*id)),
            Literal::LongInt(id) => {
                let value = interner.get_long_int(*id);
                check_bigint_str_digits_limit(value).ok()?;
                format!("{sign}{value}")
            }
            // `-2j` negates `0+2j`, so its real part is `-0.0` and CPython shows `(-0-2j)`.
            Literal::Complex(imag) => FormatComplex {
                real: if negated { -0.0 } else { 0.0 },
                imag: if negated { -imag } else { *imag },
            }
            .to_string(),
            Literal::Ellipsis => "Ellipsis".to_owned(),
            Literal::Marker(_) => "<marker>".to_owned(),
        };
        Some(repr)
    }
}

/// A [`ConstantKey`] with its numeric value computed once, for the pairwise duplicate scan.
struct FoldedKey<'a> {
    key: ConstantKey<'a>,
    number: Option<ConstantNumber>,
}

impl FoldedKey<'_> {
    /// Python equality between two constant keys, as a `set` of them would see it.
    fn py_eq(&self, other: &Self) -> bool {
        match (&self.number, &other.number) {
            (Some(a), Some(b)) => a.py_eq(b),
            (None, None) => match (self.key, other.key) {
                (ConstantKey::Literal { literal: a, .. }, ConstantKey::Literal { literal: b, .. }) => match (a, b) {
                    (Literal::None, Literal::None) => true,
                    (Literal::Str(a), Literal::Str(b)) => a == b,
                    (Literal::Bytes(a), Literal::Bytes(b)) => a == b,
                    _ => false,
                },
                _ => false,
            },
            _ => false,
        }
    }
}

/// A constant mapping-pattern key's numeric value, compared without rounding
/// so distinct integers above 2**53 never collide and `2**63 == 2.0**63` does.
enum ConstantNumber {
    Int(BigInt),
    Float(f64),
    Complex { real: f64, imag: f64 },
}

impl ConstantNumber {
    fn neg(self) -> Self {
        match self {
            Self::Int(i) => Self::Int(-i),
            Self::Float(f) => Self::Float(-f),
            Self::Complex { real, imag } => Self::Complex {
                real: -real,
                imag: -imag,
            },
        }
    }

    /// Python `==` across `int`, `float` and `complex`.
    fn py_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Int(i), Self::Float(f)) | (Self::Float(f), Self::Int(i)) => {
                bigint_cmp_f64(i, *f) == Some(Ordering::Equal)
            }
            (Self::Complex { real: ar, imag: ai }, Self::Complex { real: br, imag: bi }) => ar == br && ai == bi,
            // A complex equals a real only when its imaginary part is zero.
            (Self::Complex { real, imag }, other) | (other, Self::Complex { real, imag }) => {
                *imag == 0.0 && other.py_eq(&Self::Float(*real))
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/parse_depth.rs"]
mod parse_depth_tests;

#[cfg(test)]
#[path = "../tests/unit/source_length.rs"]
mod source_length_tests;
