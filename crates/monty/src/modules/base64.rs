//! Implementation of Python's `base64` module.
//!
//! Covers the base64/base32/base16/base85 codecs, the ascii85 pair and the
//! MIME helpers `encodebytes`/`decodebytes`; the file-object `encode`/`decode`
//! pair is not — see `limitations/base64.md`.
//!
//! CPython's `base64` is pure Python delegating to `binascii`, so every
//! function here uses `#[from_args(style = def)]` and coerces in the body,
//! reproducing both CPython's signature errors and the order its bodies reject
//! bad values in. Decode failures raise [`ExcType::BinasciiError`]
//! (`binascii.Error`, a `ValueError` subclass) with `binascii`'s wording.
//!
//! Encoders take contiguous buffers. Decoders also take ASCII `str` (CPython's
//! `_bytes_from_decode_data`).

use std::ops::Range;

use monty_types::ResourceTracker;
use num_traits::{Signed, ToPrimitive};

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    heap::HeapObjectRead,
    intern::StaticStrings,
    modules::{ModuleFunctions, binascii::hex_decode},
    py_value::PyValue,
    resource_checks::check_estimated_size,
    types::{
        ByteArray, Bytes, MemoryView, Module, PyTrait,
        bytearray::{BufferExport, export_buffer},
        bytes::{PyBytes, bytes_repr, copy_buffer},
        str::PyStr,
    },
    value::Value,
};

/// Standard base64 alphabet (RFC 4648 §4).
const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// Standard base32 alphabet (RFC 4648 §6).
const B32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
/// Base85 alphabet used by `b85encode` (RFC 1924 order, as CPython spells it).
const B85_ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
/// Z85 alphabet (ZeroMQ RFC 32), the same scheme over a shell-safe character set.
const Z85_ALPHABET: &[u8; 85] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";

/// Lowest Ascii85 digit: value `v` encodes as `A85_FIRST_DIGIT + v`, so the
/// alphabet is the 85 characters `!` through `u`.
const A85_FIRST_DIGIT: u8 = b'!';
/// Highest Ascii85 digit, and the character CPython pads a trailing partial
/// group with.
const A85_LAST_DIGIT: u8 = b'u';
/// Opening marker of the Adobe framing, optional on decode.
const A85_ADOBE_START: &[u8; 2] = b"<~";
/// Closing marker of the Adobe framing, required on decode when `adobe` is set.
const A85_ADOBE_END: &[u8; 2] = b"~>";

/// Extended-hex base32 alphabet (RFC 4648 §7), used by `b32hexencode`.
const B32HEX_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";

/// Bytes per `encodebytes` output line: 57 input bytes encode to 76 base64
/// characters, CPython's `MAXBINSIZE`.
const MAX_BIN_SIZE: u8 = 57;
/// Characters per `encodebytes` output line, CPython's `MAXLINESIZE`. Both are
/// exposed as module attributes, as CPython does.
const MAX_LINE_SIZE: u8 = 76;

/// `base64` module functions, one variant per Python-visible function.
///
/// Serialized into dumps by variant name, so renaming one needs `#[serde(alias)]`.
#[monty_macros::explicit_discriminants(checksum = 0x15d1_f528_cc90_6ab5)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display, serde::Serialize, serde::Deserialize)]
pub(crate) enum Base64Functions {
    #[strum(serialize = "b64encode")]
    B64Encode = 0,
    #[strum(serialize = "b64decode")]
    B64Decode = 1,
    #[strum(serialize = "standard_b64encode")]
    StandardB64Encode = 2,
    #[strum(serialize = "standard_b64decode")]
    StandardB64Decode = 3,
    #[strum(serialize = "urlsafe_b64encode")]
    UrlsafeB64Encode = 4,
    #[strum(serialize = "urlsafe_b64decode")]
    UrlsafeB64Decode = 5,
    #[strum(serialize = "b32encode")]
    B32Encode = 6,
    #[strum(serialize = "b32decode")]
    B32Decode = 7,
    #[strum(serialize = "b32hexencode")]
    B32HexEncode = 8,
    #[strum(serialize = "b32hexdecode")]
    B32HexDecode = 9,
    #[strum(serialize = "b16encode")]
    B16Encode = 10,
    #[strum(serialize = "b16decode")]
    B16Decode = 11,
    #[strum(serialize = "encodebytes")]
    Encodebytes = 12,
    #[strum(serialize = "decodebytes")]
    Decodebytes = 13,
    #[strum(serialize = "b85encode")]
    B85Encode = 14,
    #[strum(serialize = "b85decode")]
    B85Decode = 15,
    #[strum(serialize = "z85encode")]
    Z85Encode = 16,
    #[strum(serialize = "z85decode")]
    Z85Decode = 17,
    #[strum(serialize = "a85encode")]
    A85Encode = 18,
    #[strum(serialize = "a85decode")]
    A85Decode = 19,
}

/// Static mapping of attribute names to functions for module creation.
const BASE64_FUNCTIONS: &[(StaticStrings, Base64Functions)] = &[
    (StaticStrings::B64Encode, Base64Functions::B64Encode),
    (StaticStrings::B64Decode, Base64Functions::B64Decode),
    (StaticStrings::StandardB64Encode, Base64Functions::StandardB64Encode),
    (StaticStrings::StandardB64Decode, Base64Functions::StandardB64Decode),
    (StaticStrings::UrlsafeB64Encode, Base64Functions::UrlsafeB64Encode),
    (StaticStrings::UrlsafeB64Decode, Base64Functions::UrlsafeB64Decode),
    (StaticStrings::B32Encode, Base64Functions::B32Encode),
    (StaticStrings::B32Decode, Base64Functions::B32Decode),
    (StaticStrings::B32HexEncode, Base64Functions::B32HexEncode),
    (StaticStrings::B32HexDecode, Base64Functions::B32HexDecode),
    (StaticStrings::B16Encode, Base64Functions::B16Encode),
    (StaticStrings::B16Decode, Base64Functions::B16Decode),
    (StaticStrings::Encodebytes, Base64Functions::Encodebytes),
    (StaticStrings::Decodebytes, Base64Functions::Decodebytes),
    (StaticStrings::B85Encode, Base64Functions::B85Encode),
    (StaticStrings::B85Decode, Base64Functions::B85Decode),
    (StaticStrings::Z85Encode, Base64Functions::Z85Encode),
    (StaticStrings::Z85Decode, Base64Functions::Z85Decode),
    (StaticStrings::A85Encode, Base64Functions::A85Encode),
    (StaticStrings::A85Decode, Base64Functions::A85Decode),
];

