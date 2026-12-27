//! Pre-parse bound on how deeply ruff's parser may recurse on long sources.
//!
//! ruff grows its parser stack on demand (via `stacker`), in segments the
//! sandbox allocator never sees, so a source of N bytes could otherwise cost
//! O(N) untracked memory before Monty's own nesting check
//! ([`MAX_NESTING_DEPTH`]) ever runs. One lexer pass over-approximates the
//! parser's recursion depth; a source of at most `source_scan_threshold` bytes
//! skips it, its depth being bounded by its length.
//!
//! The scan cannot bound the AST itself: ruff folds `1+1+...` and `a.x.x...`
//! in a loop, one level deeper per link, and recovers from a syntax error into
//! trees as deep. Dropping one recurses once per level, so [`parse_shallow`]
//! measures every AST parsed here and tears a deep one down iteratively.

use std::{cell::RefCell, mem};

use monty_types::{ResourceError, ResourceTracker};
use ruff_python_ast::{
    AtomicNodeIndex, Expr, ExprEllipsisLiteral, Mod, Pattern, PatternMatchStar, Stmt, StmtPass, StringFlags,
    StringLiteral,
    token::{Token, TokenKind},
    visitor::{
        Visitor,
        transformer::{self, Transformer},
        walk_expr, walk_pattern, walk_stmt,
    },
};
use ruff_python_parser::{Mode, ParseOptions, Parsed, lexer::lex, parse_unchecked};
use ruff_text_size::{Ranged, TextLen, TextRange};

use crate::parse::MAX_NESTING_DEPTH;

/// Whether `source` can be handed to ruff (or ty) without the parser recursing
/// past [`MAX_NESTING_DEPTH`]; a source of at most `source_scan_threshold`
/// bytes always can.
///
/// Compilation applies the same test and raises `SyntaxError: Source is too
/// deeply nested`, so hosts that also type-check use this to skip the type
/// checker and let the compiler report the located error.
#[must_use]
pub fn source_within_nesting_bound(source: &str, source_scan_threshold: usize) -> bool {
    source.len() <= source_scan_threshold || nesting_bound_exceeded(source, Mode::Module, MAX_NESTING_DEPTH).is_none()
}

/// Deepest AST [`parse_shallow`] returns: one that drops, and unwinds a
/// visitor stopped part way, within a 1 MiB native stack.
const DROP_SAFE_DEPTH: usize = MAX_NESTING_DEPTH as usize * 10;

/// Deepest AST a string literal that fails to parse may recover to.
///
/// ty drops that AST itself, on the worker's 16 MiB stack, and only for a
/// literal in an annotation; most are data, such as a list of absolute paths,
/// so the bound is as loose as that stack allows.
const UNPARSED_STRING_DEPTH: usize = DROP_SAFE_DEPTH * 10;

/// Parses `source` as ruff would, syntax errors included, unless its AST nests
/// deeper than [`DROP_SAFE_DEPTH`]; then returns the range of the node that
/// crossed it.
///
/// Every parse of untrusted source goes through here, because Rust drops an
/// AST recursively: one from `'1' + '+1' * 400_000` overflows the stack. The
/// deep AST is torn down without recursion before the error is returned, so
/// callers may drop what they get, or abandon a conversion of it part way.
pub(crate) fn parse_shallow(source: &str, mode: Mode) -> Result<Parsed<Mod>, TextRange> {
    let parsed = parse_unchecked(source, ParseOptions::from(mode));
    // ruff nests at most one level per byte, so a short source needs no walk.
    let too_deep = if source.len() <= DROP_SAFE_DEPTH {
        None
    } else {
        DeepAstCheck::exceeded(parsed.syntax(), DROP_SAFE_DEPTH)
    };
    match too_deep {
        Some(range) => {
            Dismantler::dismantle(parsed.into_syntax());
            Err(range)
        }
        None => Ok(parsed),
    }
}

/// [`parse_shallow`] for a caller that must hand `source` to a ruff entry
/// point which drops the AST itself, as `parse_expression_range` does on a
/// syntax error: the range of the node nested too deep to let it.
///
/// Costs a second parse, but only of a source longer than [`DROP_SAFE_DEPTH`].
pub(crate) fn ast_too_deep(source: &str, mode: Mode) -> Option<TextRange> {
    if source.len() <= DROP_SAFE_DEPTH {
        None
    } else {
        parse_shallow(source, mode).err()
    }
}

