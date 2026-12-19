//! `TextEncoder` and `TextDecoder`: UTF-8 encoding, and decoding from UTF-8,
//! UTF-16LE and windows-1252 (the encodings Node's labels name).

use std::str;

use crate::{
    builtins::{
        NativeFn, arg, install_constructor, install_function, install_getter, install_tag, raw_object, received,
    },
    error::{RunResult, Throw},
    heap::{ElementKind, HeapId, ObjectClass, PropertyKey, TextEncoding},
    string::JsString,
    value::JsValue,
    vm::Vm,
};

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let object_prototype = vm.session.realm.object_prototype;
    let encoder_prototype = raw_object(vm, Some(object_prototype));
    vm.session.realm.text_encoder_prototype = encoder_prototype;
    install_getter(vm, encoder_prototype, "encoding", NativeFn::TextEncoderProtoEncoding);
    install_function(vm, encoder_prototype, NativeFn::TextEncoderProtoEncode);
    install_function(vm, encoder_prototype, NativeFn::TextEncoderProtoEncodeInto);
    install_tag(vm, encoder_prototype, "TextEncoder");
    install_constructor(vm, global, NativeFn::TextEncoder, encoder_prototype);
    let decoder_prototype = raw_object(vm, Some(object_prototype));
    vm.session.realm.text_decoder_prototype = decoder_prototype;
    install_function(vm, decoder_prototype, NativeFn::TextDecoderProtoDecode);
    install_getter(vm, decoder_prototype, "encoding", NativeFn::TextDecoderProtoEncoding);
    install_getter(vm, decoder_prototype, "fatal", NativeFn::TextDecoderProtoFatal);
    install_getter(vm, decoder_prototype, "ignoreBOM", NativeFn::TextDecoderProtoIgnoreBom);
    install_tag(vm, decoder_prototype, "TextDecoder");
    install_constructor(vm, global, NativeFn::TextDecoder, decoder_prototype);
}

impl TextEncoding {
    /// The encoding a WHATWG label names, `None` for one Node does not support.
    fn from_label(label: &str) -> Option<Self> {
        let label = label
            .trim_matches(|c: char| c.is_ascii_whitespace())
            .to_ascii_lowercase();
        Some(match label.as_str() {
            "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8" | "x-unicode20utf8" => {
                Self::Utf8
            }
            "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16" | "utf-16le" => {
                Self::Utf16Le
            }
            "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819" | "iso-8859-1"
            | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1" | "iso_8859-1:1987" | "l1" | "latin1"
            | "us-ascii" | "windows-1252" | "x-cp1252" => Self::Windows1252,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Windows1252 => "windows-1252",
        }
    }
}

/// The code points windows-1252 puts at `0x80..=0x9F` (C1 controls elsewhere in latin-1).
const WINDOWS_1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D,
    0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
    0x0153, 0x009D, 0x017E, 0x0178,
];

fn class_without_new(vm: &mut Vm<'_>, name: &str) -> Throw {
    vm.type_error(&format!("Class constructor {name} cannot be invoked without 'new'"))
}

// === TextEncoder ===

pub(super) fn text_encoder(vm: &mut Vm<'_>, _: &JsValue, _: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        return Err(class_without_new(vm, "TextEncoder"));
    }
    let proto = vm.session.realm.text_encoder_prototype;
    Ok(JsValue::Ref(vm.new_class_object(proto, ObjectClass::TextEncoder)))
}

pub(super) fn encoder_encoding(vm: &mut Vm<'_>, _: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    Ok(vm.atom_value("utf-8"))
}

