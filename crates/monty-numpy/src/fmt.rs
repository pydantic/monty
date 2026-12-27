//! NumPy-compatible `repr()` and `str()` for arrays, following `numpy._core.arrayprint`
//! with its default print options.

use std::fmt::{self, Write};

use crate::{
    array::{ArrayView, ShapeDisplay},
    dtype::{DType, Scalar},
    error::{Budget, NdError, NdResult},
};

/// Arrays with more elements than this are summarised with `...`.
const THRESHOLD: usize = 1000;
/// Items shown at each end of a summarised axis.
const EDGE_ITEMS: usize = 3;
/// The widest line NumPy prints.
const LINE_WIDTH: usize = 75;
/// The most fractional digits shown for a float.
const PRECISION: usize = 8;

/// Which of Python's two string forms to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatStyle {
    /// `repr(a)`: `array([1, 2, 3])`.
    Repr,
    /// `str(a)`: `[1 2 3]`.
    Str,
}

/// Writes `view` to `out` exactly as NumPy prints it.
///
/// Large arrays are summarised, so the scratch space asked of `budget` is small
/// unless the array has many short axes.
pub fn format_array(view: ArrayView<'_>, style: FormatStyle, out: &mut impl Write, budget: Budget<'_>) -> NdResult<()> {
    write_array(view, style, out, budget)?.map_err(|fmt::Error| NdError::Format)
}

/// The outer result is an engine error, the inner one a failed write to `out`.
fn write_array(
    view: ArrayView<'_>,
    style: FormatStyle,
    out: &mut impl Write,
    budget: Budget<'_>,
) -> NdResult<fmt::Result> {
    let repr = style == FormatStyle::Repr;
    let shape = view.shape();
    if view.size() == 0 {
        return Ok(if !repr {
            out.write_str("[]")
        } else if shape == [0] {
            write!(out, "array([], dtype={})", view.dtype().name())
        } else {
            write!(
                out,
                "array([], shape={}, dtype={})",
                ShapeDisplay(shape),
                view.dtype().name()
            )
        });
    }
    let summarize = view.size() > THRESHOLD;
    let shown = shown_elements(view, summarize, budget)?;
    let words = ElementFormat::new(view.dtype(), &shown, shape.is_empty());
    let (prefix, separator, suffix_len) = if repr { ("array(", ", ", 1) } else { ("", " ", 0) };
    let mut printer = Printer {
        out,
        words: &words,
        shown: shown.iter(),
        shape,
        summarize,
        separator,
        indent: prefix.len() + 1,
        line_width: LINE_WIDTH - suffix_len,
        last_line_len: prefix.len(),
    };
    Ok(printer.print(prefix, repr))
}

/// The elements NumPy would print, in C order: all of them, or the edges of each long axis.
fn shown_elements(view: ArrayView<'_>, summarize: bool, budget: Budget<'_>) -> NdResult<Vec<Scalar>> {
    let count = view
        .shape()
        .iter()
        .map(|len| shown_indices(*len, summarize).count())
        .try_fold(1_usize, usize::checked_mul)
        .unwrap_or(usize::MAX);
    budget.reserve::<Scalar>(count)?;
    let mut shown = Vec::with_capacity(count);
    if summarize {
        collect_edges(view, 0, view.layout().offset().cast_signed(), &mut shown);
    } else {
        view.for_each(|scalar| shown.push(scalar));
    }
    Ok(shown)
}

/// The indices printed along an axis of `len`.
fn shown_indices(len: usize, summarize: bool) -> impl Iterator<Item = usize> {
    let cut = summarize && len > 2 * EDGE_ITEMS;
    let (head, tail) = if cut {
        (EDGE_ITEMS, len - EDGE_ITEMS)
    } else {
        (len, len)
    };
    (0..head).chain(tail..len)
}

fn collect_edges(view: ArrayView<'_>, axis: usize, position: isize, shown: &mut Vec<Scalar>) {
    let Some(len) = view.shape().get(axis) else {
        shown.push(view.scalar_at(position.cast_unsigned()));
        return;
    };
    let stride = view.layout().stride(axis);
    for index in shown_indices(*len, true) {
        collect_edges(view, axis + 1, position + index.cast_signed() * stride, shown);
    }
}

/// Streams the nested brackets, consuming one formatted word per shown element.
struct Printer<'a, W: Write, I: Iterator<Item = &'a Scalar>> {
    out: &'a mut W,
    words: &'a ElementFormat,
    shown: I,
    shape: &'a [usize],
    summarize: bool,
    separator: &'static str,
    /// The column of the outermost bracket's first element.
    indent: usize,
    line_width: usize,
    /// The length of the line being written, which decides where the repr suffix goes.
    last_line_len: usize,
}

