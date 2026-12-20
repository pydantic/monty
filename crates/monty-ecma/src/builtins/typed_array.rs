//! `ArrayBuffer` and the typed arrays: byte storage and the views that read
//! and write it as numbers of one element type.
//!
//! A buffer is an object holding its bytes; a typed array is a view (element
//! kind, owned buffer reference, byte offset, length). Views share their
//! buffer, so writes through one are seen by every other. Buffers neither
//! resize nor detach. Indexed access is wired into `vm/property.rs`.

use crate::{
    builtins::{
        NativeFn, arg, array, install_constructor, install_function, install_getter, install_tag, install_value,
        integer_arg, raw_object, relative_index, require_callable,
    },
    error::RunResult,
    heap::{
        ByteBuffer, ElementKind, FunctionObject, HeapId, IterKind, ObjectClass, PropFlags, PropertyKey, TypedArrayView,
    },
    intern::{StaticAtom, WellKnownSymbol},
    string::JsString,
    value::JsValue,
    vm::{
        Vm,
        number::{to_int32, to_uint32, to_usize},
    },
};

/// Every element kind, in the order of `Realm::typed_array_prototypes`.
pub(crate) const KINDS: [ElementKind; 9] = [
    ElementKind::Int8,
    ElementKind::Uint8,
    ElementKind::Uint8Clamped,
    ElementKind::Int16,
    ElementKind::Uint16,
    ElementKind::Int32,
    ElementKind::Uint32,
    ElementKind::Float32,
    ElementKind::Float64,
];

impl ElementKind {
    /// Bytes per element.
    pub fn size(self) -> usize {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 1,
            Self::Int16 | Self::Uint16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Float64 => 8,
        }
    }

    /// The constructor's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
        }
    }

    pub(crate) fn index(self) -> usize {
        KINDS.iter().position(|kind| *kind == self).expect("listed kind")
    }

    fn native(self) -> NativeFn {
        match self {
            Self::Int8 => NativeFn::Int8Array,
            Self::Uint8 => NativeFn::Uint8Array,
            Self::Uint8Clamped => NativeFn::Uint8ClampedArray,
            Self::Int16 => NativeFn::Int16Array,
            Self::Uint16 => NativeFn::Uint16Array,
            Self::Int32 => NativeFn::Int32Array,
            Self::Uint32 => NativeFn::Uint32Array,
            Self::Float32 => NativeFn::Float32Array,
            Self::Float64 => NativeFn::Float64Array,
        }
    }

    /// Decodes one little-endian element.
    pub fn read(self, bytes: &[u8]) -> f64 {
        match self {
            Self::Int8 => f64::from(i8::from_le_bytes([bytes[0]])),
            Self::Uint8 | Self::Uint8Clamped => f64::from(bytes[0]),
            Self::Int16 => f64::from(i16::from_le_bytes([bytes[0], bytes[1]])),
            Self::Uint16 => f64::from(u16::from_le_bytes([bytes[0], bytes[1]])),
            Self::Int32 => f64::from(i32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"))),
            Self::Uint32 => f64::from(u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"))),
            Self::Float32 => f64::from(f32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"))),
            Self::Float64 => f64::from_le_bytes(bytes[..8].try_into().expect("8 bytes")),
        }
    }

    /// Encodes a number with the kind's conversion (wrapping, clamping or rounding).
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the wrapping conversions are the point"
    )]
    pub fn write(self, value: f64, out: &mut [u8]) {
        match self {
            Self::Int8 => out[0] = to_int32(value) as u8,
            Self::Uint8 => out[0] = to_uint32(value) as u8,
            Self::Uint8Clamped => {
                out[0] = if value.is_nan() {
                    0
                } else {
                    value.clamp(0.0, 255.0).round_ties_even() as u8
                };
            }
            Self::Int16 => out[..2].copy_from_slice(&(to_int32(value) as i16).to_le_bytes()),
            Self::Uint16 => out[..2].copy_from_slice(&(to_uint32(value) as u16).to_le_bytes()),
            Self::Int32 => out[..4].copy_from_slice(&to_int32(value).to_le_bytes()),
            Self::Uint32 => out[..4].copy_from_slice(&to_uint32(value).to_le_bytes()),
            Self::Float32 => out[..4].copy_from_slice(&(value as f32).to_le_bytes()),
            Self::Float64 => out[..8].copy_from_slice(&value.to_le_bytes()),
        }
    }
}

