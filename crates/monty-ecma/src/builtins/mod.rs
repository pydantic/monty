//! The builtins: every native function as a [`NativeFn`] variant (a stable
//! id, so function objects serialize without addresses) and the realm setup
//! that wires them into the intrinsic objects.
//!
//! Each submodule implements one area with `fn(vm, this, args, construct)`
//! natives and an `install` that defines them on their prototype or
//! constructor; `create_realm` calls the installs in dependency order.
#![expect(clippy::unnecessary_wraps, reason = "every native shares the `NativeImpl` signature")]

pub(crate) mod array;
mod collections;
pub(crate) mod console;
pub(crate) mod date;
mod error;
pub(crate) mod function;
mod generator;
mod global;
mod iterator;
mod json;
pub(crate) mod jsx;
mod math;
mod number;
pub(crate) mod object;
mod promise;
mod reflect;
pub(crate) mod regexp;
mod string;
pub(crate) mod text;
pub(crate) mod typed_array;
pub(crate) mod url;
pub(crate) mod web;

pub(crate) use regexp::regexp_error_message;
use serde::{Deserialize, Serialize};

use crate::{
    error::RunResult,
    heap::{FunctionObject, HeapId, JsHeapData, JsObject, ObjectClass, PropFlags, PropertyKey},
    intern::{StaticAtom, WellKnownSymbol},
    value::JsValue,
    vm::{Vm, number::to_usize},
};

/// The signature every native shares: `this`, the arguments (borrowed; the
/// caller releases them) and whether it was invoked with `new`.
pub(crate) type NativeImpl = fn(&mut Vm<'_>, &JsValue, &[JsValue], bool) -> RunResult<JsValue>;

/// Declares the native table: variant, JavaScript name, `length`, whether
/// `new` is allowed, and the Rust function.
macro_rules! natives {
    ($( $variant:ident => ($name:expr, $length:expr, $ctor:expr, $func:path) ),* $(,)?) => {
        /// A builtin function, identified by variant rather than address.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub(crate) enum NativeFn {
            $( $variant, )*
        }

        impl NativeFn {
            /// The function's `name` property.
            pub fn name(self) -> &'static str {
                match self { $( Self::$variant => $name, )* }
            }

            /// The function's `length` property.
            pub fn length(self) -> u16 {
                match self { $( Self::$variant => $length, )* }
            }

            /// Whether `new` may call it.
            pub fn is_constructor(self) -> bool {
                match self { $( Self::$variant => $ctor, )* }
            }

            fn implementation(self) -> NativeImpl {
                match self { $( Self::$variant => $func, )* }
            }
        }
    };
}

