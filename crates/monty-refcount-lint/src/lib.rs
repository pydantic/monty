//! Indexed textual MIR for the reference-count checker.

use std::{error::Error, fmt, ops::Range};

mod callees;
mod flow;
mod ownership;
mod ownership_proofs;
mod places;
mod policy;
mod predicates;
mod projections;
mod return_summaries;
mod scan;
mod snapshot;
mod storage;
mod syntax;
mod tags;
mod types;

pub use flow::scalar_reachability;
pub use policy::{Audit, AuditError, Finding, ReportEntry, Reports, audit_findings, report_findings};
pub use scan::{ScanMode, ScanOptions, scan, scan_with_options};
use syntax::{Invocation, parse_edges};
pub use syntax::{Operand, OperandKind};
pub use types::discover_context_owners;

/// A MIR dump and its structural index. Ranges index the corresponding flat
/// arrays, and source coordinates are one-based.
#[derive(Debug)]
pub struct Mir<'a> {
    pub source: &'a str,
    pub bodies: Vec<Body<'a>>,
    pub locals: Vec<Local<'a>>,
    pub blocks: Vec<Block>,
    pub statements: Vec<Statement<'a>>,
    pub edges: Vec<Edge<'a>>,
    pub calls: Vec<Call<'a>>,
    pub operands: Vec<Operand<'a>>,
}

/// An emitted body. Identical function names, including CTFE copies, remain separate.
#[derive(Debug)]
pub struct Body<'a> {
    pub header: &'a str,
    pub kind: BodyKind<'a>,
    pub lines: Range<usize>,
    pub locals: Range<usize>,
    pub blocks: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind<'a> {
    Function { name: &'a str, ctfe: bool },
    Constant,
    Static,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Local<'a> {
    pub name: &'a str,
    pub ty: &'a str,
    pub line: usize,
}

#[derive(Debug)]
pub struct Block {
    pub number: u32,
    pub cleanup: bool,
    pub lines: Range<usize>,
    pub statements: Range<usize>,
}

#[derive(Debug)]
pub struct Statement<'a> {
    pub text: &'a str,
    pub line: usize,
    pub source_span: Option<&'a str>,
    pub kind: StatementKind<'a>,
}

/// Syntax only: an unrecognized operation remains visible to the analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementKind<'a> {
    Assign {
        place: &'a str,
        value: &'a str,
    },
    Terminator {
        operation: &'a str,
        edges: Range<usize>,
        call: Option<usize>,
    },
    Exit,
    Other,
}

