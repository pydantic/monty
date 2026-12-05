//! Python reads one interactive statement at a time. Ruff parses modules and recovers
//! an AST even for incomplete input. Use its tokens and diagnostics to decide when
//! the CLI can submit a statement to the regular compiler.

use monty_types::{SOURCE_SCAN_THRESHOLD, StackFrame};
use ruff_python_ast::{
    Mod,
    helpers::is_compound_statement,
    token::{TokenKind, Tokens},
};
use ruff_python_parser::{InterpolatedStringErrorType, LexicalErrorType, Mode, ParseError, ParseErrorType, Parsed};
use ruff_text_size::{Ranged, TextLen, TextRange, TextSize};

use crate::{
    intern::StringId,
    parse::{CodeRange, check_source_length},
    source_map::{SourceMap, StackFrameExt},
    source_nesting::{parse_shallow, source_within_nesting_bound},
};

/// Parse-derived continuation state for interactive REPL input collection.
///
/// `monty-runtime` uses this to decide whether to execute the buffered snippet
/// immediately, keep collecting continuation lines, or require a terminating
/// blank line for block statements (`if:`, `def:`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplContinuationMode {
    /// The current snippet is syntactically complete and can run now.
    Complete,
    /// The snippet is incomplete and needs more continuation lines.
    IncompleteImplicit,
    /// The snippet opened an indented block and should wait for a trailing blank
    /// line before execution, matching CPython interactive behavior.
    IncompleteBlock,
}

const MISSING_EXCEPT: &str = "Expected `except` or `finally` after `try` block";
const MISSING_DECORATED_DEF: &str = "Expected class, function definition or async function definition after decorator";