natives! {
    // console
    ConsoleLog => ("log", 0, false, console::log),
    ConsoleError => ("error", 0, false, console::error),
    ConsoleWarn => ("warn", 0, false, console::error),
    ConsoleInfo => ("info", 0, false, console::log),
    ConsoleDebug => ("debug", 0, false, console::log),
    ConsoleTrace => ("trace", 0, false, console::trace),
    ConsoleAssert => ("assert", 0, false, console::assert),
    ConsoleDir => ("dir", 0, false, console::dir),
    ConsoleTable => ("table", 1, false, console::table),
    ConsoleCount => ("count", 0, false, console::count),
    ConsoleCountReset => ("countReset", 0, false, console::count_reset),
    ConsoleGroup => ("group", 0, false, console::group),
    ConsoleGroupCollapsed => ("groupCollapsed", 0, false, console::group),
    ConsoleGroupEnd => ("groupEnd", 0, false, console::group_end),
    ConsoleTime => ("time", 0, false, console::time),
    ConsoleTimeLog => ("timeLog", 0, false, console::time_log),
    ConsoleTimeEnd => ("timeEnd", 0, false, console::time_end),
    // Object
    Object => ("Object", 1, true, object::constructor),
    ObjectKeys => ("keys", 1, false, object::keys),
    ObjectValues => ("values", 1, false, object::values),
    ObjectEntries => ("entries", 1, false, object::entries),
    ObjectAssign => ("assign", 2, false, object::assign),
    ObjectFreeze => ("freeze", 1, false, object::freeze),
    ObjectIsFrozen => ("isFrozen", 1, false, object::is_frozen),
    ObjectCreate => ("create", 2, false, object::create),
    ObjectGetPrototypeOf => ("getPrototypeOf", 1, false, object::get_prototype_of),
    ObjectSetPrototypeOf => ("setPrototypeOf", 2, false, object::set_prototype_of),
    ObjectDefineProperty => ("defineProperty", 3, false, object::define_property),
    ObjectGetOwnPropertyNames => ("getOwnPropertyNames", 1, false, object::get_own_property_names),
    ObjectFromEntries => ("fromEntries", 1, false, object::from_entries),
    ObjectHasOwn => ("hasOwn", 2, false, object::has_own),
    ObjectGetOwnPropertyDescriptor => ("getOwnPropertyDescriptor", 2, false, object::get_own_property_descriptor),
    ObjectGetOwnPropertyDescriptors => ("getOwnPropertyDescriptors", 1, false, object::get_own_property_descriptors),
    ObjectGetOwnPropertySymbols => ("getOwnPropertySymbols", 1, false, object::get_own_property_symbols),
    ObjectDefineProperties => ("defineProperties", 2, false, object::define_properties),
    ObjectSeal => ("seal", 1, false, object::seal),
    ObjectIsSealed => ("isSealed", 1, false, object::is_sealed),
    ObjectPreventExtensions => ("preventExtensions", 1, false, object::prevent_extensions),
    ObjectIsExtensible => ("isExtensible", 1, false, object::is_extensible),
    ObjectIs => ("is", 2, false, object::is),
    ObjectProtoHasOwnProperty => ("hasOwnProperty", 1, false, object::proto_has_own_property),
    ObjectProtoToString => ("toString", 0, false, object::proto_to_string),
    ObjectProtoValueOf => ("valueOf", 0, false, object::proto_value_of),
    ObjectProtoIsPrototypeOf => ("isPrototypeOf", 1, false, object::proto_is_prototype_of),
    ObjectProtoProtoGetter => ("get __proto__", 0, false, object::proto_getter),
    ObjectProtoProtoSetter => ("set __proto__", 1, false, object::proto_setter),
    ObjectProtoPropertyIsEnumerable => ("propertyIsEnumerable", 1, false, object::proto_property_is_enumerable),
    // Function
    Function => ("Function", 1, true, function::constructor),
    AsyncFunction => ("AsyncFunction", 1, true, function::async_constructor),
    GeneratorFunction => ("GeneratorFunction", 1, true, function::generator_constructor),
    Eval => ("eval", 1, false, function::eval),
    FunctionProtoCall => ("call", 1, false, function::proto_call),
    FunctionProtoApply => ("apply", 2, false, function::proto_apply),
    FunctionProtoBind => ("bind", 1, false, function::proto_bind),
    FunctionProtoToString => ("toString", 0, false, function::proto_to_string),
    // Array
    Array => ("Array", 1, true, array::constructor),
    ArrayIsArray => ("isArray", 1, false, array::is_array),
    ArrayFrom => ("from", 1, false, array::from),
    ArrayOf => ("of", 0, false, array::of),
    ArrayProtoPush => ("push", 1, false, array::push),
    ArrayProtoPop => ("pop", 0, false, array::pop),
    ArrayProtoShift => ("shift", 0, false, array::shift),
    ArrayProtoUnshift => ("unshift", 1, false, array::unshift),
    ArrayProtoSlice => ("slice", 2, false, array::slice),
    ArrayProtoSplice => ("splice", 2, false, array::splice),
    ArrayProtoIndexOf => ("indexOf", 1, false, array::index_of),
    ArrayProtoLastIndexOf => ("lastIndexOf", 1, false, array::last_index_of),
    ArrayProtoIncludes => ("includes", 1, false, array::includes),
    ArrayProtoJoin => ("join", 1, false, array::join),
    ArrayProtoMap => ("map", 1, false, array::map),
    ArrayProtoFilter => ("filter", 1, false, array::filter),
    ArrayProtoForEach => ("forEach", 1, false, array::for_each),
    ArrayProtoReduce => ("reduce", 1, false, array::reduce),
    ArrayProtoReduceRight => ("reduceRight", 1, false, array::reduce_right),
    ArrayProtoFind => ("find", 1, false, array::find),
    ArrayProtoFindIndex => ("findIndex", 1, false, array::find_index),
    ArrayProtoFindLast => ("findLast", 1, false, array::find_last),
    ArrayProtoFindLastIndex => ("findLastIndex", 1, false, array::find_last_index),
    ArrayProtoSome => ("some", 1, false, array::some),
    ArrayProtoEvery => ("every", 1, false, array::every),
    ArrayProtoConcat => ("concat", 1, false, array::concat),
    ArrayProtoReverse => ("reverse", 0, false, array::reverse),
    ArrayProtoSort => ("sort", 1, false, array::sort),
    ArrayProtoFlat => ("flat", 0, false, array::flat),
    ArrayProtoFlatMap => ("flatMap", 1, false, array::flat_map),
    ArrayProtoFill => ("fill", 1, false, array::fill),
    ArrayProtoAt => ("at", 1, false, array::at),
    ArrayProtoCopyWithin => ("copyWithin", 2, false, array::copy_within),
    ArrayProtoToSorted => ("toSorted", 1, false, array::to_sorted),
    ArrayProtoToReversed => ("toReversed", 0, false, array::to_reversed),
    ArrayProtoToSpliced => ("toSpliced", 2, false, array::to_spliced),
    ArrayProtoWith => ("with", 2, false, array::with),
    ArrayProtoKeys => ("keys", 0, false, array::keys),
    ArrayProtoValues => ("values", 0, false, array::values),
    ArrayProtoEntries => ("entries", 0, false, array::entries),
    ArrayProtoToString => ("toString", 0, false, array::to_string),
    ArrayIteratorNext => ("next", 0, false, array::iterator_next),
    IteratorProtoIterator => ("[Symbol.iterator]", 0, false, array::iterator_self),
    Iterator => ("Iterator", 0, true, iterator::constructor),
    IteratorFrom => ("from", 1, false, iterator::from),
    IteratorProtoConstructor => ("get constructor", 0, false, iterator::constructor_getter),
    IteratorProtoMap => ("map", 1, false, iterator::map),
    IteratorProtoFilter => ("filter", 1, false, iterator::filter),
    IteratorProtoTake => ("take", 1, false, iterator::take),
    IteratorProtoDrop => ("drop", 1, false, iterator::drop),
    IteratorProtoFlatMap => ("flatMap", 1, false, iterator::flat_map),
    IteratorProtoReduce => ("reduce", 1, false, iterator::reduce),
    IteratorProtoToArray => ("toArray", 0, false, iterator::to_array),
    IteratorProtoForEach => ("forEach", 1, false, iterator::for_each),
    IteratorProtoSome => ("some", 1, false, iterator::some),
    IteratorProtoEvery => ("every", 1, false, iterator::every),
    IteratorProtoFind => ("find", 1, false, iterator::find),
    IteratorHelperNext => ("next", 0, false, iterator::helper_next),
    IteratorHelperReturn => ("return", 0, false, iterator::helper_return),
    // String
    String => ("String", 1, true, string::constructor),
    StringFromCharCode => ("fromCharCode", 1, false, string::from_char_code),
    StringFromCodePoint => ("fromCodePoint", 1, false, string::from_code_point),
    StringRaw => ("raw", 1, false, string::raw),
    TemplateObject => ("templateObject", 3, false, string::template_object),
    StringProtoCharAt => ("charAt", 1, false, string::char_at),
    StringProtoCharCodeAt => ("charCodeAt", 1, false, string::char_code_at),
    StringProtoCodePointAt => ("codePointAt", 1, false, string::code_point_at),
    StringProtoIndexOf => ("indexOf", 1, false, string::index_of),
    StringProtoLastIndexOf => ("lastIndexOf", 1, false, string::last_index_of),
    StringProtoIncludes => ("includes", 1, false, string::includes),
    StringProtoStartsWith => ("startsWith", 1, false, string::starts_with),
    StringProtoEndsWith => ("endsWith", 1, false, string::ends_with),
    StringProtoSlice => ("slice", 2, false, string::slice),
    StringProtoSubstring => ("substring", 2, false, string::substring),
    StringProtoSubstr => ("substr", 2, false, string::substr),
    StringProtoToUpperCase => ("toUpperCase", 0, false, string::to_upper_case),
    StringProtoToLowerCase => ("toLowerCase", 0, false, string::to_lower_case),
    StringProtoTrim => ("trim", 0, false, string::trim),
    StringProtoTrimStart => ("trimStart", 0, false, string::trim_start),
    StringProtoTrimEnd => ("trimEnd", 0, false, string::trim_end),
    StringProtoSplit => ("split", 2, false, string::split),
    StringProtoRepeat => ("repeat", 1, false, string::repeat),
    StringProtoPadStart => ("padStart", 2, false, string::pad_start),
    StringProtoPadEnd => ("padEnd", 2, false, string::pad_end),
    StringProtoReplace => ("replace", 2, false, string::replace),
    StringProtoReplaceAll => ("replaceAll", 2, false, string::replace_all),
    StringProtoMatch => ("match", 1, false, string::match_),
    StringProtoMatchAll => ("matchAll", 1, false, string::match_all),
    StringProtoSearch => ("search", 1, false, string::search),
    StringProtoNormalize => ("normalize", 0, false, string::normalize),
    StringProtoAt => ("at", 1, false, string::at),
    StringProtoConcat => ("concat", 1, false, string::concat),
    StringProtoToString => ("toString", 0, false, string::to_string),
    StringProtoLocaleCompare => ("localeCompare", 1, false, string::locale_compare),
    StringProtoIterator => ("[Symbol.iterator]", 0, false, string::iterator),
    // Number and Boolean
    Number => ("Number", 1, true, number::constructor),
    NumberIsInteger => ("isInteger", 1, false, number::is_integer),
    NumberIsFinite => ("isFinite", 1, false, number::is_finite),
    NumberIsNaN => ("isNaN", 1, false, number::is_nan),
    NumberIsSafeInteger => ("isSafeInteger", 1, false, number::is_safe_integer),
    NumberProtoToString => ("toString", 1, false, number::to_string),
    NumberProtoToFixed => ("toFixed", 1, false, number::to_fixed),
    NumberProtoToPrecision => ("toPrecision", 1, false, number::to_precision),
    NumberProtoToExponential => ("toExponential", 1, false, number::to_exponential),
    NumberProtoValueOf => ("valueOf", 0, false, number::value_of),
    NumberProtoToLocaleString => ("toLocaleString", 0, false, number::to_locale_string),
    Boolean => ("Boolean", 1, true, number::boolean_constructor),
    BooleanProtoToString => ("toString", 0, false, number::boolean_to_string),
    BooleanProtoValueOf => ("valueOf", 0, false, number::boolean_value_of),
    Symbol => ("Symbol", 0, false, number::symbol_constructor),
    // ArrayBuffer and typed arrays
    ArrayBuffer => ("ArrayBuffer", 1, true, typed_array::array_buffer),
    ArrayBufferIsView => ("isView", 1, false, typed_array::array_buffer_is_view),
    ArrayBufferProtoByteLength => ("byteLength", 0, false, typed_array::array_buffer_byte_length),
    ArrayBufferProtoSlice => ("slice", 2, false, typed_array::array_buffer_slice),
    Int8Array => ("Int8Array", 3, true, typed_array::int8_array),
    Uint8Array => ("Uint8Array", 3, true, typed_array::uint8_array),
    Uint8ClampedArray => ("Uint8ClampedArray", 3, true, typed_array::uint8_clamped_array),
    Int16Array => ("Int16Array", 3, true, typed_array::int16_array),
    Uint16Array => ("Uint16Array", 3, true, typed_array::uint16_array),
    Int32Array => ("Int32Array", 3, true, typed_array::int32_array),
    Uint32Array => ("Uint32Array", 3, true, typed_array::uint32_array),
    Float32Array => ("Float32Array", 3, true, typed_array::float32_array),
    Float64Array => ("Float64Array", 3, true, typed_array::float64_array),
    TypedArrayFrom => ("from", 1, false, typed_array::from),
    TypedArrayOf => ("of", 0, false, typed_array::of),
    TypedArrayProtoLength => ("length", 0, false, typed_array::length),
    TypedArrayProtoByteLength => ("byteLength", 0, false, typed_array::byte_length),
    TypedArrayProtoByteOffset => ("byteOffset", 0, false, typed_array::byte_offset),
    TypedArrayProtoBuffer => ("buffer", 0, false, typed_array::buffer),
    TypedArrayProtoAt => ("at", 1, false, typed_array::at),
    TypedArrayProtoCopyWithin => ("copyWithin", 2, false, typed_array::copy_within),
    TypedArrayProtoEntries => ("entries", 0, false, typed_array::entries),
    TypedArrayProtoEvery => ("every", 1, false, typed_array::every),
    TypedArrayProtoFill => ("fill", 1, false, typed_array::fill),
    TypedArrayProtoFilter => ("filter", 1, false, typed_array::filter),
    TypedArrayProtoFind => ("find", 1, false, typed_array::find),
    TypedArrayProtoFindIndex => ("findIndex", 1, false, typed_array::find_index),
    TypedArrayProtoForEach => ("forEach", 1, false, typed_array::for_each),
    TypedArrayProtoIncludes => ("includes", 1, false, typed_array::includes),
    TypedArrayProtoIndexOf => ("indexOf", 1, false, typed_array::index_of),
    TypedArrayProtoJoin => ("join", 1, false, typed_array::join),
    TypedArrayProtoKeys => ("keys", 0, false, typed_array::keys),
    TypedArrayProtoLastIndexOf => ("lastIndexOf", 1, false, typed_array::last_index_of),
    TypedArrayProtoMap => ("map", 1, false, typed_array::map),
    TypedArrayProtoReduce => ("reduce", 1, false, typed_array::reduce),
    TypedArrayProtoReverse => ("reverse", 0, false, typed_array::reverse),
    TypedArrayProtoSet => ("set", 1, false, typed_array::set),
    TypedArrayProtoSlice => ("slice", 2, false, typed_array::slice),
    TypedArrayProtoSome => ("some", 1, false, typed_array::some),
    TypedArrayProtoSort => ("sort", 1, false, typed_array::sort),
    TypedArrayProtoSubarray => ("subarray", 2, false, typed_array::subarray),
    TypedArrayProtoToString => ("toString", 0, false, typed_array::to_string),
    TypedArrayProtoValues => ("values", 0, false, typed_array::values),
    // TextEncoder and TextDecoder
    TextEncoder => ("TextEncoder", 0, true, text::text_encoder),
    TextEncoderProtoEncoding => ("encoding", 0, false, text::encoder_encoding),
    TextEncoderProtoEncode => ("encode", 0, false, text::encode),
    TextEncoderProtoEncodeInto => ("encodeInto", 2, false, text::encode_into),
    TextDecoder => ("TextDecoder", 0, true, text::text_decoder),
    TextDecoderProtoDecode => ("decode", 0, false, text::decode),
    TextDecoderProtoEncoding => ("encoding", 0, false, text::decoder_encoding),
    TextDecoderProtoFatal => ("fatal", 0, false, text::decoder_fatal),
    TextDecoderProtoIgnoreBom => ("ignoreBOM", 0, false, text::decoder_ignore_bom),
    // URL and URLSearchParams
    Url => ("URL", 1, true, url::url_constructor),
    UrlCanParse => ("canParse", 1, false, url::can_parse),
    UrlParse => ("parse", 1, false, url::parse),
    UrlProtoHref => ("href", 0, false, url::href),
    UrlProtoSetHref => ("href", 1, false, url::set_href),
    UrlProtoOrigin => ("origin", 0, false, url::origin),
    UrlProtoProtocol => ("protocol", 0, false, url::protocol),
    UrlProtoSetProtocol => ("protocol", 1, false, url::set_protocol),
    UrlProtoUsername => ("username", 0, false, url::username),
    UrlProtoSetUsername => ("username", 1, false, url::set_username),
    UrlProtoPassword => ("password", 0, false, url::password),
    UrlProtoSetPassword => ("password", 1, false, url::set_password),
    UrlProtoHost => ("host", 0, false, url::host),
    UrlProtoSetHost => ("host", 1, false, url::set_host),
    UrlProtoHostname => ("hostname", 0, false, url::hostname),
    UrlProtoSetHostname => ("hostname", 1, false, url::set_hostname),
    UrlProtoPort => ("port", 0, false, url::port),
    UrlProtoSetPort => ("port", 1, false, url::set_port),
    UrlProtoPathname => ("pathname", 0, false, url::pathname),
    UrlProtoSetPathname => ("pathname", 1, false, url::set_pathname),
    UrlProtoSearch => ("search", 0, false, url::search),
    UrlProtoSetSearch => ("search", 1, false, url::set_search),
    UrlProtoSearchParams => ("searchParams", 0, false, url::search_params),
    UrlProtoHash => ("hash", 0, false, url::hash),
    UrlProtoSetHash => ("hash", 1, false, url::set_hash),
    UrlProtoToString => ("toString", 0, false, url::url_to_string),
    UrlProtoToJson => ("toJSON", 0, false, url::url_to_string),
    UrlSearchParams => ("URLSearchParams", 0, true, url::search_params_constructor),
    SearchParamsProtoAppend => ("append", 2, false, url::append),
    SearchParamsProtoDelete => ("delete", 1, false, url::delete),
    SearchParamsProtoGet => ("get", 1, false, url::get),
    SearchParamsProtoGetAll => ("getAll", 1, false, url::get_all),
    SearchParamsProtoHas => ("has", 1, false, url::has),
    SearchParamsProtoSet => ("set", 2, false, url::set),
    SearchParamsProtoSort => ("sort", 0, false, url::sort),
    SearchParamsProtoForEach => ("forEach", 1, false, url::for_each),
    SearchParamsProtoKeys => ("keys", 0, false, url::keys),
    SearchParamsProtoValues => ("values", 0, false, url::values),
    SearchParamsProtoEntries => ("entries", 0, false, url::entries),
    SearchParamsProtoSize => ("size", 0, false, url::size),
    SearchParamsProtoToString => ("toString", 0, false, url::params_to_string),
    // Reflect and Proxy
    ReflectApply => ("apply", 3, false, reflect::apply),
    ReflectConstruct => ("construct", 2, false, reflect::construct),
    ReflectDefineProperty => ("defineProperty", 3, false, reflect::define_property),
    ReflectDeleteProperty => ("deleteProperty", 2, false, reflect::delete_property),
    ReflectGet => ("get", 2, false, reflect::get),
    ReflectGetOwnPropertyDescriptor => ("getOwnPropertyDescriptor", 2, false, reflect::get_own_property_descriptor),
    ReflectGetPrototypeOf => ("getPrototypeOf", 1, false, reflect::get_prototype_of),
    ReflectHas => ("has", 2, false, reflect::has),
    ReflectIsExtensible => ("isExtensible", 1, false, reflect::is_extensible),
    ReflectOwnKeys => ("ownKeys", 1, false, reflect::own_keys),
    ReflectPreventExtensions => ("preventExtensions", 1, false, reflect::prevent_extensions),
    ReflectSet => ("set", 3, false, reflect::set),
    ReflectSetPrototypeOf => ("setPrototypeOf", 2, false, reflect::set_prototype_of),
    Proxy => ("Proxy", 2, true, reflect::proxy),
    ProxyRevocable => ("revocable", 2, false, reflect::revocable),
    ProxyRevoke => ("", 0, false, reflect::revoke),
    // web platform globals
    Atob => ("atob", 1, false, web::atob),
    Btoa => ("btoa", 1, false, web::btoa),
    StructuredClone => ("structuredClone", 1, false, web::structured_clone),
    CryptoGetRandomValues => ("getRandomValues", 1, false, web::get_random_values),
    CryptoRandomUuid => ("randomUUID", 0, false, web::random_uuid),
    PerformanceNow => ("now", 0, false, web::performance_now),
    DomException => ("DOMException", 0, true, web::dom_exception_constructor),
    EncodeUriComponent => ("encodeURIComponent", 1, false, url::encode_uri_component),
    EncodeUri => ("encodeURI", 1, false, url::encode_uri),
    DecodeUriComponent => ("decodeURIComponent", 1, false, url::decode_uri_component),
    DecodeUri => ("decodeURI", 1, false, url::decode_uri),
    SymbolFor => ("for", 1, false, number::symbol_for),
    SymbolKeyFor => ("keyFor", 1, false, number::symbol_key_for),
    SymbolProtoToString => ("toString", 0, false, number::symbol_to_string),
    SymbolProtoDescription => ("description", 0, false, number::symbol_description),
    // Math
    MathAbs => ("abs", 1, false, math::abs),
    MathFloor => ("floor", 1, false, math::floor),
    MathCeil => ("ceil", 1, false, math::ceil),
    MathRound => ("round", 1, false, math::round),
    MathTrunc => ("trunc", 1, false, math::trunc),
    MathSign => ("sign", 1, false, math::sign),
    MathSqrt => ("sqrt", 1, false, math::sqrt),
    MathCbrt => ("cbrt", 1, false, math::cbrt),
    MathPow => ("pow", 2, false, math::pow),
    MathMin => ("min", 2, false, math::min),
    MathMax => ("max", 2, false, math::max),
    MathRandom => ("random", 0, false, math::random),
    MathLog => ("log", 1, false, math::log),
    MathLog2 => ("log2", 1, false, math::log2),
    MathLog10 => ("log10", 1, false, math::log10),
    MathExp => ("exp", 1, false, math::exp),
    MathSin => ("sin", 1, false, math::sin),
    MathCos => ("cos", 1, false, math::cos),
    MathTan => ("tan", 1, false, math::tan),
    MathAsin => ("asin", 1, false, math::asin),
    MathAcos => ("acos", 1, false, math::acos),
    MathAtan => ("atan", 1, false, math::atan),
    MathAtan2 => ("atan2", 2, false, math::atan2),
    MathHypot => ("hypot", 2, false, math::hypot),
    MathImul => ("imul", 2, false, math::imul),
    MathClz32 => ("clz32", 1, false, math::clz32),
    MathFround => ("fround", 1, false, math::fround),
    MathSinh => ("sinh", 1, false, math::sinh),
    MathCosh => ("cosh", 1, false, math::cosh),
    MathTanh => ("tanh", 1, false, math::tanh),
    MathAsinh => ("asinh", 1, false, math::asinh),
    MathAcosh => ("acosh", 1, false, math::acosh),
    MathAtanh => ("atanh", 1, false, math::atanh),
    MathLog1p => ("log1p", 1, false, math::log1p),
    MathExpm1 => ("expm1", 1, false, math::expm1),
    // Map, Set, WeakMap, WeakSet
    Map => ("Map", 0, true, collections::map),
    MapGroupBy => ("groupBy", 2, false, collections::map_group_by),
    MapProtoGet => ("get", 1, false, collections::map_get),
    MapProtoSet => ("set", 2, false, collections::map_set),
    MapProtoHas => ("has", 1, false, collections::map_has),
    MapProtoDelete => ("delete", 1, false, collections::map_delete),
    MapProtoClear => ("clear", 0, false, collections::map_clear),
    MapProtoSize => ("size", 0, false, collections::map_size),
    MapProtoForEach => ("forEach", 1, false, collections::map_for_each),
    MapProtoKeys => ("keys", 0, false, collections::map_keys),
    MapProtoValues => ("values", 0, false, collections::map_values),
    MapProtoEntries => ("entries", 0, false, collections::map_entries),
    Set => ("Set", 0, true, collections::set),
    SetProtoAdd => ("add", 1, false, collections::set_add),
    SetProtoHas => ("has", 1, false, collections::set_has),
    SetProtoDelete => ("delete", 1, false, collections::set_delete),
    SetProtoClear => ("clear", 0, false, collections::set_clear),
    SetProtoSize => ("size", 0, false, collections::set_size),
    SetProtoForEach => ("forEach", 1, false, collections::set_for_each),
    SetProtoValues => ("values", 0, false, collections::set_values),
    SetProtoEntries => ("entries", 0, false, collections::set_entries),
    SetProtoUnion => ("union", 1, false, collections::set_union),
    SetProtoIntersection => ("intersection", 1, false, collections::set_intersection),
    SetProtoDifference => ("difference", 1, false, collections::set_difference),
    SetProtoSymmetricDifference => ("symmetricDifference", 1, false, collections::set_symmetric_difference),
    SetProtoIsSubsetOf => ("isSubsetOf", 1, false, collections::set_is_subset_of),
    SetProtoIsSupersetOf => ("isSupersetOf", 1, false, collections::set_is_superset_of),
    SetProtoIsDisjointFrom => ("isDisjointFrom", 1, false, collections::set_is_disjoint_from),
    WeakMap => ("WeakMap", 0, true, collections::weak_map),
    WeakMapProtoGet => ("get", 1, false, collections::weak_map_get),
    WeakMapProtoSet => ("set", 2, false, collections::weak_map_set),
    WeakMapProtoHas => ("has", 1, false, collections::weak_map_has),
    WeakMapProtoDelete => ("delete", 1, false, collections::weak_map_delete),
    WeakSet => ("WeakSet", 0, true, collections::weak_set),
    WeakSetProtoAdd => ("add", 1, false, collections::weak_set_add),
    WeakSetProtoHas => ("has", 1, false, collections::weak_set_has),
    WeakSetProtoDelete => ("delete", 1, false, collections::weak_set_delete),
    ObjectGroupBy => ("groupBy", 2, false, collections::object_group_by),
    // Date
    Date => ("Date", 7, true, date::constructor),
    DateNow => ("now", 0, false, date::now_static),
    DateParse => ("parse", 1, false, date::parse_static),
    DateUtc => ("UTC", 7, false, date::utc),
    DateProtoGetTime => ("getTime", 0, false, date::get_time),
    DateProtoValueOf => ("valueOf", 0, false, date::value_of),
    DateProtoGetTimezoneOffset => ("getTimezoneOffset", 0, false, date::get_timezone_offset),
    DateProtoGetFullYear => ("getFullYear", 0, false, date::get_full_year),
    DateProtoGetMonth => ("getMonth", 0, false, date::get_month),
    DateProtoGetDate => ("getDate", 0, false, date::get_date),
    DateProtoGetDay => ("getDay", 0, false, date::get_day),
    DateProtoGetHours => ("getHours", 0, false, date::get_hours),
    DateProtoGetMinutes => ("getMinutes", 0, false, date::get_minutes),
    DateProtoGetSeconds => ("getSeconds", 0, false, date::get_seconds),
    DateProtoGetMilliseconds => ("getMilliseconds", 0, false, date::get_milliseconds),
    DateProtoGetUtcFullYear => ("getUTCFullYear", 0, false, date::get_utc_full_year),
    DateProtoGetUtcMonth => ("getUTCMonth", 0, false, date::get_utc_month),
    DateProtoGetUtcDate => ("getUTCDate", 0, false, date::get_utc_date),
    DateProtoGetUtcDay => ("getUTCDay", 0, false, date::get_utc_day),
    DateProtoGetUtcHours => ("getUTCHours", 0, false, date::get_utc_hours),
    DateProtoGetUtcMinutes => ("getUTCMinutes", 0, false, date::get_utc_minutes),
    DateProtoGetUtcSeconds => ("getUTCSeconds", 0, false, date::get_utc_seconds),
    DateProtoGetUtcMilliseconds => ("getUTCMilliseconds", 0, false, date::get_utc_milliseconds),
    DateProtoSetTime => ("setTime", 1, false, date::set_time),
    DateProtoSetMilliseconds => ("setMilliseconds", 1, false, date::set_milliseconds),
    DateProtoSetSeconds => ("setSeconds", 2, false, date::set_seconds),
    DateProtoSetMinutes => ("setMinutes", 3, false, date::set_minutes),
    DateProtoSetHours => ("setHours", 4, false, date::set_hours),
    DateProtoSetDate => ("setDate", 1, false, date::set_date),
    DateProtoSetMonth => ("setMonth", 2, false, date::set_month),
    DateProtoSetFullYear => ("setFullYear", 3, false, date::set_full_year),
    DateProtoSetUtcMilliseconds => ("setUTCMilliseconds", 1, false, date::set_utc_milliseconds),
    DateProtoSetUtcSeconds => ("setUTCSeconds", 2, false, date::set_utc_seconds),
    DateProtoSetUtcMinutes => ("setUTCMinutes", 3, false, date::set_utc_minutes),
    DateProtoSetUtcHours => ("setUTCHours", 4, false, date::set_utc_hours),
    DateProtoSetUtcDate => ("setUTCDate", 1, false, date::set_utc_date),
    DateProtoSetUtcMonth => ("setUTCMonth", 2, false, date::set_utc_month),
    DateProtoSetUtcFullYear => ("setUTCFullYear", 3, false, date::set_utc_full_year),
    DateProtoToIsoString => ("toISOString", 0, false, date::to_iso_string),
    DateProtoToJson => ("toJSON", 1, false, date::to_json),
    DateProtoToString => ("toString", 0, false, date::to_string),
    DateProtoToDateString => ("toDateString", 0, false, date::to_date_string),
    DateProtoToTimeString => ("toTimeString", 0, false, date::to_time_string),
    DateProtoToUtcString => ("toUTCString", 0, false, date::to_utc_string),
    DateProtoToLocaleString => ("toLocaleString", 0, false, date::to_locale_string),
    DateProtoToLocaleDateString => ("toLocaleDateString", 0, false, date::to_locale_date_string),
    DateProtoToLocaleTimeString => ("toLocaleTimeString", 0, false, date::to_locale_time_string),
    DateProtoToPrimitive => ("[Symbol.toPrimitive]", 1, false, date::to_primitive),
    // Promise, timers and microtasks
    Promise => ("Promise", 1, true, promise::constructor),
    PromiseResolve => ("resolve", 1, false, promise::resolve),
    PromiseReject => ("reject", 1, false, promise::reject),
    PromiseAll => ("all", 1, false, promise::all),
    PromiseAllSettled => ("allSettled", 1, false, promise::all_settled),
    PromiseRace => ("race", 1, false, promise::race),
    PromiseAny => ("any", 1, false, promise::any),
    PromiseWithResolvers => ("withResolvers", 0, false, promise::with_resolvers),
    PromiseTry => ("try", 1, false, promise::try_),
    PromiseProtoThen => ("then", 2, false, promise::then),
    PromiseProtoCatch => ("catch", 1, false, promise::catch),
    PromiseProtoFinally => ("finally", 1, false, promise::finally),
    PromiseResolveFunction => ("", 1, false, promise::resolve_function),
    PromiseRejectFunction => ("", 1, false, promise::reject_function),
    PromiseCombinatorElement => ("", 1, false, promise::combinator_element),
    QueueMicrotask => ("queueMicrotask", 1, false, promise::queue_microtask),
    SetTimeout => ("setTimeout", 2, false, promise::set_timeout),
    SetInterval => ("setInterval", 2, false, promise::set_interval),
    SetImmediate => ("setImmediate", 1, false, promise::set_immediate),
    ClearTimeout => ("clearTimeout", 1, false, promise::clear_timeout),
    ClearInterval => ("clearInterval", 1, false, promise::clear_timeout),
    ClearImmediate => ("clearImmediate", 1, false, promise::clear_timeout),
    // Generators
    GeneratorProtoNext => ("next", 1, false, generator::next),
    GeneratorProtoReturn => ("return", 1, false, generator::return_),
    GeneratorProtoThrow => ("throw", 1, false, generator::throw),
    // RegExp
    RegExp => ("RegExp", 2, true, regexp::constructor),
    RegExpProtoExec => ("exec", 1, false, regexp::exec),
    RegExpProtoTest => ("test", 1, false, regexp::test),
    RegExpProtoToString => ("toString", 0, false, regexp::proto_to_string),
    RegExpProtoSource => ("source", 0, false, regexp::source),
    RegExpProtoFlags => ("flags", 0, false, regexp::flags),
    RegExpProtoGlobal => ("global", 0, false, regexp::global),
    RegExpProtoIgnoreCase => ("ignoreCase", 0, false, regexp::ignore_case),
    RegExpProtoMultiline => ("multiline", 0, false, regexp::multiline),
    RegExpProtoDotAll => ("dotAll", 0, false, regexp::dot_all),
    RegExpProtoUnicode => ("unicode", 0, false, regexp::unicode),
    RegExpProtoUnicodeSets => ("unicodeSets", 0, false, regexp::unicode_sets),
    RegExpProtoSticky => ("sticky", 0, false, regexp::sticky),
    RegExpProtoHasIndices => ("hasIndices", 0, false, regexp::has_indices),
    RegExpProtoMatch => ("[Symbol.match]", 1, false, regexp::symbol_match),
    RegExpProtoMatchAll => ("[Symbol.matchAll]", 1, false, regexp::symbol_match_all),
    RegExpProtoReplace => ("[Symbol.replace]", 2, false, regexp::symbol_replace),
    RegExpProtoSearch => ("[Symbol.search]", 1, false, regexp::symbol_search),
    RegExpProtoSplit => ("[Symbol.split]", 2, false, regexp::symbol_split),
    // JSON
    JsonStringify => ("stringify", 3, false, json::stringify),
    JsonParse => ("parse", 2, false, json::parse),
    // Errors
    Error => ("Error", 1, true, error::error),
    TypeError => ("TypeError", 1, true, error::type_error),
    RangeError => ("RangeError", 1, true, error::range_error),
    ReferenceError => ("ReferenceError", 1, true, error::reference_error),
    SyntaxError => ("SyntaxError", 1, true, error::syntax_error),
    EvalError => ("EvalError", 1, true, error::eval_error),
    UriError => ("URIError", 1, true, error::uri_error),
    AggregateError => ("AggregateError", 2, true, error::aggregate_error),
    ErrorProtoToString => ("toString", 0, false, error::proto_to_string),
    ErrorCaptureStackTrace => ("captureStackTrace", 2, false, error::capture_stack_trace),
    // JSX
    Jsx => ("jsx", 2, false, jsx::jsx),
    RenderToString => ("renderToString", 1, false, jsx::render_to_string),
    JsxSettle => ("", 1, false, jsx::settle),
    // globals
    ParseInt => ("parseInt", 2, false, global::parse_int),
    ParseFloat => ("parseFloat", 1, false, global::parse_float),
    IsNaN => ("isNaN", 1, false, global::is_nan),
    IsFinite => ("isFinite", 1, false, global::is_finite),
    BigInt => ("BigInt", 1, false, global::big_int),
}

