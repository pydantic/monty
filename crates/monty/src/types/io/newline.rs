//! Newline handling shared by `open()` text files and `io.StringIO`.
//!
//! Both take CPython's `newline` argument with the same meaning: where
//! `readline()` splits, whether `\r\n` / `\r` are translated to `\n`, and what
//! `\n` becomes on write. Files translate when their content is loaded;
//! `StringIO` translates as text is written, as CPython's does.

use memchr::memchr_iter;
use monty_types::ResourceTracker;

use crate::{
    exception_private::RunResult,
    heap::Heap,
    types::{Tuple, bytes::replacement_chunk_size},
    value::Value,
};

/// The `newline` argument: where lines end on read, whether `\r\n` / `\r` are
/// translated to `\n`, and what `\n` becomes on write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub(crate) enum Newline {
    /// `None`: universal newlines translated to `\n` on read; `\n` written as is,
    /// since the sandbox's `os.linesep` is `\n` on every host.
    #[default]
    Universal,
    /// `''`: universal line splitting with terminators kept; nothing translated.
    Passthrough,
    /// `'\n'`: lines end at `\n` only; nothing translated.
    Lf,
    /// `'\r'`: lines end at `\r`; `\n` is written as `\r`.
    Cr,
    /// `'\r\n'`: lines end at `\r\n`; `\n` is written as `\r\n`.
    CrLf,
}

impl Newline {
    /// Parses the str form of the argument; `None` for a value CPython rejects.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "" => Some(Self::Passthrough),
            "\n" => Some(Self::Lf),
            "\r" => Some(Self::Cr),
            "\r\n" => Some(Self::CrLf),
            _ => None,
        }
    }

    /// Whether `\r\n` and `\r` become `\n` on input.
    pub(crate) fn translates_on_read(self) -> bool {
        matches!(self, Self::Universal)
    }

    /// Whether `readline()` splits on any of `\r`, `\n` and `\r\n`, which is
    /// also when CPython tracks the `newlines` attribute.
    pub(crate) fn is_universal(self) -> bool {
        matches!(self, Self::Universal | Self::Passthrough)
    }

    /// Byte length of the first line of `tail` including its terminator, or all
    /// of `tail` for an unterminated last line. `Universal` text was translated
    /// on input, so only `\n` is left to find.
    pub(crate) fn line_len(self, tail: &str) -> usize {
        match self {
            Self::Universal | Self::Lf => tail.find('\n').map_or(tail.len(), |i| i + 1),
            Self::Cr => tail.find('\r').map_or(tail.len(), |i| i + 1),
            Self::CrLf => tail.find("\r\n").map_or(tail.len(), |i| i + 2),
            Self::Passthrough => match tail.find(['\r', '\n']) {
                Some(i) if tail[i..].starts_with("\r\n") => i + 2,
                Some(i) => i + 1,
                None => tail.len(),
            },
        }
    }

    /// Applies the write-side translation: `\n` becomes `\r` or `\r\n` for
    /// those modes, every other mode writes `text` as passed. Also returns the
    /// original char count when the payload changed, since `write()` reports
    /// the length of the text it was given rather than what was stored.
    pub(crate) fn translate_write(self, text: String, tracker: &ResourceTracker) -> RunResult<(String, Option<usize>)> {
        match self {
            Self::Cr => return translate_cr(text, tracker),
            Self::CrLf => {}
            Self::Universal | Self::Passthrough | Self::Lf => return Ok((text, None)),
        }
        let count = bytecount::count(text.as_bytes(), b'\n');
        if count == 0 {
            return Ok((text, None));
        }
        let capacity = text.len().saturating_add(count);
        let mut translated = tracker.string_with_capacity(capacity)?;
        let mut start = 0;
        for (index, end) in memchr_iter(b'\n', text.as_bytes()).enumerate() {
            tracker.check_time_every(index)?;
            translated.push_str(&text[start..end]);
            translated.push_str("\r\n");
            start = end + 1;
        }
        translated.push_str(&text[start..]);
        Ok((translated, Some(bytecount::num_chars(text.as_bytes()))))
    }
}