/// The UTF-8 bytes of a string, lone surrogates becoming U+FFFD.
fn utf8(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<Vec<u8>> {
    let text = match value {
        JsValue::Undefined => JsString::empty(),
        other => vm.coerce_string(other)?,
    };
    vm.tracker().check_allocation(text.len() * 3)?;
    Ok(text.to_string_lossy().into_bytes())
}

pub(super) fn encode(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let bytes = utf8(vm, arg(args, 0))?;
    Ok(vm.new_typed_array(ElementKind::Uint8, bytes))
}

/// `encodeInto(source, destination)`: writes the whole characters that fit and
/// returns `{ read, written }` (`read` in UTF-16 units).
pub(super) fn encode_into(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let text = vm.coerce_string(arg(args, 0))?;
    let view = match arg(args, 1) {
        JsValue::Ref(id) => vm.typed_view(*id).filter(|view| view.kind == ElementKind::Uint8),
        _ => None,
    };
    let Some(view) = view else {
        let received = received(vm, arg(args, 1))?;
        return Err(vm.type_error(&format!(
            "The \"dest\" argument must be an instance of Uint8Array. Received {received}"
        )));
    };
    let (mut read, mut written) = (0usize, 0usize);
    for decoded in char::decode_utf16(text.units()) {
        let units = decoded.as_ref().map_or(1, |c| c.len_utf16());
        let c = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut buffer = [0; 4];
        let encoded = c.encode_utf8(&mut buffer).as_bytes();
        if written + encoded.len() > view.length {
            break;
        }
        for byte in encoded {
            vm.typed_set(&view, written, f64::from(*byte));
            written += 1;
        }
        read += units;
    }
    let result = vm.new_object();
    let read_key = vm.session.interns.intern_str("read");
    let written_key = vm.session.interns.intern_str("written");
    vm.set(&result, PropertyKey::Atom(read_key), JsValue::Number(read as f64))?;
    vm.set(&result, PropertyKey::Atom(written_key), JsValue::Number(written as f64))?;
    Ok(result)
}

// === TextDecoder ===

pub(super) fn text_decoder(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        return Err(class_without_new(vm, "TextDecoder"));
    }
    let encoding = match arg(args, 0) {
        JsValue::Undefined => TextEncoding::Utf8,
        label => {
            let label = vm.coerce_string(label)?.to_string_lossy();
            match TextEncoding::from_label(&label) {
                Some(encoding) => encoding,
                None => return Err(vm.range_error(&format!("The \"{label}\" encoding is not supported"))),
            }
        }
    };
    let options = arg(args, 1);
    let (fatal, ignore_bom) = if options.is_nullish() {
        (false, false)
    } else {
        let fatal_key = vm.session.interns.intern_str("fatal");
        let ignore_key = vm.session.interns.intern_str("ignoreBOM");
        let fatal = vm.get(options, PropertyKey::Atom(fatal_key))?;
        let ignore_bom = vm.get(options, PropertyKey::Atom(ignore_key))?;
        let flags = (vm.to_boolean(&fatal), vm.to_boolean(&ignore_bom));
        fatal.drop_with(&mut vm.session.heap);
        ignore_bom.drop_with(&mut vm.session.heap);
        flags
    };
    let proto = vm.session.realm.text_decoder_prototype;
    let class = ObjectClass::TextDecoder {
        encoding,
        fatal,
        ignore_bom,
    };
    Ok(JsValue::Ref(vm.new_class_object(proto, class)))
}

/// The decoder a method was called on.
fn this_decoder(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<(TextEncoding, bool, bool)> {
    if let JsValue::Ref(id) = this
        && let Some(ObjectClass::TextDecoder {
            encoding,
            fatal,
            ignore_bom,
        }) = vm.object(*id).map(|o| &o.class)
    {
        return Ok((*encoding, *fatal, *ignore_bom));
    }
    let shown = vm.inspect_short(this)?;
    Err(vm.type_error(&format!(
        "Method TextDecoder.prototype.{method} called on incompatible receiver {shown}"
    )))
}

pub(super) fn decoder_encoding(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (encoding, ..) = this_decoder(vm, this, "encoding")?;
    Ok(vm.atom_value(encoding.name()))
}

pub(super) fn decoder_fatal(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, fatal, _) = this_decoder(vm, this, "fatal")?;
    Ok(JsValue::Bool(fatal))
}