/// Runs a native.
pub(crate) fn dispatch(
    vm: &mut Vm<'_>,
    native: NativeFn,
    this: &JsValue,
    args: &[JsValue],
    construct: bool,
) -> RunResult<JsValue> {
    if native.reads_array_like() && array::is_array_like(vm, this) {
        array::on_array_like(vm, native, this, args)
    } else {
        native.implementation()(vm, this, args, construct)
    }
}

impl NativeFn {
    /// An `Array.prototype` method that only reads its receiver, so it also
    /// runs on an array-like one (`arguments`-style objects, strings).
    fn reads_array_like(self) -> bool {
        matches!(
            self,
            Self::ArrayProtoSlice
                | Self::ArrayProtoIndexOf
                | Self::ArrayProtoLastIndexOf
                | Self::ArrayProtoIncludes
                | Self::ArrayProtoJoin
                | Self::ArrayProtoMap
                | Self::ArrayProtoFilter
                | Self::ArrayProtoForEach
                | Self::ArrayProtoReduce
                | Self::ArrayProtoReduceRight
                | Self::ArrayProtoFind
                | Self::ArrayProtoFindIndex
                | Self::ArrayProtoFindLast
                | Self::ArrayProtoFindLastIndex
                | Self::ArrayProtoSome
                | Self::ArrayProtoEvery
                | Self::ArrayProtoFlat
                | Self::ArrayProtoFlatMap
                | Self::ArrayProtoAt
                | Self::ArrayProtoToSorted
                | Self::ArrayProtoToReversed
                | Self::ArrayProtoToSpliced
                | Self::ArrayProtoWith
                | Self::ArrayProtoKeys
                | Self::ArrayProtoValues
                | Self::ArrayProtoEntries
        )
    }
}

