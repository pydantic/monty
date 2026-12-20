//! `console`: output through the session's `PrintWriter`, formatted as Node does.

use std::{borrow::Cow, collections::BTreeMap};

use indexmap::IndexMap;
use monty_types::{OsFunctionCall, PrintStream, TimeCaller};
use serde::{Deserialize, Serialize};

use super::{NativeFn, arg, install_function, plain_object, web};
use crate::{
    error::RunResult,
    heap::{HeapId, ObjectClass, PropFlags, PropertyKey},
    intern::StaticAtom,
    realm::ErrorKind,
    string::JsString,
    value::JsValue,
    vm::{Vm, host::OsAnswer, number::number_to_string},
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let console = plain_object(vm);
    for native in [
        NativeFn::ConsoleLog,
        NativeFn::ConsoleError,
        NativeFn::ConsoleWarn,
        NativeFn::ConsoleInfo,
        NativeFn::ConsoleDebug,
        NativeFn::ConsoleTrace,
        NativeFn::ConsoleAssert,
        NativeFn::ConsoleDir,
        NativeFn::ConsoleTable,
        NativeFn::ConsoleCount,
        NativeFn::ConsoleCountReset,
        NativeFn::ConsoleGroup,
        NativeFn::ConsoleGroupCollapsed,
        NativeFn::ConsoleGroupEnd,
        NativeFn::ConsoleTime,
        NativeFn::ConsoleTimeLog,
        NativeFn::ConsoleTimeEnd,
    ] {
        install_function(vm, console, native);
    }
    super::install_value(vm, global, "console", JsValue::Ref(console), PropFlags::HIDDEN);
}

/// The state `console` keeps across calls: counters, timers and the group indentation.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ConsoleState {
    counts: BTreeMap<String, u32>,
    /// Each running timer's start, in milliseconds since the epoch.
    timers: BTreeMap<String, f64>,
    /// Spaces before every line, two per open `console.group`.
    indent: usize,
}

pub(super) fn log(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    write(vm, PrintStream::Stdout, args)
}

pub(super) fn error(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    write(vm, PrintStream::Stderr, args)
}

/// Formats the arguments (`%` directives when the first is a string) and
/// writes one line.
fn write(vm: &mut Vm<'_>, stream: PrintStream, args: &[JsValue]) -> RunResult<JsValue> {
    let text = format_args(vm, args)?;
    emit(vm, stream, text)
}