pub(super) fn install(vm: &mut Vm<'_>, global: HeapId) {
    let object_prototype = vm.session.realm.object_prototype;
    // ArrayBuffer
    let buffer_prototype = raw_object(vm, Some(object_prototype));
    vm.session.realm.array_buffer_prototype = buffer_prototype;
    install_getter(vm, buffer_prototype, "byteLength", NativeFn::ArrayBufferProtoByteLength);
    install_function(vm, buffer_prototype, NativeFn::ArrayBufferProtoSlice);
    install_tag(vm, buffer_prototype, "ArrayBuffer");
    let buffer = install_constructor(vm, global, NativeFn::ArrayBuffer, buffer_prototype);
    install_function(vm, buffer, NativeFn::ArrayBufferIsView);
    // %TypedArray%.prototype, shared by every kind
    let shared = raw_object(vm, Some(object_prototype));
    vm.session.realm.typed_array_prototype = shared;
    for (name, native) in [
        ("length", NativeFn::TypedArrayProtoLength),
        ("byteLength", NativeFn::TypedArrayProtoByteLength),
        ("byteOffset", NativeFn::TypedArrayProtoByteOffset),
        ("buffer", NativeFn::TypedArrayProtoBuffer),
    ] {
        install_getter(vm, shared, name, native);
    }
    for native in [
        NativeFn::TypedArrayProtoAt,
        NativeFn::TypedArrayProtoCopyWithin,
        NativeFn::TypedArrayProtoEntries,
        NativeFn::TypedArrayProtoEvery,
        NativeFn::TypedArrayProtoFill,
        NativeFn::TypedArrayProtoFilter,
        NativeFn::TypedArrayProtoFind,
        NativeFn::TypedArrayProtoFindIndex,
        NativeFn::TypedArrayProtoForEach,
        NativeFn::TypedArrayProtoIncludes,
        NativeFn::TypedArrayProtoIndexOf,
        NativeFn::TypedArrayProtoJoin,
        NativeFn::TypedArrayProtoKeys,
        NativeFn::TypedArrayProtoLastIndexOf,
        NativeFn::TypedArrayProtoMap,
        NativeFn::TypedArrayProtoReduce,
        NativeFn::TypedArrayProtoReverse,
        NativeFn::TypedArrayProtoSet,
        NativeFn::TypedArrayProtoSlice,
        NativeFn::TypedArrayProtoSome,
        NativeFn::TypedArrayProtoSort,
        NativeFn::TypedArrayProtoSubarray,
        NativeFn::TypedArrayProtoToString,
    ] {
        install_function(vm, shared, native);
    }
    let values = install_function(vm, shared, NativeFn::TypedArrayProtoValues);
    vm.session.heap.inc_ref(values);
    vm.define_with_flags(
        shared,
        PropertyKey::Symbol(WellKnownSymbol::Iterator.id()),
        JsValue::Ref(values),
        PropFlags::HIDDEN,
    );
    for kind in KINDS {
        let prototype = raw_object(vm, Some(shared));
        vm.session.realm.typed_array_prototypes[kind.index()] = prototype;
        install_tag(vm, prototype, kind.name());
        let size = kind.size() as f64;
        install_value(
            vm,
            prototype,
            "BYTES_PER_ELEMENT",
            JsValue::Number(size),
            PropFlags::NONE,
        );
        let constructor = install_constructor(vm, global, kind.native(), prototype);
        install_value(
            vm,
            constructor,
            "BYTES_PER_ELEMENT",
            JsValue::Number(size),
            PropFlags::NONE,
        );
        install_function(vm, constructor, NativeFn::TypedArrayFrom);
        install_function(vm, constructor, NativeFn::TypedArrayOf);
    }
}

// === Vm helpers ===