impl ReplContinuationMode {
    /// Classifies the source accumulated by a line-oriented REPL. Keep reading on
    /// either incomplete state. A terminating blank line completes a suite. At EOF,
    /// set `end_of_input` to diagnose a missing suite and submit any remaining source.
    /// An error contains the diagnostic to display before reading the next statement.
    pub fn interactive(source: &str, end_of_input: bool) -> Result<Self, String> {
        let Some(parsed) = parse_repl_input(source) else {
            return Ok(Self::Complete);
        };
        let Mod::Module(module) = parsed.syntax() else {
            unreachable!("REPL input is parsed in module mode")
        };
        let before_newline = source.strip_suffix("\r\n").or_else(|| source.strip_suffix('\n'));
        // A form feed resets the indentation column. Spaces or tabs after the last form feed
        // still count, so a line ending in a space keeps the continuation prompt open.
        let finish = end_of_input
            || before_newline.is_some_and(|s| {
                let line = s.rsplit(['\n', '\r']).next().unwrap_or_default();
                line.is_empty() || (line.ends_with('\x0c') && line.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\x0c')))
            });
        // A file can use a leading BOM to select its encoding. An interactive command is
        // already decoded, and a BOM at the primary prompt is an invalid source character.
        if source.starts_with('\u{feff}') {
            let frame = interactive_error_frame(source, TextRange::up_to("\u{feff}".text_len()));
            return Err(format!("{frame}SyntaxError: invalid non-printable character U+FEFF"));
        }
        let first = parsed.errors().first();
        if let Some((range, message)) = indentation_error(source, parsed.tokens(), first) {
            return Err(format!("{}{message}", interactive_error_frame(source, range)));
        }
        if let Some(error) = first
            && let ParseErrorType::OtherError(msg) = &error.error
        {
            // A recovery AST can contain two statements when the first is missing its suite.
            let has_token = !source[error.location].trim().is_empty();
            let frame = || {
                let position = if has_token {
                    error.location
                } else {
                    TextRange::empty(before_newline.unwrap_or(source).text_len())
                };
                interactive_error_frame(source, position)
            };
            if let Some(header) = msg.strip_prefix("Expected an indented block after ")
                && (has_token || finish)
            {
                return Err(format!(
                    "{}IndentationError: expected an indented block after {}",
                    frame(),
                    header.replace('`', "'")
                ));
            }
            if msg == MISSING_DECORATED_DEF && finish && error.location.start() == source.text_len() {
                // The lexer emits a final dedent if the dangling decorator was inside a suite.
                let diagnostic = if parsed.tokens().last().is_some_and(|t| t.kind() == TokenKind::Dedent) {
                    "IndentationError: unexpected unindent"
                } else {
                    "SyntaxError: invalid syntax"
                };
                return Err(format!("{}{diagnostic}", frame()));
            }
            if msg == MISSING_EXCEPT && (has_token || finish) {
                return Err(format!("{}SyntaxError: expected 'except' or 'finally' block", frame()));
            }
        }
        let compound = module.body.first().is_some_and(is_compound_statement);
        // A semicolon joins simple statements on one logical line. A logical newline between
        // top-level statements starts another command, even when both arrived in one pipe record.
        if let [first_stmt, .., last_stmt] = module.body.as_slice()
            && (compound
                || parsed.tokens().iter().any(|token| {
                    token.kind() == TokenKind::Newline
                        && token.start() >= first_stmt.end()
                        && token.start() < last_stmt.start()
                }))
        {
            return Err("SyntaxError: multiple statements found while compiling a single statement".to_owned());
        }
        let mode = match first {
            Some(error) => interactive_continuation(source, &parsed, error)?,
            None if compound => Self::IncompleteBlock,
            None => Self::Complete,
        };
        Ok(if finish && mode == Self::IncompleteBlock {
            Self::Complete
        } else {
            mode
        })
    }
}

/// Detects whether REPL source is complete or needs more input.
///
/// This mirrors CPython's broad interactive behavior:
/// - Incomplete bracketed / parenthesized / triple-quoted constructs continue.
/// - Decorators continue until their class or function definition arrives.
/// - Clause headers (`if:`, `def:`, etc.) require an indented body and then a
///   terminating blank line before execution.
/// - All other parse outcomes are treated as complete (either valid code or a
///   syntax error that should be shown immediately).
#[must_use]
pub fn detect_repl_continuation_mode(source: &str) -> ReplContinuationMode {
    let Some(parsed) = parse_repl_input(source) else {
        return ReplContinuationMode::Complete;
    };
    parsed.errors().first().map_or(ReplContinuationMode::Complete, |error| {
        interactive_continuation(source, &parsed, error).unwrap_or(ReplContinuationMode::Complete)
    })
}

fn parse_repl_input(source: &str) -> Option<Parsed<Mod>> {
    // Feeding invalid source reports the error through the regular compiler.
    if check_source_length(source.len(), StringId::default()).is_err()
        || !source_within_nesting_bound(source, SOURCE_SCAN_THRESHOLD)
    {
        return None;
    }
    parse_shallow(source, Mode::Module).ok()
}

fn interactive_error_frame(source: &str, range: TextRange) -> StackFrame {
    let position = CodeRange {
        start_byte: range.start().into(),
        end_byte: range.end().into(),
        ..CodeRange::default()
    };
    let mut frame = StackFrame::from_position_syntax_error(position, "<stdin>", &mut SourceMap::new(source));
    // A terminating blank line has a line number but no source text to underline.
    if frame.preview_line.as_deref().is_some_and(|line| line.trim().is_empty()) {
        frame.preview_line = None;
    }
    frame
}

/// Ruff measures tabs at two columns. CPython uses eight-column tab stops and checks
/// each indent again with one-column tabs to detect ambiguous mixtures of tabs and spaces.
fn indentation_error(source: &str, tokens: &Tokens, first: Option<&ParseError>) -> Option<(TextRange, &'static str)> {
    let ruff_error = first.and_then(|err| match err.error {
        ParseErrorType::UnexpectedIndentation => Some((err.location, "IndentationError: unexpected indent")),
        ParseErrorType::Lexical(LexicalErrorType::IndentationError) => Some((
            err.location,
            "IndentationError: unindent does not match any outer indentation level",
        )),
        _ => None,
    });
    if !source.contains('\t') {
        return ruff_error;
    }

    let mut levels = vec![(0usize, 0usize)];
    let mut line_start = Some(TextSize::default());
    for token in tokens {
        match token.kind() {
            TokenKind::Newline => line_start = Some(token.end()),
            TokenKind::NonLogicalNewline if line_start.is_some() => line_start = Some(token.end()),
            TokenKind::Indent | TokenKind::Dedent | TokenKind::Comment | TokenKind::NonLogicalNewline => {}
            _ => {
                let Some(start) = line_start.take() else { continue };
                if first.is_some_and(|err| start > err.location.start()) {
                    break;
                }
                // Only logical line starts affect the indent stack. Tabs inside a bracketed
                // continuation or a triple-quoted string belong to the expression itself.
                let line = &source[start.to_usize()..];
                let body = line.trim_start_matches([' ', '\t', '\x0c']);
                let prefix = &line[..line.len() - body.len()];
                if let Err(message) = check_indent(&mut levels, prefix) {
                    return Some((TextRange::at(start, prefix.text_len()), message));
                }
            }
        }
    }
    ruff_error
}

/// Both column counts must agree on whether a line indents, stays level or dedents
/// to an earlier level. A form feed discards the whitespace before it in both counts.
fn check_indent(levels: &mut Vec<(usize, usize)>, prefix: &str) -> Result<(), &'static str> {
    let (column, alternate) = prefix.bytes().fold((0usize, 0usize), |(col, alt), byte| match byte {
        b'\x0c' => (0, 0),
        b'\t' => (col + (8 - col % 8), alt + 1),
        _ => (col + 1, alt + 1),
    });
    let &(previous, previous_alt) = levels.last().expect("root indent");
    if column > previous && alternate > previous_alt {
        levels.push((column, alternate));
        return Ok(());
    }
    if column <= previous {
        while levels.last().is_some_and(|&(c, _)| c > column) {
            levels.pop();
        }
        let &(col, alt) = levels.last().expect("root indent");
        if column != col {
            return Err("IndentationError: unindent does not match any outer indentation level");
        }
        if alternate == alt {
            return Ok(());
        }
    }
    Err("TabError: inconsistent use of tabs and spaces in indentation")
}