/// `util.format` of the arguments.
fn format_args(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<String> {
    match args.first() {
        Some(first)
            if first.is_string()
                && vm
                    .string_of(first)
                    .is_some_and(|s| s.units().any(|u| u == u16::from(b'%'))) =>
        {
            format_directives(vm, args)
        }
        _ => vm.format_log_args(args),
    }
}

/// Writes one line, indented for the open groups.
fn emit(vm: &mut Vm<'_>, stream: PrintStream, text: String) -> RunResult<JsValue> {
    let indent = vm.session.console.indent;
    let text = if indent == 0 {
        text
    } else {
        let pad = " ".repeat(indent);
        format!("{pad}{}", text.replace('\n', &format!("\n{pad}")))
    };
    let outcome = vm
        .print
        .write(stream, Cow::Owned(text))
        .and_then(|()| vm.print.push(stream, '\n'));
    if let Err(exc) = outcome {
        return Err(Vm::print_failure(&exc));
    }
    Ok(JsValue::Undefined)
}

/// A label argument: `'default'` when absent.
fn label(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<String> {
    match arg(args, 0) {
        JsValue::Undefined => Ok("default".to_owned()),
        value => Ok(vm.coerce_string(value)?.to_string_lossy()),
    }
}

/// `console.trace(...data)`: `Trace: message` and the stack, on stderr.
pub(super) fn trace(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let message = format_args(vm, args)?;
    let error = vm.new_error(ErrorKind::Error, &message);
    let stack = vm.get(&error, PropertyKey::Atom(StaticAtom::Stack.id()));
    error.drop_with(&mut vm.session.heap);
    let stack = stack?;
    let text = vm.string_of(&stack).map_or_default(|s| s.to_string_lossy());
    stack.drop_with(&mut vm.session.heap);
    let frames = text.split_once('\n').map_or("", |(_, rest)| rest);
    let head = if message.is_empty() {
        "Trace".to_owned()
    } else {
        format!("Trace: {message}")
    };
    let text = if frames.is_empty() {
        head
    } else {
        format!("{head}\n{frames}")
    };
    emit(vm, PrintStream::Stderr, text)
}

/// `console.assert(value, ...data)`: `Assertion failed` and the data on stderr when `value` is falsy.
pub(super) fn assert(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    if vm.to_boolean(arg(args, 0)) {
        return Ok(JsValue::Undefined);
    }
    let data = args.get(1..).unwrap_or_default();
    let text = match data.first() {
        None => "Assertion failed".to_owned(),
        Some(first) if first.is_string() => {
            let first = vm.string_of(first).expect("string").to_string_lossy();
            let combined = vm.alloc_string(JsString::from(format!("Assertion failed: {first}").as_str()))?;
            let mut parts = vec![combined];
            parts.extend(data[1..].iter().map(|value| value.clone_with_heap(&vm.session.heap)));
            let text = format_args(vm, &parts);
            for part in parts {
                part.drop_with(&mut vm.session.heap);
            }
            text?
        }
        Some(_) => format!("Assertion failed {}", vm.format_log_args(data)?),
    };
    emit(vm, PrintStream::Stderr, text)
}

/// `console.dir(value, options)`: the value inspected, honouring `options.depth`.
pub(super) fn dir(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let options = arg(args, 1);
    let depth = if options.is_object() {
        let depth_key = super::key(vm, "depth");
        let depth = vm.get(options, depth_key)?;
        let parsed = match depth {
            JsValue::Undefined => Ok(DEFAULT_DEPTH),
            JsValue::Null => Ok(usize::MAX),
            ref other => vm.coerce_number(other).map(depth_limit),
        };
        depth.drop_with(&mut vm.session.heap);
        parsed?
    } else {
        DEFAULT_DEPTH
    };
    let text = vm.inspect_depth(arg(args, 0), depth)?;
    emit(vm, PrintStream::Stdout, text)
}

/// How deep `console.dir` looks without a `depth` option, as `console.log` does.
const DEFAULT_DEPTH: usize = 2;

/// An inspection depth from a number: negative and `NaN` count as 0, the cast saturates past `usize`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a saturating cast is the intent"
)]
fn depth_limit(n: f64) -> usize {
    n.max(0.0) as usize
}

pub(super) fn count(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let label = label(vm, args)?;
    let count = vm.session.console.counts.entry(label.clone()).or_default();
    *count += 1;
    let text = format!("{label}: {count}");
    emit(vm, PrintStream::Stdout, text)
}

pub(super) fn count_reset(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let label = label(vm, args)?;
    match vm.session.console.counts.get_mut(&label) {
        Some(count) => {
            *count = 0;
            Ok(JsValue::Undefined)
        }
        None => emit(
            vm,
            PrintStream::Stderr,
            format!("Warning: Count for '{label}' does not exist"),
        ),
    }
}

/// `console.group(...label)` (and `groupCollapsed`): prints the label, then indents what follows.
pub(super) fn group(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    if !args.is_empty() {
        log(vm, this, args, false)?;
    }
    vm.session.console.indent += 2;
    Ok(JsValue::Undefined)
}

pub(super) fn group_end(vm: &mut Vm<'_>, _: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    vm.session.console.indent = vm.session.console.indent.saturating_sub(2);
    Ok(JsValue::Undefined)
}

// === Timers ===

/// A `console.time` family call, kept whole while the host answers the clock.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ConsoleTimer {
    label: String,
    op: TimerOp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum TimerOp {
    Start,
    /// `timeLog`, with its extra data already formatted.
    Log(String),
    End,
}

pub(super) fn time(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let label = label(vm, args)?;
    run_timer(
        vm,
        ConsoleTimer {
            label,
            op: TimerOp::Start,
        },
    )
}

pub(super) fn time_log(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let label = label(vm, args)?;
    let extra = vm.format_log_args(args.get(1..).unwrap_or_default())?;
    run_timer(
        vm,
        ConsoleTimer {
            label,
            op: TimerOp::Log(extra),
        },
    )
}

pub(super) fn time_end(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let label = label(vm, args)?;
    run_timer(
        vm,
        ConsoleTimer {
            label,
            op: TimerOp::End,
        },
    )
}

/// Reads the clock, asking the host when the policy says so, then applies the call.
fn run_timer(vm: &mut Vm<'_>, timer: ConsoleTimer) -> RunResult<JsValue> {
    match web::precise_now(vm) {
        Some(now) => finish_timer(vm, &timer, now),
        None => Err(vm.os_call(
            OsFunctionCall::Time(TimeCaller::Time),
            OsAnswer::ConsoleTimer(Box::new(timer)),
        )),
    }
}