impl<'a, W: Write, I: Iterator<Item = &'a Scalar>> Printer<'a, W, I> {
    fn next_word(&mut self) -> String {
        self.shown
            .next()
            .map_or_else(String::new, |scalar| self.words.format(*scalar))
    }

    /// Writes the whole array between `prefix` and, for a repr, its closing suffix.
    fn print(&mut self, prefix: &str, repr: bool) -> fmt::Result {
        self.out.write_str(prefix)?;
        self.axis(0)?;
        if !repr {
            Ok(())
        } else if self.summarize {
            // NumPy 2.2+ names the shape of a summarised array.
            let extra = format!("shape={})", ShapeDisplay(self.shape));
            let wrap = self.last_line_len + 1 + extra.len() + 1 > LINE_WIDTH;
            let spacer = if wrap { "\n      " } else { " " };
            write!(self.out, ",{spacer}{extra}")
        } else {
            self.out.write_str(")")
        }
    }

    /// Writes the sub-array at nesting depth `axis`.
    fn axis(&mut self, axis: usize) -> fmt::Result {
        let axes_left = self.shape.len() - axis;
        if axes_left == 0 {
            let word = self.next_word();
            self.last_line_len += word.len();
            return self.out.write_str(&word);
        }
        if axes_left == 1 {
            return self.row(axis);
        }
        let len = self.shape[axis];
        let cut = self.summarize && len > 2 * EDGE_ITEMS;
        let items = if cut { 2 * EDGE_ITEMS + 1 } else { len };
        let hanging_indent = self.indent + axis;
        self.out.write_char('[')?;
        self.last_line_len += 1;
        for item in 0..items {
            if item > 0 {
                write!(self.out, "{:hanging_indent$}", "")?;
                self.last_line_len = hanging_indent;
            }
            if cut && item == EDGE_ITEMS {
                self.out.write_str("...")?;
            } else {
                self.axis(axis + 1)?;
            }
            if item + 1 < items {
                self.out.write_str(self.separator.trim_end())?;
                for _ in 0..axes_left - 1 {
                    self.out.write_char('\n')?;
                }
            }
        }
        self.last_line_len += 1;
        self.out.write_char(']')
    }

    /// Writes one innermost row, wrapping at the line width.
    fn row(&mut self, axis: usize) -> fmt::Result {
        let len = self.shape[axis];
        let cut = self.summarize && len > 2 * EDGE_ITEMS;
        let items = if cut { 2 * EDGE_ITEMS + 1 } else { len };
        let hanging_indent = self.indent + axis;
        let elem_width = self
            .line_width
            .saturating_sub(axis + self.separator.trim_end().len().max(1));
        // The first line continues after the bracket, which stands where the indent would.
        let mut line_len = hanging_indent;
        self.out.write_char('[')?;
        let mut pending_separator = "";
        for item in 0..items {
            let word = if cut && item == EDGE_ITEMS {
                String::from("...")
            } else {
                self.next_word()
            };
            let wrap = line_len + pending_separator.len() + word.len() > elem_width
                && line_len + pending_separator.len() > hanging_indent;
            if wrap {
                self.out.write_str(pending_separator.trim_end())?;
                write!(self.out, "\n{:hanging_indent$}", "")?;
                line_len = hanging_indent;
            } else {
                self.out.write_str(pending_separator)?;
                line_len += pending_separator.len();
            }
            self.out.write_str(&word)?;
            line_len += word.len();
            pending_separator = self.separator;
        }
        self.last_line_len = line_len + 1;
        self.out.write_char(']')
    }
}

/// How each element of one array is rendered, so that columns line up.
enum ElementFormat {
    Bool { pad: bool },
    Int { width: usize },
    Float(FloatFormat),
}

impl ElementFormat {
    fn new(dtype: DType, shown: &[Scalar], zero_dim: bool) -> Self {
        match dtype {
            DType::Bool => Self::Bool { pad: !zero_dim },
            DType::Int64 => Self::Int {
                width: shown.iter().map(|scalar| int_len(scalar.as_i64())).max().unwrap_or(0),
            },
            DType::Float64 => Self::Float(FloatFormat::new(shown)),
        }
    }

    fn format(&self, scalar: Scalar) -> String {
        match self {
            Self::Bool { pad } => match (scalar.as_bool(), pad) {
                (true, true) => " True".to_owned(),
                (true, false) => "True".to_owned(),
                (false, _) => "False".to_owned(),
            },
            Self::Int { width } => format!("{:>width$}", scalar.as_i64()),
            Self::Float(format) => format.format(scalar.as_f64()),
        }
    }
}

/// The printed length of an integer, sign included.
fn int_len(value: i64) -> usize {
    let digits = value.unsigned_abs().checked_ilog10().map_or(1, |log| log as usize + 1);
    digits + usize::from(value < 0)
}

