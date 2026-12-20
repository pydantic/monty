//! Pre-parse bound on bracket nesting.
//!
//! oxc parses and the compiler walks the tree on the Rust stack, so a source
//! nested a few thousand brackets deep (`((((…`, `[[[[…`, `{{{{…`) would
//! abort the worker before any limit the interpreter enforces can apply. One
//! pass over the source counts the open `(`, `[`, `{` and template `${`,
//! skipping strings, comments, template text and regular expressions, and a
//! source past [`MAX_NESTING_DEPTH`] is rejected as a `SyntaxError`.
//! Deep nesting without brackets (`!!!!…`, `a => a => …`, long `else if`
//! chains) is not counted: it can still overflow the stack, which ends the
//! worker process rather than the host.

/// The deepest bracket nesting a feed may have.
#[cfg(not(debug_assertions))]
pub(crate) const MAX_NESTING_DEPTH: u32 = 500;
/// Debug frames are several times larger, so the bound is tighter.
#[cfg(debug_assertions)]
pub(crate) const MAX_NESTING_DEPTH: u32 = 150;

/// The message of the `SyntaxError` a too-deep source raises.
pub(crate) const TOO_DEEP: &str = "Source is too deeply nested";

/// The byte offset at which the bracket nesting first exceeds the limit,
/// or `None` when the source is fine.
pub(crate) fn nesting_bound_exceeded(source: &str) -> Option<usize> {
    // every level costs at least one byte, so a short source cannot exceed the bound
    if source.len() <= MAX_NESTING_DEPTH as usize {
        return None;
    }
    Scanner::new(source).run()
}

/// What opened a bracket level.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LevelKind {
    Bracket,
    /// A `${` inside a template literal: its `}` resumes the template text.
    TemplateHole,
}

struct Scanner<'s> {
    source: &'s [u8],
    pos: usize,
    levels: Vec<LevelKind>,
    /// Whether the previous token can end an operand (so `/` divides rather
    /// than starting a regular expression).
    prev_operand: bool,
}

impl<'s> Scanner<'s> {
    fn new(source: &'s str) -> Self {
        Self {
            source: source.as_bytes(),
            pos: 0,
            levels: Vec::new(),
            prev_operand: false,
        }
    }

    fn run(mut self) -> Option<usize> {
        while self.pos < self.source.len() {
            let at = self.pos;
            if self.step().is_err() {
                return Some(at);
            }
        }
        None
    }

    /// Consumes one token (or run of whitespace / a comment).
    fn step(&mut self) -> Result<(), ()> {
        let byte = self.source[self.pos];
        let mut ends_operand = false;
        match byte {
            b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C => {
                self.pos += 1;
                return Ok(());
            }
            b'/' if self.peek(1) == Some(b'/') => {
                while self.pos < self.source.len() && !matches!(self.source[self.pos], b'\n' | b'\r') {
                    self.pos += 1;
                }
                return Ok(());
            }
            b'/' if self.peek(1) == Some(b'*') => {
                self.pos += 2;
                while self.pos < self.source.len() && !(self.source[self.pos] == b'*' && self.peek(1) == Some(b'/')) {
                    self.pos += 1;
                }
                self.pos = (self.pos + 2).min(self.source.len());
                return Ok(());
            }
            b'/' if !self.prev_operand => {
                self.skip_regex();
                ends_operand = true;
            }
            b'\'' | b'"' => {
                self.skip_string(byte);
                ends_operand = true;
            }
            b'`' => {
                self.pos += 1;
                ends_operand = !self.skip_template_text()?;
            }
            b'(' | b'[' | b'{' => {
                self.open(LevelKind::Bracket)?;
                self.pos += 1;
            }
            b')' | b']' => {
                self.levels.pop();
                ends_operand = true;
                self.pos += 1;
            }
            b'}' => {
                self.pos += 1;
                if self.levels.pop() == Some(LevelKind::TemplateHole) {
                    ends_operand = !self.skip_template_text()?;
                }
            }
            _ if is_word_byte(byte) => {
                let start = self.pos;
                while self.pos < self.source.len() && is_word_byte(self.source[self.pos]) {
                    self.pos += 1;
                }
                // a keyword before `/` starts a regular expression
                ends_operand = !matches!(
                    &self.source[start..self.pos],
                    b"return"
                        | b"typeof"
                        | b"void"
                        | b"delete"
                        | b"await"
                        | b"yield"
                        | b"new"
                        | b"in"
                        | b"of"
                        | b"instanceof"
                        | b"case"
                        | b"do"
                        | b"else"
                        | b"throw"
                );
            }
            _ => self.pos += 1,
        }
        self.prev_operand = ends_operand;
        Ok(())
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.source.get(self.pos + offset).copied()
    }

    fn open(&mut self, kind: LevelKind) -> Result<(), ()> {
        self.levels.push(kind);
        if self.levels.len() > MAX_NESTING_DEPTH as usize {
            Err(())
        } else {
            Ok(())
        }
    }

    fn skip_string(&mut self, quote: u8) {
        self.pos += 1;
        while self.pos < self.source.len() {
            match self.source[self.pos] {
                b'\\' => self.pos += 2,
                b'\n' => return,
                byte if byte == quote => {
                    self.pos += 1;
                    return;
                }
                _ => self.pos += 1,
            }
        }
    }

    /// Template text up to the closing backtick (consumed) or a `${`, which
    /// opens a level the main loop scans; `true` when a hole opened.
    fn skip_template_text(&mut self) -> Result<bool, ()> {
        while self.pos < self.source.len() {
            match self.source[self.pos] {
                b'\\' => self.pos += 2,
                b'`' => {
                    self.pos += 1;
                    return Ok(false);
                }
                b'$' if self.peek(1) == Some(b'{') => {
                    self.pos += 2;
                    self.open(LevelKind::TemplateHole)?;
                    return Ok(true);
                }
                _ => self.pos += 1,
            }
        }
        Ok(false)
    }

    fn skip_regex(&mut self) {
        self.pos += 1;
        let mut in_class = false;
        while self.pos < self.source.len() {
            match self.source[self.pos] {
                b'\\' => self.pos += 2,
                b'\n' => return,
                b'[' => {
                    in_class = true;
                    self.pos += 1;
                }
                b']' => {
                    in_class = false;
                    self.pos += 1;
                }
                b'/' if !in_class => {
                    self.pos += 1;
                    while self.pos < self.source.len() && is_word_byte(self.source[self.pos]) {
                        self.pos += 1;
                    }
                    return;
                }
                _ => self.pos += 1,
            }
        }
    }
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}