impl Vm<'_> {
    /// A new zeroed buffer of `length` bytes, charged to the memory limit.
    pub(crate) fn new_array_buffer(&mut self, bytes: Vec<u8>) -> HeapId {
        let proto = self.session.realm.array_buffer_prototype;
        self.new_class_object(proto, ObjectClass::ArrayBuffer(Box::new(ByteBuffer { bytes })))
    }

    /// A new typed array of `kind` over a fresh buffer holding `bytes`.
    pub(crate) fn new_typed_array(&mut self, kind: ElementKind, bytes: Vec<u8>) -> JsValue {
        let length = bytes.len() / kind.size();
        let buffer = self.new_array_buffer(bytes);
        let proto = self.session.realm.typed_array_prototypes[kind.index()];
        let view = TypedArrayView {
            kind,
            buffer,
            offset: 0,
            length,
        };
        JsValue::Ref(self.new_class_object(proto, ObjectClass::TypedArray(view)))
    }

    /// The view a typed array object holds.
    pub(crate) fn typed_view(&self, id: HeapId) -> Option<TypedArrayView> {
        match self.object(id).map(|o| &o.class) {
            Some(ObjectClass::TypedArray(view)) => Some(*view),
            _ => None,
        }
    }

    /// A buffer's bytes.
    pub(crate) fn buffer_bytes(&self, buffer: HeapId) -> &[u8] {
        match self.object(buffer).map(|o| &o.class) {
            Some(ObjectClass::ArrayBuffer(data)) => &data.bytes,
            _ => &[],
        }
    }

    pub(crate) fn buffer_bytes_mut(&mut self, buffer: HeapId) -> &mut [u8] {
        match self.object_mut(buffer).map(|o| &mut o.class) {
            Some(ObjectClass::ArrayBuffer(data)) => &mut data.bytes,
            _ => &mut [],
        }
    }

    /// Element `index` of a view, `None` past its end.
    pub(crate) fn typed_get(&self, view: &TypedArrayView, index: usize) -> Option<f64> {
        if index >= view.length {
            return None;
        }
        let start = view.offset + index * view.kind.size();
        self.buffer_bytes(view.buffer)
            .get(start..start + view.kind.size())
            .map(|bytes| view.kind.read(bytes))
    }

    /// Writes element `index` of a view; past its end the write is dropped.
    pub(crate) fn typed_set(&mut self, view: &TypedArrayView, index: usize, value: f64) {
        if index < view.length {
            let start = view.offset + index * view.kind.size();
            if let Some(out) = self
                .buffer_bytes_mut(view.buffer)
                .get_mut(start..start + view.kind.size())
            {
                view.kind.write(value, out);
            }
        }
    }

    /// A view's bytes, copied.
    pub(crate) fn typed_bytes(&self, view: &TypedArrayView) -> Vec<u8> {
        let end = view.offset + view.length * view.kind.size();
        self.buffer_bytes(view.buffer)
            .get(view.offset..end)
            .unwrap_or_default()
            .to_vec()
    }
}

// === ArrayBuffer ===

fn this_buffer(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<HeapId> {
    match this {
        JsValue::Ref(id) if matches!(vm.object(*id).map(|o| &o.class), Some(ObjectClass::ArrayBuffer(_))) => Ok(*id),
        _ => {
            let shown = vm.inspect_short(this)?;
            Err(vm.type_error(&format!(
                "Method ArrayBuffer.prototype.{method} called on incompatible receiver {shown}"
            )))
        }
    }
}

/// `new ArrayBuffer(length)`.
pub(super) fn array_buffer(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        return Err(vm.type_error("Constructor ArrayBuffer requires 'new'"));
    }
    let length = integer_arg(vm, args, 0, 0.0)?;
    if !(0.0..=9_007_199_254_740_991.0).contains(&length) {
        return Err(vm.range_error("Invalid array buffer length"));
    }
    let length = byte_count(vm, length)?;
    Ok(JsValue::Ref(vm.new_array_buffer(vec![0; length])))
}

/// A byte length checked against the memory limit before it is allocated.
fn byte_count(vm: &mut Vm<'_>, length: f64) -> RunResult<usize> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked non-negative integer"
    )]
    let length = length as usize;
    vm.tracker().check_allocation(length)?;
    Ok(length)
}

pub(super) fn array_buffer_is_view(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    Ok(JsValue::Bool(
        matches!(arg(args, 0), JsValue::Ref(id) if vm.typed_view(*id).is_some()),
    ))
}