/// Creates the `base64` module.
pub fn create_module(vm: &mut VM<'_>) -> Module {
    let mut module = Module::new(StaticStrings::Base64, vm.interns);

    for (name, func) in BASE64_FUNCTIONS {
        module.set_attr(*name, Value::ModuleFunction(ModuleFunctions::Base64(*func)), vm);
    }

    module.set_attr(StaticStrings::MaxBinSize, Value::Int(i64::from(MAX_BIN_SIZE)), vm);
    module.set_attr(StaticStrings::MaxLineSize, Value::Int(i64::from(MAX_LINE_SIZE)), vm);

    module
}

/// Dispatches a call to a `base64` module function.
///
/// All functions are pure computations and return `Value` directly.
pub(super) fn call(vm: &mut VM<'_>, function: Base64Functions, args: ArgValues) -> RunResult<Value> {
    match function {
        Base64Functions::B64Encode => call_b64encode(vm, args),
        Base64Functions::B64Decode => call_b64decode(vm, args),
        Base64Functions::StandardB64Encode => call_standard_b64encode(vm, args),
        Base64Functions::StandardB64Decode => call_standard_b64decode(vm, args),
        Base64Functions::UrlsafeB64Encode => call_urlsafe_b64encode(vm, args),
        Base64Functions::UrlsafeB64Decode => call_urlsafe_b64decode(vm, args),
        Base64Functions::B32Encode => call_b32encode(vm, args),
        Base64Functions::B32Decode => call_b32decode(vm, args),
        Base64Functions::B32HexEncode => call_b32hexencode(vm, args),
        Base64Functions::B32HexDecode => call_b32hexdecode(vm, args),
        Base64Functions::B16Encode => call_b16encode(vm, args),
        Base64Functions::B16Decode => call_b16decode(vm, args),
        Base64Functions::Encodebytes => call_encodebytes(vm, args),
        Base64Functions::Decodebytes => call_decodebytes(vm, args),
        Base64Functions::B85Encode => call_b85encode(vm, args),
        Base64Functions::B85Decode => call_b85decode(vm, args),
        Base64Functions::Z85Encode => call_z85encode(vm, args),
        Base64Functions::Z85Decode => call_z85decode(vm, args),
        Base64Functions::A85Encode => call_a85encode(vm, args),
        Base64Functions::A85Decode => call_a85decode(vm, args),
    }
}

/// `base64.b64encode(s, altchars=None)` — standard base64 with optional
/// substitutes for the `+` and `/` characters.
fn call_b64encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B64EncodeArgs { s, altchars } = B64EncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(altchars, vm);

    let alt = if matches!(altchars, Value::None) {
        None
    } else {
        check_altchars_len(altchars, vm)?;
        let bytes = altchars
            .contiguous_buffer(vm)?
            .ok_or_else(|| ExcType::type_error(format!("can't concat {} to bytes", altchars.py_type_name(vm))))?;
        if bytes.len() != 2 {
            return Err(ExcType::value_error("alphabet must have length 64"));
        }
        Some(bytes)
    };
    let mut encoded = b64_encode(s.try_as_buffer(vm)?, vm.heap.tracker())?;
    if let Some(alt) = alt {
        translate(&mut encoded, b"+/", alt);
    }
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.b64decode(s, altchars=None, validate=False)`.
///
/// With `validate=False` (the default) anything outside the alphabet is
/// discarded before the quads are assembled; `validate=True` rejects it.
fn call_b64decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B64DecodeArgs { s, altchars, validate } = B64DecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(altchars, vm);
    defer_drop!(validate, vm);

    let input = DecoderInput::new(s, vm)?;
    let alt = if matches!(altchars, Value::None) {
        None
    } else {
        let bytes = decode_input(altchars, vm)?;
        let Ok(pair) = bytes.try_into() else {
            // CPython converts ASCII strings to bytes but keeps bytearray arguments intact.
            let repr = if altchars.is_str(vm.heap) {
                bytes_repr(bytes)
            } else {
                altchars.py_repr_string(vm)?
            };
            return Err(ExcType::value_error(format!("invalid altchars: {repr}")));
        };
        Some(pair)
    };
    let input = input.snapshot_if_translated(alt.is_some(), validate, vm)?;
    // binascii holds a buffer export while converting strict_mode.
    let export = input.export(vm);
    defer_drop!(export, vm);
    let strict = validate.py_bool_sync(vm)?;
    let decoded = b64_decode(input.as_slice(vm)?, strict, alt)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.standard_b64encode(s)` — `b64encode` without `altchars`.
fn call_standard_b64encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let StandardB64EncodeArgs { s } = StandardB64EncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    let encoded = b64_encode(s.try_as_buffer(vm)?, vm.heap.tracker())?;
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.standard_b64decode(s)` — `b64decode` without `altchars`.
fn call_standard_b64decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let StandardB64DecodeArgs { s } = StandardB64DecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    let input = DecoderInput::new(s, vm)?;
    let decoded = b64_decode(input.as_slice(vm)?, false, None)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.urlsafe_b64encode(s)` — standard base64 with `-` and `_` in place
/// of `+` and `/`.
fn call_urlsafe_b64encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let UrlsafeB64EncodeArgs { s, padded } = UrlsafeB64EncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(padded, vm);
    let export = s.export_buffer(vm)?;
    defer_drop!(export, vm);
    let padded = padded.py_bool_sync(vm)?;
    let data = s.try_as_buffer(vm)?;
    let mut encoded = b64_encode(data, vm.heap.tracker())?;
    if !padded && data.len() % 3 != 0 {
        encoded.truncate(encoded.len() - (3 - data.len() % 3));
    }
    translate(&mut encoded, b"+/", b"-_");
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.urlsafe_b64decode(s)` — the inverse of [`call_urlsafe_b64encode`].
fn call_urlsafe_b64decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let UrlsafeB64DecodeArgs { s, padded } = UrlsafeB64DecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(padded, vm);
    let input = DecoderInput::new(s, vm)?.snapshot_if_translated(true, padded, vm)?;
    let padded = padded.py_bool_sync(vm)?;
    let decoded = b64_decode_with_padding(input.as_slice(vm)?, false, Some(*b"-_"), padded)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.b32encode(s)` — RFC 4648 base32.