pub(super) fn decoder_ignore_bom(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (.., ignore_bom) = this_decoder(vm, this, "ignoreBOM")?;
    Ok(JsValue::Bool(ignore_bom))
}

/// The bytes of an `ArrayBuffer` or any typed array.
fn source_bytes(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<Vec<u8>> {
    match value {
        JsValue::Undefined => return Ok(Vec::new()),
        JsValue::Ref(id) => {
            if let Some(view) = vm.typed_view(*id) {
                return Ok(vm.typed_bytes(&view));
            }
            if let Some(ObjectClass::ArrayBuffer(_)) = vm.object(*id).map(|o| &o.class) {
                return Ok(vm.buffer_bytes(*id).to_vec());
            }
        }
        _ => {}
    }
    Err(vm
        .type_error("The \"list\" argument must be an instance of SharedArrayBuffer, ArrayBuffer or ArrayBufferView."))
}

/// `decode(input)`: the text of the bytes, invalid sequences becoming U+FFFD
/// (or a `TypeError` when `fatal`). Streaming (`{ stream: true }`) is not kept.
pub(super) fn decode(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (encoding, fatal, ignore_bom) = this_decoder(vm, this, "decode")?;
    let bytes = source_bytes(vm, arg(args, 0))?;
    vm.tracker().check_allocation(bytes.len() * 2)?;
    let units: Option<Vec<u16>> = match encoding {
        TextEncoding::Utf8 => {
            let body = if !ignore_bom && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                &bytes[3..]
            } else {
                &bytes[..]
            };
            match str::from_utf8(body) {
                Ok(text) => Some(text.encode_utf16().collect()),
                Err(_) if fatal => None,
                Err(_) => Some(String::from_utf8_lossy(body).encode_utf16().collect()),
            }
        }
        TextEncoding::Utf16Le => {
            let body = if !ignore_bom && bytes.starts_with(&[0xFF, 0xFE]) {
                &bytes[2..]
            } else {
                &bytes[..]
            };
            let pairs = body.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair));
            let trailing = body.len() % 2 == 1;
            let mut units = Vec::with_capacity(body.len() / 2 + 1);
            let mut invalid = trailing;
            for decoded in char::decode_utf16(pairs) {
                let c = decoded.unwrap_or_else(|_| {
                    invalid = true;
                    char::REPLACEMENT_CHARACTER
                });
                let mut buffer = [0; 2];
                units.extend_from_slice(c.encode_utf16(&mut buffer));
            }
            if trailing {
                units.push(0xFFFD);
            }
            (!(fatal && invalid)).then_some(units)
        }
        TextEncoding::Windows1252 => Some(
            bytes
                .iter()
                .map(|byte| match byte {
                    0x80..=0x9F => WINDOWS_1252_HIGH[usize::from(byte - 0x80)],
                    _ => u16::from(*byte),
                })
                .collect(),
        ),
    };
    match units {
        Some(units) => vm.alloc_string(JsString::from_units(&units)),
        None => Err(vm.type_error(&format!(
            "The encoded data was not valid for encoding {}",
            encoding.name()
        ))),
    }
}

/// Node's own rendering of the two classes in `console.log`.
pub(crate) fn inspect_entries(class: &ObjectClass) -> Option<(&'static str, Vec<String>)> {
    match class {
        ObjectClass::TextEncoder => Some(("", vec!["encoding: 'utf-8'".to_owned()])),
        ObjectClass::TextDecoder {
            encoding,
            fatal,
            ignore_bom,
        } => Some((
            "TextDecoder",
            vec![
                format!("encoding: '{}'", encoding.name()),
                format!("fatal: {fatal}"),
                format!("ignoreBOM: {ignore_bom}"),
            ],
        )),
        _ => None,
    }
}