pub(super) fn array_buffer_byte_length(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let buffer = this_buffer(vm, this, "byteLength")?;
    Ok(JsValue::Number(vm.buffer_bytes(buffer).len() as f64))
}

pub(super) fn array_buffer_slice(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let buffer = this_buffer(vm, this, "slice")?;
    let len = vm.buffer_bytes(buffer).len();
    let start = relative_index(integer_arg(vm, args, 0, 0.0)?, len);
    let end = relative_index(integer_arg(vm, args, 1, len as f64)?, len);
    let bytes = vm.buffer_bytes(buffer)[start..end.max(start)].to_vec();
    Ok(JsValue::Ref(vm.new_array_buffer(bytes)))
}

// === Constructors ===

macro_rules! constructors {
    ($( $func:ident => $kind:ident ),* $(,)?) => {
        $(
            pub(super) fn $func(vm: &mut Vm<'_>, _: &JsValue, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
                construct_typed(vm, ElementKind::$kind, args, construct)
            }
        )*
    };
}

constructors! {
    int8_array => Int8,
    uint8_array => Uint8,
    uint8_clamped_array => Uint8Clamped,
    int16_array => Int16,
    uint16_array => Uint16,
    int32_array => Int32,
    uint32_array => Uint32,
    float32_array => Float32,
    float64_array => Float64,
}

/// `new XArray(length | typedArray | arrayLike | iterable | buffer, byteOffset?, length?)`.
fn construct_typed(vm: &mut Vm<'_>, kind: ElementKind, args: &[JsValue], construct: bool) -> RunResult<JsValue> {
    if !construct {
        return Err(vm.type_error(&format!("Constructor {} requires 'new'", kind.name())));
    }
    match arg(args, 0) {
        JsValue::Ref(id) => {
            let id = *id;
            if matches!(vm.object(id).map(|o| &o.class), Some(ObjectClass::ArrayBuffer(_))) {
                view_of_buffer(vm, kind, id, args)
            } else {
                let values = numbers_of(vm, &JsValue::Ref(id))?;
                from_numbers(vm, kind, &values)
            }
        }
        JsValue::Undefined => Ok(vm.new_typed_array(kind, Vec::new())),
        other => {
            let length = vm.coerce_integer(other)?;
            if !(0.0..=9_007_199_254_740_991.0).contains(&length) {
                let shown = vm.inspect(other)?;
                return Err(vm.range_error(&format!("Invalid typed array length: {shown}")));
            }
            let bytes = byte_count(vm, length * kind.size() as f64)?;
            Ok(vm.new_typed_array(kind, vec![0; bytes]))
        }
    }
}

/// `new XArray(buffer, byteOffset, length)`: a view sharing the buffer.
fn view_of_buffer(vm: &mut Vm<'_>, kind: ElementKind, buffer: HeapId, args: &[JsValue]) -> RunResult<JsValue> {
    let size = kind.size();
    let name = kind.name();
    let offset = integer_arg(vm, args, 1, 0.0)?;
    if offset < 0.0 {
        return Err(vm.range_error(&format!("Start offset {offset} is outside the bounds of the buffer")));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "non-negative integer"
    )]
    let offset = offset as usize;
    if !offset.is_multiple_of(size) {
        return Err(vm.range_error(&format!("start offset of {name} should be a multiple of {size}")));
    }
    let buffer_len = vm.buffer_bytes(buffer).len();
    let length = match arg(args, 2) {
        JsValue::Undefined => {
            if !buffer_len.is_multiple_of(size) {
                return Err(vm.range_error(&format!("byte length of {name} should be a multiple of {size}")));
            }
            if offset > buffer_len {
                return Err(vm.range_error(&format!("Start offset {offset} is outside the bounds of the buffer")));
            }
            (buffer_len - offset) / size
        }
        value => {
            let length = vm.coerce_integer(value)?;
            if length < 0.0 || offset as f64 + length * size as f64 > buffer_len as f64 {
                return Err(vm.range_error(&format!("Invalid typed array length: {length}")));
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "bounded by the buffer"
            )]
            let length = length as usize;
            length
        }
    };
    vm.session.heap.inc_ref(buffer);
    let proto = vm.session.realm.typed_array_prototypes[kind.index()];
    let view = TypedArrayView {
        kind,
        buffer,
        offset,
        length,
    };
    Ok(JsValue::Ref(vm.new_class_object(proto, ObjectClass::TypedArray(view))))
}