/// Finds a statement, expression or pattern nested more than `limit` deep.
///
/// Walks from a worklist rather than by recursion, which an AST that deep
/// would overflow as surely as dropping it.
struct DeepAstCheck<'a> {
    /// Nodes still to walk, each with its depth.
    pending: Vec<(Nested<'a>, usize)>,
    /// Depth of the node being walked; its children are one deeper.
    depth: usize,
}

/// A statement, expression or pattern: the nodes an AST nests without limit.
enum Nested<'a> {
    Stmt(&'a Stmt),
    Expr(&'a Expr),
    Pattern(&'a Pattern),
}

impl DeepAstCheck<'_> {
    fn exceeded(module: &Mod, limit: usize) -> Option<TextRange> {
        let mut check = DeepAstCheck {
            pending: Vec::new(),
            depth: 0,
        };
        match module {
            Mod::Module(module) => check.visit_body(&module.body),
            Mod::Expression(expression) => check.visit_expr(&expression.body),
        }
        while let Some((node, depth)) = check.pending.pop() {
            check.depth = depth;
            match node {
                _ if depth > limit => return Some(node.range()),
                Nested::Stmt(stmt) => walk_stmt(&mut check, stmt),
                Nested::Expr(expr) => walk_expr(&mut check, expr),
                Nested::Pattern(pattern) => walk_pattern(&mut check, pattern),
            }
        }
        None
    }
}

impl Nested<'_> {
    fn range(&self) -> TextRange {
        match self {
            Self::Stmt(stmt) => stmt.range(),
            Self::Expr(expr) => expr.range(),
            Self::Pattern(pattern) => pattern.range(),
        }
    }
}

impl<'a> Visitor<'a> for DeepAstCheck<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        self.pending.push((Nested::Stmt(stmt), self.depth + 1));
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        self.pending.push((Nested::Expr(expr), self.depth + 1));
    }

    fn visit_pattern(&mut self, pattern: &'a Pattern) {
        self.pending.push((Nested::Pattern(pattern), self.depth + 1));
    }
}

/// Drops an AST of any depth in constant stack: each node is detached from its
/// parent onto a worklist, leaving a leaf behind, before either is dropped.
#[derive(Default)]
struct Dismantler {
    /// Detached nodes whose own children are still attached.
    detached: RefCell<Vec<Detached>>,
}

/// An owned [`Nested`] node, taken out of its parent.
enum Detached {
    Stmt(Stmt),
    Expr(Expr),
    Pattern(Pattern),
}

impl Dismantler {
    fn dismantle(module: Mod) {
        let dismantler = Self::default();
        match module {
            Mod::Module(mut module) => dismantler.visit_body(&mut module.body),
            Mod::Expression(mut expression) => dismantler.visit_expr(&mut expression.body),
        }
        loop {
            // Popped in its own statement: the walk below pushes to the worklist.
            let next = dismantler.detached.borrow_mut().pop();
            match next {
                Some(Detached::Stmt(mut stmt)) => transformer::walk_stmt(&dismantler, &mut stmt),
                Some(Detached::Expr(mut expr)) => transformer::walk_expr(&dismantler, &mut expr),
                Some(Detached::Pattern(mut pattern)) => transformer::walk_pattern(&dismantler, &mut pattern),
                None => break,
            }
        }
    }

    fn detach(&self, node: Detached) {
        self.detached.borrow_mut().push(node);
    }
}

impl Transformer for Dismantler {
    fn visit_stmt(&self, stmt: &mut Stmt) {
        let leaf = Stmt::Pass(StmtPass {
            node_index: AtomicNodeIndex::NONE,
            range: TextRange::default(),
        });
        self.detach(Detached::Stmt(mem::replace(stmt, leaf)));
    }

    fn visit_expr(&self, expr: &mut Expr) {
        let leaf = Expr::EllipsisLiteral(ExprEllipsisLiteral::default());
        self.detach(Detached::Expr(mem::replace(expr, leaf)));
    }