/// The `i`th argument, `undefined` when absent.
pub(crate) fn arg(args: &[JsValue], i: usize) -> &JsValue {
    args.get(i).unwrap_or(&JsValue::Undefined)
}

/// Builds the realm: prototypes, constructors and the global object, into
/// the placeholder realm of `vm.session`.
pub(crate) fn create_realm(vm: &mut Vm<'_>) {
    // the roots of every prototype chain come first, since every allocation reads them
    let object_prototype = raw_object(vm, None);
    vm.session.realm.object_prototype = object_prototype;
    let function_prototype = vm.session.heap.allocate(JsHeapData::Object(JsObject::with_class(
        Some(object_prototype),
        ObjectClass::Function(FunctionObject::Native(NativeFn::FunctionProtoToString)),
    )));
    vm.session.heap.inc_ref(object_prototype);
    vm.session.realm.function_prototype = function_prototype;
    let global = raw_object(vm, Some(object_prototype));
    vm.session.realm.global = global;

    object::install(vm, global, object_prototype);
    function::install(vm, global, function_prototype);
    array::install(vm, global);
    string::install(vm, global);
    number::install(vm, global);
    error::install(vm, global);
    collections::install(vm, global);
    iterator::install(vm, global);
    regexp::install(vm, global);
    generator::install(vm, global);
    promise::install(vm, global);
    date::install(vm, global);
    typed_array::install(vm, global);
    text::install(vm, global);
    url::install(vm, global);
    web::install(vm, global);
    reflect::install(vm, global);
    math::install(vm, global);
    json::install(vm, global);
    console::install(vm, global);
    jsx::install(vm, global);
    global::install(vm, global);
}