/// The numbers of a typed array, an iterable or an array-like, coerced in order.
fn numbers_of(vm: &mut Vm<'_>, source: &JsValue) -> RunResult<Vec<f64>> {
    if let JsValue::Ref(id) = source
        && let Some(view) = vm.typed_view(*id)
    {
        return Ok((0..view.length).filter_map(|i| vm.typed_get(&view, i)).collect());
    }
    let iterator = vm.get(source, PropertyKey::Symbol(WellKnownSymbol::Iterator.id()))?;
    let iterable = !iterator.is_nullish();
    iterator.drop_with(&mut vm.session.heap);
    let items = if iterable {
        vm.iterate_to_vec(source.clone_with_heap(&vm.session.heap))?
    } else {
        let length = vm.get(source, PropertyKey::Atom(StaticAtom::Length.id()))?;
        let length = vm.coerce_number_owned(length)?;
        let length = to_usize(length);
        vm.tracker().check_allocation(length * 8)?;
        let mut items = Vec::with_capacity(length);
        for index in 0..length {
            let key = PropertyKey::Index(u32::try_from(index).unwrap_or(u32::MAX));
            match vm.get(source, key) {
                Ok(item) => items.push(item),
                Err(err) => {
                    drop_values(vm, items);
                    return Err(err);
                }
            }
        }
        items
    };
    let mut numbers = Vec::with_capacity(items.len());
    let mut items = items.into_iter();
    while let Some(item) = items.next() {
        match vm.coerce_number_owned(item) {
            Ok(number) => numbers.push(number),
            Err(err) => {
                drop_values(vm, items.collect());
                return Err(err);
            }
        }
    }
    Ok(numbers)
}

fn drop_values(vm: &mut Vm<'_>, values: Vec<JsValue>) {
    for value in values {
        value.drop_with(&mut vm.session.heap);
    }
}

fn from_numbers(vm: &mut Vm<'_>, kind: ElementKind, numbers: &[f64]) -> RunResult<JsValue> {
    vm.tracker().check_allocation(numbers.len() * kind.size())?;
    let mut bytes = vec![0; numbers.len() * kind.size()];
    for (number, out) in numbers.iter().zip(bytes.chunks_exact_mut(kind.size())) {
        kind.write(*number, out);
    }
    Ok(vm.new_typed_array(kind, bytes))
}

/// The kind a constructor creates, for `from` and `of` called on it.
fn constructor_kind(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<ElementKind> {
    let native = match this {
        JsValue::Ref(id) => match vm.object(*id).map(|o| &o.class) {
            Some(ObjectClass::Function(FunctionObject::Native(native))) => Some(*native),
            _ => None,
        },
        _ => None,
    };
    if let Some(kind) = KINDS.into_iter().find(|kind| Some(kind.native()) == native) {
        Ok(kind)
    } else {
        let shown = vm.inspect_short(this)?;
        Err(vm.type_error(&format!("{shown} is not a constructor (TypedArray.{method})")))
    }
}

pub(super) fn from(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let kind = constructor_kind(vm, this, "from")?;
    let mapper = arg(args, 1);
    if *mapper != JsValue::Undefined {
        require_callable(vm, mapper)?;
    }
    let mut numbers = numbers_of(vm, arg(args, 0))?;
    if *mapper != JsValue::Undefined {
        for (index, number) in numbers.iter_mut().enumerate() {
            let result = vm.call(
                mapper.clone_with_heap(&vm.session.heap),
                arg(args, 2).clone_with_heap(&vm.session.heap),
                vec![JsValue::Number(*number), JsValue::Number(index as f64)],
            )?;
            *number = vm.coerce_number_owned(result)?;
        }
    }
    from_numbers(vm, kind, &numbers)
}

pub(super) fn of(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let kind = constructor_kind(vm, this, "of")?;
    let mut numbers = Vec::with_capacity(args.len());
    for value in args {
        numbers.push(vm.coerce_number(value)?);
    }
    from_numbers(vm, kind, &numbers)
}

// === %TypedArray%.prototype ===

/// The view a method was called on.
fn this_view(vm: &mut Vm<'_>, this: &JsValue) -> RunResult<(HeapId, TypedArrayView)> {
    match this {
        JsValue::Ref(id) if let Some(view) = vm.typed_view(*id) => Ok((*id, view)),
        _ => Err(vm.type_error("this is not a typed array.")),
    }
}

pub(super) fn length(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    Ok(JsValue::Number(view.length as f64))
}

pub(super) fn byte_length(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    Ok(JsValue::Number((view.length * view.kind.size()) as f64))
}

pub(super) fn byte_offset(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    Ok(JsValue::Number(view.offset as f64))
}

pub(super) fn buffer(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    vm.session.heap.inc_ref(view.buffer);
    Ok(JsValue::Ref(view.buffer))
}

fn elements(vm: &Vm<'_>, view: &TypedArrayView) -> Vec<f64> {
    (0..view.length).filter_map(|i| vm.typed_get(view, i)).collect()
}

pub(super) fn at(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let index = integer_arg(vm, args, 0, 0.0)?;
    let index = if index < 0.0 { index + view.length as f64 } else { index };
    Ok(if index < 0.0 {
        JsValue::Undefined
    } else {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "non-negative integer"
        )]
        let index = index as usize;
        vm.typed_get(&view, index).map_or(JsValue::Undefined, JsValue::Number)
    })
}