    fn visit_pattern(&self, pattern: &mut Pattern) {
        let leaf = Pattern::MatchStar(PatternMatchStar {
            node_index: AtomicNodeIndex::NONE,
            range: TextRange::default(),
            name: None,
        });
        self.detach(Detached::Pattern(mem::replace(pattern, leaf)));
    }
}

/// Estimates ruff's peak parser recursion from one lexer pass, returning the
/// range of the token at which the estimate first exceeds `limit`.
///
/// The estimate never undercounts a recursion point (see [`Scanner`]), so a
/// source that passes cannot recurse more than `limit` plus a small constant
/// for operator-precedence climbing. String literals are scanned in turn,
/// since the type checker parses a forward-reference annotation's contents.
pub(crate) fn nesting_bound_exceeded(source: &str, mode: Mode, limit: u16) -> Option<TextRange> {
    nesting_bound_exceeded_within(source, mode, u32::from(limit), 0)
}

/// Checks nesting and parser memory, visiting integer tokens for the decimal digit limit.
pub(crate) fn scan_literal_expression(
    source: &str,
    limit: u16,
    tracker: &ResourceTracker,
    mut visit_integer: impl FnMut(TextRange),
) -> Result<Option<TextRange>, ResourceError> {
    // Allow room for AST nodes, tokens, diagnostics, and buffer growth.
    const BYTES_PER_TOKEN: usize = 4 * (size_of::<Expr>() + size_of::<Token>());

    let memory_limited = tracker.max_memory().is_some();
    if !memory_limited && source.len() <= usize::from(limit) {
        return Ok(None);
    }

    let mut lexer = lex(source, Mode::Expression);
    let mut scanner = Scanner::new(u32::from(limit));
    let mut parser_bytes = 0usize;
    let mut index = 0;
    loop {
        let kind = lexer.next_token();
        if kind == TokenKind::EndOfFile {
            tracker.check_pending_allocation(parser_bytes)?;
            return Ok(None);
        }

        let range = lexer.current_range();
        if memory_limited {
            // Reserve for copied or decoded token text without charging skipped whitespace.
            let text_bytes = if kind == TokenKind::Comment {
                0
            } else {
                range.len().to_usize()
            };
            parser_bytes = parser_bytes
                .saturating_add(BYTES_PER_TOKEN)
                .saturating_add(text_bytes.saturating_mul(4));
            if index % ResourceTracker::LOOP_CHECK_INTERVAL == ResourceTracker::LOOP_CHECK_INTERVAL - 1 {
                tracker.check_pending_allocation(parser_bytes)?;
            }
        }
        tracker.check_time_every(index)?;
        index += 1;

        if scanner.observe(kind) {
            return Ok(Some(range));
        }
        if kind == TokenKind::Int {
            visit_integer(range);
        }
    }
}

/// How many string literals deep the scan follows before rejecting outright;
/// a forward reference rarely quotes even one level inside another.
const MAX_STRING_LITERAL_DEPTH: u8 = 8;

/// [`nesting_bound_exceeded`] for the contents of a string literal
/// `string_depth` literals deep.
fn nesting_bound_exceeded_within(source: &str, mode: Mode, limit: u32, string_depth: u8) -> Option<TextRange> {
    // Every frame [`Scanner`] charges costs at least one byte of source, so a
    // source no longer than the limit cannot exceed it; that spares nearly
    // every string literal a second lexer.
    if source.len() <= limit as usize {
        return None;
    }
    if string_depth > MAX_STRING_LITERAL_DEPTH {
        return Some(TextRange::up_to(source.text_len()));
    }
    let mut lexer = lex(source, mode);
    let mut scanner = Scanner::new(limit);
    loop {
        let kind = lexer.next_token();
        let range = lexer.current_range();
        if kind == TokenKind::EndOfFile {
            return None;
        }
        // ruff parses an annotation from the raw source between the quotes, so
        // that slice gets the same estimate as the code around it.
        if kind == TokenKind::String
            && let Some((contents, mode)) = string_literal_contents(&source[range])
            && nesting_bound_exceeded_within(contents, mode, limit, string_depth + 1).is_some()
        {
            return Some(range);
        }
        if scanner.observe(kind) {
            return Some(range);
        }
    }
}