/// Allocates a bare ordinary object (an owned reference to `proto` is taken).
pub(crate) fn raw_object(vm: &mut Vm<'_>, proto: Option<HeapId>) -> HeapId {
    if let Some(proto) = proto {
        vm.session.heap.inc_ref(proto);
    }
    vm.session.heap.allocate(JsHeapData::Object(JsObject::ordinary(proto)))
}

/// A new ordinary object with `Object.prototype`.
pub(crate) fn plain_object(vm: &mut Vm<'_>) -> HeapId {
    let proto = vm.session.realm.object_prototype;
    raw_object(vm, Some(proto))
}

/// Defines `target[native.name()]` as a native function (hidden, as builtins are).
pub(crate) fn install_function(vm: &mut Vm<'_>, target: HeapId, native: NativeFn) -> HeapId {
    let name = vm.session.interns.intern_str(native.name());
    let function = vm.new_function_object(FunctionObject::Native(native), name, native.length());
    vm.define_with_flags(
        target,
        PropertyKey::Atom(name),
        JsValue::Ref(function),
        PropFlags::HIDDEN,
    );
    function
}

/// Defines `target[symbol]` as a native function.
pub(crate) fn install_symbol_function(
    vm: &mut Vm<'_>,
    target: HeapId,
    symbol: WellKnownSymbol,
    native: NativeFn,
) -> HeapId {
    let name = vm.session.interns.intern_str(native.name());
    let function = vm.new_function_object(FunctionObject::Native(native), name, native.length());
    vm.define_with_flags(
        target,
        PropertyKey::Symbol(symbol.id()),
        JsValue::Ref(function),
        PropFlags::HIDDEN,
    );
    function
}