pub(super) fn fill(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let value = vm.coerce_number(arg(args, 0))?;
    let start = relative_index(integer_arg(vm, args, 1, 0.0)?, view.length);
    let end = relative_index(integer_arg(vm, args, 2, view.length as f64)?, view.length);
    for index in start..end {
        vm.typed_set(&view, index, value);
    }
    Ok(this.clone_with_heap(&vm.session.heap))
}

pub(super) fn set(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let offset = integer_arg(vm, args, 1, 0.0)?;
    if offset < 0.0 {
        return Err(vm.range_error("offset is out of bounds"));
    }
    let source = arg(args, 0);
    if !matches!(source, JsValue::Ref(_)) {
        let shown = vm.inspect_short(source)?;
        return Err(vm.type_error(&format!("invalid_argument: {shown}")));
    }
    let numbers = numbers_of(vm, source)?;
    if offset + numbers.len() as f64 > view.length as f64 {
        return Err(vm.range_error("offset is out of bounds"));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bounded by the length"
    )]
    let offset = offset as usize;
    for (index, number) in numbers.into_iter().enumerate() {
        vm.typed_set(&view, offset + index, number);
    }
    Ok(JsValue::Undefined)
}

pub(super) fn subarray(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let start = relative_index(integer_arg(vm, args, 0, 0.0)?, view.length);
    let end = relative_index(integer_arg(vm, args, 1, view.length as f64)?, view.length);
    vm.session.heap.inc_ref(view.buffer);
    let proto = vm.session.realm.typed_array_prototypes[view.kind.index()];
    let sub = TypedArrayView {
        offset: view.offset + start * view.kind.size(),
        length: end.saturating_sub(start),
        ..view
    };
    Ok(JsValue::Ref(vm.new_class_object(proto, ObjectClass::TypedArray(sub))))
}

pub(super) fn slice(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let start = relative_index(integer_arg(vm, args, 0, 0.0)?, view.length);
    let end = relative_index(integer_arg(vm, args, 1, view.length as f64)?, view.length);
    let bytes = vm.typed_bytes(&view);
    let size = view.kind.size();
    let copied = bytes[start * size..end.max(start) * size].to_vec();
    Ok(vm.new_typed_array(view.kind, copied))
}

pub(super) fn copy_within(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let len = view.length;
    let target = relative_index(integer_arg(vm, args, 0, 0.0)?, len);
    let start = relative_index(integer_arg(vm, args, 1, 0.0)?, len);
    let end = relative_index(integer_arg(vm, args, 2, len as f64)?, len);
    let values = elements(vm, &view);
    let count = end.saturating_sub(start).min(len - target);
    for i in 0..count {
        vm.typed_set(&view, target + i, values[start + i]);
    }
    Ok(this.clone_with_heap(&vm.session.heap))
}