/// NumPy's `FloatingFormat` in its default `maxprec` mode.
struct FloatFormat {
    /// Scientific notation, with this many exponent digits.
    exp_digits: Option<usize>,
    /// Width of the part before the decimal point, sign included.
    pad_left: usize,
    /// Width of the part after the decimal point.
    pad_right: usize,
    /// Fractional digits every element is given in scientific notation.
    precision: usize,
}

impl FloatFormat {
    fn new(shown: &[Scalar]) -> Self {
        let finite = || {
            shown
                .iter()
                .map(|scalar| scalar.as_f64())
                .filter(|value| value.is_finite())
        };
        let magnitudes = || finite().map(f64::abs).filter(|value| *value != 0.0);
        let largest = magnitudes().fold(0.0, f64::max);
        let smallest = magnitudes().fold(f64::INFINITY, f64::min);
        let exponential = largest != 0.0 && (largest >= 1e8 || smallest < 1e-4 || largest / smallest > 1000.0);
        let mut format = if exponential {
            let (mut pad_left, mut precision, mut exp_digits) = (0, 0, 2);
            for (index, part) in finite().map(Scientific::new).enumerate() {
                pad_left = pad_left.max(part.integer.len());
                precision = precision.max(part.fraction.len());
                let digits = part.exponent_digits();
                exp_digits = if index == 0 { digits } else { exp_digits.max(digits) };
            }
            Self {
                exp_digits: Some(exp_digits),
                pad_left,
                pad_right: exp_digits + 2 + precision,
                precision,
            }
        } else {
            let (mut pad_left, mut pad_right) = (0, 0);
            for (integer, fraction) in finite().map(positional) {
                pad_left = pad_left.max(integer.len());
                pad_right = pad_right.max(fraction.len());
            }
            Self {
                exp_digits: None,
                pad_left,
                pad_right,
                precision: 0,
            }
        };
        if finite().count() != shown.len() {
            // `nan` and `inf` are right-aligned over the whole element width.
            let negative_inf = shown.iter().any(|scalar| scalar.as_f64() == f64::NEG_INFINITY);
            let special = 3 + usize::from(negative_inf);
            format.pad_left = format.pad_left.max(special.saturating_sub(format.pad_right + 1));
        }
        format
    }

    fn format(&self, value: f64) -> String {
        let (pad_left, pad_right) = (self.pad_left, self.pad_right);
        if value.is_nan() {
            format!("{:>width$}", "nan", width = pad_left + pad_right + 1)
        } else if value.is_infinite() {
            let text = if value < 0.0 { "-inf" } else { "inf" };
            format!("{text:>width$}", width = pad_left + pad_right + 1)
        } else if let Some(exp_digits) = self.exp_digits {
            let Scientific {
                integer,
                fraction,
                exponent,
            } = Scientific::new(value);
            let sign = if exponent < 0 { '-' } else { '+' };
            format!(
                "{integer:>pad_left$}.{fraction:0<precision$}e{sign}{:0>exp_digits$}",
                exponent.unsigned_abs(),
                precision = self.precision
            )
        } else {
            let (integer, fraction) = positional(value);
            format!("{integer:>pad_left$}.{fraction:<pad_right$}")
        }
    }
}

/// A finite float as `(integer part with sign, fractional digits)`: the shortest digits that
/// round-trip, capped at [`PRECISION`] fractional digits, without trailing zeros.
fn positional(value: f64) -> (String, String) {
    let shortest = value.to_string();
    let fraction_len = shortest.split_once('.').map_or(0, |(_, fraction)| fraction.len());
    let text = if fraction_len > PRECISION {
        format!("{value:.PRECISION$}")
    } else {
        shortest
    };
    match text.split_once('.') {
        Some((integer, fraction)) => (integer.to_owned(), fraction.trim_end_matches('0').to_owned()),
        None => (text, String::new()),
    }
}

/// A finite float in scientific notation, with the same digit rules as [`positional`].
struct Scientific {
    /// The leading digit, with its sign.
    integer: String,
    /// The mantissa's fractional digits, without trailing zeros.
    fraction: String,
    exponent: i32,
}

impl Scientific {
    fn new(value: f64) -> Self {
        let shortest = format!("{value:e}");
        let (mantissa, _) = shortest.split_once('e').unwrap_or((&shortest, "0"));
        let fraction_len = mantissa.split_once('.').map_or(0, |(_, fraction)| fraction.len());
        let text = if fraction_len > PRECISION {
            format!("{value:.PRECISION$e}")
        } else {
            shortest
        };
        let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
        let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        Self {
            integer: integer.to_owned(),
            fraction: fraction.trim_end_matches('0').to_owned(),
            exponent: exponent.parse().unwrap_or(0),
        }
    }

    /// The digits NumPy prints for the exponent: at least two.
    fn exponent_digits(&self) -> usize {
        self.exponent
            .unsigned_abs()
            .checked_ilog10()
            .map_or(1, |log| log as usize + 1)
            .max(2)
    }
}