/// Defines a data property by name with the given attributes.
pub(crate) fn install_value(vm: &mut Vm<'_>, target: HeapId, name: &str, value: JsValue, flags: PropFlags) {
    let name = vm.session.interns.intern_str(name);
    vm.define_with_flags(target, PropertyKey::Atom(name), value, flags);
}

/// Defines `Symbol.toStringTag` on a prototype.
pub(crate) fn install_tag(vm: &mut Vm<'_>, prototype: HeapId, tag: &str) {
    let tag = vm.atom_value(tag);
    vm.define_with_flags(
        prototype,
        PropertyKey::Symbol(WellKnownSymbol::ToStringTag.id()),
        tag,
        PropFlags::CONFIGURABLE,
    );
}

/// Defines a getter by name.
pub(crate) fn install_getter(vm: &mut Vm<'_>, target: HeapId, name: &str, native: NativeFn) {
    let atom = vm.session.interns.intern_str(name);
    let function = vm.new_function_object(FunctionObject::Native(native), atom, 0);
    vm.define_accessor(target, PropertyKey::Atom(atom), JsValue::Ref(function), false, false);
}

/// Creates a constructor that is not a global (`AsyncFunction`,
/// `GeneratorFunction`), reachable only as `prototype.constructor`.
pub(crate) fn install_hidden_constructor(vm: &mut Vm<'_>, native: NativeFn, prototype: HeapId) {
    let name = vm.session.interns.intern_str(native.name());
    let constructor = vm.new_function_object(FunctionObject::Native(native), name, native.length());
    vm.session.heap.inc_ref(prototype);
    vm.define_with_flags(
        constructor,
        PropertyKey::Atom(StaticAtom::Prototype.id()),
        JsValue::Ref(prototype),
        PropFlags::NONE,
    );
    vm.define_with_flags(
        prototype,
        PropertyKey::Atom(StaticAtom::Constructor.id()),
        JsValue::Ref(constructor),
        PropFlags::CONFIGURABLE,
    );
}