/// Applies a timer call at `now` (milliseconds since the epoch).
pub(crate) fn finish_timer(vm: &mut Vm<'_>, timer: &ConsoleTimer, now: f64) -> RunResult<JsValue> {
    let label = &timer.label;
    let timers = &mut vm.session.console.timers;
    match &timer.op {
        TimerOp::Start if timers.contains_key(label) => emit(
            vm,
            PrintStream::Stderr,
            format!("Warning: Label '{label}' already exists for console.time()"),
        ),
        TimerOp::Start => {
            timers.insert(label.clone(), now);
            Ok(JsValue::Undefined)
        }
        TimerOp::Log(extra) => match timers.get(label) {
            Some(start) => {
                let elapsed = format_time(now - start);
                let text = if extra.is_empty() {
                    format!("{label}: {elapsed}")
                } else {
                    format!("{label}: {elapsed} {extra}")
                };
                emit(vm, PrintStream::Stdout, text)
            }
            None => emit(
                vm,
                PrintStream::Stderr,
                format!("Warning: No such label '{label}' for console.timeLog()"),
            ),
        },
        TimerOp::End => match timers.remove(label) {
            Some(start) => {
                let text = format!("{label}: {}", format_time(now - start));
                emit(vm, PrintStream::Stdout, text)
            }
            None => emit(
                vm,
                PrintStream::Stderr,
                format!("Warning: No such label '{label}' for console.timeEnd()"),
            ),
        },
    }
}

/// Node's `formatTime`: `1.234ms`, `1.234s`, `1:02.345 (m:ss.mmm)`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "whole hours and minutes"
)]
fn format_time(ms: f64) -> String {
    const SECOND: f64 = 1000.0;
    const MINUTE: f64 = 60.0 * SECOND;
    const HOUR: f64 = 60.0 * MINUTE;
    let (mut hours, mut minutes, mut seconds, mut ms) = (0u64, 0u64, 0.0, ms.max(0.0));
    if ms >= SECOND {
        if ms >= MINUTE {
            if ms >= HOUR {
                hours = (ms / HOUR).floor() as u64;
                ms %= HOUR;
            }
            minutes = (ms / MINUTE).floor() as u64;
            ms %= MINUTE;
        }
        seconds = ms / SECOND;
    }
    if hours != 0 || minutes != 0 {
        let fixed = format!("{seconds:.3}");
        let (whole, fraction) = fixed.split_once('.').unwrap_or((&fixed, "000"));
        let lead = if hours == 0 {
            minutes.to_string()
        } else {
            format!("{hours}:{minutes:02}")
        };
        let unit = if hours == 0 { "m:ss.mmm" } else { "h:mm:ss.mmm" };
        format!("{lead}:{whole:0>2}.{fraction} ({unit})")
    } else if seconds != 0.0 {
        format!("{seconds:.3}s")
    } else {
        let rounded: f64 = format!("{ms:.3}").parse().unwrap_or(ms);
        format!("{}ms", number_to_string(rounded))
    }
}

// === console.table ===

/// `console.table(data, properties)`: a box-drawn table of an object's rows,
/// a `Map`'s entries or a `Set`'s values; anything else is logged.
pub(super) fn table(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let data = arg(args, 0);
    let id = match data {
        JsValue::Ref(id) if !vm.is_callable(data) => *id,
        _ => return log(vm, this, &args[..args.len().min(1)], false),
    };
    let properties = match arg(args, 1) {
        JsValue::Undefined => None,
        other => {
            let items = vm.iterate_to_vec(other.clone_with_heap(&vm.session.heap))?;
            let mut names = Vec::with_capacity(items.len());
            let mut failure = None;
            for item in items {
                if failure.is_none() {
                    match vm.coerce_string(&item) {
                        Ok(name) => names.push(name.to_string_lossy()),
                        Err(err) => failure = Some(err),
                    }
                }
                item.drop_with(&mut vm.session.heap);
            }
            if let Some(err) = failure {
                return Err(err);
            }
            Some(names)
        }
    };
    let collection = match vm.object(id).map(|o| &o.class) {
        Some(ObjectClass::Map(data)) => Some((
            true,
            data.entries
                .iter()
                .flatten()
                .map(|e| {
                    (
                        e.key.clone_with_heap(&vm.session.heap),
                        e.value.clone_with_heap(&vm.session.heap),
                    )
                })
                .collect::<Vec<_>>(),
        )),
        Some(ObjectClass::Set(data)) => Some((
            false,
            data.entries
                .iter()
                .flatten()
                .map(|e| (e.key.clone_with_heap(&vm.session.heap), JsValue::Undefined))
                .collect::<Vec<_>>(),
        )),
        _ => None,
    };
    let text = match collection {
        Some((is_map, entries)) => collection_table(vm, is_map, entries)?,
        None => object_table(vm, id, properties.as_deref())?,
    };
    emit(vm, PrintStream::Stdout, text)
}