pub(super) fn reverse(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let values = elements(vm, &view);
    for (index, value) in values.into_iter().rev().enumerate() {
        vm.typed_set(&view, index, value);
    }
    Ok(this.clone_with_heap(&vm.session.heap))
}

/// `indexOf` / `lastIndexOf` / `includes`: strict equality, except that `includes` finds `NaN`.
fn search(
    vm: &mut Vm<'_>,
    this: &JsValue,
    args: &[JsValue],
    from_end: bool,
    same_value_zero: bool,
) -> RunResult<Option<usize>> {
    let (_, view) = this_view(vm, this)?;
    let len = view.length;
    if len == 0 {
        return Ok(None);
    }
    let JsValue::Number(target) = *arg(args, 0) else {
        return Ok(None);
    };
    let values = elements(vm, &view);
    #[expect(clippy::float_cmp, reason = "strict equality is exact")]
    let matches = |value: f64| value == target || (same_value_zero && value.is_nan() && target.is_nan());
    Ok(if from_end {
        let from = integer_arg(vm, args, 1, len as f64 - 1.0)?;
        let from = if from < 0.0 {
            from + len as f64
        } else {
            from.min(len as f64 - 1.0)
        };
        if from < 0.0 {
            None
        } else {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "within the length"
            )]
            let from = from as usize;
            (0..=from).rev().find(|i| matches(values[*i]))
        }
    } else {
        let from = relative_index(integer_arg(vm, args, 1, 0.0)?, len);
        (from..len).find(|i| matches(values[*i]))
    })
}

fn index_result(found: Option<usize>) -> JsValue {
    JsValue::Number(found.map_or(-1.0, |i| i as f64))
}

pub(super) fn index_of(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    search(vm, this, args, false, false).map(index_result)
}

pub(super) fn last_index_of(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    search(vm, this, args, true, false).map(index_result)
}

pub(super) fn includes(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    search(vm, this, args, false, true).map(|found| JsValue::Bool(found.is_some()))
}

pub(super) fn join(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let separator = match arg(args, 0) {
        JsValue::Undefined => JsString::from(","),
        other => vm.coerce_string(other)?,
    };
    let mut parts = Vec::with_capacity(view.length);
    for value in elements(vm, &view) {
        parts.push(vm.coerce_string(&JsValue::Number(value))?);
    }
    let mut joined = JsString::empty();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            vm.tracker().check_allocation(joined.len() + separator.len())?;
            joined.append(&separator);
        }
        joined.append(part);
    }
    vm.alloc_string(joined)
}

pub(super) fn to_string(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    join(vm, this, &[], false)
}