/// LF and CR are both single-byte ASCII characters, so the input buffer can be reused.
#[inline(never)] // Inlining this loop slows down the CRLF expansion loop on Apple silicon.
fn translate_cr(text: String, tracker: &ResourceTracker) -> RunResult<(String, Option<usize>)> {
    if !text.contains('\n') {
        return Ok((text, None));
    }
    let mut bytes = text.into_bytes();
    for chunk in bytes.chunks_mut(replacement_chunk_size(tracker)) {
        for byte in chunk {
            *byte = if *byte == b'\n' { b'\r' } else { *byte };
        }
        tracker.check_time()?;
    }
    let text = String::from_utf8(bytes).expect("ASCII replacement preserves UTF-8");
    let chars = bytecount::num_chars(text.as_bytes());
    Ok((text, Some(chars)))
}

/// Rewrites `\r\n` and lone `\r` to `\n` in one pass: universal newlines on
/// input. The output is never longer than the input, so a plain `String` is fine.
pub(crate) fn translate_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// The kinds of line ending seen so far, behind the `newlines` attribute of
/// universal-newline streams (CPython's `IncrementalNewlineDecoder.seennl`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct SeenNewlines(u8);

impl SeenNewlines {
    /// A lone `\r`.
    const CR: u8 = 1;
    /// A `\n` not preceded by `\r`.
    const LF: u8 = 2;
    /// A `\r\n` pair.
    const CRLF: u8 = 4;

    /// Records the line endings in `text`, which must be untranslated input.
    pub(crate) fn record(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut i = 0;
        // Line endings are ASCII, so scanning bytes never splits a char.
        while let Some(offset) = bytes[i..].iter().position(|&b| b == b'\r' || b == b'\n') {
            let at = i + offset;
            if bytes[at] == b'\n' {
                self.0 |= Self::LF;
                i = at + 1;
            } else if bytes.get(at + 1) == Some(&b'\n') {
                self.0 |= Self::CRLF;
                i = at + 2;
            } else {
                self.0 |= Self::CR;
                i = at + 1;
            }
        }
    }

    /// The `newlines` value: `None`, one terminator, or a tuple of them in
    /// CPython's fixed `('\r', '\n', '\r\n')` order.
    pub(crate) fn to_value(self, heap: &Heap) -> Value {
        let kinds: Vec<&str> = [(Self::CR, "\r"), (Self::LF, "\n"), (Self::CRLF, "\r\n")]
            .into_iter()
            .filter(|(flag, _)| self.0 & flag != 0)
            .map(|(_, text)| text)
            .collect();
        match kinds.as_slice() {
            [] => Value::None,
            [one] => Value::from_str(*one, heap),
            many => Tuple::allocate(many.iter().map(|text| Value::from_str(*text, heap)).collect(), heap),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use monty_types::{ExcType, ResourceLimits, ResourceTracker};

    use super::{Newline, replacement_chunk_size};
    use crate::exception_private::RunError;

    #[test]
    fn cr_translation_chunks_only_with_a_deadline() {
        let tracker = ResourceTracker::default();
        assert_eq!(replacement_chunk_size(&tracker), usize::MAX);
        let text = "é\n".repeat(2048);
        let (translated, chars) = Newline::Cr.translate_write(text.clone(), &tracker).unwrap();
        assert_eq!(translated, "é\r".repeat(2048));
        assert_eq!(chars, Some(4096));

        let tracker = ResourceTracker::new(ResourceLimits::default().max_turn_duration(Duration::ZERO));
        assert_eq!(replacement_chunk_size(&tracker), 4096);
        tracker.on_execution_start();
        let result = Newline::Cr.translate_write(text, &tracker);
        assert!(matches!(result, Err(RunError::UncatchableExc(e)) if e.exc.exc_type() == ExcType::TimeoutError));
    }

    #[test]
    fn crlf_translation_polls_the_deadline() {
        let tracker = ResourceTracker::new(ResourceLimits::default().max_turn_duration(Duration::ZERO));
        tracker.on_execution_start();
        let text = "\n".repeat(ResourceTracker::LOOP_CHECK_INTERVAL);
        let result = Newline::CrLf.translate_write(text, &tracker);
        assert!(matches!(result, Err(RunError::UncatchableExc(e)) if e.exc.exc_type() == ExcType::TimeoutError));
    }
}
