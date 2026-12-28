use std::{borrow::Cow, iter, mem};

use super::{Edge, EdgeKind, types::is_local};

pub(super) fn parse_edges<'a>(text: &'a str, edges: &mut Vec<Edge<'a>>) {
    if let Some(target) = block_number(text) {
        edges.push(Edge {
            kind: EdgeKind::Jump,
            target: Some(target),
        });
    } else if let Some(labels) = text.strip_prefix('[').and_then(|text| text.strip_suffix(']')) {
        edges.extend(labels.split(", ").map(parse_edge));
    } else {
        edges.push(parse_edge(text));
    }
}

fn parse_edge(text: &str) -> Edge<'_> {
    if let Some((label, target)) = text.split_once(": ")
        && let Some(target) = block_number(target)
    {
        let kind = match label {
            "return" => EdgeKind::Return,
            "success" => EdgeKind::Success,
            "real" => EdgeKind::Real,
            "imaginary" => EdgeKind::Imaginary,
            "unwind" => EdgeKind::Unwind,
            "otherwise" => EdgeKind::Otherwise,
            digit if !digit.is_empty() && digit.bytes().all(|byte| byte.is_ascii_digit()) => EdgeKind::Case(digit),
            _ => EdgeKind::Unknown(text),
        };
        Edge {
            kind,
            target: Some(target),
        }
    } else if let Some(reason) = text.strip_prefix("unwind ")
        && (matches!(reason, "continue" | "unreachable") || reason.starts_with("terminate("))
    {
        Edge {
            kind: EdgeKind::UnwindExit(reason),
            target: None,
        }
    } else {
        Edge {
            kind: EdgeKind::Unknown(text),
            target: None,
        }
    }
}

fn block_number(text: &str) -> Option<u32> {
    text.strip_prefix("bb")?.parse().ok()
}

pub(super) struct Invocation<'a> {
    pub destination: &'a str,
    pub callee: &'a str,
    arguments: &'a str,
}

impl<'a> Invocation<'a> {
    pub(super) fn parse(operation: &'a str) -> Option<Self> {
        let (destination, invocation) = operation.split_once(" = ")?;
        let invocation = invocation.strip_suffix(')')?;
        let at = delimiter(invocation, "(", true)?;
        let (callee, arguments) = invocation.split_at(at);
        Some(Self {
            destination,
            callee: callee.trim_end(),
            arguments: &arguments[1..],
        })
    }

    /// Split arguments without interpreting their types or ownership effects.
    pub(super) fn operands(&self) -> impl Iterator<Item = Operand<'a>> {
        let mut rest = self.arguments;
        iter::from_fn(move || {
            if rest.is_empty() {
                return None;
            }
            let text = if let Some(at) = delimiter(rest, ",", false) {
                let (head, tail) = rest.split_at(at);
                rest = &tail[1..];
                head.trim()
            } else {
                mem::take(&mut rest).trim()
            };
            let (kind, text) = if let Some(place) = text.strip_prefix("move ") {
                (OperandKind::Move, place)
            } else if let Some(place) = text.strip_prefix("copy ") {
                (OperandKind::Copy, place)
            } else if let Some(value) = text.strip_prefix("const ") {
                (OperandKind::Constant, value)
            } else {
                (OperandKind::Other, text)
            };
            Some(Operand { kind, text })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Operand<'a> {
    pub kind: OperandKind,
    pub text: &'a str,
}

impl<'a> Operand<'a> {
    pub(super) fn local(&self) -> Option<&'a str> {
        (matches!(self.kind, OperandKind::Move | OperandKind::Copy) && is_local(self.text)).then_some(self.text)
    }
}

pub(super) fn copied_local(value: &str) -> Option<&str> {
    let place = value.strip_prefix("move ").or_else(|| value.strip_prefix("copy "))?;
    is_local(place).then_some(place)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperandKind {
    Move,
    Copy,
    Constant,
    Other,
}

/// Split on the first shallow separator, outside nested MIR syntax and literals.
pub(super) fn split_top_level<'a>(text: &'a str, separator: &str) -> Option<(&'a str, &'a str)> {
    let at = find_top_level(text, separator)?;
    Some((text[..at].trim(), text[at + separator.len()..].trim()))
}

pub(super) fn find_top_level(text: &str, separator: &str) -> Option<usize> {
    delimiter(text, separator, false)
}

pub(super) fn fields<'a>(text: &'a str, separator: &'static str) -> impl Iterator<Item = &'a str> {
    let mut rest = Some(text);
    iter::from_fn(move || {
        let text = rest.take()?;
        if let Some((field, tail)) = split_top_level(text, separator) {
            rest = Some(tail);
            Some(field)
        } else {
            Some(text.trim())
        }
    })
}

/// Whole field operands of an already identified aggregate; text inside literals is never a move.
pub(super) fn aggregate_fields(rhs: &str) -> Option<Vec<(Cow<'_, str>, &str)>> {
    let (open, close) = match rhs.as_bytes().last()? {
        b')' => ("(", ')'),
        b'}' => ("{", '}'),
        b']' => ("[", ']'),
        _ => return None,
    };
    let (_, tail) = split_top_level(rhs, open)?;
    fields(tail.strip_suffix(close)?, ",")
        .enumerate()
        .map(|(i, field)| {
            if close == '}' {
                let (name, value) = field.split_once(": ")?;
                Some((Cow::Borrowed(name), value))
            } else {
                Some((Cow::Owned(i.to_string()), field))
            }
        })
        .collect()
}

fn delimiter(text: &str, separator: &str, last: bool) -> Option<usize> {
    if !text.contains(separator) {
        return None;
    }
    let separator = separator.as_bytes();
    let mut closers = Vec::new();
    let mut literal_end = 0;
    let mut found = None;
    for (index, byte) in text.bytes().enumerate() {
        if index < literal_end {
            continue;
        }
        if matches!(byte, b'\'' | b'"')
            && let Some(length) = literal_len(&text[index..], byte)
        {
            literal_end = index + length;
            continue;
        }
        if byte == b'>' && index > 0 && text.as_bytes()[index - 1] == b'-' {
            continue;
        }
        if byte == separator[0] && closers.is_empty() && text.as_bytes()[index..].starts_with(separator) {
            if !last {
                return Some(index);
            }
            found = Some(index);
        }
        if closers.last() == Some(&byte) {
            closers.pop();
        } else {
            match byte {
                b'(' => closers.push(b')'),
                b'[' => closers.push(b']'),
                b'{' => closers.push(b'}'),
                b'<' => closers.push(b'>'),
                _ => {}
            }
        }
    }
    found
}

fn literal_len(text: &str, quote: u8) -> Option<usize> {
    let content = &text[1..];
    if quote == b'"' {
        let mut escaped = false;
        for (index, byte) in content.bytes().enumerate() {
            if !escaped && byte == b'"' {
                return Some(index + 2);
            }
            escaped = !escaped && byte == b'\\';
        }
        None
    } else {
        // An apostrophe in MIR can also start a lifetime, not a literal.
        let length = match content.as_bytes() {
            [b'\\', b'x', ..] => 4,
            [b'\\', b'u', b'{', ..] => content.find('}')? + 1,
            [b'\\', _, ..] => 2,
            _ => content.chars().next()?.len_utf8(),
        };
        (content.as_bytes().get(length) == Some(&b'\'')).then_some(length + 2)
    }
}