/// Calls `callback(value, index, array)` for each element, until `stop` accepts a result.
fn each(
    vm: &mut Vm<'_>,
    this: &JsValue,
    args: &[JsValue],
    mut on_result: impl FnMut(&mut Vm<'_>, usize, f64, JsValue) -> RunResult<bool>,
) -> RunResult<()> {
    let (id, view) = this_view(vm, this)?;
    let callback = arg(args, 0);
    require_callable(vm, callback)?;
    for index in 0..view.length {
        let Some(value) = vm.typed_get(&view, index) else {
            break;
        };
        vm.session.heap.inc_ref(id);
        let result = vm.call(
            callback.clone_with_heap(&vm.session.heap),
            arg(args, 1).clone_with_heap(&vm.session.heap),
            vec![JsValue::Number(value), JsValue::Number(index as f64), JsValue::Ref(id)],
        )?;
        if on_result(vm, index, value, result)? {
            break;
        }
    }
    Ok(())
}

/// Consumes a callback result as a boolean.
fn truthy(vm: &mut Vm<'_>, result: JsValue) -> bool {
    let truthy = vm.to_boolean(&result);
    result.drop_with(&mut vm.session.heap);
    truthy
}

pub(super) fn for_each(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    each(vm, this, args, |vm, _, _, result| {
        result.drop_with(&mut vm.session.heap);
        Ok(false)
    })?;
    Ok(JsValue::Undefined)
}

pub(super) fn map(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let mut mapped = Vec::with_capacity(view.length);
    each(vm, this, args, |vm, _, _, result| {
        mapped.push(vm.coerce_number_owned(result)?);
        Ok(false)
    })?;
    from_numbers(vm, view.kind, &mapped)
}

pub(super) fn filter(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let mut kept = Vec::new();
    each(vm, this, args, |vm, _, value, result| {
        if truthy(vm, result) {
            kept.push(value);
        }
        Ok(false)
    })?;
    from_numbers(vm, view.kind, &kept)
}

pub(super) fn some(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut found = false;
    each(vm, this, args, |vm, _, _, result| {
        found = truthy(vm, result);
        Ok(found)
    })?;
    Ok(JsValue::Bool(found))
}

pub(super) fn every(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut all = true;
    each(vm, this, args, |vm, _, _, result| {
        all = truthy(vm, result);
        Ok(!all)
    })?;
    Ok(JsValue::Bool(all))
}

pub(super) fn find(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut found = JsValue::Undefined;
    each(vm, this, args, |vm, _, value, result| {
        let hit = truthy(vm, result);
        if hit {
            found = JsValue::Number(value);
        }
        Ok(hit)
    })?;
    Ok(found)
}

pub(super) fn find_index(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let mut found = None;
    each(vm, this, args, |vm, index, _, result| {
        let hit = truthy(vm, result);
        if hit {
            found = Some(index);
        }
        Ok(hit)
    })?;
    Ok(index_result(found))
}

pub(super) fn reduce(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (id, view) = this_view(vm, this)?;
    let callback = arg(args, 0);
    require_callable(vm, callback)?;
    let values = elements(vm, &view);
    let mut indices = 0..values.len();
    let mut accumulator = match args.get(1) {
        Some(initial) => initial.clone_with_heap(&vm.session.heap),
        None => match indices.next() {
            Some(index) => JsValue::Number(values[index]),
            None => return Err(vm.type_error("Reduce of empty array with no initial value")),
        },
    };
    for index in indices {
        vm.session.heap.inc_ref(id);
        accumulator = vm.call(
            callback.clone_with_heap(&vm.session.heap),
            JsValue::Undefined,
            vec![
                accumulator,
                JsValue::Number(values[index]),
                JsValue::Number(index as f64),
                JsValue::Ref(id),
            ],
        )?;
    }
    Ok(accumulator)
}

pub(super) fn sort(vm: &mut Vm<'_>, this: &JsValue, args: &[JsValue], _: bool) -> RunResult<JsValue> {
    let (_, view) = this_view(vm, this)?;
    let comparator = arg(args, 0);
    if *comparator != JsValue::Undefined && !vm.is_callable(comparator) {
        let shown = vm.inspect_short(comparator)?;
        return Err(vm.type_error(&format!(
            "The comparison function must be either a function or undefined: {shown}"
        )));
    }
    let mut values = elements(vm, &view);
    if *comparator == JsValue::Undefined {
        // numeric order, -0 before +0, NaN last
        values.sort_by(f64::total_cmp);
        let nan_first = values.iter().take_while(|v| v.is_nan() && v.is_sign_negative()).count();
        values.rotate_left(nan_first);
    } else {
        let items = values.into_iter().map(JsValue::Number).collect();
        let sorted = array::merge_sort(vm, items, comparator)?;
        values = sorted
            .into_iter()
            .map(|v| if let JsValue::Number(n) = v { n } else { 0.0 })
            .collect();
    }
    for (index, value) in values.into_iter().enumerate() {
        vm.typed_set(&view, index, value);
    }
    Ok(this.clone_with_heap(&vm.session.heap))
}

fn iterator(vm: &mut Vm<'_>, this: &JsValue, kind: IterKind) -> RunResult<JsValue> {
    let (id, _) = this_view(vm, this)?;
    Ok(vm.array_iterator(id, kind))
}

pub(super) fn values(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    iterator(vm, this, IterKind::Values)
}

pub(super) fn keys(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    iterator(vm, this, IterKind::Keys)
}

pub(super) fn entries(vm: &mut Vm<'_>, this: &JsValue, _: &[JsValue], _: bool) -> RunResult<JsValue> {
    iterator(vm, this, IterKind::Entries)
}