/// Creates a constructor on the global object linked to its prototype:
/// `ctor.prototype` (frozen) and `proto.constructor` (hidden).
pub(crate) fn install_constructor(vm: &mut Vm<'_>, global: HeapId, native: NativeFn, prototype: HeapId) -> HeapId {
    let constructor = install_function(vm, global, native);
    vm.session.heap.inc_ref(prototype);
    vm.define_with_flags(
        constructor,
        PropertyKey::Atom(StaticAtom::Prototype.id()),
        JsValue::Ref(prototype),
        PropFlags::NONE,
    );
    vm.session.heap.inc_ref(constructor);
    vm.define_with_flags(
        prototype,
        PropertyKey::Atom(StaticAtom::Constructor.id()),
        JsValue::Ref(constructor),
        PropFlags::HIDDEN,
    );
    constructor
}

/// `ToIntegerOrInfinity` of an argument, `default` when absent.
pub(crate) fn integer_arg(vm: &mut Vm<'_>, args: &[JsValue], i: usize, default: f64) -> RunResult<f64> {
    match args.get(i) {
        None | Some(JsValue::Undefined) => Ok(default),
        Some(value) => vm.coerce_integer(value),
    }
}

/// Resolves a relative index (`slice`-style: negatives count from the end).
pub(crate) fn relative_index(index: f64, len: usize) -> usize {
    let len_f = len as f64;
    let resolved = if index < 0.0 {
        (len_f + index).max(0.0)
    } else {
        index.min(len_f)
    };
    to_usize(resolved)
}