/// The source between a string literal's quotes and the mode ruff parses an
/// annotation in that form with; `None` for bytes literals, which are never
/// annotations, and for anything the lexer left unterminated.
fn string_literal_contents(literal: &str) -> Option<(&str, Mode)> {
    let quote_start = literal.find(['\'', '"'])?;
    if literal[..quote_start].contains(['b', 'B']) {
        return None;
    }
    let quoted = &literal[quote_start..];
    let quote = &quoted[..1];
    let triple = if quote == "'" { "'''" } else { "\"\"\"" };
    let (closer, mode) = if quoted.starts_with(triple) {
        (triple, Mode::ParenthesizedExpression)
    } else {
        (quote, Mode::Expression)
    };
    let inner = quoted.get(closer.len()..quoted.len().checked_sub(closer.len())?)?;
    quoted.ends_with(closer).then_some((inner, mode))
}

/// Token-by-token model of the frames ruff's parser holds open.
///
/// ruff recurses on every bracketed expression, prefix operator, `**` right
/// operand, lambda body, conditional `else` branch, f-string format spec,
/// indented block and `case` complex-literal pattern. Each is charged when its
/// token arrives and released when a token proves the frame has returned;
/// anything ambiguous stays charged, so the model only ever overcounts.
struct Scanner {
    limit: u32,
    /// Open bracket levels, bottom entry being the module or expression itself.
    levels: Vec<Level>,
    /// Open indented blocks.
    indent: u32,
    /// Whether the previous token can end an operand, making a following
    /// `-`, `+`, `*` or `not` binary rather than prefix.
    prev_ends_operand: bool,
    /// Whether a `case` began the current logical line, so `+` and `-` join
    /// complex-literal patterns, which recurse on their right operand.
    in_pattern: bool,
    /// Open levels (excluding the bottom), indentation and every level's counts.
    total: u32,
}

/// Frames open at one bracket level.
struct Level {
    kind: LevelKind,
    /// Prefix operators and `**` right operands: any lower-precedence binary
    /// operator proves they have returned.
    tight: u32,
    /// Lambda bodies, `else` branches and format specs: only the level's end
    /// or a comma, newline or statement colon proves they have returned.
    loose: u32,
    /// `lambda` keywords whose `:` has not arrived, so commas are still
    /// separating parameters rather than ending a body.
    pending_lambdas: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LevelKind {
    /// The module or expression itself.
    Top,
    /// `(`, `[` or `{` outside an f-string.
    Bracket,
    /// Between `FStringStart` and `FStringEnd` (or the t-string pair).
    FString,
    /// A `{...}` replacement field; `in_spec` once its format spec began,
    /// where a nested `{` opens another replacement field.
    Interpolation { in_spec: bool },
}

impl Scanner {
    fn new(limit: u32) -> Self {
        Self {
            limit,
            levels: vec![Level::new(LevelKind::Top)],
            indent: 0,
            prev_ends_operand: false,
            in_pattern: false,
            total: 0,
        }
    }