/// The table of a `Map` (`Key` and `Values`) or a `Set` (`Values`); consumes the entries.
fn collection_table(vm: &mut Vm<'_>, is_map: bool, entries: Vec<(JsValue, JsValue)>) -> RunResult<String> {
    let mut indexes = Vec::with_capacity(entries.len());
    let mut keys = Vec::with_capacity(entries.len());
    let mut values = Vec::with_capacity(entries.len());
    let mut failure = None;
    for (index, (key, value)) in entries.into_iter().enumerate() {
        if failure.is_none() {
            indexes.push(Some(index.to_string()));
            let shown = if is_map {
                cell(vm, &key).and_then(|k| Ok((Some(k), cell(vm, &value)?)))
            } else {
                cell(vm, &key).map(|v| (None, v))
            };
            match shown {
                Ok((key_text, value_text)) => {
                    keys.push(key_text);
                    values.push(Some(value_text));
                }
                Err(err) => failure = Some(err),
            }
        }
        key.drop_with(&mut vm.session.heap);
        value.drop_with(&mut vm.session.heap);
    }
    if let Some(err) = failure {
        return Err(err);
    }
    let (head, columns) = if is_map {
        (vec!["(iteration index)", "Key", "Values"], vec![indexes, keys, values])
    } else {
        (vec!["(iteration index)", "Values"], vec![indexes, values])
    };
    Ok(render_table(
        &head.iter().map(|h| (*h).to_owned()).collect::<Vec<_>>(),
        &columns,
    ))
}

/// The table of an object or array: one row per own enumerable key, one
/// column per property of the rows, and `Values` for primitive rows.
fn object_table(vm: &mut Vm<'_>, id: HeapId, properties: Option<&[String]>) -> RunResult<String> {
    let object = JsValue::Ref(id);
    let row_keys: Vec<PropertyKey> = vm
        .own_keys(id, true)
        .into_iter()
        .filter(|key| !matches!(key, PropertyKey::Symbol(_)))
        .collect();
    let mut index_column = Vec::with_capacity(row_keys.len());
    let mut columns: IndexMap<String, Vec<Option<String>>> = IndexMap::new();
    let mut values_column: Vec<Option<String>> = vec![None; row_keys.len()];
    let mut has_primitives = false;
    for (row, key) in row_keys.iter().enumerate() {
        index_column.push(Some(vm.key_display(*key)));
        let item = vm.get(&object, *key)?;
        let outcome = table_row(
            vm,
            &item,
            row,
            properties,
            &mut columns,
            &mut values_column,
            &mut has_primitives,
        );
        item.drop_with(&mut vm.session.heap);
        outcome?;
    }
    let mut head = vec!["(index)".to_owned()];
    let mut all = vec![index_column];
    for (name, column) in columns {
        head.push(name);
        all.push(column);
    }
    if has_primitives {
        head.push("Values".to_owned());
        all.push(values_column);
    }
    Ok(render_table(&head, &all))
}

