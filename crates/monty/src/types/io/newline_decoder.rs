//! `io.IncrementalNewlineDecoder`: universal-newline handling of text fed to it
//! in pieces, holding back a trailing `\r` until the next piece shows whether
//! a `\n` follows.
//!
//! CPython's wraps a `codecs` incremental decoder; Monty has no `codecs`
//! module, so the only decoder accepted is `None` and the input must already be
//! `str` (see `limitations/io.md`).

use serde::{Deserialize, Serialize};

use super::newline::{SeenNewlines, translate_newlines};
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    hash::{HashValue, identity_hash},
    heap::{DropWithContext, HeapData, HeapId, HeapItem, HeapObjectRead},
    intern::StaticStrings,
    py_value::PyValue,
    types::{PyTrait, Type, TypeRef, bytes::allocate_bytes, str::PyStr, tuple::allocate_tuple},
    value::{EitherStr, Value},
};

/// The state of one `IncrementalNewlineDecoder(None, translate)`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct NewlineDecoder {
    /// Whether `\r\n` and `\r` become `\n`.
    translate: bool,
    /// A `\r` ended the last piece and is held back until the next one.
    pending_cr: bool,
    /// Line endings decoded so far, for `newlines`.
    seen: SeenNewlines,
}

/// `IncrementalNewlineDecoder(decoder, translate, errors='strict')`.
#[derive(FromArgs)]
#[from_args(name = "IncrementalNewlineDecoder", style = c_named, at_most_total)]
struct NewlineDecoderArgs {
    decoder: Value,
    translate: Value,
    /// Only consulted by a wrapped decoder, which Monty never has.
    #[from_args(default = Value::None)]
    errors: Value,
}

/// `decode(input, final=False)`.
#[derive(FromArgs)]
#[from_args(name = "decode", style = c_named)]
struct DecodeArgs {
    input: Value,
    #[from_args(default = Value::Bool(false), static_string = "Final")]
    is_final: Value,
}

impl NewlineDecoder {
    /// The `IncrementalNewlineDecoder(decoder, translate, errors='strict')` constructor.
    pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let NewlineDecoderArgs {
            decoder,
            translate,
            errors,
        } = NewlineDecoderArgs::from_args(args, vm)?;
        defer_drop!(decoder, vm);
        defer_drop!(translate, vm);
        defer_drop!(errors, vm);
        if !matches!(decoder, Value::None) {
            return Err(ExcType::not_implemented(
                "IncrementalNewlineDecoder only supports decoder=None, since Monty has no codecs module",
            )
            .into());
        }
        let translate = translate.py_bool(vm)?;
        let decoder = Self {
            translate,
            ..Self::default()
        };
        Ok(Value::Ref(vm.heap.allocate(HeapData::NewlineDecoder(decoder))))
    }

    /// Feeds one piece, CPython's `_PyIncrementalNewlineDecoder_decode` with no
    /// wrapped decoder: a held-back `\r` rejoins the text, a new trailing one
    /// is held back unless this is the final piece.
    fn decode(&mut self, input: &str, is_final: bool) -> String {
        let mut text = String::with_capacity(input.len() + 1);
        if self.pending_cr && (is_final || !input.is_empty()) {
            text.push('\r');
            self.pending_cr = false;
        }
        text.push_str(input);
        if !is_final && text.ends_with('\r') {
            text.pop();
            self.pending_cr = true;
        }
        self.seen.record(&text);
        if self.translate {
            translate_newlines(&text)
        } else {
            text
        }
    }
}

impl HeapItem for NewlineDecoder {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // No wrapped decoder, so no heap references.
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, NewlineDecoder> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::IncrementalNewlineDecoder.into()
    }

    fn py_len(&self, _vm: &VM<'h>) -> Option<usize> {
        None
    }

    fn py_eq_impl(&self, _other: &Value, _vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_hash(&self, _vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        Ok(Some(identity_hash(self.id())))
    }

    fn py_bool(&self, _vm: &mut VM<'h>) -> RunResult<bool> {
        Ok(true)
    }

    fn py_getattr(&self, attr: &EitherStr, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        Ok((attr.static_string(vm.interns) == Some(StaticStrings::Newlines))
            .then(|| CallResult::Value(self.get(vm.heap).seen.to_value(vm.heap))))
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &EitherStr, args: ArgValues) -> RunResult<CallResult> {
        let value = match attr.static_string(vm.interns) {
            Some(StaticStrings::Decode) => {
                let DecodeArgs { input, is_final } = DecodeArgs::from_args(args, vm)?;
                defer_drop!(input, vm);
                defer_drop!(is_final, vm);
                let is_final = is_final.py_bool(vm)?;
                let Some(text) = PyStr::from_value(input, vm) else {
                    return Err(ExcType::type_error(format!(
                        "decoder should return a string result, not '{}'",
                        input.py_type_name(vm)
                    )));
                };
                // The copy, the joined text and its translation are live together.
                let len = text.as_str(vm).len();
                vm.heap.tracker.check_allocation(len.saturating_mul(3))?;
                let text = text.as_str(vm).to_owned();
                let output = self.get_mut(vm.heap).decode(&text, is_final);
                Value::from_str(output, vm.heap)
            }
            Some(StaticStrings::Getstate) => {
                args.check_zero_args("IncrementalNewlineDecoder.getstate", vm.heap)?;
                let flag = Value::Int(i64::from(self.get(vm.heap).pending_cr));
                allocate_tuple(
                    [allocate_bytes(Vec::new(), vm.heap), flag].into_iter().collect(),
                    vm.heap,
                )
            }
            Some(StaticStrings::Setstate) => {
                let state = args.get_one_arg("IncrementalNewlineDecoder.setstate", vm.heap)?;
                defer_drop!(state, vm);
                let pending_cr = state_flag(state, vm)?;
                self.get_mut(vm.heap).pending_cr = pending_cr;
                Value::None
            }
            Some(StaticStrings::Reset) => {
                args.check_zero_args("IncrementalNewlineDecoder.reset", vm.heap)?;
                let decoder = self.get_mut(vm.heap);
                decoder.pending_cr = false;
                decoder.seen = SeenNewlines::default();
                Value::None
            }
            _ => {
                args.drop_with(vm);
                return Err(ExcType::attribute_error(
                    Type::IncrementalNewlineDecoder,
                    attr.as_str(vm.interns),
                ));
            }
        };
        Ok(CallResult::Value(value))
    }
}

/// The low bit of a `setstate((buffer, flag))` argument's flag, masked from an
/// `int` of any size as CPython's `K` format does; the buffer is ignored,
/// having no wrapped decoder to restore.
fn state_flag(state: &Value, vm: &mut VM<'_>) -> RunResult<bool> {
    let PyValue::Tuple(tuple) = state.py_value(vm) else {
        return Err(ExcType::type_error("state argument must be a tuple"));
    };
    let flag = match tuple.get(vm.heap).as_slice() {
        [_, flag] => flag.clone_with_heap(vm.heap),
        _ => return Err(illegal_state()),
    };
    defer_drop!(flag, vm);
    match flag.py_value(vm) {
        PyValue::Bool(flag) => Ok(flag),
        PyValue::Int(flag) => Ok(flag.with_value(vm, |flag| flag & 1 == 1, |flag| flag.bit(0))),
        _ => Err(illegal_state()),
    }
}

/// `TypeError: setstate(): illegal state argument`.
fn illegal_state() -> RunError {
    ExcType::type_error("setstate(): illegal state argument")
}