/// Ruff can report both an unfinished delimiter and a grammar error caused by the
/// missing tail. Try completing the ambiguous production before deciding which error
/// wins. The probe goes through the same parser limits and never reaches the VM.
fn interactive_continuation(
    source: &str,
    parsed: &Parsed<Mod>,
    first: &ParseError,
) -> Result<ReplContinuationMode, String> {
    let mode = continuation_after_error(source, first);
    let at_open_delimiter = parsed.errors().iter().any(|err| {
        err.location.is_empty()
            && err.location.start() == source.text_len()
            && continuation_after_error(source, err) == ReplContinuationMode::IncompleteImplicit
    });
    if !at_open_delimiter || parsed.errors().len() < 2 {
        return Ok(mode);
    }
    let probe = match &first.error {
        // A bare name in a call, or a parameter after a default, can acquire its own
        // default on the following physical line while the parentheses are open.
        ParseErrorType::PositionalAfterKeywordArgument
        | ParseErrorType::PositionalAfterKeywordUnpacking
        | ParseErrorType::NonDefaultParamAfterDefaultParam => format!("{source}=None,"),
        _ if mode == ReplContinuationMode::IncompleteImplicit
            || first.error == ParseErrorType::InvalidStarredExpressionUsage =>
        {
            let Some(star) = parsed
                .errors()
                .iter()
                .find(|e| e.error == ParseErrorType::InvalidStarredExpressionUsage)
            else {
                return Ok(mode);
            };
            // A starred tuple item may still need both an operand and a comma. Test the
            // surrounding grammar with a complete item, even if its real operand has open brackets.
            // A token already following the item (such as a closing parenthesis) fixes its meaning.
            let has_following_token = parsed.tokens().iter().any(|t| {
                t.start() >= star.location.end()
                    && !t.range().is_empty()
                    && !t.kind().is_trivia()
                    && t.kind() != TokenKind::Newline
            });
            let prefix = &source[..star.location.start().to_usize()];
            if !has_following_token && permits_continuation(&format!("{prefix}*(),"), prefix.text_len()) {
                return Ok(ReplContinuationMode::IncompleteImplicit);
            }
            // The first diagnostic may point at EOF. Point at the star that made more input futile.
            let frame = interactive_error_frame(source, star.location);
            return Err(format!("{frame}SyntaxError: invalid syntax"));
        }
        _ => return Ok(mode),
    };
    Ok(if permits_continuation(&probe, source.text_len()) {
        ReplContinuationMode::IncompleteImplicit
    } else {
        ReplContinuationMode::Complete
    })
}