    /// Accounts for one token, returning whether the estimate now exceeds the limit.
    fn observe(&mut self, kind: TokenKind) -> bool {
        let exceeded = match kind {
            TokenKind::Lpar | TokenKind::Lsqb => self.push(LevelKind::Bracket),
            TokenKind::Lbrace => {
                let kind = match self.top().kind {
                    LevelKind::FString | LevelKind::Interpolation { in_spec: true } => {
                        LevelKind::Interpolation { in_spec: false }
                    }
                    LevelKind::Top | LevelKind::Bracket | LevelKind::Interpolation { in_spec: false } => {
                        LevelKind::Bracket
                    }
                };
                self.push(kind)
            }
            TokenKind::FStringStart | TokenKind::TStringStart => self.push(LevelKind::FString),
            TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace | TokenKind::FStringEnd | TokenKind::TStringEnd => {
                self.pop();
                false
            }
            TokenKind::Indent => {
                self.indent += 1;
                self.add(1)
            }
            TokenKind::Dedent => {
                if self.indent > 0 {
                    self.indent -= 1;
                    self.total -= 1;
                }
                false
            }
            // `case 1+1+1:` parses each `+` or `-` as a nested complex literal.
            TokenKind::Minus | TokenKind::Plus if self.in_pattern => self.add_tight(1),
            // Binary after an operand (`a - b`, `a * b`, `a not in b`), prefix otherwise.
            TokenKind::Minus | TokenKind::Plus | TokenKind::Star | TokenKind::Not => {
                if self.prev_ends_operand {
                    self.reset_tight();
                    false
                } else {
                    self.add_tight(1)
                }
            }
            // `**` as a binary operator recurses for its right operand; as
            // unpacking it is merely overcounted.
            TokenKind::Tilde | TokenKind::Await | TokenKind::Yield | TokenKind::Async | TokenKind::DoubleStar => {
                self.add_tight(1)
            }
            TokenKind::Lambda => {
                self.top().pending_lambdas += 1;
                false
            }
            // Also lexed for a variable named `case`, where the charge merely overcounts.
            TokenKind::Case => {
                self.in_pattern = true;
                false
            }
            TokenKind::Colon => self.observe_colon(),
            // The `orelse` branch recurses once itself and once for its expression.
            TokenKind::Else => self.add_loose(2),
            // A comma between `lambda` and its `:` separates parameters.
            TokenKind::Comma if self.top().pending_lambdas > 0 => false,
            TokenKind::Comma => {
                self.reset_level();
                false
            }
            TokenKind::Newline | TokenKind::Semi => {
                self.in_pattern = false;
                self.reset_level();
                false
            }
            // Lower precedence than every prefix operator and `**`, so those frames have returned.
            TokenKind::Slash
            | TokenKind::DoubleSlash
            | TokenKind::Percent
            | TokenKind::At
            | TokenKind::Vbar
            | TokenKind::Amper
            | TokenKind::CircumFlex
            | TokenKind::LeftShift
            | TokenKind::RightShift
            | TokenKind::Less
            | TokenKind::Greater
            | TokenKind::EqEqual
            | TokenKind::NotEqual
            | TokenKind::LessEqual
            | TokenKind::GreaterEqual
            | TokenKind::In
            | TokenKind::Is
            | TokenKind::And
            | TokenKind::Or
            | TokenKind::If
            | TokenKind::For => {
                self.reset_tight();
                false
            }
            _ => false,
        };
        self.prev_ends_operand = matches!(
            kind,
            TokenKind::Identifier
                | TokenKind::Int
                | TokenKind::Float
                | TokenKind::Complex
                | TokenKind::String
                | TokenKind::FStringEnd
                | TokenKind::TStringEnd
                | TokenKind::Rpar
                | TokenKind::Rsqb
                | TokenKind::Rbrace
                | TokenKind::True
                | TokenKind::False
                | TokenKind::None
                | TokenKind::Ellipsis
        );
        exceeded
    }

    /// A lambda's `:` opens its body; any other colon ends the expression
    /// before it, and inside a replacement field opens the format spec.
    fn observe_colon(&mut self) -> bool {
        let top = self.top();
        if top.pending_lambdas > 0 {
            top.pending_lambdas -= 1;
            // The body recurses once itself and once for its expression.
            self.add_loose(2)
        } else {
            self.reset_level();
            let top = self.top();
            if let LevelKind::Interpolation { in_spec } = &mut top.kind {
                *in_spec = true;
                self.add_loose(1)
            } else {
                false
            }
        }
    }

    fn top(&mut self) -> &mut Level {
        self.levels.last_mut().expect("the bottom level is never popped")
    }

    fn push(&mut self, kind: LevelKind) -> bool {
        self.levels.push(Level::new(kind));
        self.add(1)
    }

    fn pop(&mut self) {
        if self.levels.len() > 1 {
            let level = self.levels.pop().expect("length checked above");
            self.total -= 1 + level.tight + level.loose;
        }
    }

    fn add_tight(&mut self, frames: u32) -> bool {
        self.top().tight += frames;
        self.add(frames)
    }

    fn add_loose(&mut self, frames: u32) -> bool {
        self.top().loose += frames;
        self.add(frames)
    }

    fn reset_tight(&mut self) {
        let top = self.top();
        let released = top.tight;
        top.tight = 0;
        self.total -= released;
    }