fn call_b32encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B32EncodeArgs { s } = B32EncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    let encoded = b32_encode(s.try_as_buffer(vm)?, B32_ALPHABET, vm.heap.tracker())?;
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.b32decode(s, casefold=False, map01=None)`.
///
/// `map01` names the letter that the digit `1` maps to; `0` always maps to
/// `O`. Both translations happen before the optional case folding.
fn call_b32decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B32DecodeArgs { s, casefold, map01 } = B32DecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(casefold, vm);
    defer_drop!(map01, vm);

    let input = DecoderInput::new(s, vm)?;
    let map01 = if matches!(map01, Value::None) {
        None
    } else {
        let [digit] = decode_input(map01, vm)? else {
            return Err(ExcType::value_error("maketrans arguments must have same length"));
        };
        Some(*digit)
    };
    let input = input.snapshot_if_translated(map01.is_some(), casefold, vm)?;
    let fold = casefold.py_bool_sync(vm)?;
    let decoded = b32_decode(input.as_slice(vm)?, B32_ALPHABET, fold, map01)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.b32hexencode(s)` — base32 over the extended-hex alphabet.
fn call_b32hexencode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B32HexEncodeArgs { s } = B32HexEncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    let encoded = b32_encode(s.try_as_buffer(vm)?, B32HEX_ALPHABET, vm.heap.tracker())?;
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.b32hexdecode(s, casefold=False)` — no `map01`, since `0` and `1`
/// are themselves digits in the extended-hex alphabet.
fn call_b32hexdecode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B32HexDecodeArgs { s, casefold } = B32HexDecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(casefold, vm);

    let input = DecoderInput::new(s, vm)?;
    let fold = casefold.py_bool_sync(vm)?;
    let decoded = b32_decode(input.as_slice(vm)?, B32HEX_ALPHABET, fold, None)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.b16encode(s)` — uppercase hex.
fn call_b16encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B16EncodeArgs { s } = B16EncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    let encoded = b16_encode(s.try_as_buffer(vm)?, vm.heap.tracker())?;
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.b16decode(s, casefold=False)` — rejects lowercase hex unless
/// `casefold` is set, as CPython does.
fn call_b16decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B16DecodeArgs { s, casefold } = B16DecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    defer_drop!(casefold, vm);

    let fold = casefold.py_bool_sync(vm)?;
    let input = if fold {
        DecoderInput::new_described(s, vm, "bytes, buffer or ASCII string")?
    } else {
        DecoderInput::new(s, vm)?
    };
    let decoded = b16_decode(input.as_slice(vm)?, fold)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.encodebytes(s)` — base64 split into 76-character lines, each