/// What Node's `ERR_INVALID_ARG_TYPE` messages say they received: `type number (1)`,
/// `an instance of Array`.
pub(crate) fn received(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<String> {
    Ok(match value {
        JsValue::Undefined | JsValue::Hole => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::Bool(b) => format!("type boolean ({b})"),
        JsValue::Number(_) => format!("type number ({})", vm.inspect(value)?),
        JsValue::Atom(_) | JsValue::Str(_) => format!("type string ('{}')", vm.inspect(value)?),
        JsValue::Symbol(_) => format!("type symbol ({})", vm.inspect(value)?),
        JsValue::BigInt(_) => "type bigint".to_owned(),
        JsValue::Ref(id) => match vm.constructor_name(*id, false) {
            Some(name) if !vm.is_callable(value) => format!("an instance of {name}"),
            _ => {
                let shown = vm.inspect_short(value)?;
                let name = shown.trim_start_matches("#<").trim_end_matches('>').to_owned();
                format!("an instance of {name}")
            }
        },
    })
}

/// Throws when `value` is not callable, naming it as V8 does for a builtin's
/// callback argument: the type, then the value for primitives.
pub(crate) fn require_callable(vm: &mut Vm<'_>, value: &JsValue) -> RunResult<()> {
    if vm.is_callable(value) {
        return Ok(());
    }
    let shown = vm.describe_for_error(value)?;
    Err(vm.type_error(&format!("{shown} is not a function")))
}

/// The object a method was called on, or a `TypeError` naming the method.
pub(crate) fn this_object(vm: &mut Vm<'_>, this: &JsValue, method: &str) -> RunResult<HeapId> {
    match this {
        JsValue::Ref(id) => Ok(*id),
        _ => Err(vm.type_error(&format!("{method} called on non-object"))),
    }
}

/// Interns a name for a property key.
pub(crate) fn key(vm: &mut Vm<'_>, name: &str) -> PropertyKey {
    PropertyKey::Atom(vm.session.interns.intern_str(name))
}