    fn reset_level(&mut self) {
        let top = self.top();
        let released = top.tight + top.loose;
        top.tight = 0;
        top.loose = 0;
        self.total -= released;
    }

    fn add(&mut self, frames: u32) -> bool {
        self.total += frames;
        self.total > self.limit
    }
}

impl Level {
    fn new(kind: LevelKind) -> Self {
        Self {
            kind,
            tight: 0,
            loose: 0,
            pending_lambdas: 0,
        }
    }
}

/// Range of the first expression in `source` nested deeper than `limit`,
/// counting through the contents of string literals as the type checker does.
///
/// ruff builds arbitrarily deep ASTs from flat source (`1+1+...`, `a.x.x...`,
/// `A | B | ...`) without recursing itself, so [`nesting_bound_exceeded`]
/// passes them; ty then recurses once per level. The caller must already have
/// bounded ruff's own recursion with that scan.
pub(crate) fn ast_depth_exceeded(source: &str, limit: u16) -> Option<TextRange> {
    // Recovered from any syntax error, as ty type-checks the recovered AST too.
    let parsed = match parse_shallow(source, Mode::Module) {
        Ok(parsed) => parsed,
        Err(range) => return Some(range),
    };
    ast_depth_exceeded_in(parsed.syntax(), source, limit)
}

/// Range of the first expression in an already-parsed module nested deeper than `limit`.
pub(crate) fn ast_depth_exceeded_in(module: &Mod, source: &str, limit: u16) -> Option<TextRange> {
    let mut check = AstDepth {
        source,
        remaining: limit,
        string_depth: 0,
        exceeded: None,
    };
    if let Mod::Module(module) = module {
        check.visit_body(&module.body);
    }
    check.exceeded
}

/// Visitor behind [`ast_depth_exceeded`]; stops descending once over budget,
/// so its own recursion is bounded by the limit.
struct AstDepth<'s> {
    source: &'s str,
    remaining: u16,
    /// String literals currently being walked as parsed annotations.
    string_depth: u8,
    exceeded: Option<TextRange>,
}

impl<'a> Visitor<'a> for AstDepth<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.exceeded.is_none() {
            walk_stmt(self, stmt);
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.exceeded.is_some() {
            return;
        }
        if let Some(remaining) = self.remaining.checked_sub(1) {
            self.remaining = remaining;
            walk_expr(self, expr);
            self.remaining += 1;
        } else {
            self.exceeded = Some(expr.range());
        }
    }

    /// ty parses a string annotation's contents in place, continuing the depth
    /// of the expression around it. Any string might be one, so every literal
    /// long enough to exceed the remaining budget is parsed.
    fn visit_string_literal(&mut self, literal: &'a StringLiteral) {
        if self.exceeded.is_some() || literal.range().len().to_usize() <= usize::from(self.remaining) {
            return;
        }
        if self.string_depth >= MAX_STRING_LITERAL_DEPTH {
            self.exceeded = Some(literal.range());
            return;
        }
        // As `parse_string_annotation` parses it, but keeping hold of the AST,
        // which may be of any depth.
        let contents = literal
            .range()
            .add_start(literal.flags.opener_len())
            .sub_end(literal.flags.closer_len());
        let contents = &self.source[contents];
        let mode = if literal.flags.is_triple_quoted() {
            Mode::ParenthesizedExpression
        } else {
            Mode::Expression
        };
        let parsed = parse_unchecked(contents, ParseOptions::from(mode));
        if let (true, Mod::Expression(expression)) = (parsed.has_valid_syntax(), parsed.syntax()) {
            // Ranges in this AST count from the start of the contents.
            let source = mem::replace(&mut self.source, contents);
            self.string_depth += 1;
            self.visit_expr(&expression.body);
            self.string_depth -= 1;
            self.source = source;
            self.exceeded = self.exceeded.map(|_| literal.range());
        } else if DeepAstCheck::exceeded(parsed.syntax(), UNPARSED_STRING_DEPTH).is_some() {
            // ty would fail to parse it too, and ruff then drops the AST recursively.
            self.exceeded = Some(literal.range());
        }
        if contents.len() > DROP_SAFE_DEPTH {
            Dismantler::dismantle(parsed.into_syntax());
        }
    }
}