/// terminated by a newline (the MIME convention).
fn call_encodebytes(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let EncodebytesArgs { s } = EncodebytesArgs::from_args(args, vm)?;
    defer_drop!(s, vm);

    let data = input_type_check(s, vm, false)?;
    // Each `MAX_BIN_SIZE` chunk becomes `MAX_LINE_SIZE` characters plus a
    // newline. The per-chunk encode only ever sees 57 bytes, so the whole
    // output has to be preflighted here.
    let capacity = data
        .len()
        .div_ceil(usize::from(MAX_BIN_SIZE))
        .saturating_mul(usize::from(MAX_LINE_SIZE) + 1);
    check_estimated_size(capacity, vm.heap.tracker())?;
    let mut encoded = Vec::with_capacity(capacity);
    for chunk in data.chunks(usize::from(MAX_BIN_SIZE)) {
        encoded.extend_from_slice(&b64_encode(chunk, vm.heap.tracker())?);
        encoded.push(b'\n');
    }
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.decodebytes(s)` — the inverse of [`call_encodebytes`]. Unlike
/// `b64decode` it takes bytes only, never a `str`.
fn call_decodebytes(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DecodebytesArgs { s } = DecodebytesArgs::from_args(args, vm)?;
    defer_drop!(s, vm);
    let decoded = b64_decode(input_type_check(s, vm, true)?, false, None)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.b85encode(b, pad=False)` — RFC 1924 base85.
///
/// `pad` keeps the characters that encode the zero-padding of a final short
/// group, so the output length is always a multiple of five.
fn call_b85encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B85EncodeArgs { b, pad } = B85EncodeArgs::from_args(args, vm)?;
    defer_drop!(b, vm);
    defer_drop!(pad, vm);

    let export = b.export_buffer(vm)?;
    defer_drop!(export, vm);
    let pad = pad.py_bool_sync(vm)?;
    let encoded = b85_encode(b.try_as_buffer(vm)?, B85_ALPHABET, pad, vm.heap.tracker())?;
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.b85decode(b)` — the inverse of [`call_b85encode`].
fn call_b85decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let B85DecodeArgs { b } = B85DecodeArgs::from_args(args, vm)?;
    defer_drop!(b, vm);

    let decoded = b85_decode(
        decode_input_described(b, vm, "bytes, buffer or ASCII string")?,
        B85_ALPHABET,
    )?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.z85encode(s)` — base85 over the shell-safe Z85 alphabet.
fn call_z85encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let Z85EncodeArgs { s } = Z85EncodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);

    let encoded = b85_encode(s.try_as_buffer(vm)?, Z85_ALPHABET, false, vm.heap.tracker())?;
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.z85decode(s)` — the inverse of [`call_z85encode`].
fn call_z85decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let Z85DecodeArgs { s } = Z85DecodeArgs::from_args(args, vm)?;
    defer_drop!(s, vm);

    let decoded = b85_decode(
        decode_input_described(s, vm, "bytes, buffer or ASCII string")?,
        Z85_ALPHABET,
    )?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// `base64.a85encode(b, *, foldspaces=False, wrapcol=0, pad=False, adobe=False)`
/// — Ascii85, the btoa/PostScript dialect of base85.
///
/// Zero folding to `z` is always on and `foldspaces` adds `y` for four spaces;
/// `adobe` frames the result in `<~`/`~>`, and `wrapcol` breaks it into lines.
fn call_a85encode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let A85EncodeArgs {
        b,
        foldspaces,
        wrapcol,
        pad,
        adobe,
    } = A85EncodeArgs::from_args(args, vm)?;
    defer_drop!(b, vm);
    defer_drop!(foldspaces, vm);
    defer_drop!(wrapcol, vm);
    defer_drop!(pad, vm);
    defer_drop!(adobe, vm);

    let export = b.export_buffer(vm)?;
    defer_drop!(export, vm);
    let fold = foldspaces.py_bool_sync(vm)?;
    let width = a85_width(wrapcol, vm)?;
    let keep_padding = pad.py_bool_sync(vm)?;
    let adobe = adobe.py_bool_sync(vm)?;
    let framing = if adobe {
        A85_ADOBE_START.len() + A85_ADOBE_END.len()
    } else {
        0
    };
    let mut encoded = a85_encode(b.try_as_buffer(vm)?, keep_padding, fold, framing, vm.heap.tracker())?;

    if adobe {
        encoded.splice(0..0, *A85_ADOBE_START);
    }
    if width != 0 {
        encoded = a85_wrap(&encoded, width.max(if adobe { 2 } else { 1 }), adobe, vm.heap.tracker())?;
    }
    if adobe {
        encoded.extend_from_slice(A85_ADOBE_END);
    }
    Ok(Bytes::allocate(encoded, vm.heap))
}

/// `base64.a85decode(b, *, foldspaces=False, adobe=False, ignorechars=b' \t\n\r\v')`
/// — the inverse of [`call_a85encode`].
///
/// `foldspaces` must be set to the same value the encoder used, since `y` is
/// otherwise not a digit at all.
fn call_a85decode(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let A85DecodeArgs {
        b,
        foldspaces,
        adobe,
        ignorechars,
    } = A85DecodeArgs::from_args(args, vm)?;
    defer_drop!(b, vm);
    defer_drop!(foldspaces, vm);
    defer_drop!(adobe, vm);
    defer_drop!(ignorechars, vm);

    let input = DecoderInput::new_described(b, vm, "bytes, buffer or ASCII string")?;
    let export = input.export(vm);
    defer_drop!(export, vm);
    let fold = foldspaces.py_bool_sync(vm)?;
    let adobe = adobe.py_bool_sync(vm)?;
    // drop-lint: allow Option::map_or std::result::Result<&[u8], exception_private::RunError> -- TODO: triage
    let ignorechars = ignorechars
        .as_ref()
        .map_or(Ok(&b" \t\n\r\x0b"[..]), |value| value.try_as_buffer(vm))?;
    let data = input.as_slice(vm)?;
    let data = &data[a85_body_range(data, adobe)?];
    let capacity = a85_decoded_size(data, fold);
    check_estimated_size(capacity, vm.heap.tracker())?;
    let decoded = a85_decode(data, fold, ignorechars, capacity)?;
    Ok(Bytes::allocate(decoded, vm.heap))
}

/// Argument shape for `b64encode(s, altchars=None)`.
///
/// Fields stay raw `Value` throughout this module: CPython's `def` binding
/// never type-checks, so the body's coercion order is what produces the
/// observable errors.
#[derive(FromArgs)]
#[from_args(name = "b64encode", style = def)]
struct B64EncodeArgs {
    s: Value,
    #[from_args(default = Value::None)]
    altchars: Value,
}

/// Argument shape for `b64decode(s, altchars=None, validate=False)`.
///
/// `validate` is a raw `Value` truth-tested in the body — CPython forwards it
/// to `binascii.a2b_base64(strict_mode=...)`, which accepts any object.
#[derive(FromArgs)]
#[from_args(name = "b64decode", style = def)]
struct B64DecodeArgs {
    s: Value,
    #[from_args(default = Value::None)]
    altchars: Value,
    #[from_args(default = Value::Bool(false))]
    validate: Value,
}

/// Argument shape for `b32decode(s, casefold=False, map01=None)` — see
/// [`B64DecodeArgs`] for why the flags are raw `Value`s.
#[derive(FromArgs)]
#[from_args(name = "b32decode", style = def)]
struct B32DecodeArgs {
    s: Value,
    #[from_args(default = Value::Bool(false))]
    casefold: Value,
    #[from_args(default = Value::None)]
    map01: Value,
}

/// Argument shape for `b32hexdecode(s, casefold=False)`.
#[derive(FromArgs)]
#[from_args(name = "b32hexdecode", style = def)]
struct B32HexDecodeArgs {
    s: Value,
    #[from_args(default = Value::Bool(false))]
    casefold: Value,
}

/// Argument shape for `b16decode(s, casefold=False)`.
#[derive(FromArgs)]
#[from_args(name = "b16decode", style = def)]
struct B16DecodeArgs {
    s: Value,
    #[from_args(default = Value::Bool(false))]
    casefold: Value,
}

/// Argument shape for `b85encode(b, pad=False)` — note the parameter is `b`,
/// not the `s` the rest of the module uses, which signature errors report.
#[derive(FromArgs)]
#[from_args(name = "b85encode", style = def)]
struct B85EncodeArgs {
    b: Value,
    #[from_args(default = Value::Bool(false))]
    pad: Value,
}

/// Argument shape for `b85decode(b)`.
#[derive(FromArgs)]
#[from_args(name = "b85decode", style = def)]
struct B85DecodeArgs {
    b: Value,
}

/// Argument shape for
/// `a85encode(b, *, foldspaces=False, wrapcol=0, pad=False, adobe=False)`.
#[derive(FromArgs)]
#[from_args(name = "a85encode", style = def)]
struct A85EncodeArgs {
    b: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    foldspaces: Value,
    #[from_args(kw_only, default = Value::Int(0))]
    wrapcol: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    pad: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    adobe: Value,
}

/// Argument shape for
/// `a85decode(b, *, foldspaces=False, adobe=False, ignorechars=b' \t\n\r\v')`.
///
#[derive(FromArgs)]
#[from_args(name = "a85decode", style = def)]
struct A85DecodeArgs {
    b: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    foldspaces: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    adobe: Value,
    #[from_args(kw_only, default)]
    ignorechars: Option<Value>,
}

/// Declares the argument struct for one of the module's `f(s)` functions.
///
/// These differ only in the name reported by signature errors
/// (`b32encode() missing 1 required positional argument: 's'`), which the
/// derive bakes in, so a shared struct cannot serve them.
macro_rules! single_arg_struct {
    ($struct_name:ident, $py_name:literal) => {
        #[derive(FromArgs)]
        #[from_args(name = $py_name, style = def)]
        struct $struct_name {
            s: Value,
        }
    };
}

single_arg_struct!(StandardB64EncodeArgs, "standard_b64encode");
single_arg_struct!(StandardB64DecodeArgs, "standard_b64decode");
#[derive(FromArgs)]
#[from_args(name = "urlsafe_b64encode", style = def)]
struct UrlsafeB64EncodeArgs {
    s: Value,
    #[from_args(kw_only, default = Value::Bool(true))]
    padded: Value,
}

#[derive(FromArgs)]
#[from_args(name = "urlsafe_b64decode", style = def)]
struct UrlsafeB64DecodeArgs {
    s: Value,
    #[from_args(kw_only, default = Value::Bool(false))]
    padded: Value,
}
single_arg_struct!(B32EncodeArgs, "b32encode");
single_arg_struct!(B32HexEncodeArgs, "b32hexencode");
single_arg_struct!(B16EncodeArgs, "b16encode");
single_arg_struct!(EncodebytesArgs, "encodebytes");
single_arg_struct!(DecodebytesArgs, "decodebytes");
single_arg_struct!(Z85EncodeArgs, "z85encode");
single_arg_struct!(Z85DecodeArgs, "z85decode");

/// Encodes bytes as standard base64 with `=` padding.
pub(super) fn b64_encode(data: &[u8], tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    b64_encode_reserving(data, 0, tracker)
}

/// [`b64_encode`], leaving room for `extra` bytes the caller will append.
///
/// The encoder fills its buffer exactly, so appending even one byte —
/// `b2a_base64`'s trailing newline — grows it, and a `Vec` grows by doubling:
/// a second copy of the output, charged as a burst the preflight never saw.
pub(super) fn b64_encode_reserving(data: &[u8], extra: usize, tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    let capacity = data.len().div_ceil(3) * 4 + extra;
    check_estimated_size(capacity, tracker)?;
    let mut out = Vec::with_capacity(capacity);
    for chunk in data.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = chunk.get(1).map_or(0, |b| usize::from(*b));
        let b2 = chunk.get(2).map_or(0, |b| usize::from(*b));
        out.push(B64_ALPHABET[b0 >> 2]);
        out.push(B64_ALPHABET[((b0 & 0x03) << 4) | (b1 >> 4)]);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[((b1 & 0x0f) << 2) | (b2 >> 6)]
        } else {
            b'='
        });
        out.push(if chunk.len() > 2 { B64_ALPHABET[b2 & 0x3f] } else { b'=' });
    }
    Ok(out)
}

/// Decodes base64, mirroring `binascii.a2b_base64`'s two modes.
///
/// Non-strict decoding skips bytes outside the alphabet, and padding only
/// *permits* a quad to end rather than stopping the scan, so
/// `b64decode(b'YQ==YQ==')` is three bytes, not two `a`s. The state machine
/// transcribes CPython's, since which error an input produces depends on
/// exactly where CPython gives up.
pub(super) fn b64_decode(data: &[u8], strict: bool, alt: Option<[u8; 2]>) -> RunResult<Vec<u8>> {
    b64_decode_with_padding(data, strict, alt, true)
}

/// Decodes complete or unpadded final Base64 groups, according to `padded`.
fn b64_decode_with_padding(data: &[u8], strict: bool, alt: Option<[u8; 2]>, padded: bool) -> RunResult<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len().div_ceil(4) * 3);
    let mut quad_pos = 0u8;
    let mut leftchar = 0u8;
    let mut pads = 0u8;
    let mut padding_started = false;
    // Whether padding has closed the quad currently in progress, which makes a
    // non-zero `quad_pos` legal at end of input.
    let mut quad_closed = false;

    for (i, &raw) in data.iter().enumerate() {
        // maketrans uses the last mapping when both alternate characters are equal.
        let byte = match alt {
            Some([_, slash]) if raw == slash => b'/',
            Some([plus, _]) if raw == plus => b'+',
            _ => raw,
        };
        if byte == b'=' {
            if strict {
                if i == 0 {
                    return Err(binascii_error("Leading padding not allowed"));
                }
                // A pad is only ever legal two or three characters into an
                // open quad. One character in, CPython reports the same
                // "1 more than a multiple of 4" error it would at end of input.
                if quad_closed || quad_pos == 0 {
                    return Err(binascii_error("Excess padding not allowed"));
                } else if quad_pos == 1 {
                    return Err(invalid_data_characters(out.len()));
                }
            }
            padding_started = true;
            // Only count pads while the quad is open: once closed, further `=`
            // bytes are inert, and counting them would overflow these `u8`s.
            if quad_pos >= 2 && !quad_closed {
                pads += 1;
                if quad_pos + pads >= 4 {
                    quad_closed = true;
                }
            }
            continue;
        }

        let Some(sextet) = b64_value(byte) else {
            if strict {
                return Err(binascii_error("Only base64 data is allowed"));
            }
            continue;
        };
        if strict {
            if quad_closed {
                return Err(binascii_error("Excess data after padding"));
            } else if padding_started {
                return Err(binascii_error("Discontinuous padding not allowed"));
            }
        }
        pads = 0;
        quad_closed = false;

        match quad_pos {
            0 => {
                quad_pos = 1;
                leftchar = sextet;
            }
            1 => {
                quad_pos = 2;
                out.push((leftchar << 2) | (sextet >> 4));
                leftchar = sextet & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push((leftchar << 4) | (sextet >> 2));
                leftchar = sextet & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((leftchar << 6) | sextet);
                leftchar = 0;
            }
        }
    }

    if quad_pos == 0 || quad_closed {
        Ok(out)
    } else if quad_pos == 1 {
        Err(invalid_data_characters(out.len()))
    } else if padded {
        Err(incorrect_padding())
    } else {
        Ok(out)
    }
}

/// The error for a quad holding a single character, which no encoder can
/// produce. The count is of decoded characters, derived from the output so far,
/// not of input bytes — junk and padding never reach it.
fn invalid_data_characters(decoded_len: usize) -> RunError {
    let data_chars = decoded_len / 3 * 4 + 1;
    binascii_error(format!(
        "Invalid base64-encoded string: number of data characters ({data_chars}) cannot be 1 more than a multiple of 4"
    ))
}

/// Maps a base64 character to its 6-bit value.
fn b64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Encodes bytes as base32 over `alphabet`, padding the final group to eight
/// characters with `=`.
fn b32_encode(data: &[u8], alphabet: &[u8; 32], tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    let capacity = data.len().div_ceil(5) * 8;
    check_estimated_size(capacity, tracker)?;
    let mut out = Vec::with_capacity(capacity);
    for chunk in data.chunks(5) {
        let mut acc: u64 = 0;
        for i in 0..5 {
            acc = (acc << 8) | u64::from(chunk.get(i).copied().unwrap_or(0));
        }
        // Characters carrying data; the remaining 8 - encoded_len are pads.
        let encoded_len = match chunk.len() {
            1 => 2,
            2 => 4,
            3 => 5,
            4 => 7,
            _ => 8,
        };
        for i in 0..8 {
            out.push(if i < encoded_len {
                let shift = 35 - i * 5;
                alphabet[usize::try_from((acc >> shift) & 0x1f).expect("5 bits fit usize")]
            } else {
                b'='
            });
        }
    }
    Ok(out)
}

/// Decodes padded RFC 4648 base32, checking characters before final padding.
fn b32_decode(data: &[u8], alphabet: &[u8; 32], casefold: bool, map01: Option<u8>) -> RunResult<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len().div_ceil(8) * 5);
    let mut values = [u8::MAX; 256];
    for (index, &digit) in alphabet.iter().enumerate() {
        values[usize::from(digit)] = u8::try_from(index).expect("base32 digit fits u8");
    }
    let mut pads = 0_usize;
    let mut digits = 0_usize;
    let mut bits = 0;
    let mut acc: u16 = 0;
    for &byte in data {
        let byte = match (byte, map01) {
            (b'0', Some(_)) => b'O',
            (b'1', Some(one)) => one,
            _ => byte,
        };
        if byte == b'=' {
            let partial = digits % 8;
            if matches!(partial, 1 | 3 | 6) {
                break;
            }
            if partial == 0 || partial + pads == 8 {
                return Err(binascii_error(if digits == 0 {
                    "Leading padding not allowed"
                } else {
                    "Excess padding not allowed"
                }));
            }
            pads += 1;
        } else {
            let digit = if casefold { byte.to_ascii_uppercase() } else { byte };
            let value = values[usize::from(digit)];
            if value == u8::MAX {
                return Err(binascii_error("Only base32 data is allowed"));
            }
            if pads != 0 {
                return Err(binascii_error(if digits % 8 + pads == 8 {
                    "Excess data after padding"
                } else {
                    "Discontinuous padding not allowed"
                }));
            }
            digits += 1;
            bits += 5;
            acc = (acc << 5) | u16::from(value);
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits).to_le_bytes()[0]);
            }
        }
    }
    if matches!(digits % 8, 1 | 3 | 6) {
        Err(binascii_error(format!(
            "Invalid base32-encoded string: number of data characters ({digits}) cannot be 1, 3, or 6 more than a multiple of 8"
        )))
    } else if !(digits + pads).is_multiple_of(8) {
        Err(incorrect_padding())
    } else {
        Ok(out)
    }
}

/// Encodes bytes as uppercase hex (`b16encode`).
fn b16_encode(data: &[u8], tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let capacity = data.len() * 2;
    check_estimated_size(capacity, tracker)?;
    let mut out = Vec::with_capacity(capacity);
    for byte in data {
        out.push(HEX[usize::from(byte >> 4)]);
        out.push(HEX[usize::from(byte & 0x0f)]);
    }
    Ok(out)
}

/// Strict Base16 rejects lowercase hex before passing the data to `unhexlify`.
fn b16_decode(data: &[u8], casefold: bool) -> RunResult<Vec<u8>> {
    if !casefold && data.iter().any(|byte| matches!(byte, b'a'..=b'f')) {
        return Err(binascii_error("Non-base16 digit found"));
    }
    hex_decode(data)
}

/// Encodes bytes as base85 over `alphabet`, five characters per four bytes.
///
/// A short final group is zero-padded to four bytes; unless `pad` is set, the
/// characters those padding bytes produced are dropped again, so the output
/// length tracks the input's.
fn b85_encode(data: &[u8], alphabet: &[u8; 85], pad: bool, tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    let padding = (4 - data.len() % 4) % 4;
    let capacity = data.len().div_ceil(4) * 5;
    check_estimated_size(capacity, tracker)?;
    let mut out = Vec::with_capacity(capacity);

    for chunk in data.chunks(4) {
        let mut word: u32 = 0;
        for i in 0..4 {
            word = (word << 8) | u32::from(chunk.get(i).copied().unwrap_or(0));
        }
        // Five base-85 digits, most significant first.
        let mut digits = [0u8; 5];
        for slot in digits.iter_mut().rev() {
            *slot = alphabet[usize::try_from(word % 85).expect("remainder below 85")];
            word /= 85;
        }
        out.extend_from_slice(&digits);
    }

    if !pad {
        out.truncate(out.len() - padding);
    }
    Ok(out)
}

/// Decodes base85 over `alphabet` and rejects a one-character final group.
fn b85_decode(data: &[u8], alphabet: &[u8; 85]) -> RunResult<Vec<u8>> {
    let table = base85_table(alphabet);
    let padding = (5 - data.len() % 5) % 5;
    let mut out = Vec::with_capacity(data.len().div_ceil(5) * 4);

    for (chunk_index, chunk) in data.chunks(5).enumerate() {
        let start = chunk_index * 5;
        let mut acc: u64 = 0;
        for offset in 0..5 {
            // Positions past the end are the virtual padding: the top digit.
            let value = match chunk.get(offset) {
                Some(byte) => table[usize::from(*byte)]
                    .ok_or_else(|| binascii_error(format!("bad Base85 character at position {}", start + offset)))?,
                None => 84,
            };
            acc = acc * 85 + u64::from(value);
        }
        let word = u32::try_from(acc)
            .map_err(|_| binascii_error(format!("Base85 overflow in hunk starting at byte {start}")))?;
        if chunk.len() == 1 {
            return Err(binascii_error("Incomplete Base85 group"));
        }
        out.extend_from_slice(&word.to_be_bytes());
    }

    out.truncate(out.len() - padding);
    Ok(out)
}

/// Reverse lookup for a base85 alphabet: index by byte, `None` outside it.
fn base85_table(alphabet: &[u8; 85]) -> [Option<u8>; 256] {
    let mut table = [None; 256];
    for (value, byte) in alphabet.iter().enumerate() {
        table[usize::from(*byte)] = Some(u8::try_from(value).expect("index bounded by alphabet length"));
    }
    table
}

/// Encodes bytes as Ascii85, five digits per four-byte word.
///
/// An all-zero word folds to `z` and, with `foldspaces`, four spaces fold to
/// `y`. A short final group is zero-padded to a full word and the digits that
/// padding produced are dropped again unless `pad` is set.
///
/// `extra` reserves the Adobe framing the caller splices onto both ends, which
/// would otherwise double a buffer this fills to the byte.
fn a85_encode(data: &[u8], pad: bool, foldspaces: bool, extra: usize, tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    let padding = (4 - data.len() % 4) % 4;
    let capacity = data.len().div_ceil(4) * 5 + extra;
    check_estimated_size(capacity, tracker)?;
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    // Where the final word's digits start, so the padding trim below can
    // rewrite them the way CPython rewrites `chunks[-1]`.
    let mut last_start = 0;

    for chunk in data.chunks(4) {
        last_start = out.len();
        let mut word: u32 = 0;
        for i in 0..4 {
            word = (word << 8) | u32::from(chunk.get(i).copied().unwrap_or(0));
        }
        if word == 0 {
            out.push(b'z');
        } else if foldspaces && word == 0x2020_2020 {
            out.push(b'y');
        } else {
            // Five base-85 digits, most significant first.
            let mut digits = [0u8; 5];
            for slot in digits.iter_mut().rev() {
                *slot = A85_FIRST_DIGIT + u8::try_from(word % 85).expect("remainder below 85");
                word /= 85;
            }
            out.extend_from_slice(&digits);
        }
    }

    if padding != 0 && !pad {
        // Padding cannot make a word four spaces, but it can make one zero —
        // and a folded `z` has no digits to trim, so it is expanded first.
        if out[last_start..] == *b"z" {
            out.truncate(last_start);
            out.extend_from_slice(&[A85_FIRST_DIGIT; 5]);
        }
        out.truncate(out.len() - padding);
    }
    Ok(out)
}

/// Breaks encoded output into lines of at most `width` characters.
///
/// With the Adobe framing an extra newline is added when `~>` would not fit on
/// the last line, so no line ever exceeds `width`.
fn a85_wrap(result: &[u8], width: usize, adobe: bool, tracker: &ResourceTracker) -> RunResult<Vec<u8>> {
    // The closing marker is appended to what this returns, so it is reserved
    // here alongside the newlines rather than growing the buffer afterwards.
    let closing = if adobe { A85_ADOBE_END.len() } else { 0 };
    let capacity = result.len() + result.len() / width + 1 + closing;
    check_estimated_size(capacity, tracker)?;
    let mut out = Vec::with_capacity(capacity);
    let mut last_len = 0;
    for (index, line) in result.chunks(width).enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
        last_len = line.len();
    }
    if adobe && last_len + A85_ADOBE_END.len() > width {
        out.push(b'\n');
    }
    Ok(out)
}

/// Converts `wrapcol` to a nonnegative line length.
fn a85_width(wrapcol: &Value, vm: &mut VM<'_>) -> RunResult<usize> {
    let width = wrapcol.py_index_sync(vm)?;
    defer_drop!(width, vm);
    match width {
        Value::Bool(width) => Ok(usize::from(*width)),
        Value::Int(width) if *width < 0 => Err(ExcType::value_error_negative_int()),
        Value::Int(width) => usize::try_from(*width).map_err(|_| ExcType::overflow_c_size_t()),
        _ => {
            let width = width.as_long_int(vm).expect("py_index returned an integer");
            if width.is_negative() {
                Err(ExcType::value_error_negative_int())
            } else {
                width.to_usize().ok_or_else(ExcType::overflow_c_size_t)
            }
        }
    }
}

/// Strips the `<~` / `~>` framing when `adobe` is set, leaving the digits.
///
/// Only the terminator is required; PDF streams may omit the opening marker.
fn a85_body_range(data: &[u8], adobe: bool) -> RunResult<Range<usize>> {
    if !adobe {
        Ok(0..data.len())
    } else if data.ends_with(A85_ADOBE_END) {
        let end = data.len() - A85_ADOBE_END.len();
        let start = if data[..end].starts_with(A85_ADOBE_START) {
            A85_ADOBE_START.len()
        } else {
            0
        };
        Ok(start..end)
    } else {
        Err(binascii_error("Ascii85 encoded byte sequences must end with b'~>'"))
    }
}

/// Decodes Ascii85, transcribing CPython's byte-at-a-time loop.
///
/// A partial group is extended with `u` and trimmed to the bytes it carries.
///
/// Alone among the decoders this can outgrow its input, so its buffer is sized
/// by [`a85_decoded_size`] rather than from the input's length.
fn a85_decode(data: &[u8], foldspaces: bool, ignorechars: &[u8], capacity: usize) -> RunResult<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    let mut acc: u64 = 0;
    let mut digits = 0u8;
    let mut ignored = [false; 256];
    for &byte in ignorechars {
        ignored[usize::from(byte)] = true;
    }

    for &byte in data {
        if (A85_FIRST_DIGIT..=A85_LAST_DIGIT).contains(&byte) {
            acc = acc * 85 + u64::from(byte - A85_FIRST_DIGIT);
            digits += 1;
            if digits == 5 {
                // Five digits reach 85**5 - 1, half again as much as a word holds.
                let word = u32::try_from(acc).map_err(|_| binascii_error("Ascii85 overflow"))?;
                out.extend_from_slice(&word.to_be_bytes());
                acc = 0;
                digits = 0;
            }
        } else if byte == b'z' {
            // The short forms stand for a whole word, so they cannot appear
            // part-way through one.
            if digits != 0 {
                return Err(binascii_error("'z' inside Ascii85 5-tuple"));
            }
            out.extend_from_slice(&[0; 4]);
        } else if foldspaces && byte == b'y' {
            if digits != 0 {
                return Err(binascii_error("'y' inside Ascii85 5-tuple"));
            }
            out.extend_from_slice(b"    ");
        } else if !ignored[usize::from(byte)] {
            return Err(binascii_error(format!("Non-Ascii85 digit found: {}", char::from(byte))));
        }
    }

    if digits == 1 {
        return Err(binascii_error("Incomplete Ascii85 group"));
    }
    if digits > 1 {
        for _ in digits..5 {
            acc = acc * 85 + 84;
        }
        let word = u32::try_from(acc).map_err(|_| binascii_error("Ascii85 overflow"))?;
        out.extend_from_slice(&word.to_be_bytes()[..usize::from(digits - 1)]);
    }
    Ok(out)
}

/// Upper bound on the bytes written by [`a85_decode`].
///
/// The input's length is no guide: five ordinary digits decode to four bytes,
/// but `z` (and `y` when folding) stands for a whole four-byte word, so a
/// buffer of them quadruples. Exact for an input that decodes, and an upper
/// bound for one that fails part-way.
fn a85_decoded_size(data: &[u8], foldspaces: bool) -> usize {
    // Two plain counts rather than one if/else chain, so each vectorises.
    let digits = data
        .iter()
        .filter(|byte| (A85_FIRST_DIGIT..=A85_LAST_DIGIT).contains(*byte))
        .count();
    let words = data
        .iter()
        .filter(|byte| **byte == b'z' || (foldspaces && **byte == b'y'))
        .count();
    // The decode appends four digits of its own, so a partial group is flushed
    // as a whole one. Saturating so a 32-bit target reports a rejectable size.
    digits.div_ceil(5).saturating_add(words).saturating_mul(4)
}

/// Rewrites `data` in place, mapping each byte of `from` to the byte at the
/// same index of `to` — CPython's `bytes.translate(bytes.maketrans(...))`.
///
/// Later entries win, matching `maketrans` when `from` repeats a byte.
fn translate(data: &mut [u8], from: &[u8], to: &[u8]) {
    let mut table: [u8; 256] = [0; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = u8::try_from(i).expect("index bounded by table length");
    }
    for (src, dst) in from.iter().zip(to) {
        table[usize::from(*src)] = *dst;
    }
    for byte in data {
        *byte = table[usize::from(*byte)];
    }
}

/// Keeps the input available across conversions that can call Python.
pub(super) enum DecoderInput<'h> {
    Bytes(PyBytes<'h>),
    Mutable(HeapObjectRead<'h, ByteArray>),
    View(HeapObjectRead<'h, MemoryView>),
    Copied(Vec<u8>),
    Ascii(PyStr<'h>),
}

impl<'h> DecoderInput<'h> {
    fn new(value: &Value, vm: &VM<'h>) -> RunResult<Self> {
        // base64._bytes_from_decode_data copies a view before any flag callbacks.
        if let Some(view) = value.get_as::<MemoryView>(vm.heap) {
            return Ok(Self::Copied(view.to_vec(vm)?));
        }
        Self::new_described(value, vm, DECODE_INPUT_TYPES)
    }

    pub(super) fn new_described(value: &Value, vm: &VM<'h>, expected: &str) -> RunResult<Self> {
        match value.py_value(vm) {
            PyValue::Bytes(bytes) => Ok(Self::Bytes(bytes)),
            PyValue::ByteArray(bytes) => Ok(Self::Mutable(bytes)),
            PyValue::MemoryView(view) => {
                view.get(vm.heap)
                    .contiguous(vm)
                    .map_err(|_| decode_type_error(value, vm, expected))?;
                Ok(Self::View(view))
            }
            PyValue::Str(text) => {
                ascii_bytes(text.as_str(vm))?;
                Ok(Self::Ascii(text))
            }
            _ => Err(decode_type_error(value, vm, expected)),
        }
    }

    /// Direct binascii calls keep the input exported while converting flags.
    pub(super) fn export(&self, vm: &mut VM<'h>) -> Option<BufferExport<'h>> {
        match self {
            Self::Mutable(bytes) => export_buffer(bytes.id(), vm),
            Self::View(view) => export_buffer(view.id(), vm),
            _ => None,
        }
    }

    /// CPython translates before testing the flag. Only a callback can change the input in between.
    fn snapshot_if_translated(self, translated: bool, flag: &Value, vm: &VM<'h>) -> RunResult<Self> {
        if translated
            && !matches!(flag, Value::Bool(_))
            && let Self::Mutable(bytes) = self
        {
            Ok(Self::Copied(copy_buffer(bytes.get(vm.heap).as_slice(), vm.heap)?))
        } else {
            Ok(self)
        }
    }

    pub(super) fn as_slice<'a>(&'a self, vm: &'a VM<'h>) -> RunResult<&'a [u8]> {
        Ok(match self {
            Self::Bytes(bytes) => bytes.as_slice(vm),
            Self::Mutable(bytes) => bytes.get(vm.heap).as_slice(),
            Self::View(view) => view.get(vm.heap).contiguous(vm)?,
            Self::Copied(bytes) => bytes,
            Self::Ascii(text) => text.as_str(vm).as_bytes(),
        })
    }
}

const DECODE_INPUT_TYPES: &str = "a bytes-like object or ASCII string";

/// Borrows the bytes of a decoder input — CPython's `_bytes_from_decode_data`.
///
/// Decoders additionally accept `str`, provided it is pure ASCII.
pub(super) fn decode_input<'a>(value: &'a Value, vm: &'a VM<'_>) -> RunResult<&'a [u8]> {
    decode_input_described(value, vm, DECODE_INPUT_TYPES)
}

/// The same coercion with `expected` naming the accepted types, which
/// `binascii`'s own functions word differently from `base64`'s.
pub(super) fn decode_input_described<'a>(value: &'a Value, vm: &'a VM<'_>, expected: &str) -> RunResult<&'a [u8]> {
    if let Some(text) = value.as_str(vm) {
        ascii_bytes(text)
    } else {
        value
            .contiguous_buffer(vm)
            .ok()
            .flatten()
            .ok_or_else(|| decode_type_error(value, vm, expected))
    }
}

fn ascii_bytes(text: &str) -> RunResult<&[u8]> {
    if text.is_ascii() {
        Ok(text.as_bytes())
    } else {
        Err(SimpleException::new_msg(
            ExcType::ValueError,
            "string argument should contain only ASCII characters",
        )
        .into())
    }
}

fn decode_type_error(value: &Value, vm: &VM<'_>, expected: &str) -> RunError {
    ExcType::type_error(format!(
        "argument should be {expected}, not '{}'",
        value.py_type_name(vm)
    ))
}

/// Borrows the bytes of an `encodebytes` / `decodebytes` argument.
///
/// These two go through `base64._input_type_check`, whose message differs from
/// both other paths.
fn input_type_check<'a>(value: &Value, vm: &'a VM<'_>, decode: bool) -> RunResult<&'a [u8]> {
    if let Some(view) = value.get_as::<MemoryView>(vm.heap) {
        view.check_live()?;
        let format = view.format_name();
        if !matches!(format.as_str(), "B" | "b" | "c") {
            return Err(ExcType::type_error(format!(
                "expected single byte elements, not '{format}' from memoryview"
            )));
        }
        if view.ndim() != 1 {
            return Err(ExcType::type_error(format!(
                "expected 1-D data, not {}-D data from memoryview",
                view.ndim()
            )));
        }
        return if decode {
            view.contiguous(vm)
                .map_err(|_| decode_type_error(value, vm, "bytes, buffer or ASCII string"))
        } else {
            Ok(view.contiguous(vm)?)
        };
    }
    value
        .as_buffer(vm)
        .ok_or_else(|| ExcType::type_error(format!("expected bytes-like object, not {}", value.py_type_name(vm))))
}

/// Checks the length of the encoder's alternate alphabet before it checks the type.
fn check_altchars_len(value: &Value, vm: &mut VM<'_>) -> RunResult<()> {
    if value.py_len_sync(vm)? == 2 {
        Ok(())
    } else {
        let repr = value.py_repr(vm)?;
        defer_drop!(repr, vm);
        let repr = repr.as_str(vm).expect("py_repr returns str");
        Err(ExcType::value_error(format!("invalid altchars: {repr}")))
    }
}

/// `binascii.Error("Incorrect padding")` — shared by the base64 and base32
/// padding checks.
fn incorrect_padding() -> RunError {
    binascii_error("Incorrect padding")
}

/// Builds a `binascii.Error`, the `ValueError` subclass every codec failure uses.
pub(super) fn binascii_error(message: impl Into<String>) -> RunError {
    SimpleException::new_msg(ExcType::BinasciiError, message.into()).into()
}