/// Fills one row's cells.
fn table_row(
    vm: &mut Vm<'_>,
    item: &JsValue,
    row: usize,
    properties: Option<&[String]>,
    columns: &mut IndexMap<String, Vec<Option<String>>>,
    values_column: &mut [Option<String>],
    has_primitives: &mut bool,
) -> RunResult<()> {
    let primitive = !item.is_object();
    if properties.is_none() && primitive {
        *has_primitives = true;
        values_column[row] = Some(cell(vm, item)?);
        return Ok(());
    }
    let names: Vec<String> = if let Some(names) = properties {
        names.to_vec()
    } else {
        let JsValue::Ref(item_id) = item else { return Ok(()) };
        vm.own_keys(*item_id, true)
            .into_iter()
            .filter(|key| !matches!(key, PropertyKey::Symbol(_)))
            .map(|key| vm.key_display(key))
            .collect()
    };
    let rows = values_column.len();
    for name in names {
        let column = columns.entry(name.clone()).or_insert_with(|| vec![None; rows]);
        let text = match item {
            JsValue::Ref(item_id) if !primitive => {
                let name_value = vm.alloc_string(JsString::from(name.as_str()))?;
                let key = vm.coerce_key(name_value)?;
                if vm.has_own_id(*item_id, key) {
                    let value = vm.get(item, key)?;
                    let text = cell(vm, &value);
                    value.drop_with(&mut vm.session.heap);
                    text?
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        column[row] = Some(text);
    }
    Ok(())
}

/// One cell, as Node's table inspects it: an object with more than two keys is `[Object]`.
fn cell(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<String> {
    if let JsValue::Ref(id) = value
        && !vm.is_array(value)
        && !vm.is_callable(value)
        && vm.own_keys(*id, true).len() > 2
    {
        let name = vm.constructor_name(*id, false).unwrap_or_else(|| "Object".to_owned());
        return Ok(format!("[{name}]"));
    }
    vm.inspect_table_cell(value)
}

/// Node's `cli_table` layout, cells left-aligned.
fn render_table(head: &[String], columns: &[Vec<Option<String>>]) -> String {
    let longest = columns.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths: Vec<usize> = head.iter().map(|h| display_width(h)).collect();
    let mut rows = vec![vec![String::new(); head.len()]; longest];
    for (i, column) in columns.iter().enumerate() {
        for (j, row) in rows.iter_mut().enumerate() {
            let value = column.get(j).cloned().flatten().unwrap_or_default();
            widths[i] = widths[i].max(display_width(&value));
            row[i] = value;
        }
    }
    let divider: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
    let render_row = |row: &[String]| -> String {
        let cells: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell}{}", " ".repeat(width - display_width(cell))))
            .collect();
        format!("│ {} │", cells.join(" │ "))
    };
    let mut out = format!(
        "┌{}┐\n{}\n├{}┤\n",
        divider.join("┬"),
        render_row(head),
        divider.join("┼")
    );
    for row in &rows {
        out.push_str(&render_row(row));
        out.push('\n');
    }
    out.push('└');
    out.push_str(&divider.join("┴"));
    out.push('┘');
    out
}

/// Columns a string fills in a terminal: wide East Asian characters and
/// emoji take two, combining marks none.
fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| match u32::from(c) {
            0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
            0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD => 2,
            _ => 1,
        })
        .sum()
}

/// `util.format`'s `%s %d %i %f %j %o %O %c %%` directives.
fn format_directives(vm: &mut Vm<'_>, args: &[JsValue]) -> RunResult<String> {
    let template = vm.string_of(&args[0]).expect("string").to_string_lossy();
    let mut out = String::with_capacity(template.len());
    let mut next = 1;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(directive) = chars.peek().copied() else {
            out.push('%');
            break;
        };
        if directive == '%' {
            chars.next();
            out.push('%');
            continue;
        }
        if !matches!(directive, 's' | 'd' | 'i' | 'f' | 'j' | 'o' | 'O' | 'c') || next >= args.len() {
            out.push('%');
            continue;
        }
        chars.next();
        let value = &args[next];
        next += 1;
        match directive {
            's' => match value {
                JsValue::Atom(_) | JsValue::Str(_) => {
                    out.push_str(&vm.string_of(value).expect("string").to_string_lossy());
                }
                JsValue::Ref(_) => out.push_str(&vm.inspect(value)?),
                other => out.push_str(&vm.coerce_string(other)?.to_string_lossy()),
            },
            'd' | 'i' => {
                let number = if value.is_object() {
                    f64::NAN
                } else {
                    vm.coerce_number(value)?
                };
                let number = if directive == 'i' { number.trunc() } else { number };
                out.push_str(&number_to_string(number));
            }
            'f' => {
                let number = vm.coerce_number(value)?;
                out.push_str(&number_to_string(number));
            }
            'j' => {
                out.push_str(&super::json::stringify_to_string(vm, value)?.unwrap_or_else(|| "undefined".to_owned()));
            }
            'o' => out.push_str(&vm.inspect_verbose(value)?),
            'O' => out.push_str(&vm.inspect(value)?),
            _ => {} // `%c` consumes its argument and prints nothing
        }
    }
    for value in &args[next..] {
        out.push(' ');
        match value {
            JsValue::Atom(_) | JsValue::Str(_) => out.push_str(&vm.string_of(value).expect("string").to_string_lossy()),
            other => out.push_str(&vm.inspect(other)?),
        }
    }
    Ok(out)
}