/// A MIR control-flow edge. Unwind exits have no in-body target.
#[derive(Debug, PartialEq, Eq)]
pub struct Edge<'a> {
    pub kind: EdgeKind<'a>,
    pub target: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EdgeKind<'a> {
    Jump,
    Return,
    Success,
    Real,
    Imaginary,
    Unwind,
    UnwindExit(&'a str),
    Case(&'a str),
    Otherwise,
    Unknown(&'a str),
}

/// A call site, with its operands in [`Mir::operands`].
#[derive(Debug)]
pub struct Call<'a> {
    pub destination: &'a str,
    pub callee: &'a str,
    pub operands: Range<usize>,
}

/// A structural error in textual rustc MIR.
#[derive(Debug, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl Error for ParseError {}

impl<'a> Mir<'a> {
    /// Index function, constant, and static bodies, preserving their original text.
    pub fn parse(source: &'a str) -> Result<Self, ParseError> {
        let mut mir = Self {
            source,
            bodies: Vec::new(),
            locals: Vec::new(),
            blocks: Vec::new(),
            statements: Vec::new(),
            edges: Vec::new(),
            calls: Vec::new(),
            operands: Vec::new(),
        };
        let mut lines = source.lines().enumerate().map(|(index, text)| (index + 1, text));
        let mut ctfe = false;
        while let Some((line, text)) = lines.next() {
            if text == "// MIR FOR CTFE" {
                ctfe = true;
                continue;
            }
            if let Some(kind) = body_kind(text, ctfe).map_err(|message| ParseError { line, message })? {
                mir.parse_body(&mut lines, text, line, kind)?;
            }
            if !text.is_empty() {
                ctfe = false;
            }
        }
        if mir.bodies.is_empty() {
            return Err(ParseError {
                line: 1,
                message: "no MIR bodies found",
            });
        }
        Ok(mir)
    }

    fn parse_body(
        &mut self,
        lines: &mut impl Iterator<Item = (usize, &'a str)>,
        header: &'a str,
        start: usize,
        kind: BodyKind<'a>,
    ) -> Result<(), ParseError> {
        let locals = self.locals.len();
        let blocks = self.blocks.len();
        while let Some((line, text)) = lines.next() {
            if text == "}" {
                if self.blocks.len() == blocks {
                    return Err(ParseError {
                        line: start,
                        message: "MIR body has no basic blocks",
                    });
                }
                let body = Body {
                    header,
                    kind,
                    lines: start..line + 1,
                    locals: locals..self.locals.len(),
                    blocks: blocks..self.blocks.len(),
                };
                self.normalize_unwind_only(&body);
                self.bodies.push(body);
                return Ok(());
            }
            if text.trim_start().starts_with("//") {
                continue;
            }
            let (text, _) = statement_annotation(text);
            if let Some(header) = text.strip_prefix("    bb") {
                let (number, cleanup) = block_header(header).ok_or(ParseError {
                    line,
                    message: "unrecognized MIR block header",
                })?;
                self.parse_block(lines, line, number, cleanup)?;
            } else if let Some(declaration) = text.trim_start().strip_prefix("let ") {
                let (name, ty) = declaration
                    .strip_prefix("mut ")
                    .unwrap_or(declaration)
                    .strip_suffix(';')
                    .and_then(|declaration| declaration.split_once(": "))
                    .ok_or(ParseError {
                        line,
                        message: "unrecognized MIR local declaration",
                    })?;
                self.locals.push(Local { name, ty, line });
            } else if !text.is_empty() && (self.blocks.len() != blocks || !text.starts_with(' ')) {
                return Err(ParseError {
                    line,
                    message: "unexpected text outside a MIR block",
                });
            }
        }
        Err(ParseError {
            line: start,
            message: "unterminated MIR body",
        })
    }

    /// Look up the compiler's source span for a MIR statement line, if emitted.
    #[must_use]
    pub fn source_span(&self, line: usize) -> Option<&'a str> {
        let index = self
            .statements
            .binary_search_by_key(&line, |statement| statement.line)
            .ok()?;
        self.statements[index].source_span
    }

    /// A bare target of a diverging call can denote an unwind cleanup block.
    fn normalize_unwind_only(&mut self, body: &Body<'a>) {
        let blocks = &self.blocks[body.blocks.clone()];
        let locals = &self.locals[body.locals.clone()];
        if !blocks.iter().any(|block| block.cleanup) || !locals.iter().any(|local| local.ty == "!") {
            return;
        }
        for block in blocks {
            if let Some(Statement {
                kind:
                    StatementKind::Terminator {
                        call: Some(call),
                        edges,
                        ..
                    },
                ..
            }) = self.statements[block.statements.clone()].last()
                && let [edge] = &mut self.edges[edges.clone()]
                && edge.kind == EdgeKind::Jump
                && let Some(target) = edge.target
                && locals
                    .iter()
                    .any(|local| local.name == self.calls[*call].destination && local.ty == "!")
                && blocks.iter().any(|block| block.number == target && block.cleanup)
            {
                edge.kind = EdgeKind::Unwind;
            }
        }
    }

    fn parse_block(
        &mut self,
        lines: &mut impl Iterator<Item = (usize, &'a str)>,
        start: usize,
        number: u32,
        cleanup: bool,
    ) -> Result<(), ParseError> {
        let statements = self.statements.len();
        for (line, text) in lines {
            if text == "    }" {
                self.blocks.push(Block {
                    number,
                    cleanup,
                    lines: start..line + 1,
                    statements: statements..self.statements.len(),
                });
                return Ok(());
            }
            if !text.is_empty() && !text.trim_start().starts_with("//") {
                let (text, source_span) = statement_annotation(text);
                let text = text.strip_prefix("        ").ok_or(ParseError {
                    line,
                    message: "unexpected indentation inside a MIR block",
                })?;
                let kind = self.statement_kind(text);
                self.statements.push(Statement {
                    text,
                    line,
                    source_span,
                    kind,
                });
            }
        }
        Err(ParseError {
            line: start,
            message: "unterminated MIR block",
        })
    }

    fn statement_kind(&mut self, text: &'a str) -> StatementKind<'a> {
        if let Some((operation, edges)) = text
            .strip_suffix(';')
            .and_then(|text| text.rsplit_once(" -> "))
            .filter(|(_, edges)| edges.starts_with('[') || edges.starts_with("bb") || edges.starts_with("unwind "))
        {
            let call = Invocation::parse(operation).map(|invocation| {
                let start = self.operands.len();
                self.operands.extend(invocation.operands());
                let index = self.calls.len();
                self.calls.push(Call {
                    destination: invocation.destination,
                    callee: invocation.callee,
                    operands: start..self.operands.len(),
                });
                index
            });
            let start = self.edges.len();
            parse_edges(edges, &mut self.edges);
            StatementKind::Terminator {
                operation,
                edges: start..self.edges.len(),
                call,
            }
        } else if let Some((place, value)) = text.strip_suffix(';').and_then(|text| text.split_once(" = ")) {
            StatementKind::Assign { place, value }
        } else if matches!(text, "return;" | "unreachable;" | "resume;" | "abort;") {
            StatementKind::Exit
        } else {
            StatementKind::Other
        }
    }
}

/// Separate rustc's span annotation from the MIR without altering its line number.
fn statement_annotation(text: &str) -> (&str, Option<&str>) {
    let annotation = [" // return place in scope ", " // in scope ", " // scope "]
        .into_iter()
        .filter_map(|marker| text.rsplit_once(marker))
        .filter_map(|(code, tail)| {
            let (scope, span) = tail.split_once(" at ")?;
            let code = code.trim_end();
            (scope.parse::<u32>().is_ok() && (code.ends_with(';') || code.ends_with('{')))
                .then_some((code, (span != "no-location").then_some(span)))
        })
        .max_by_key(|(code, _)| code.len());
    annotation.unwrap_or((text, None))
}

fn body_kind(text: &str, ctfe: bool) -> Result<Option<BodyKind<'_>>, &'static str> {
    if let Some(function) = text.strip_prefix("fn ") {
        let name = function
            .match_indices('(')
            .find(|(at, _)| {
                let after = &function[at + 1..];
                after.starts_with("_1: ") || after.starts_with(") -> ")
            })
            .filter(|_| text.ends_with(" {"))
            .map(|(at, _)| &function[..at])
            .ok_or("unrecognized MIR function header")?;
        Ok(Some(BodyKind::Function { name, ctfe }))
    } else if text.ends_with(" = {") && text.starts_with("const ") {
        Ok(Some(BodyKind::Constant))
    } else if text.ends_with(" = {") && text.starts_with("static ") {
        Ok(Some(BodyKind::Static))
    } else {
        Ok(None)
    }
}

fn block_header(header: &str) -> Option<(u32, bool)> {
    let label = header.strip_suffix(": {")?;
    let (number, cleanup) = label
        .strip_suffix(" (cleanup)")
        .map_or((label, false), |label| (label, true));
    Some((number.parse().ok()?, cleanup))
}