/// Diagnostics in the added suffix (usually an open bracket at EOF) are expected.
/// An error in the original production means that another physical line cannot fix it.
fn permits_continuation(probe: &str, suffix_start: TextSize) -> bool {
    parse_repl_input(probe).is_some_and(|p| {
        p.errors()
            .iter()
            .all(|e| e.location.start() >= suffix_start && e.error != ParseErrorType::InvalidStarredExpressionUsage)
    })
}

fn continuation_after_error(source: &str, error: &ParseError) -> ReplContinuationMode {
    let error_is_at_end = error.location.is_empty() && error.location.start().to_usize() == source.len();
    let error_source = source
        .get(error.location.start().to_usize()..error.location.end().to_usize())
        .unwrap_or_default();

    // Ruff stops a string's error range before an unescaped newline. Once another line
    // has arrived, a backslash at the old end of that range cannot continue the string.
    let continued_literal = || error.location.end() == source.text_len() && escaped_final_newline(error_source);
    match &error.error {
        ParseErrorType::OtherError(msg) => {
            if msg.starts_with("Expected an indented block after ") || msg == MISSING_EXCEPT {
                ReplContinuationMode::IncompleteBlock
            } else if msg == MISSING_DECORATED_DEF && error_is_at_end {
                ReplContinuationMode::IncompleteImplicit
            } else {
                ReplContinuationMode::Complete
            }
        }
        ParseErrorType::Lexical(
            LexicalErrorType::Eof
            | LexicalErrorType::FStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString)
            | LexicalErrorType::TStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString),
        )
        | ParseErrorType::ExpectedToken {
            found: TokenKind::EndOfFile,
            ..
        }
        | ParseErrorType::FStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString)
        | ParseErrorType::TStringError(InterpolatedStringErrorType::UnterminatedTripleQuotedString) => {
            ReplContinuationMode::IncompleteImplicit
        }
        // A single-quoted literal may cross a physical newline with an unpaired backslash.
        ParseErrorType::Lexical(LexicalErrorType::UnclosedStringError)
            if starts_with_triple_quote(error_source) || continued_literal() =>
        {
            ReplContinuationMode::IncompleteImplicit
        }
        // Inside a replacement field Ruff reaches EOF. In literal text it stops before the newline.
        ParseErrorType::Lexical(
            LexicalErrorType::FStringError(InterpolatedStringErrorType::UnterminatedString)
            | LexicalErrorType::TStringError(InterpolatedStringErrorType::UnterminatedString),
        ) if (error_is_at_end && source.ends_with('\n')) || continued_literal() => {
            ReplContinuationMode::IncompleteImplicit
        }
        _ => ReplContinuationMode::Complete,
    }
}

fn escaped_final_newline(literal: &str) -> bool {
    let Some(line) = literal.strip_suffix('\n') else {
        return false;
    };
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn starts_with_triple_quote(source: &str) -> bool {
    // Ruff uses `UnclosedStringError` for both single- and triple-quoted plain
    // strings. Its error range starts at the optional prefix, so the first
    // quote distinguishes the forms without treating `"unfinished` as input
    // that should continue.
    let bytes = source.as_bytes();
    bytes
        .iter()
        .position(|byte| matches!(byte, b'\'' | b'"'))
        .is_some_and(|quote_start| matches!(bytes.get(quote_start..quote_start + 3), Some(b"'''" | b"\"\"\"")))
}
