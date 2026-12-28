//! String, bytes, and long integer interning for efficient storage of literals and identifiers.
//!
//! This module provides interners that store unique strings, bytes, and long integers in vectors
//! and return indices (`StringId`, `BytesId`, `LongIntId`) for efficient storage and comparison.
//! This avoids the overhead of cloning strings or using atomic reference counting.
//!
//! One table serves parsing, preparation, compilation and execution. Runtime paths
//! can append static strings without invalidating existing borrows.
//!
//! StringIds are laid out as follows:
//! * 0 to 127 - single character strings for all 128 ASCII characters
//! * 128 - the empty string
//! * 129 to 2³¹-1 - strings interned per executor
//! * 2³¹ and above - snippet filename identities, never Python string values
//!
//! Other static strings occupy ordinary executor-local slots. Their interner entries
//! retain a [`StaticStrings`] tag for dispatch, while snapshots serialize only
//! their text so another build can load an unknown static string as owned text.

mod compile;
mod storage;
mod string_access_cache;

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::BTreeMap,
    mem,
    num::NonZeroU32,
    slice::from_ref,
    str::FromStr,
    sync::{Arc, LazyLock},
};

use ahash::AHashMap;
pub(crate) use compile::CompileInterns;
use monty_types::ResourceTracker;
use num_bigint::BigInt;
use storage::Entries;
use string_access_cache::AccessCacheStore;
use strum::{EnumString, FromRepr, IntoStaticStr};

use crate::{
    frozen::FrozenFunction,
    function::Function,
    hash::{HashValue, RESERVED_STRING_HASHES, WithHash, hash_python_str},
    modules::vendored::VendoredStore,
    prepare::SnippetNames,
    types::str::AccessCache,
};

/// Base of the shared vendored stdlib string ID range (`0x8000..=0xFFFE`).
/// `0xFFFF` stays reserved as the `DictMerge` / `MethodDictMerge` unknown-caller sentinel.
pub(crate) const VENDORED_STRING_ID_BASE: usize = 0x8000;
pub(crate) const VENDORED_STRING_ID_MAX: usize = 0xFFFE;
/// Session string literals beyond [`SESSION_BYTECODE_STRING_LIMIT`] skip the vendored range.
pub(crate) const SESSION_STRING_OVERFLOW_BASE: usize = 0x1_0000;
/// Maximum dense session string index that fits in a `u16` bytecode operand (`129..0x8000`).
pub(crate) const SESSION_BYTECODE_STRING_LIMIT: usize = VENDORED_STRING_ID_BASE - INTERN_STRING_ID_OFFSET;

/// Base of the shared vendored stdlib function ID range (`0x8000..=0xFFFF`).
pub(crate) const VENDORED_FUNCTION_ID_BASE: usize = 0x8000;
/// Maximum number of session-local functions (`0x0000..=0x7FFF`).
pub(crate) const MAX_SESSION_FUNCTIONS: usize = VENDORED_FUNCTION_ID_BASE;

/// Bit 31 marks vendored `BytesId` and `LongIntId` entries (neither is a `u16` operand).
pub(crate) const VENDORED_BYTES_BIT: u32 = 1 << 31;
pub(crate) const VENDORED_LONG_INT_BIT: u32 = 1 << 31;

/// Filename-only IDs are separate from canonical Python strings.
/// Each snippet has distinct source identity but the same displayed filename.
pub(crate) const SOURCE_ID_BASE: usize = 1 << 31;
/// Vendored stdlib module source IDs (`0xA000_0000..0xC000_0000`).
pub(crate) const VENDORED_SOURCE_ID_BASE: usize = 5 << 29;
/// Imported host files take IDs above vendored sources (`0xC000_0000..=0xFFFF_FFFF`).
pub(crate) const FILE_SOURCE_ID_BASE: usize = 3 << 30;

/// Index into the string interner's storage.
///
/// Uses `u32` to save space (4 bytes vs 8 bytes for `usize`). This limits us to
/// ~4 billion unique interns, which is more than sufficient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, serde::Serialize, serde::Deserialize)]
pub struct StringId(u32);

impl StringId {
    /// Executor-independent ID for the empty string, immediately after ASCII.
    pub const EMPTY: Self = Self(128);

    /// Creates a StringId from a raw index value.
    ///
    /// Used by the bytecode VM to reconstruct StringIds from operands stored
    /// in bytecode. The caller is responsible for ensuring the index is valid.
    #[inline]
    pub fn from_index(index: u16) -> Self {
        Self(u32::from(index))
    }

    /// Returns the raw index value.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The raw ID, for compact encodings that persist it (the dumped location table).
    #[inline]
    pub(crate) fn raw(self) -> u32 {
        self.0
    }

    /// Rebuilds an ID persisted with [`Self::raw`].
    #[inline]
    pub(crate) fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    /// Returns the StringId for an ASCII byte.
    #[must_use]
    pub const fn from_ascii(byte: u8) -> Self {
        Self(byte as u32)
    }

    /// True for shared vendored stdlib string IDs (`0x8000..=0xFFFE`).
    #[inline]
    pub(crate) const fn is_vendored(self) -> bool {
        (self.0 & !0x7FFF) == 0x8000
    }

    /// Zero-based offset into the vendored string store.
    #[inline]
    pub(crate) const fn vendored_offset(self) -> usize {
        (self.0 as usize) - VENDORED_STRING_ID_BASE
    }
}

/// Executor-local intern IDs follow ASCII and the empty string.
const INTERN_STRING_ID_OFFSET: usize = RESERVED_STRS.len();

/// Strings runtime paths can materialize without a corresponding source name.
const CORE_STATIC_STRINGS: &[StaticStrings] = &[
    StaticStrings::Module,
    StaticStrings::NoneRepr,
    StaticStrings::TrueRepr,
    StaticStrings::FalseRepr,
    StaticStrings::EllipsisRepr,
    StaticStrings::NotImplementedRepr,
    StaticStrings::DunderMain,
    StaticStrings::DunderDoc,
];

/// Executor-independent text for ASCII IDs 0–127 and the empty-string ID 128.
/// Hashes in [`crate::hash::RESERVED_STRING_HASHES`] use the same indices.
pub(crate) static RESERVED_STRS: [&str; 129] = const {
    // Initialize array of 128 bytes which will be used as the raw storage
    const ASCII_BYTES: [u8; 128] = const {
        let mut bytes: [u8; 128] = [0; 128];
        let mut i: u8 = 0;
        while i < 128 {
            bytes[i as usize] = i;
            i += 1;
        }
        bytes
    };
    // Index into the above array to build the `&'static str` forms
    let mut strs: [&str; 129] = [""; 129];
    let mut i = 0;
    while i < 128 {
        strs[i] = match str::from_utf8(from_ref(&ASCII_BYTES[i])) {
            Ok(s) => s,
            Err(_) => panic!("invalid ascii byte"),
        };
        i += 1;
    }
    strs
};

/// Static string values known at compile time.
///
/// The `Ascii*` variants and [`Self::EmptyString`] pin the discriminants
/// [`get_static_string`] reverses with [`FromRepr`](strum::FromRepr), so they
/// stay in code-point order. Every variant after them is in alphabetical
/// order by variant name, purely so that two branches adding a string rarely
/// touch the same line; nothing reads those discriminants. Interner entries
/// serialize as text and recover a tag only when the loading build recognizes
/// that text, so reordering them does not invalidate a dump.
///
/// `use_phf` makes the derived `FromStr` (run for every string interned, compiled
/// or loaded from a dump) a compile-time perfect-hash lookup. strum's default is
/// a `match` that LLVM turns into a chain of comparisons per text length.
#[repr(u16)]
#[derive(Debug, Clone, Copy, EnumString, FromRepr, IntoStaticStr, PartialEq, Eq, Hash)]
#[strum(serialize_all = "snake_case", use_phf)]
pub enum StaticStrings {
    /// ASCII character 0x00.
    #[strum(serialize = "\x00")]
    AsciiNull = 0,
    /// ASCII character 0x01.
    #[strum(serialize = "\x01")]
    AsciiStartOfHeading = 1,
    /// ASCII character 0x02.
    #[strum(serialize = "\x02")]
    AsciiStartOfText = 2,
    /// ASCII character 0x03.
    #[strum(serialize = "\x03")]
    AsciiEndOfText = 3,
    /// ASCII character 0x04.
    #[strum(serialize = "\x04")]
    AsciiEndOfTransmission = 4,
    /// ASCII character 0x05.
    #[strum(serialize = "\x05")]
    AsciiEnquiry = 5,
    /// ASCII character 0x06.
    #[strum(serialize = "\x06")]
    AsciiAcknowledge = 6,
    /// ASCII character 0x07.
    #[strum(serialize = "\x07")]
    AsciiBell = 7,
    /// ASCII character 0x08.
    #[strum(serialize = "\x08")]
    AsciiBackspace = 8,
    /// ASCII character 0x09.
    #[strum(serialize = "\x09")]
    AsciiTab = 9,
    /// ASCII character 0x0a.
    #[strum(serialize = "\x0a")]
    AsciiLineFeed = 10,
    /// ASCII character 0x0b.
    #[strum(serialize = "\x0b")]
    AsciiVerticalTab = 11,
    /// ASCII character 0x0c.
    #[strum(serialize = "\x0c")]
    AsciiFormFeed = 12,
    /// ASCII character 0x0d.
    #[strum(serialize = "\x0d")]
    AsciiCarriageReturn = 13,
    /// ASCII character 0x0e.
    #[strum(serialize = "\x0e")]
    AsciiShiftOut = 14,
    /// ASCII character 0x0f.
    #[strum(serialize = "\x0f")]
    AsciiShiftIn = 15,
    /// ASCII character 0x10.
    #[strum(serialize = "\x10")]
    AsciiDataLinkEscape = 16,
    /// ASCII character 0x11.
    #[strum(serialize = "\x11")]
    AsciiDeviceControl1 = 17,
    /// ASCII character 0x12.
    #[strum(serialize = "\x12")]
    AsciiDeviceControl2 = 18,
    /// ASCII character 0x13.
    #[strum(serialize = "\x13")]
    AsciiDeviceControl3 = 19,
    /// ASCII character 0x14.
    #[strum(serialize = "\x14")]
    AsciiDeviceControl4 = 20,
    /// ASCII character 0x15.
    #[strum(serialize = "\x15")]
    AsciiNegativeAcknowledge = 21,
    /// ASCII character 0x16.
    #[strum(serialize = "\x16")]
    AsciiSynchronousIdle = 22,
    /// ASCII character 0x17.
    #[strum(serialize = "\x17")]
    AsciiEndOfTransmissionBlock = 23,
    /// ASCII character 0x18.
    #[strum(serialize = "\x18")]
    AsciiCancel = 24,
    /// ASCII character 0x19.
    #[strum(serialize = "\x19")]
    AsciiEndOfMedium = 25,
    /// ASCII character 0x1a.
    #[strum(serialize = "\x1a")]
    AsciiSubstitute = 26,
    /// ASCII character 0x1b.
    #[strum(serialize = "\x1b")]
    AsciiEscape = 27,
    /// ASCII character 0x1c.
    #[strum(serialize = "\x1c")]
    AsciiFileSeparator = 28,
    /// ASCII character 0x1d.
    #[strum(serialize = "\x1d")]
    AsciiGroupSeparator = 29,
    /// ASCII character 0x1e.
    #[strum(serialize = "\x1e")]
    AsciiRecordSeparator = 30,
    /// ASCII character 0x1f.
    #[strum(serialize = "\x1f")]
    AsciiUnitSeparator = 31,
    /// ASCII character 0x20.
    #[strum(serialize = "\x20")]
    AsciiSpace = 32,
    /// ASCII character 0x21.
    #[strum(serialize = "\x21")]
    AsciiExclamationMark = 33,
    /// ASCII character 0x22.
    #[strum(serialize = "\x22")]
    AsciiDoubleQuote = 34,
    /// ASCII character 0x23.
    #[strum(serialize = "\x23")]
    AsciiHash = 35,
    /// ASCII character 0x24.
    #[strum(serialize = "\x24")]
    AsciiDollar = 36,
    /// ASCII character 0x25.
    #[strum(serialize = "\x25")]
    AsciiPercent = 37,
    /// ASCII character 0x26.
    #[strum(serialize = "\x26")]
    AsciiAmpersand = 38,
    /// ASCII character 0x27.
    #[strum(serialize = "\x27")]
    AsciiSingleQuote = 39,
    /// ASCII character 0x28.
    #[strum(serialize = "\x28")]
    AsciiLeftParen = 40,
    /// ASCII character 0x29.
    #[strum(serialize = "\x29")]
    AsciiRightParen = 41,
    /// ASCII character 0x2a.
    #[strum(serialize = "\x2a")]
    AsciiAsterisk = 42,
    /// ASCII character 0x2b.
    #[strum(serialize = "\x2b")]
    AsciiPlus = 43,
    /// ASCII character 0x2c.
    #[strum(serialize = "\x2c")]
    AsciiComma = 44,
    /// ASCII character 0x2d.
    #[strum(serialize = "\x2d")]
    AsciiHyphen = 45,
    /// ASCII character 0x2e.
    #[strum(serialize = "\x2e")]
    AsciiDot = 46,
    /// ASCII character 0x2f.
    #[strum(serialize = "\x2f")]
    AsciiSlash = 47,
    /// ASCII character 0x30.
    #[strum(serialize = "\x30")]
    AsciiDigit0 = 48,
    /// ASCII character 0x31.
    #[strum(serialize = "\x31")]
    AsciiDigit1 = 49,
    /// ASCII character 0x32.
    #[strum(serialize = "\x32")]
    AsciiDigit2 = 50,
    /// ASCII character 0x33.
    #[strum(serialize = "\x33")]
    AsciiDigit3 = 51,
    /// ASCII character 0x34.
    #[strum(serialize = "\x34")]
    AsciiDigit4 = 52,
    /// ASCII character 0x35.
    #[strum(serialize = "\x35")]
    AsciiDigit5 = 53,
    /// ASCII character 0x36.
    #[strum(serialize = "\x36")]
    AsciiDigit6 = 54,
    /// ASCII character 0x37.
    #[strum(serialize = "\x37")]
    AsciiDigit7 = 55,
    /// ASCII character 0x38.
    #[strum(serialize = "\x38")]
    AsciiDigit8 = 56,
    /// ASCII character 0x39.
    #[strum(serialize = "\x39")]
    AsciiDigit9 = 57,
    /// ASCII character 0x3a.
    #[strum(serialize = "\x3a")]
    AsciiColon = 58,
    /// ASCII character 0x3b.
    #[strum(serialize = "\x3b")]
    AsciiSemicolon = 59,
    /// ASCII character 0x3c.
    #[strum(serialize = "\x3c")]
    AsciiLessThan = 60,
    /// ASCII character 0x3d.
    #[strum(serialize = "\x3d")]
    AsciiEquals = 61,
    /// ASCII character 0x3e.
    #[strum(serialize = "\x3e")]
    AsciiGreaterThan = 62,
    /// ASCII character 0x3f.
    #[strum(serialize = "\x3f")]
    AsciiQuestionMark = 63,
    /// ASCII character 0x40.
    #[strum(serialize = "\x40")]
    AsciiAt = 64,
    /// ASCII character 0x41.
    #[strum(serialize = "\x41")]
    AsciiA = 65,
    /// ASCII character 0x42.
    #[strum(serialize = "\x42")]
    AsciiB = 66,
    /// ASCII character 0x43.
    #[strum(serialize = "\x43")]
    AsciiC = 67,
    /// ASCII character 0x44.
    #[strum(serialize = "\x44")]
    AsciiD = 68,
    /// ASCII character 0x45.
    #[strum(serialize = "\x45")]
    AsciiE = 69,
    /// ASCII character 0x46.
    #[strum(serialize = "\x46")]
    AsciiF = 70,
    /// ASCII character 0x47.
    #[strum(serialize = "\x47")]
    AsciiG = 71,
    /// ASCII character 0x48.
    #[strum(serialize = "\x48")]
    AsciiH = 72,
    /// ASCII character 0x49.
    #[strum(serialize = "\x49")]
    AsciiI = 73,
    /// ASCII character 0x4a.
    #[strum(serialize = "\x4a")]
    AsciiJ = 74,
    /// ASCII character 0x4b.
    #[strum(serialize = "\x4b")]
    AsciiK = 75,
    /// ASCII character 0x4c.
    #[strum(serialize = "\x4c")]
    AsciiL = 76,
    /// ASCII character 0x4d.
    #[strum(serialize = "\x4d")]
    AsciiM = 77,
    /// ASCII character 0x4e.
    #[strum(serialize = "\x4e")]
    AsciiN = 78,
    /// ASCII character 0x4f.
    #[strum(serialize = "\x4f")]
    AsciiO = 79,
    /// ASCII character 0x50.
    #[strum(serialize = "\x50")]
    AsciiP = 80,
    /// ASCII character 0x51.
    #[strum(serialize = "\x51")]
    AsciiQ = 81,
    /// ASCII character 0x52.
    #[strum(serialize = "\x52")]
    AsciiR = 82,
    /// ASCII character 0x53.
    #[strum(serialize = "\x53")]
    AsciiS = 83,
    /// ASCII character 0x54.
    #[strum(serialize = "\x54")]
    AsciiT = 84,
    /// ASCII character 0x55.
    #[strum(serialize = "\x55")]
    AsciiU = 85,
    /// ASCII character 0x56.
    #[strum(serialize = "\x56")]
    AsciiV = 86,
    /// ASCII character 0x57.
    #[strum(serialize = "\x57")]
    AsciiW = 87,
    /// ASCII character 0x58.
    #[strum(serialize = "\x58")]
    AsciiX = 88,
    /// ASCII character 0x59.
    #[strum(serialize = "\x59")]
    AsciiY = 89,
    /// ASCII character 0x5a.
    #[strum(serialize = "\x5a")]
    AsciiZ = 90,
    /// ASCII character 0x5b.
    #[strum(serialize = "\x5b")]
    AsciiLeftBracket = 91,
    /// ASCII character 0x5c.
    #[strum(serialize = "\x5c")]
    AsciiBackslash = 92,
    /// ASCII character 0x5d.
    #[strum(serialize = "\x5d")]
    AsciiRightBracket = 93,
    /// ASCII character 0x5e.
    #[strum(serialize = "\x5e")]
    AsciiCaret = 94,
    /// ASCII character 0x5f.
    #[strum(serialize = "\x5f")]
    AsciiUnderscore = 95,
    /// ASCII character 0x60.
    #[strum(serialize = "\x60")]
    AsciiBacktick = 96,
    /// ASCII character 0x61.
    #[strum(serialize = "\x61")]
    AsciiLowerA = 97,
    /// ASCII character 0x62.
    #[strum(serialize = "\x62")]
    AsciiLowerB = 98,
    /// ASCII character 0x63.
    #[strum(serialize = "\x63")]
    AsciiLowerC = 99,
    /// ASCII character 0x64.
    #[strum(serialize = "\x64")]
    AsciiLowerD = 100,
    /// ASCII character 0x65.
    #[strum(serialize = "\x65")]
    AsciiLowerE = 101,
    /// ASCII character 0x66.
    #[strum(serialize = "\x66")]
    AsciiLowerF = 102,
    /// ASCII character 0x67.
    #[strum(serialize = "\x67")]
    AsciiLowerG = 103,
    /// ASCII character 0x68.
    #[strum(serialize = "\x68")]
    AsciiLowerH = 104,
    /// ASCII character 0x69.
    #[strum(serialize = "\x69")]
    AsciiLowerI = 105,
    /// ASCII character 0x6a.
    #[strum(serialize = "\x6a")]
    AsciiLowerJ = 106,
    /// ASCII character 0x6b.
    #[strum(serialize = "\x6b")]
    AsciiLowerK = 107,
    /// ASCII character 0x6c.
    #[strum(serialize = "\x6c")]
    AsciiLowerL = 108,
    /// ASCII character 0x6d.
    #[strum(serialize = "\x6d")]
    AsciiLowerM = 109,
    /// ASCII character 0x6e.
    #[strum(serialize = "\x6e")]
    AsciiLowerN = 110,
    /// ASCII character 0x6f.
    #[strum(serialize = "\x6f")]
    AsciiLowerO = 111,
    /// ASCII character 0x70.
    #[strum(serialize = "\x70")]
    AsciiLowerP = 112,
    /// ASCII character 0x71.
    #[strum(serialize = "\x71")]
    AsciiLowerQ = 113,
    /// ASCII character 0x72.
    #[strum(serialize = "\x72")]
    AsciiLowerR = 114,
    /// ASCII character 0x73.
    #[strum(serialize = "\x73")]
    AsciiLowerS = 115,
    /// ASCII character 0x74.
    #[strum(serialize = "\x74")]
    AsciiLowerT = 116,
    /// ASCII character 0x75.
    #[strum(serialize = "\x75")]
    AsciiLowerU = 117,
    /// ASCII character 0x76.
    #[strum(serialize = "\x76")]
    AsciiLowerV = 118,
    /// ASCII character 0x77.
    #[strum(serialize = "\x77")]
    AsciiLowerW = 119,
    /// ASCII character 0x78.
    #[strum(serialize = "\x78")]
    AsciiLowerX = 120,
    /// ASCII character 0x79.
    #[strum(serialize = "\x79")]
    AsciiLowerY = 121,
    /// ASCII character 0x7a.
    #[strum(serialize = "\x7a")]
    AsciiLowerZ = 122,
    /// ASCII character 0x7b.
    #[strum(serialize = "\x7b")]
    AsciiLeftBrace = 123,
    /// ASCII character 0x7c.
    #[strum(serialize = "\x7c")]
    AsciiPipe = 124,
    /// ASCII character 0x7d.
    #[strum(serialize = "\x7d")]
    AsciiRightBrace = 125,
    /// ASCII character 0x7e.
    #[strum(serialize = "\x7e")]
    AsciiTilde = 126,
    /// ASCII character 0x7f.
    #[strum(serialize = "\x7f")]
    AsciiDelete = 127,
    /// The empty string, addressed by [`StringId::EMPTY`] immediately after ASCII.
    #[strum(serialize = "")]
    EmptyString = 128,
    /// `binascii.a2b_base64()` function.
    #[strum(serialize = "a2b_base64")]
    A2bBase64,
    /// `binascii.a2b_hex()` function, an alias of `unhexlify`.
    #[strum(serialize = "a2b_hex")]
    A2bHex,
    /// `binascii.a2b_qp()` function.
    #[strum(serialize = "a2b_qp")]
    A2bQp,
    /// `binascii.a2b_uu()` function.
    #[strum(serialize = "a2b_uu")]
    A2bUu,
    /// `base64.a85decode()` function.
    #[strum(serialize = "a85decode")]
    A85Decode,
    /// `base64.a85encode()` function.
    #[strum(serialize = "a85encode")]
    A85Encode,
    /// `sys.abiflags` attribute.
    Abiflags,
    /// `Context.abs()`.
    Abs,
    /// Kwarg name `abs_tol` — `math.isclose(abs_tol=...)`.
    AbsTol,
    /// `Path.absolute()` method — yields a host call.
    Absolute,
    /// `os.path.abspath()` function.
    Abspath,
    /// `itertools.accumulate()` function.
    Accumulate,
    /// `math.acos()` function.
    Acos,
    /// `math.acosh()` function.
    Acosh,
    /// `set.add()` method.
    Add,
    /// `Decimal.adjusted()`.
    Adjusted,
    /// `adobe` parameter of `base64.a85encode()` / `a85decode()`.
    #[strum(serialize = "adobe")]
    Adobe,
    /// `hashlib.algorithms_available`, equal to `algorithms_guaranteed`.
    AlgorithmsAvailable,
    /// `hashlib.algorithms_guaranteed`.
    AlgorithmsGuaranteed,
    /// `asyncio.ALL_COMPLETED`.
    #[strum(serialize = "ALL_COMPLETED")]
    AllCompleted,
    /// `json.dumps(allow_nan=...)` keyword.
    #[strum(serialize = "allow_nan")]
    AllowNan,
    /// `alpha` parameter of `random.gammavariate()` and the other shape variates.
    Alpha,
    /// `altchars` parameter of `base64.b64encode()` / `b64decode()`.
    #[strum(serialize = "altchars")]
    Altchars,
    /// `os.altsep` constant name.
    Altsep,
    /// `time.altzone` constant.
    Altzone,
    /// `Path.anchor` property.
    Anchor,
    /// `typing.Annotated` marker.
    #[strum(serialize = "Annotated")]
    Annotated,
    /// The `annotationlib` module.
    Annotationlib,
    /// `typing.Any` marker.
    #[strum(serialize = "Any")]
    Any,
    /// `sys.api_version` attribute.
    ApiVersion,
    /// `list.append()` method.
    Append,
    /// `Path.append_bytes()` method — yields a host call.
    AppendBytes,
    /// `Path.append_text()` method — yields a host call.
    AppendText,
    /// `deque.appendleft()` method.
    Appendleft,
    /// `arg` parameter of `annotationlib.ForwardRef()`.
    Arg,
    /// `BaseException.args` attribute.
    Args,
    /// `sys.argv` attribute.
    Argv,
    /// `as_integer_ratio()` method on `int`, `float`, and `Decimal`.
    AsIntegerRatio,
    /// `Path.as_posix()` method, answered without host I/O.
    AsPosix,
    /// `re.ASCII` flag
    #[strum(serialize = "ASCII")]
    AsciiFlag,
    /// `Decimal.as_tuple()`.
    AsTuple,
    /// `time.asctime()` function.
    Asctime,
    /// `math.asin()` function.
    Asin,
    /// `math.asinh()` function.
    Asinh,
    /// `typing.assert_never()` function.
    AssertNever,
    /// `typing.assert_type()` function.
    AssertType,
    /// Module name for `import ast`.
    Ast,
    /// `datetime.astimezone()` method.
    Astimezone,
    /// Module name for `import asyncio`.
    Asyncio,
    /// `math.atan()` function.
    Atan,
    /// `math.atan2()` function.
    Atan2,
    /// `math.atanh()` function.
    Atanh,
    /// `base64.b16decode()` function.
    #[strum(serialize = "b16decode")]
    B16Decode,
    /// `base64.b16encode()` function.
    #[strum(serialize = "b16encode")]
    B16Encode,
    /// `binascii.b2a_base64()` function.
    #[strum(serialize = "b2a_base64")]
    B2aBase64,
    /// `binascii.b2a_hex()` function, an alias of `hexlify`.
    #[strum(serialize = "b2a_hex")]
    B2aHex,
    /// `binascii.b2a_qp()` function.
    #[strum(serialize = "b2a_qp")]
    B2aQp,
    /// `binascii.b2a_uu()` function.
    #[strum(serialize = "b2a_uu")]
    B2aUu,
    /// `base64.b32decode()` function.
    #[strum(serialize = "b32decode")]
    B32Decode,
    /// `base64.b32encode()` function.
    #[strum(serialize = "b32encode")]
    B32Encode,
    /// `base64.b32hexdecode()` function.
    #[strum(serialize = "b32hexdecode")]
    B32HexDecode,
    /// `base64.b32hexencode()` function.
    #[strum(serialize = "b32hexencode")]
    B32HexEncode,
    /// `base64.b64decode()` function.
    #[strum(serialize = "b64decode")]
    B64Decode,
    /// `base64.b64encode()` function.
    #[strum(serialize = "b64encode")]
    B64Encode,
    /// `base64.b85decode()` function.
    #[strum(serialize = "b85decode")]
    B85Decode,
    /// `base64.b85encode()` function.
    #[strum(serialize = "b85encode")]
    B85Encode,
    /// `backtick` parameter of `binascii.b2a_uu()`.
    #[strum(serialize = "backtick")]
    Backtick,
    /// Kwarg name `base` — `pow(base=...)`.
    Base,
    /// Module name for `import base64`.
    #[strum(serialize = "base64")]
    Base64,
    /// `sys.base_exec_prefix` attribute.
    BaseExecPrefix,
    /// `sys.base_prefix` attribute.
    BasePrefix,
    /// `os.path.basename()` function.
    Basename,
    /// `decimal.BasicContext` template context.
    #[strum(serialize = "BasicContext")]
    BasicContext,
    /// `itertools.batched()` function.
    Batched,
    /// `beta` parameter of `random.gammavariate()` and the other shape variates.
    Beta,
    /// `random.betavariate()` function.
    Betavariate,
    /// Module name for `import binascii`.
    #[strum(serialize = "binascii")]
    Binascii,
    /// `random.binomialvariate()` function.
    Binomialvariate,
    /// `int.bit_count()` method.
    BitCount,
    /// `int.bit_length()` method.
    BitLength,
    /// `bisect` in the bisect module.
    Bisect,
    /// `bisect_left` in the bisect module.
    BisectLeft,
    /// `bisect_right` in the bisect module.
    BisectRight,
    /// `hashlib.blake2b` type and hash name.
    Blake2b,
    /// `hashlib.blake2s` type and hash name.
    Blake2s,
    /// `block_size` attribute of a hash object.
    BlockSize,
    /// `BlockingIOError`, a builtin also exported by `io`.
    #[strum(serialize = "BlockingIOError")]
    BlockingIoError,
    /// `io.BufferedRandom` file class.
    #[strum(serialize = "BufferedRandom")]
    BufferedRandom,
    /// `io.BufferedReader` file class.
    #[strum(serialize = "BufferedReader")]
    BufferedReader,
    /// `io.BufferedWriter` file class.
    #[strum(serialize = "BufferedWriter")]
    BufferedWriter,
    /// Kwarg name `buffering` — `open(buffering=...)`.
    Buffering,
    /// `sys.builtin_module_names` attribute.
    BuiltinModuleNames,
    /// Module name for `import builtins`.
    Builtins,
    /// Kwarg name `by_alias` — `TypeAdapter` methods.
    ByAlias,
    /// Kwarg name `by_name` — `TypeAdapter` methods.
    ByName,
    /// `sys.byteorder` attribute.
    Byteorder,
    /// `bytes` parameter of `int.from_bytes()`.
    Bytes,
    /// `io.BytesIO` in-memory binary stream.
    #[strum(serialize = "BytesIO")]
    BytesIo,
    /// `bytes_per_sep` parameter of `binascii.hexlify()`.
    #[strum(serialize = "bytes_per_sep")]
    BytesPerSep,
    /// `sys.flags.bytes_warning` field.
    BytesWarning,
    /// `functools.cache()` function and private helper parameter.
    Cache,
    /// Cached callable's `cache_clear()` method.
    CacheClear,
    /// Cached callable's `cache_info()` method.
    CacheInfo,
    /// The named tuple returned by `cache_info()`.
    #[strum(serialize = "CacheInfo")]
    CacheInfoName,
    /// Cached callable's `cache_parameters()` method.
    CacheParameters,
    /// `typing.Callable` marker.
    #[strum(serialize = "Callable")]
    Callable,
    /// `asyncio.Task.cancel()` method.
    Cancel,
    /// `asyncio.Task.cancelled()` method.
    Cancelled,
    /// `Decimal.canonical()` / `Context.canonical()`.
    Canonical,
    /// `capitalize()` method, shared by `str` and `bytes`.
    Capitalize,
    /// Kwarg name `capitals` — `decimal.Context()`.
    Capitals,
    /// Kwarg name `case_sensitive` — `Path.glob(case_sensitive=...)`.
    CaseSensitive,
    /// `str.casefold()` method.
    Casefold,
    /// `typing.cast()` function.
    Cast,
    /// `unicodedata.category()` function.
    Category,
    /// `math.cbrt()` function.
    Cbrt,
    /// `math.ceil()` function.
    Ceil,
    /// `center()` method, shared by `str` and `bytes`.
    Center,
    /// `itertools.chain()` function.
    Chain,
    /// `os.chdir()` function.
    Chdir,
    /// `random.choice()` function.
    Choice,
    /// `random.choices()` function.
    Choices,
    /// Kwarg name `clamp` — `decimal.Context()`.
    Clamp,
    /// `decimal.Clamped` signal.
    #[strum(serialize = "Clamped")]
    Clamped,
    /// `__class_getitem__`, the classmethod behind `list[int]`.
    #[strum(serialize = "__class_getitem__")]
    ClassGetitem,
    /// `typing.ClassVar` marker.
    #[strum(serialize = "ClassVar")]
    ClassVar,
    /// `clear()` method, shared by `list`, `dict` and `set`.
    Clear,
    /// `Context.clear_flags()`.
    ClearFlags,
    /// `Context.clear_traps()`.
    ClearTraps,
    /// `file.close()` method.
    Close,
    /// `file.closed` attribute.
    Closed,
    /// Kwarg name `closefd` — `open(closefd=...)`.
    Closefd,
    /// `closure` parameter of exec.
    Closure,
    /// The class parameter of the decorator `@dataclass(...)` returns, which
    /// CPython spells `def wrap(cls)` and so accepts by keyword.
    Cls,
    /// `code` keyword of `PydanticUserError()`.
    Code,
    /// `gc.collect()` function.
    Collect,
    /// Module name for `import collections`.
    Collections,
    /// `math.comb()` function.
    Comb,
    /// `itertools.combinations()` function.
    Combinations,
    /// `itertools.combinations_with_replacement()` function.
    #[strum(serialize = "combinations_with_replacement")]
    CombinationsWithReplacement,
    /// `datetime.combine()` class method.
    Combine,
    /// `unicodedata.combining()` function.
    Combining,
    /// `os.path.commonpath()` function.
    Commonpath,
    /// `os.path.commonprefix()` function.
    Commonprefix,
    /// `field(compare=...)`.
    Compare,
    /// `Decimal.compare_signal()` / `Context.compare_signal()`.
    CompareSignal,
    /// `Decimal.compare_total()` / `Context.compare_total()`.
    CompareTotal,
    /// `Decimal.compare_total_mag()` / `Context.compare_total_mag()`.
    CompareTotalMag,
    /// `re.compile()` function
    Compile,
    /// `itertools.compress()` function.
    Compress,
    /// Kwarg name `config` — `TypeAdapter()`.
    Config,
    /// `complex.conjugate()` method.
    Conjugate,
    /// Kwarg name `context` — the `decimal` methods.
    Context,
    /// `decimal.Context` class.
    #[strum(serialize = "Context")]
    ContextType,
    /// `decimal.ConversionSyntax` condition.
    #[strum(serialize = "ConversionSyntax")]
    ConversionSyntax,
    /// `copy()` method, shared by `list`, `dict` and `set`; also the `copy` module and `copy.copy()`.
    Copy,
    /// `Decimal.copy_abs()` / `Context.copy_abs()`.
    CopyAbs,
    /// `Context.copy_decimal()`.
    CopyDecimal,
    /// `Decimal.copy_negate()` / `Context.copy_negate()`.
    CopyNegate,
    /// `Decimal.copy_sign()` / `Context.copy_sign()`.
    CopySign,
    /// `sys.copyright` attribute.
    Copyright,
    /// `math.copysign()` function.
    Copysign,
    /// `coro` parameter of `asyncio.create_task()`.
    Coro,
    /// `math.cos()` function.
    Cos,
    /// `math.cosh()` function.
    Cosh,
    /// `count()` method, shared by `str`, `bytes`, `list` and `tuple`; also `itertools.count()`.
    Count,
    /// The `collections.Counter` type/factory.
    #[strum(serialize = "Counter")]
    Counter,
    /// `counts` parameter of `random.sample()`.
    Counts,
    /// `crc` parameter of `binascii.crc32()`.
    #[strum(serialize = "crc")]
    Crc,
    /// `binascii.crc32()` function.
    #[strum(serialize = "crc32")]
    Crc32,
    /// `binascii.crc_hqx()` function.
    #[strum(serialize = "crc_hqx")]
    CrcHqx,
    /// `Context.create_decimal()`.
    CreateDecimal,
    /// `Context.create_decimal_from_float()`.
    CreateDecimalFromFloat,
    /// `asyncio.create_task()` function.
    #[strum(serialize = "create_task")]
    CreateTask,
    /// Module name for `import csv`.
    Csv,
    /// `time.ctime()` function.
    Ctime,
    /// Kwarg name `ctx` — `decimal.localcontext()`.
    Ctx,
    /// `cum_weights` parameter of `random.choices()`.
    CumWeights,
    /// `os.curdir` constant name.
    Curdir,
    /// `CacheInfo.currsize` field.
    Currsize,
    /// `Path.cwd()` classmethod: answered from the VM's working directory, no host call.
    Cwd,
    /// `itertools.cycle()` function.
    Cycle,
    /// `data` keyword argument of `itertools.compress()`.
    Data,
    /// `time.strptime()` parameter name `data_string`.
    DataString,
    /// `dataclasses.dataclass` decorator.
    Dataclass,
    /// The `__dataclass_fields__` class attribute `@dataclass` writes: the
    /// name -> `Field` mapping the generated dunders were built from.
    #[strum(serialize = "__dataclass_fields__")]
    DataclassFields,
    /// The `__dataclass_params__` class attribute `@dataclass` writes: the
    /// options the class was decorated with.
    #[strum(serialize = "__dataclass_params__")]
    DataclassParams,
    /// Module name for `import dataclasses`.
    Dataclasses,
    /// The `datetime.date` type.
    Date,
    /// Module name for `import datetime`, and the `datetime.datetime` type.
    Datetime,
    /// `date` / `datetime` `day` attribute and constructor kwarg.
    Day,
    /// `time.daylight` constant.
    Daylight,
    /// `timedelta.days` attribute and constructor kwarg.
    Days,
    /// `sys.flags.debug` field.
    Debug,
    /// `decimal.DecimalException` exception class.
    #[strum(serialize = "DecimalException")]
    DecimalException,
    /// Module name for `import decimal`.
    #[strum(serialize = "decimal")]
    DecimalMod,
    /// `decimal.DecimalTuple`, the named tuple `Decimal.as_tuple()` returns.
    #[strum(serialize = "DecimalTuple")]
    DecimalTuple,
    /// `decimal.Decimal` class.
    #[strum(serialize = "Decimal")]
    DecimalType,
    /// `bytes.decode()` method.
    Decode,
    /// `base64.decodebytes()` function.
    #[strum(serialize = "decodebytes")]
    Decodebytes,
    /// `copy.deepcopy()`. The module name and `copy.copy()` reuse [`Self::Copy`].
    Deepcopy,
    /// Kwarg name `default` — `os.getenv(default=...)`.
    Default,
    /// `io.DEFAULT_BUFFER_SIZE` constant.
    #[strum(serialize = "DEFAULT_BUFFER_SIZE")]
    DefaultBufferSize,
    /// `decimal.DefaultContext` template context.
    #[strum(serialize = "DefaultContext")]
    DefaultContext,
    /// `defaultdict.default_factory` attribute.
    #[strum(serialize = "default_factory")]
    DefaultFactory,
    /// The `collections.defaultdict` factory function.
    Defaultdict,
    /// `namedtuple(..., defaults=...)` keyword argument.
    Defaults,
    /// `os.defpath` / `os.path.defpath` constant name.
    Defpath,
    /// Value of `os.defpath`.
    #[strum(serialize = "/bin:/usr/bin")]
    DefpathString,
    /// `math.degrees()` function.
    Degrees,
    /// `delay` parameter of `asyncio.sleep()`.
    Delay,
    /// `delete` parameter of `bytes.translate()`.
    Delete,
    /// `property.deleter()` method.
    Deleter,
    /// `delimiter` dialect attribute and `csv` format parameter.
    Delimiter,
    /// `int.denominator` attribute.
    Denominator,
    /// `depth` parameter of `hashlib.blake2b()`.
    Depth,
    /// The `collections.deque` type.
    Deque,
    /// `detach()` method of the io classes.
    Detach,
    /// `sys.flags.dev_mode` field.
    DevMode,
    /// Value of `os.devnull`.
    #[strum(serialize = "/dev/null")]
    DevNullString,
    /// `os.devnull` constant name.
    Devnull,
    /// `dialect` parameter and attribute of the `csv` readers and writers.
    Dialect,
    /// `csv.Dialect`, the `_csv.Dialect` class.
    #[strum(serialize = "Dialect")]
    DialectClass,
    /// `csv.DictReader` class.
    #[strum(serialize = "DictReader")]
    DictReader,
    /// `typing.Dict` marker.
    #[strum(serialize = "Dict")]
    DictType,
    /// `csv.DictWriter` class.
    #[strum(serialize = "DictWriter")]
    DictWriter,
    /// `set.difference()` method.
    Difference,
    /// `set.difference_update()` method.
    DifferenceUpdate,
    /// `sys.float_info.dig` field.
    Dig,
    /// `digest()` method of a hash object.
    Digest,
    /// `digest_size` attribute of a hash object, and the `blake2b()` parameter.
    DigestSize,
    /// `DecimalTuple.digits` field.
    Digits,
    /// Kwarg name `dir_fd` — `os.stat(dir_fd=...)`, `os.mkdir(dir_fd=...)`, etc.
    DirFd,
    /// `os.path.dirname()` function.
    Dirname,
    /// `gc.disable()` function.
    Disable,
    /// `set.discard()` method.
    Discard,
    /// `math.dist()` function.
    Dist,
    /// `Context.divide()`.
    Divide,
    /// `Context.divide_int()`.
    DivideInt,
    /// `decimal.DivisionByZero` signal.
    #[strum(serialize = "DivisionByZero")]
    DivisionByZero,
    /// `decimal.DivisionImpossible` condition.
    #[strum(serialize = "DivisionImpossible")]
    DivisionImpossible,
    /// `decimal.DivisionUndefined` condition.
    #[strum(serialize = "DivisionUndefined")]
    DivisionUndefined,
    /// `Context.divmod()`.
    Divmod,
    /// `dklen` parameter of `hashlib.pbkdf2_hmac()`.
    Dklen,
    /// `field(doc=...)`, CPython's per-field docstring.
    Doc,
    /// `asyncio.Task.done()` method.
    Done,
    /// `sys.dont_write_bytecode` attribute.
    DontWriteBytecode,
    /// `re.DOTALL` flag
    #[strum(serialize = "DOTALL")]
    DotallFlag,
    /// `doublequote` dialect attribute and `csv` format parameter.
    Doublequote,
    /// `Path.drive` property.
    Drive,
    /// `itertools.dropwhile()` function.
    Dropwhile,
    /// Kwarg name `dst` — `os.rename(dst=...)`, `os.replace(dst=...)`.
    Dst,
    /// Kwarg name `dst_dir_fd` — `os.rename(dst_dir_fd=...)`.
    DstDirFd,
    /// `json.dump()` function.
    Dump,
    /// `dump_json()` method of `pydantic.TypeAdapter`.
    DumpJson,
    /// `dump_python()` method of `pydantic.TypeAdapter`.
    DumpPython,
    /// `json.dumps()` function.
    Dumps,
    #[strum(serialize = "__add__")]
    DunderAdd,
    /// `__all__` — the names `from m import *` binds from a module.
    #[strum(serialize = "__all__")]
    DunderAll,
    /// `__annotate__` — a function's PEP 649 annotate function, and the key a
    /// namespace handed to `type()` may store a class's under.
    #[strum(serialize = "__annotate__")]
    DunderAnnotate,
    /// `__annotate_func__` — where a compiled class body stores its `__annotate__`.
    #[strum(serialize = "__annotate_func__")]
    DunderAnnotateFunc,
    /// `__annotations__` — a class's stored annotations dict.
    #[strum(serialize = "__annotations__")]
    DunderAnnotations,
    /// `__annotations_cache__` — a class's evaluated annotations, cached on first access.
    #[strum(serialize = "__annotations_cache__")]
    DunderAnnotationsCache,
    /// `__args__` of a `types.GenericAlias`.
    #[strum(serialize = "__args__")]
    DunderArgs,
    /// The call operator on a callable object.
    #[strum(serialize = "__call__")]
    DunderCall,
    /// `__cause__` of an exception, set by `raise ... from`.
    #[strum(serialize = "__cause__")]
    DunderCause,
    /// `__class__` — implicit closure cell synthesized in class bodies for methods using `super()` or `__class__`.
    #[strum(serialize = "__class__")]
    DunderClass,
    /// `__classcell__` — class-namespace entry carrying the implicit `__class__` cell to `type.__new__`.
    #[strum(serialize = "__classcell__")]
    DunderClasscell,
    /// `Decimal.__ceil__()`.
    #[strum(serialize = "__ceil__")]
    DunderCeil,
    /// `Decimal.__complex__()`.
    #[strum(serialize = "__complex__")]
    DunderComplex,
    /// `dict.__contains__()`, `set.__contains__()` and `frozenset.__contains__()`.
    #[strum(serialize = "__contains__")]
    DunderContains,
    /// `__context__` of an exception: the one being handled when it was raised.
    #[strum(serialize = "__context__")]
    DunderContext,
    /// `Decimal.__copy__()` / `Context.__copy__()`.
    #[strum(serialize = "__copy__")]
    DunderCopy,
    /// `Decimal.__deepcopy__()`.
    #[strum(serialize = "__deepcopy__")]
    DunderDeepcopy,
    /// `__delattr__` — the frozen-dataclass hook `@dataclass` generates.
    #[strum(serialize = "__delattr__")]
    DunderDelattr,
    /// Descriptor hook for deleting an attribute.
    #[strum(serialize = "__delete__")]
    DunderDelete,
    /// `Context.__delitem__()`.
    #[strum(serialize = "__delitem__")]
    DunderDelitem,
    /// `__doc__` — synthesized into the namespace of classes created by the
    /// 3-arg `type()` builtin when the caller's dict omits it.
    #[strum(serialize = "__doc__")]
    DunderDoc,
    /// `__eq__` — written into a class namespace by `@dataclass`.
    #[strum(serialize = "__eq__")]
    DunderEq,
    /// `Decimal.__float__()`.
    #[strum(serialize = "__float__")]
    DunderFloat,
    /// `Decimal.__floor__()`.
    #[strum(serialize = "__floor__")]
    DunderFloor,
    /// `Decimal.__format__()`.
    #[strum(serialize = "__format__")]
    DunderFormat,
    /// `__forward_arg__` — the source text of an `annotationlib.ForwardRef`.
    #[strum(serialize = "__forward_arg__")]
    DunderForwardArg,
    /// `__forward_is_argument__` attribute of `annotationlib.ForwardRef`.
    #[strum(serialize = "__forward_is_argument__")]
    DunderForwardIsArgument,
    /// `__forward_is_class__` attribute of `annotationlib.ForwardRef`.
    #[strum(serialize = "__forward_is_class__")]
    DunderForwardIsClass,
    /// `__forward_module__` attribute of `annotationlib.ForwardRef`.
    #[strum(serialize = "__forward_module__")]
    DunderForwardModule,
    #[strum(serialize = "__ge__")]
    DunderGe,
    /// Binds a descriptor to its receiver.
    #[strum(serialize = "__get__")]
    DunderGet,
    #[strum(serialize = "__getitem__")]
    DunderGetitem,
    /// `__getnewargs__` — the copy/pickle hook on named tuples.
    #[strum(serialize = "__getnewargs__")]
    DunderGetnewargs,
    #[strum(serialize = "__gt__")]
    DunderGt,
    /// `__hash__` — written into a class namespace by `@dataclass`, or synthesized for classes with `__eq__`.
    #[strum(serialize = "__hash__")]
    DunderHash,
    #[strum(serialize = "__iadd__")]
    DunderIadd,
    #[strum(serialize = "__imul__")]
    DunderImul,
    /// `__init__` — written into a class namespace by `@dataclass`.
    #[strum(serialize = "__init__")]
    DunderInit,
    /// `object.__init_subclass__` class creation hook.
    #[strum(serialize = "__init_subclass__")]
    DunderInitSubclass,
    /// `Decimal.__int__()`.
    #[strum(serialize = "__int__")]
    DunderInt,
    #[strum(serialize = "__iter__")]
    DunderIter,
    #[strum(serialize = "__le__")]
    DunderLe,
    #[strum(serialize = "__len__")]
    DunderLen,
    /// `decimal.__libmpdec_version__` attribute.
    #[strum(serialize = "__libmpdec_version__")]
    DunderLibmpdecVersion,
    #[strum(serialize = "__lt__")]
    DunderLt,
    /// `__main__`, the `__name__` of the module being run.
    #[strum(serialize = "__main__")]
    DunderMain,
    /// `__metadata__` of `typing.Annotated[T, *metadata]`.
    #[strum(serialize = "__metadata__")]
    DunderMetadata,
    /// `defaultdict.__missing__` method.
    #[strum(serialize = "__missing__")]
    DunderMissing,
    #[strum(serialize = "__mod__")]
    DunderMod,
    /// `__module__` — the defining module name, exposed on namedtuple classes.
    #[strum(serialize = "__module__")]
    DunderModule,
    #[strum(serialize = "__mul__")]
    DunderMul,
    /// `__name__` attribute of a type.
    #[strum(serialize = "__name__")]
    DunderName,
    /// `object.__new__` instance construction hook.
    #[strum(serialize = "__new__")]
    DunderNew,
    /// `__next__` of a native iterator.
    #[strum(serialize = "__next__")]
    DunderNext,
    /// `__origin__` of a `types.GenericAlias`.
    #[strum(serialize = "__origin__")]
    DunderOrigin,
    /// `__owner__` attribute of `annotationlib.ForwardRef`.
    #[strum(serialize = "__owner__")]
    DunderOwner,
    /// `__parameters__` of a `types.GenericAlias`.
    #[strum(serialize = "__parameters__")]
    DunderParameters,
    /// Class namespace preparation.
    #[strum(serialize = "__prepare__")]
    DunderPrepare,
    /// `__qualname__` — the qualified class name, exposed on namedtuple classes.
    #[strum(serialize = "__qualname__")]
    DunderQualname,
    /// `Decimal.__reduce__()`.
    #[strum(serialize = "__reduce__")]
    DunderReduce,
    /// `__repr__` — written into a class namespace by `@dataclass`.
    #[strum(serialize = "__repr__")]
    DunderRepr,
    /// `__resolved_str__` attribute of `annotationlib.ForwardRef`.
    #[strum(serialize = "__resolved_str__")]
    DunderResolvedStr,
    #[strum(serialize = "__rmul__")]
    DunderRmul,
    /// `Decimal.__round__()`.
    #[strum(serialize = "__round__")]
    DunderRound,
    /// Descriptor hook for assigning an attribute.
    #[strum(serialize = "__set__")]
    DunderSet,
    /// Hook that receives the owning class and attribute name.
    #[strum(serialize = "__set_name__")]
    DunderSetName,
    /// `__setattr__` — the frozen-dataclass hook `@dataclass` generates.
    #[strum(serialize = "__setattr__")]
    DunderSetattr,
    #[strum(serialize = "__setitem__")]
    DunderSetitem,
    /// `sys.__stdin__` attribute.
    #[strum(serialize = "__stdin__")]
    DunderStdin,
    #[strum(serialize = "__str__")]
    DunderStr,
    /// `__suppress_context__` of an exception, set by `raise ... from`.
    #[strum(serialize = "__suppress_context__")]
    DunderSuppressContext,
    /// `Decimal.__trunc__()`.
    #[strum(serialize = "__trunc__")]
    DunderTrunc,
    /// `decimal.__version__` and `pydantic.__version__` attributes.
    #[strum(serialize = "__version__")]
    DunderVersion,
    /// The uncached callable.
    #[strum(serialize = "__wrapped__")]
    DunderWrapped,
    #[strum(serialize = "E2BIG")]
    E2big,
    #[strum(serialize = "EACCES")]
    Eacces,
    #[strum(serialize = "EADDRINUSE")]
    Eaddrinuse,
    #[strum(serialize = "EADDRNOTAVAIL")]
    Eaddrnotavail,
    #[strum(serialize = "EADV")]
    Eadv,
    #[strum(serialize = "EAFNOSUPPORT")]
    Eafnosupport,
    #[strum(serialize = "EAGAIN")]
    Eagain,
    #[strum(serialize = "EALREADY")]
    Ealready,
    #[strum(serialize = "EBADE")]
    Ebade,
    #[strum(serialize = "EBADF")]
    Ebadf,
    #[strum(serialize = "EBADFD")]
    Ebadfd,
    #[strum(serialize = "EBADMSG")]
    Ebadmsg,
    #[strum(serialize = "EBADR")]
    Ebadr,
    #[strum(serialize = "EBADRQC")]
    Ebadrqc,
    #[strum(serialize = "EBADSLT")]
    Ebadslt,
    #[strum(serialize = "EBFONT")]
    Ebfont,
    #[strum(serialize = "EBUSY")]
    Ebusy,
    #[strum(serialize = "ECANCELED")]
    Ecanceled,
    #[strum(serialize = "ECHILD")]
    Echild,
    #[strum(serialize = "ECHRNG")]
    Echrng,
    #[strum(serialize = "ECOMM")]
    Ecomm,
    #[strum(serialize = "ECONNABORTED")]
    Econnaborted,
    #[strum(serialize = "ECONNREFUSED")]
    Econnrefused,
    #[strum(serialize = "ECONNRESET")]
    Econnreset,
    #[strum(serialize = "EDEADLK")]
    Edeadlk,
    #[strum(serialize = "EDEADLOCK")]
    Edeadlock,
    #[strum(serialize = "EDESTADDRREQ")]
    Edestaddrreq,
    #[strum(serialize = "EDOM")]
    Edom,
    #[strum(serialize = "EDOTDOT")]
    Edotdot,
    #[strum(serialize = "EDQUOT")]
    Edquot,
    #[strum(serialize = "EEXIST")]
    Eexist,
    #[strum(serialize = "EFAULT")]
    Efault,
    #[strum(serialize = "EFBIG")]
    Efbig,
    #[strum(serialize = "EHOSTDOWN")]
    Ehostdown,
    #[strum(serialize = "EHOSTUNREACH")]
    Ehostunreach,
    #[strum(serialize = "EHWPOISON")]
    Ehwpoison,
    #[strum(serialize = "EIDRM")]
    Eidrm,
    #[strum(serialize = "EILSEQ")]
    Eilseq,
    #[strum(serialize = "EINPROGRESS")]
    Einprogress,
    #[strum(serialize = "EINTR")]
    Eintr,
    #[strum(serialize = "EINVAL")]
    Einval,
    #[strum(serialize = "EIO")]
    Eio,
    #[strum(serialize = "EISCONN")]
    Eisconn,
    #[strum(serialize = "EISDIR")]
    Eisdir,
    #[strum(serialize = "EISNAM")]
    Eisnam,
    #[strum(serialize = "EKEYEXPIRED")]
    Ekeyexpired,
    #[strum(serialize = "EKEYREJECTED")]
    Ekeyrejected,
    #[strum(serialize = "EKEYREVOKED")]
    Ekeyrevoked,
    #[strum(serialize = "EL2HLT")]
    El2hlt,
    #[strum(serialize = "EL2NSYNC")]
    El2nsync,
    #[strum(serialize = "EL3HLT")]
    El3hlt,
    #[strum(serialize = "EL3RST")]
    El3rst,
    /// `Counter.elements()` method.
    Elements,
    #[strum(serialize = "ELIBACC")]
    Elibacc,
    #[strum(serialize = "ELIBBAD")]
    Elibbad,
    #[strum(serialize = "ELIBEXEC")]
    Elibexec,
    #[strum(serialize = "ELIBMAX")]
    Elibmax,
    #[strum(serialize = "ELIBSCN")]
    Elibscn,
    /// `repr()`/`str()` text of `Ellipsis`, interned so rendering allocates nothing.
    #[strum(serialize = "Ellipsis")]
    EllipsisRepr,
    #[strum(serialize = "ELNRNG")]
    Elnrng,
    #[strum(serialize = "ELOOP")]
    Eloop,
    /// Kwarg name `Emax` — `decimal.Context()`.
    #[strum(serialize = "Emax")]
    Emax,
    #[strum(serialize = "EMEDIUMTYPE")]
    Emediumtype,
    #[strum(serialize = "EMFILE")]
    Emfile,
    /// Kwarg name `Emin` — `decimal.Context()`.
    #[strum(serialize = "Emin")]
    Emin,
    #[strum(serialize = "EMLINK")]
    Emlink,
    #[strum(serialize = "EMSGSIZE")]
    Emsgsize,
    #[strum(serialize = "EMULTIHOP")]
    Emultihop,
    /// `gc.enable()` function.
    Enable,
    #[strum(serialize = "ENAMETOOLONG")]
    Enametoolong,
    #[strum(serialize = "ENAVAIL")]
    Enavail,
    /// `str.encode()` method.
    Encode,
    /// `base64.encodebytes()` function.
    #[strum(serialize = "encodebytes")]
    Encodebytes,
    /// `file.encoding` attribute and the `open(encoding=...)` kwarg.
    Encoding,
    /// `match.end()` method
    End,
    /// `endpos` parameter of `Pattern.search()`, `match()` and `fullmatch()`.
    Endpos,
    /// `endswith()` method, shared by `str` and `bytes`.
    Endswith,
    #[strum(serialize = "ENETDOWN")]
    Enetdown,
    #[strum(serialize = "ENETRESET")]
    Enetreset,
    #[strum(serialize = "ENETUNREACH")]
    Enetunreach,
    #[strum(serialize = "ENFILE")]
    Enfile,
    #[strum(serialize = "ENOANO")]
    Enoano,
    #[strum(serialize = "ENOBUFS")]
    Enobufs,
    #[strum(serialize = "ENOCSI")]
    Enocsi,
    #[strum(serialize = "ENODATA")]
    Enodata,
    #[strum(serialize = "ENODEV")]
    Enodev,
    #[strum(serialize = "ENOENT")]
    Enoent,
    #[strum(serialize = "ENOEXEC")]
    Enoexec,
    #[strum(serialize = "ENOKEY")]
    Enokey,
    #[strum(serialize = "ENOLCK")]
    Enolck,
    #[strum(serialize = "ENOLINK")]
    Enolink,
    #[strum(serialize = "ENOMEDIUM")]
    Enomedium,
    #[strum(serialize = "ENOMEM")]
    Enomem,
    #[strum(serialize = "ENOMSG")]
    Enomsg,
    #[strum(serialize = "ENONET")]
    Enonet,
    #[strum(serialize = "ENOPKG")]
    Enopkg,
    #[strum(serialize = "ENOPROTOOPT")]
    Enoprotoopt,
    #[strum(serialize = "ENOSPC")]
    Enospc,
    #[strum(serialize = "ENOSR")]
    Enosr,
    #[strum(serialize = "ENOSTR")]
    Enostr,
    #[strum(serialize = "ENOSYS")]
    Enosys,
    #[strum(serialize = "ENOTBLK")]
    Enotblk,
    #[strum(serialize = "ENOTCONN")]
    Enotconn,
    #[strum(serialize = "ENOTDIR")]
    Enotdir,
    #[strum(serialize = "ENOTEMPTY")]
    Enotempty,
    #[strum(serialize = "ENOTNAM")]
    Enotnam,
    #[strum(serialize = "ENOTRECOVERABLE")]
    Enotrecoverable,
    #[strum(serialize = "ENOTSOCK")]
    Enotsock,
    #[strum(serialize = "ENOTSUP")]
    Enotsup,
    #[strum(serialize = "ENOTTY")]
    Enotty,
    #[strum(serialize = "ENOTUNIQ")]
    Enotuniq,
    /// `json.dumps(ensure_ascii=...)` keyword.
    #[strum(serialize = "ensure_ascii")]
    EnsureAscii,
    /// `__enter__`, the context-manager entry method.
    #[strum(serialize = "__enter__")]
    Enter,
    /// `os.environ` attribute.
    Environ,
    #[strum(serialize = "ENXIO")]
    Enxio,
    #[strum(serialize = "EOPNOTSUPP")]
    Eopnotsupp,
    #[strum(serialize = "EOVERFLOW")]
    Eoverflow,
    #[strum(serialize = "EOWNERDEAD")]
    Eownerdead,
    #[strum(serialize = "EPERM")]
    Eperm,
    #[strum(serialize = "EPFNOSUPPORT")]
    Epfnosupport,
    #[strum(serialize = "EPIPE")]
    Epipe,
    #[strum(serialize = "EPROTO")]
    Eproto,
    #[strum(serialize = "EPROTONOSUPPORT")]
    Eprotonosupport,
    #[strum(serialize = "EPROTOTYPE")]
    Eprototype,
    /// `sys.float_info.epsilon` field.
    Epsilon,
    /// `@dataclass(eq=...)`.
    Eq,
    #[strum(serialize = "ERANGE")]
    Erange,
    #[strum(serialize = "EREMCHG")]
    Eremchg,
    #[strum(serialize = "EREMOTE")]
    Eremote,
    #[strum(serialize = "EREMOTEIO")]
    Eremoteio,
    #[strum(serialize = "ERESTART")]
    Erestart,
    /// `math.erf()` function.
    Erf,
    /// `math.erfc()` function.
    Erfc,
    #[strum(serialize = "ERFKILL")]
    Erfkill,
    #[strum(serialize = "EROFS")]
    Erofs,
    /// Module name for Linux error-number constants.
    Errno,
    /// `re.error` exception alias (same as `re.PatternError`)
    #[strum(serialize = "error")]
    Error,
    /// `binascii.Error` exception class — distinct from [`Self::Error`], which
    /// is the lowercase `re.error` alias.
    #[strum(serialize = "Error")]
    ErrorClass,
    /// Numeric errno values mapped to their symbolic names.
    Errorcode,
    /// `error_count()` method of `pydantic.ValidationError`.
    ErrorCount,
    /// Kwarg name `errors` — `open(errors=...)`.
    Errors,
    /// `re.escape()` function
    Escape,
    /// `escapechar` dialect attribute and `csv` format parameter.
    Escapechar,
    #[strum(serialize = "ESHUTDOWN")]
    Eshutdown,
    #[strum(serialize = "ESOCKTNOSUPPORT")]
    Esocktnosupport,
    #[strum(serialize = "ESPIPE")]
    Espipe,
    #[strum(serialize = "ESRCH")]
    Esrch,
    #[strum(serialize = "ESRMNT")]
    Esrmnt,
    #[strum(serialize = "ESTALE")]
    Estale,
    #[strum(serialize = "ESTRPIPE")]
    Estrpipe,
    #[strum(serialize = "ETIME")]
    Etime,
    #[strum(serialize = "ETIMEDOUT")]
    Etimedout,
    /// `Context.Etiny()`.
    #[strum(serialize = "Etiny")]
    Etiny,
    #[strum(serialize = "ETOOMANYREFS")]
    Etoomanyrefs,
    /// `Context.Etop()`.
    #[strum(serialize = "Etop")]
    Etop,
    #[strum(serialize = "ETXTBSY")]
    Etxtbsy,
    #[strum(serialize = "EUCLEAN")]
    Euclean,
    #[strum(serialize = "EUNATCH")]
    Eunatch,
    #[strum(serialize = "EUSERS")]
    Eusers,
    #[strum(serialize = "EWOULDBLOCK")]
    Ewouldblock,
    /// `eval_str` parameter of `annotationlib.get_annotations()`.
    EvalStr,
    /// `ForwardRef.evaluate()` method.
    Evaluate,
    /// `csv.excel` dialect.
    Excel,
    /// `csv.excel_tab` dialect.
    ExcelTab,
    /// `asyncio.Task.exception()` method.
    Exception,
    /// Kwarg name `exclude` — `TypeAdapter.dump_*`.
    Exclude,
    /// Kwarg name `exclude_computed_fields` — `TypeAdapter.dump_*`.
    ExcludeComputedFields,
    /// Kwarg name `exclude_defaults` — `TypeAdapter.dump_*`.
    ExcludeDefaults,
    /// Kwarg name `exclude_none` — `TypeAdapter.dump_*`.
    ExcludeNone,
    /// Kwarg name `exclude_unset` — `TypeAdapter.dump_*`.
    ExcludeUnset,
    #[strum(serialize = "EXDEV")]
    Exdev,
    /// `sys.exec_prefix` attribute.
    ExecPrefix,
    /// `sys.executable` attribute.
    Executable,
    #[strum(serialize = "EXFULL")]
    Exfull,
    /// Kwarg name `exist_ok` — `Path.mkdir(exist_ok=...)`.
    ExistOk,
    /// `Path.exists()` method — yields a host call.
    Exists,
    /// `__exit__`, the context-manager exit method.
    #[strum(serialize = "__exit__")]
    Exit,
    /// `math.exp()` function.
    Exp,
    /// `math.exp2()` function.
    Exp2,
    /// `str.expandtabs()` method.
    Expandtabs,
    /// `os.path.expanduser()` function.
    Expanduser,
    /// `os.path.expandvars()` function.
    Expandvars,
    /// Kwarg name `experimental_allow_partial` — `TypeAdapter` methods.
    ExperimentalAllowPartial,
    /// `math.expm1()` function.
    Expm1,
    /// `DecimalTuple.exponent` field.
    Exponent,
    /// `random.expovariate()` function.
    Expovariate,
    /// `extend()` method, shared by `list` and `deque`.
    Extend,
    /// `decimal.ExtendedContext` template context.
    #[strum(serialize = "ExtendedContext")]
    ExtendedContext,
    /// `deque.extendleft()` method.
    Extendleft,
    /// Kwarg name `extra` — `TypeAdapter` methods.
    Extra,
    /// `extrasaction` parameter and attribute of `csv.DictWriter`.
    Extrasaction,
    /// `os.extsep` constant name.
    Extsep,
    /// Kwarg name `f1` — `os.path.samefile(f1=...)`.
    F1,
    /// Kwarg name `f2` — `os.path.samefile(f2=...)`.
    F2,
    /// `math.fabs()` function.
    Fabs,
    /// `math.factorial()` function.
    Factorial,
    /// Kwarg name `fallback` — `TypeAdapter.dump_*`.
    Fallback,
    /// `repr()`/`str()` text of `False`, interned so rendering allocates nothing.
    #[strum(serialize = "False")]
    FalseRepr,
    /// `fanout` parameter of `hashlib.blake2b()`.
    Fanout,
    Fdel,
    Fget,
    /// `dataclasses.field()` function, and the `Field` type name.
    Field,
    /// `namedtuple(field_names=...)` keyword argument.
    #[strum(serialize = "field_names")]
    FieldNames,
    /// `csv.field_size_limit()` function.
    FieldSizeLimit,
    /// `fieldnames` parameter and attribute of `csv.DictReader` / `csv.DictWriter`.
    Fieldnames,
    /// Kwarg name `file` — `open(file=...)`.
    File,
    /// Kwarg name `filename` — `os.path.getsize(filename=...)`, `os.path.realpath(filename=...)`.
    Filename,
    /// `fileno()` method of the io classes.
    Fileno,
    /// `zip_longest(fillvalue=...)` keyword.
    Fillvalue,
    /// `fnmatch.filter()` function.
    Filter,
    /// `itertools.filterfalse()` function.
    Filterfalse,
    /// Value of `sys.version_info.releaselevel`.
    Final,
    /// `typing.Final` marker.
    #[strum(serialize = "Final")]
    FinalType,
    /// `find()` method, shared by `str` and `bytes`.
    Find,
    /// `re.findall()` / `pattern.findall()` method
    Findall,
    /// `re.finditer()` / `pattern.finditer()` method
    Finditer,
    /// `asyncio.FIRST_COMPLETED`.
    #[strum(serialize = "FIRST_COMPLETED")]
    FirstCompleted,
    /// `asyncio.FIRST_EXCEPTION`.
    #[strum(serialize = "FIRST_EXCEPTION")]
    FirstException,
    /// `pattern.flags`
    Flags,
    /// `sys.float_info` attribute.
    FloatInfo,
    /// `decimal.FloatOperation` signal.
    #[strum(serialize = "FloatOperation")]
    FloatOperation,
    /// `sys.float_repr_style` attribute.
    FloatReprStyle,
    /// `math.floor()` function.
    Floor,
    /// `file.flush()` method.
    Flush,
    /// `math.fma()` function.
    Fma,
    /// `statistics.fmean()` function.
    Fmean,
    /// `math.fmod()` function.
    Fmod,
    /// Module name for `import fnmatch`, and its `fnmatch()` function.
    Fnmatch,
    /// `fnmatch.fnmatchcase()` function.
    Fnmatchcase,
    /// `datetime` / `time` `fold` attribute and constructor kwarg.
    Fold,
    /// `foldspaces` parameter of `base64.a85encode()` / `a85decode()`.
    #[strum(serialize = "foldspaces")]
    Foldspaces,
    /// Kwarg name `follow_symlinks` — `os.stat(follow_symlinks=...)`.
    FollowSymlinks,
    /// Kwarg name `followlinks` — `os.walk(followlinks=...)`.
    Followlinks,
    /// Kwarg name `format` — `date.strftime(format=...)`, `datetime.strftime(format=...)`.
    Format,
    /// The `annotationlib.Format` class.
    #[strum(serialize = "Format")]
    FormatClass,
    /// `str.format_map()` method.
    FormatMap,
    /// `annotationlib.ForwardRef`, also exported by `typing`.
    #[strum(serialize = "ForwardRef")]
    ForwardRef,
    /// `annotationlib.Format.FORWARDREF` member.
    #[strum(serialize = "FORWARDREF")]
    Forwardref,
    /// `fp` parameter of `json.load()` / `json.dump()`.
    Fp,
    /// `math.frexp()` function.
    Frexp,
    /// Kwarg name `from_attributes` — `TypeAdapter.validate_python()`.
    FromAttributes,
    /// `int.from_bytes()` classmethod.
    FromBytes,
    /// `from_exception_data()` class method of `pydantic.ValidationError`.
    FromExceptionData,
    /// `Decimal.from_float()`.
    FromFloat,
    /// `chain.from_iterable` — the one attribute an `itertools` type carries.
    #[strum(serialize = "from_iterable")]
    FromIterable,
    /// `complex.from_number()` classmethod.
    FromNumber,
    /// `bytes.fromhex()` and `float.fromhex()` classmethods.
    Fromhex,
    /// `date.fromisocalendar()` classmethod.
    Fromisocalendar,
    /// `date.fromisoformat()` / `datetime.fromisoformat()` classmethod.
    Fromisoformat,
    /// `dict.fromkeys()` classmethod.
    Fromkeys,
    /// `date.fromordinal()` / `datetime.fromordinal()` classmethod.
    Fromordinal,
    /// `date.fromtimestamp()` / `datetime.fromtimestamp()` classmethod.
    Fromtimestamp,
    /// `@dataclass(frozen=...)`.
    Frozen,
    /// `dataclasses.FrozenInstanceError` exception.
    #[strum(serialize = "FrozenInstanceError")]
    FrozenInstanceError,
    /// `typing.FrozenSet` marker.
    #[strum(serialize = "FrozenSet")]
    FrozenSet,
    /// `fs` parameter of `asyncio.wait()`.
    Fs,
    Fset,
    /// `Path.__fspath__()` method, answered without host I/O.
    #[strum(serialize = "__fspath__")]
    Fspath,
    /// `math.fsum()` function.
    Fsum,
    /// `re.fullmatch()` / `pattern.fullmatch()` method
    Fullmatch,
    /// `partial.func` attribute, and the `accumulate(func=...)` keyword.
    Func,
    /// Module name for `import functools`.
    Functools,
    /// `math.gamma()` function.
    Gamma,
    /// `random.gammavariate()` function.
    Gammavariate,
    /// `asyncio.gather()` function.
    Gather,
    /// `random.gauss()` function.
    Gauss,
    /// Module name for `import gc`.
    Gc,
    /// `math.gcd()` function.
    Gcd,
    /// `typing.Generator` marker.
    #[strum(serialize = "Generator")]
    Generator,
    /// `typing.Generic` marker.
    #[strum(serialize = "Generic")]
    Generic,
    /// `dict.get()` method.
    Get,
    /// `annotationlib.get_annotations()` function.
    GetAnnotations,
    /// `asyncio.Task.get_coro()` method.
    GetCoro,
    /// `csv.get_dialect()` function.
    GetDialect,
    /// `asyncio.Task.get_name()` method.
    GetName,
    /// `typing.get_type_hints()` function.
    GetTypeHints,
    /// `os.path.getatime()` function.
    Getatime,
    /// `decimal.getcontext()` function.
    Getcontext,
    /// `os.path.getctime()` function.
    Getctime,
    /// `os.getcwd()` function.
    Getcwd,
    /// `os.getcwdb()` function.
    Getcwdb,
    /// `os.getenv()` function.
    Getenv,
    /// `os.path.getmtime()` function.
    Getmtime,
    /// `random.getrandbits()` function.
    Getrandbits,
    /// `os.path.getsize()` function.
    Getsize,
    /// `random.getstate()` function.
    Getstate,
    /// `property.getter()` method.
    Getter,
    /// `StringIO.getvalue()` / `BytesIO.getvalue()` method.
    Getvalue,
    /// `Path.glob()` method — yields a host scan.
    Glob,
    /// `globalns` parameter of `typing.get_type_hints()`.
    Globalns,
    /// `globals` parameter of eval/exec.
    Globals,
    /// `time.gmtime()` function.
    Gmtime,
    /// `match.group()` method
    Group,
    /// `itertools.groupby()` function.
    Groupby,
    /// `match.groupdict()` method
    Groupdict,
    /// `itertools._grouper`, the sub-iterator `groupby` hands out.
    #[strum(serialize = "_grouper")]
    Grouper,
    /// `match.groups()` method
    Groups,
    /// `field(hash=...)`.
    Hash,
    /// `hash_name` parameter of `hashlib.pbkdf2_hmac()`.
    HashName,
    /// `sys.flags.hash_randomization` field.
    HashRandomization,
    /// Module name for `import hashlib`.
    Hashlib,
    /// `decimal.HAVE_CONTEXTVAR` constant.
    #[strum(serialize = "HAVE_CONTEXTVAR")]
    HaveContextvar,
    /// `decimal.HAVE_THREADS` constant.
    #[strum(serialize = "HAVE_THREADS")]
    HaveThreads,
    /// `header` parameter of the `binascii` quoted-printable pair.
    #[strum(serialize = "header")]
    Header,
    /// `bytes.hex()` and `float.hex()` methods.
    Hex,
    /// `hexdigest()` method of a hash object.
    Hexdigest,
    /// `binascii.hexlify()` function.
    #[strum(serialize = "hexlify")]
    Hexlify,
    /// `hexstr` parameter of `binascii.unhexlify()`.
    #[strum(serialize = "hexstr")]
    Hexstr,
    /// `sys.hexversion` attribute.
    Hexversion,
    /// `hi` in the bisect module.
    Hi,
    /// Kwarg name `hide_input` — `ValidationError.from_exception_data()`.
    HideInput,
    /// `high` parameter of `random.triangular()`.
    High,
    /// `CacheInfo.hits` field.
    Hits,
    /// `datetime` / `time` `hour` attribute and constructor kwarg.
    Hour,
    /// `timedelta(hours=...)` constructor kwarg.
    Hours,
    /// `math.hypot()` function.
    Hypot,
    /// `decimal.IEEEContext()` function.
    #[strum(serialize = "IEEEContext")]
    IeeeContext,
    /// `decimal.IEEE_CONTEXT_MAX_BITS` constant.
    #[strum(serialize = "IEEE_CONTEXT_MAX_BITS")]
    IeeeContextMaxBits,
    /// `sys.flags.ignore_environment` field.
    IgnoreEnvironment,
    /// `re.IGNORECASE` flag
    #[strum(serialize = "IGNORECASE")]
    Ignorecase,
    /// `ignorechars` parameter of `base64.a85decode()`.
    #[strum(serialize = "ignorechars")]
    Ignorechars,
    /// `complex.imag` attribute.
    Imag,
    /// Kwarg name `include` — `TypeAdapter.dump_*`.
    Include,
    /// Kwarg name `include_context` — `ValidationError.errors()`.
    IncludeContext,
    /// `include_extras` parameter of `typing.get_type_hints()`.
    IncludeExtras,
    /// Kwarg name `include_input` — `ValidationError.errors()`.
    IncludeInput,
    /// Kwarg name `include_url` — `ValidationError.errors()`.
    IncludeUrl,
    /// `binascii.Incomplete` exception class.
    #[strum(serialize = "Incomplete")]
    IncompleteClass,
    /// `json.dumps(indent=...)` keyword.
    Indent,
    /// `index()` method, shared by `str`, `bytes`, `list`, `tuple` and `deque`.
    Index,
    /// `slice.indices()` method.
    Indices,
    /// `decimal.Inexact` signal.
    #[strum(serialize = "Inexact")]
    Inexact,
    /// `@dataclass(init=...)`.
    Init,
    /// `initial` keyword argument of `functools.reduce()` and
    /// `itertools.accumulate()`.
    Initial,
    /// Kwarg name `initial_bytes` — `io.BytesIO(initial_bytes=...)`.
    InitialBytes,
    /// Kwarg name `initial_value` — `io.StringIO(initial_value=...)`.
    InitialValue,
    /// `inner_size` parameter of `hashlib.blake2b()`.
    InnerSize,
    /// `input` key of a `ValidationError.errors()` entry.
    Input,
    /// Kwarg name `input_type` — `ValidationError.from_exception_data()`.
    InputType,
    /// `list.insert()` method.
    Insert,
    /// `insort` in the bisect module.
    Insort,
    /// `insort_left` in the bisect module.
    InsortLeft,
    /// `insort_right` in the bisect module.
    InsortRight,
    /// `sys.flags.inspect` field.
    Inspect,
    /// Positional name `instance` — `TypeAdapter.dump_*`.
    Instance,
    /// `sys.flags.int_max_str_digits` field.
    IntMaxStrDigits,
    /// `sys.flags.interactive` field.
    Interactive,
    /// `set.intersection()` method.
    Intersection,
    /// `set.intersection_update()` method.
    IntersectionUpdate,
    /// `decimal.InvalidContext` condition.
    #[strum(serialize = "InvalidContext")]
    InvalidContext,
    /// `decimal.InvalidOperation` signal.
    #[strum(serialize = "InvalidOperation")]
    InvalidOperation,
    /// `asyncio.InvalidStateError` class.
    #[strum(serialize = "InvalidStateError")]
    InvalidStateError,
    /// `Path.is_absolute()` method, answered without host I/O.
    IsAbsolute,
    /// `is_argument` parameter of `annotationlib.ForwardRef()`.
    IsArgument,
    /// `Decimal.is_canonical()` / `Context.is_canonical()`.
    IsCanonical,
    /// `is_class` parameter of `annotationlib.ForwardRef()`.
    IsClass,
    /// `dataclasses.is_dataclass()` function.
    IsDataclass,
    /// `Path.is_dir()` method — yields a host call.
    IsDir,
    /// `Path.is_file()` method — yields a host call.
    IsFile,
    /// `Decimal.is_finite()` / `Context.is_finite()`.
    IsFinite,
    /// `Decimal.is_infinite()` / `Context.is_infinite()`.
    IsInfinite,
    /// `DirEntry.is_junction()` method.
    IsJunction,
    /// `Decimal.is_nan()` / `Context.is_nan()`.
    IsNan,
    /// `Decimal.is_normal()` / `Context.is_normal()`.
    IsNormal,
    /// `unicodedata.is_normalized()` function.
    #[strum(serialize = "is_normalized")]
    IsNormalized,
    /// `Decimal.is_qnan()` / `Context.is_qnan()`.
    IsQnan,
    /// `Path.is_relative_to()` method.
    IsRelativeTo,
    /// `Path.is_reserved()` method.
    IsReserved,
    /// `Decimal.is_signed()` / `Context.is_signed()`.
    IsSigned,
    /// `Decimal.is_snan()` / `Context.is_snan()`.
    IsSnan,
    /// `Decimal.is_subnormal()` / `Context.is_subnormal()`.
    IsSubnormal,
    /// `Path.is_symlink()` method — yields a host call.
    IsSymlink,
    /// `Decimal.is_zero()` / `Context.is_zero()`.
    IsZero,
    /// `os.path.isabs()` function.
    Isabs,
    /// `isalnum()` method, shared by `str` and `bytes`.
    Isalnum,
    /// `isalpha()` method, shared by `str` and `bytes`.
    Isalpha,
    /// `isascii()` method, shared by `str` and `bytes`.
    Isascii,
    /// `isatty()` method of the io classes.
    Isatty,
    /// `math.isclose()` function.
    Isclose,
    /// `str.isdecimal()` method.
    Isdecimal,
    /// `os.path.isdevdrive()` function.
    Isdevdrive,
    /// `isdigit()` method, shared by `str` and `bytes`.
    Isdigit,
    /// `os.path.isdir()` function.
    Isdir,
    /// `set.isdisjoint()` method.
    Isdisjoint,
    /// `os.path.isfile()` function.
    Isfile,
    /// `math.isfinite()` function.
    Isfinite,
    /// `str.isidentifier()` method.
    Isidentifier,
    /// `math.isinf()` function.
    Isinf,
    /// `is_integer()` method on `int` and `float`.
    IsInteger,
    /// `os.path.isjunction()` function.
    Isjunction,
    /// `itertools.islice()` function.
    Islice,
    /// `os.path.islink()` function.
    Islink,
    /// `islower()` method, shared by `str` and `bytes`.
    Islower,
    /// `os.path.ismount()` function.
    Ismount,
    /// `math.isnan()` function.
    Isnan,
    /// `str.isnumeric()` method.
    Isnumeric,
    /// Named-tuple type name of the `isocalendar()` result.
    #[strum(serialize = "datetime.IsoCalendarDate")]
    IsoCalendarDate,
    /// `date.isocalendar()` / `datetime.isocalendar()` method.
    Isocalendar,
    /// `date.isoformat()` / `datetime.isoformat()` method.
    Isoformat,
    /// `sys.flags.isolated` field.
    Isolated,
    /// `date.isoweekday()` / `datetime.isoweekday()` method.
    Isoweekday,
    /// `str.isprintable()` method.
    Isprintable,
    /// `math.isqrt()` function.
    Isqrt,
    /// `isspace()` method, shared by `str` and `bytes`.
    Isspace,
    /// `set.issubset()` method.
    Issubset,
    /// `set.issuperset()` method.
    Issuperset,
    /// `istext` parameter of `binascii.b2a_qp()`.
    #[strum(serialize = "istext")]
    Istext,
    /// `istitle()` method, shared by `str` and `bytes`.
    Istitle,
    /// `isupper()` method, shared by `str` and `bytes`.
    Isupper,
    /// `dict.items()` method.
    Items,
    /// `typing.Iterable` marker.
    #[strum(serialize = "Iterable")]
    Iterable,
    /// `deque(iterable=...)` — the constructor's first parameter, which CPython
    /// also accepts by keyword. Distinct from [`Self::Iterable`], which is the
    /// capitalized `typing.Iterable`.
    #[strum(serialize = "iterable")]
    IterableArg,
    /// `iterations` parameter of `hashlib.pbkdf2_hmac()`.
    Iterations,
    /// `typing.Iterator` marker.
    #[strum(serialize = "Iterator")]
    IteratorType,
    /// `Path.iterdir()` method — yields a host call.
    Iterdir,
    /// Module name for `import itertools`.
    Itertools,
    /// `join()` method, shared by `str` and `bytes`.
    Join,
    /// `Path.joinpath()` method, answered without host I/O.
    Joinpath,
    /// Module name for `import json`.
    Json,
    /// `json.JSONDecodeError` exception.
    #[strum(serialize = "JSONDecodeError")]
    JsonDecodeError,
    /// `json_schema()` method of `pydantic.TypeAdapter`.
    JsonSchema,
    /// `kappa` parameter of `random.vonmisesvariate()`.
    Kappa,
    /// Kwarg name `keepends` — `str.splitlines(keepends=...)`.
    Keepends,
    /// Kwarg name `key` — `sorted(key=...)`, `min(key=...)`, etc.
    Key,
    /// `dict.keys()` method.
    Keys,
    /// `partial.keywords` attribute.
    Keywords,
    /// `@dataclass(kw_only=...)`.
    KwOnly,
    /// `lambd` parameter of `random.expovariate()`.
    Lambd,
    /// `last_node` parameter of `hashlib.blake2b()`.
    LastNode,
    #[strum(serialize = "lazy_modules")]
    LazyModules,
    /// `math.lcm()` function.
    Lcm,
    /// `math.ldexp()` function.
    Ldexp,
    /// `leaf_size` parameter of `hashlib.blake2b()`.
    LeafSize,
    /// `length` parameter of a SHAKE `digest()`.
    Length,
    /// `os.path.lexists()` function.
    Lexists,
    /// `math.lgamma()` function.
    Lgamma,
    /// The value of `sys.platlibdir`.
    Lib,
    /// `StringIO.line_buffering` attribute.
    LineBuffering,
    /// Kwarg name `line_errors` — `ValidationError.from_exception_data()`.
    LineErrors,
    /// `line_num` attribute of the `csv` readers.
    LineNum,
    /// `os.linesep` constant name.
    Linesep,
    /// `lineterminator` dialect attribute and `csv` format parameter.
    Lineterminator,
    /// `csv.list_dialects()` function.
    ListDialects,
    /// `list._sync()` under `test-hooks`.
    #[strum(serialize = "_sync")]
    ListSync,
    /// `typing.List` marker.
    #[strum(serialize = "List")]
    ListType,
    /// `os.listdir()` function.
    Listdir,
    /// `typing.Literal` marker.
    #[strum(serialize = "Literal")]
    Literal,
    /// `ast.literal_eval()` function.
    LiteralEval,
    /// The value of `sys.byteorder` on every target Monty builds for.
    Little,
    /// `ljust()` method, shared by `str` and `bytes`.
    Ljust,
    /// `Decimal.ln()` / `Context.ln()`.
    Ln,
    /// `lo` in the bisect module.
    Lo,
    /// `json.load()` and `tomllib.load()` functions.
    Load,
    /// `json.loads()` and `tomllib.loads()` functions.
    Loads,
    /// `loc` key of a `ValidationError.errors()` entry.
    Loc,
    /// `decimal.localcontext()` function.
    Localcontext,
    /// `localns` parameter of `typing.get_type_hints()`.
    Localns,
    /// `locals` parameter of eval/exec.
    Locals,
    /// `time.localtime()` function.
    Localtime,
    /// `math.log()` function.
    Log,
    /// `math.log10()` function.
    Log10,
    /// `math.log1p()` function.
    Log1p,
    /// `math.log2()` function.
    Log2,
    /// `Decimal.logb()` / `Context.logb()`.
    Logb,
    /// `Decimal.logical_and()` / `Context.logical_and()`.
    LogicalAnd,
    /// `Decimal.logical_invert()` / `Context.logical_invert()`.
    LogicalInvert,
    /// `Decimal.logical_or()` / `Context.logical_or()`.
    LogicalOr,
    /// `Decimal.logical_xor()` / `Context.logical_xor()`.
    LogicalXor,
    /// `random.lognormvariate()` function.
    Lognormvariate,
    /// `unicodedata.lookup()` function.
    Lookup,
    /// `low` parameter of `random.triangular()`.
    Low,
    /// `lower()` method, shared by `str` and `bytes`.
    Lower,
    /// `functools.lru_cache()` function.
    LruCache,
    /// `lstrip()` method, shared by `str` and `bytes`.
    Lstrip,
    /// `sys.version_info.major` field.
    Major,
    /// `os.makedirs()` function.
    Makedirs,
    /// `bytes.maketrans()`, `bytearray.maketrans()` and `str.maketrans()` static methods.
    Maketrans,
    /// `sys.float_info.mant_dig` field.
    MantDig,
    /// `map01` parameter of `base64.b32decode()`.
    #[strum(serialize = "map01")]
    Map01,
    /// `typing.Mapping` marker.
    #[strum(serialize = "Mapping")]
    Mapping,
    /// `re.match()` / `pattern.match()` method
    Match,
    /// `@dataclass(match_args=...)`.
    MatchArgs,
    /// The `__match_args__` class attribute class patterns read and `@dataclass` writes.
    #[strum(serialize = "__match_args__")]
    MatchArgsDunder,
    /// `re.Match`
    #[strum(serialize = "Match")]
    MatchClass,
    /// Module name for `import math`.
    Math,
    /// `math.inf` constant
    #[strum(serialize = "inf")]
    MathInf,
    /// `math.nan` constant
    #[strum(serialize = "nan")]
    MathNan,
    /// `sys.float_info.max` field; also the `max` class constant of the `datetime` classes.
    Max,
    /// `sys.float_info.max_10_exp` field.
    #[strum(serialize = "max_10_exp")]
    Max10Exp,
    /// `base64.MAXBINSIZE` module constant.
    #[strum(serialize = "MAXBINSIZE")]
    MaxBinSize,
    /// `blake2b.MAX_DIGEST_SIZE` class constant.
    #[strum(serialize = "MAX_DIGEST_SIZE")]
    MaxDigestSize,
    /// `decimal.MAX_EMAX` constant.
    #[strum(serialize = "MAX_EMAX")]
    MaxEmax,
    /// `sys.float_info.max_exp` field.
    MaxExp,
    /// `blake2b.MAX_KEY_SIZE` class constant.
    #[strum(serialize = "MAX_KEY_SIZE")]
    MaxKeySize,
    /// `base64.MAXLINESIZE` module constant.
    #[strum(serialize = "MAXLINESIZE")]
    MaxLineSize,
    /// `Decimal.max_mag()` / `Context.max_mag()`.
    MaxMag,
    /// `decimal.MAX_PREC` constant.
    #[strum(serialize = "MAX_PREC")]
    MaxPrec,
    /// `deque.maxlen` attribute (also a constructor keyword argument).
    Maxlen,
    /// `sys.maxsize` attribute.
    Maxsize,
    /// Kwarg name `maxsplit` — `str.split(maxsplit=...)`, `re.split(maxsplit=...)`.
    Maxsplit,
    /// `sys.maxunicode` attribute.
    Maxunicode,
    /// `hashlib.md5()` function and hash name.
    Md5,
    /// `statistics.mean()` function.
    Mean,
    /// `statistics.median()` function.
    Median,
    /// `statistics.median_high()` function.
    MedianHigh,
    /// `statistics.median_low()` function.
    MedianLow,
    /// `memo` parameter of `copy.deepcopy()`.
    Memo,
    /// `message` parameter of `PydanticUserError()`.
    Message,
    /// `field(metadata=...)`.
    Metadata,
    /// `method` parameter of `statistics.quantiles()`.
    Method,
    /// `sys.version_info.micro` field.
    Micro,
    /// `datetime` / `time` `microsecond` attribute and constructor kwarg.
    Microsecond,
    /// `timedelta.microseconds` attribute and constructor kwarg.
    Microseconds,
    /// `timedelta(milliseconds=...)` constructor kwarg.
    Milliseconds,
    /// `sys.float_info.min` field; also the `min` class constant of the `datetime` classes.
    Min,
    /// `sys.float_info.min_10_exp` field.
    #[strum(serialize = "min_10_exp")]
    Min10Exp,
    /// `decimal.MIN_EMIN` constant.
    #[strum(serialize = "MIN_EMIN")]
    MinEmin,
    /// `decimal.MIN_ETINY` constant.
    #[strum(serialize = "MIN_ETINY")]
    MinEtiny,
    /// `sys.float_info.min_exp` field.
    MinExp,
    /// `Decimal.min_mag()` / `Context.min_mag()`.
    MinMag,
    /// `sys.version_info.minor` field.
    Minor,
    /// `Context.minus()`.
    Minus,
    /// `datetime` / `time` `minute` attribute and constructor kwarg.
    Minute,
    /// `timedelta(minutes=...)` constructor kwarg.
    Minutes,
    /// `CacheInfo.misses` field.
    Misses,
    /// `dataclasses.MISSING` — the sentinel for an argument not given, since
    /// `None` is a legitimate default.
    #[strum(serialize = "MISSING")]
    Missing,
    /// Path.unlink missing-file option.
    MissingOk,
    /// `Path.mkdir()` and `os.mkdir()` — yields a host call.
    Mkdir,
    /// `time.mktime()` function.
    Mktime,
    /// `file.mode` attribute and the `open(mode=...)` kwarg.
    Mode,
    /// `math.modf()` function.
    Modf,
    /// `<module>`, the traceback frame name for top-level code.
    #[strum(serialize = "<module>")]
    Module,
    /// `namedtuple(..., module=...)` keyword argument.
    #[strum(serialize = "module")]
    ModuleKwarg,
    #[strum(serialize = "modules")]
    Modules,
    /// Kwarg name `modulo` — `Context.power()`.
    Modulo,
    /// `time.monotonic()` function.
    Monotonic,
    /// `time.monotonic_ns()` function.
    MonotonicNs,
    /// `date` / `datetime` `month` attribute and constructor kwarg.
    Month,
    /// Value of `sys.platform`.
    Monty,
    /// The value of `sys.copyright`.
    #[strum(serialize = "Copyright (c) Pydantic Services Inc. 2026 to present")]
    MontyCopyright,
    /// Value of `sys.version`.
    #[strum(serialize = "3.15.3 (Monty)")]
    MontyVersionString,
    /// `Counter.most_common()` method.
    #[strum(serialize = "most_common")]
    MostCommon,
    /// `type.mro()` method.
    Mro,
    /// `msg` key of a `ValidationError.errors()` entry.
    Msg,
    /// `mu` parameter of `random.gauss()` and the other normal variates.
    Mu,
    /// `re.MULTILINE` flag
    #[strum(serialize = "MULTILINE")]
    MultilineFlag,
    /// `statistics.multimode()` function.
    Multimode,
    /// `Context.multiply()`.
    Multiply,
    /// `Path.name` property; also `file.name`, `os.name` and `unicodedata.name()`.
    Name,
    /// The `collections.namedtuple` factory function.
    Namedtuple,
    /// `names` parameter of `fnmatch.filter()`.
    Names,
    /// Kwarg name `ndigits` — `round(ndigits=...)`.
    Ndigits,
    /// `typing.Never` marker.
    #[strum(serialize = "Never")]
    Never,
    /// Kwarg name `new` — `str.replace(new=...)`, `bytes.replace(new=...)`.
    New,
    /// `new_limit` parameter of `csv.field_size_limit()`.
    NewLimit,
    /// Kwarg name `newline` — `open(newline=...)`.
    Newline,
    /// `StringIO.newlines` attribute.
    Newlines,
    /// `Decimal.next_minus()` / `Context.next_minus()`.
    NextMinus,
    /// `Decimal.next_plus()` / `Context.next_plus()`.
    NextPlus,
    /// `Decimal.next_toward()` / `Context.next_toward()`.
    NextToward,
    /// `math.nextafter()` function.
    Nextafter,
    /// `re.NOFLAG` flag
    #[strum(serialize = "NOFLAG")]
    NoFlag,
    /// `typing.NoReturn` marker.
    #[strum(serialize = "NoReturn")]
    NoReturn,
    /// `sys.flags.no_site` field.
    NoSite,
    /// `sys.flags.no_user_site` field.
    NoUserSite,
    /// `node_depth` parameter of `hashlib.blake2b()`.
    NodeDepth,
    /// `node_offset` parameter of `hashlib.blake2b()`.
    NodeOffset,
    /// `node_or_string` parameter of `ast.literal_eval()`.
    NodeOrString,
    /// `repr()`/`str()` text of `None`, interned so rendering allocates nothing.
    #[strum(serialize = "None")]
    NoneRepr,
    /// `unicodedata.normalize()` function.
    Normalize,
    /// `random.normalvariate()` function.
    Normalvariate,
    /// `os.path.normcase()` function.
    Normcase,
    /// `os.path.normpath()` function.
    Normpath,
    /// Python's `NotImplemented` singleton representation.
    #[strum(serialize = "NotImplemented")]
    NotImplementedRepr,
    /// `datetime.now()` classmethod.
    Now,
    /// Kwarg name `num` — `Context.create_decimal()`.
    Num,
    /// Kwarg name `number` — `round(number=...)`.
    Number,
    /// `Decimal.number_class()` / `Context.number_class()`.
    NumberClass,
    /// `int.numerator` attribute.
    Numerator,
    /// Kwarg name `obj` — `json.dumps(obj=...)`.
    Obj,
    /// Kwarg name `object` — `str(object=...)`, `itertools.repeat(object=...)`.
    Object,
    /// `timezone(offset=...)` constructor kwarg.
    Offset,
    /// Kwarg name `old` — `str.replace(old=...)`, `bytes.replace(old=...)`.
    Old,
    /// Kwarg name `on_error` — `Path.walk(on_error=...)`.
    OnError,
    /// Kwarg name `onerror` — `os.walk(onerror=...)`.
    Onerror,
    /// `Path.open()` and the `open()` builtin, which share the `OsFunctionCall::Open`
    /// round-trip. `PyPathImpl::open` delegates to `builtin_open` for mode/kwarg
    /// validation rather than building a generic path OS call.
    Open,
    /// `io.open_code()` function.
    OpenCode,
    /// Kwarg name `opener` — `open(opener=...)`.
    Opener,
    /// `sys.flags.optimize` field.
    Optimize,
    /// `typing.Optional` marker.
    #[strum(serialize = "Optional")]
    Optional,
    /// `@dataclass(order=...)`.
    Order,
    /// Module name for `import os`.
    Os,
    /// `os.fspath()` function — distinct from `Fspath` (`__fspath__`).
    #[strum(serialize = "fspath")]
    OsFspath,
    /// Module name for `import os.path`.
    #[strum(serialize = "os.path")]
    OsPath,
    /// Named-tuple type name of the `os.stat()` result.
    #[strum(serialize = "StatResult")]
    OsStatResult,
    /// Kwarg name `other` — the binary `Decimal` and `Path` methods.
    Other,
    /// `decimal.Overflow` signal.
    #[strum(serialize = "Overflow")]
    Overflow,
    /// Kwarg name `override` — `Decimal.__format__()`.
    Override,
    /// `owner` parameter of `annotationlib.ForwardRef()` and `ForwardRef.evaluate()`.
    Owner,
    /// `pad` parameter of `base64.b85encode()`.
    #[strum(serialize = "pad")]
    Pad,
    /// `padded=` in the URL-safe Base64 codecs.
    Padded,
    /// `itertools.pairwise()` function.
    Pairwise,
    /// `os.pardir` constant name.
    Pardir,
    /// `Path.parent` property.
    Parent,
    /// Kwarg name `_parent_depth` — `TypeAdapter()`.
    #[strum(serialize = "_parent_depth")]
    ParentDepth,
    /// Value of `os.pardir`.
    #[strum(serialize = "..")]
    ParentDirString,
    /// Kwarg name `parents` — `Path.mkdir(parents=...)`.
    Parents,
    /// `random.paretovariate()` function.
    Paretovariate,
    /// Kwarg name `parse_constant` — `json.loads()`.
    ParseConstant,
    /// Kwarg name `parse_float` — `json.loads()`.
    ParseFloat,
    /// Kwarg name `parse_int` — `json.loads()`.
    ParseInt,
    /// `functools.partial` type.
    Partial,
    /// `partition()` method, shared by `str` and `bytes`.
    Partition,
    /// `Path.parts` property.
    Parts,
    /// `pat` parameter of the `fnmatch` functions.
    Pat,
    /// `password` parameter of `hashlib.pbkdf2_hmac()`.
    Password,
    /// Kwarg name `path` — `os.listdir(path=...)`, `os.stat(path=...)`, etc.
    Path,
    /// The `pathlib.Path` type.
    #[strum(serialize = "Path")]
    PathClass,
    /// Module name for `import pathlib`.
    Pathlib,
    /// Parameter name `path_pattern` — `Path.match(path_pattern=...)`.
    PathPattern,
    /// Kwarg name `paths` — `os.path.commonpath(paths=...)`.
    Paths,
    /// `os.pathsep` / `os.path.pathsep` constant name.
    Pathsep,
    /// `pattern.pattern`
    #[strum(serialize = "pattern")]
    PatternAttr,
    /// `re.Pattern`
    #[strum(serialize = "Pattern")]
    PatternClass,
    /// `re.PatternError` exception
    #[strum(serialize = "PatternError")]
    PatternError,
    /// `hashlib.pbkdf2_hmac()` function.
    Pbkdf2Hmac,
    /// `time.perf_counter()` function.
    PerfCounter,
    /// `time.perf_counter_ns()` function.
    PerfCounterNs,
    /// `math.perm()` function.
    Perm,
    /// `itertools.permutations()` function.
    Permutations,
    /// `person` parameter of `hashlib.blake2b()`.
    Person,
    /// `blake2b.PERSON_SIZE` class constant.
    #[strum(serialize = "PERSON_SIZE")]
    PersonSize,
    /// `math.pi` constant
    Pi,
    /// `sys.platform` attribute.
    Platform,
    /// `sys.platlibdir` attribute.
    Platlibdir,
    /// `Context.plus()`.
    Plus,
    /// Kwarg name `polymorphic_serialization` — `TypeAdapter.dump_*`.
    PolymorphicSerialization,
    /// `pop()` method, shared by `list`, `dict`, `set` and `deque`.
    Pop,
    /// `dict.popitem()` method.
    Popitem,
    /// `deque.popleft()` method.
    Popleft,
    /// `population` parameter of `random.choices()` and `random.sample()`.
    Population,
    /// `pos` parameter of `Pattern.search()`, `match()` and `fullmatch()`.
    Pos,
    /// Value of `os.name`.
    Posix,
    /// Module name for `import posixpath`, and the name `os.path` reports.
    Posixpath,
    /// `__post_init__` — the hook the generated `__init__` calls last.
    #[strum(serialize = "__post_init__")]
    PostInit,
    /// `math.pow()` function.
    Pow,
    /// `Context.power()`.
    Power,
    /// Kwarg name `prec` — `decimal.Context()`.
    Prec,
    /// `sys.prefix` attribute.
    Prefix,
    /// `time.process_time()` function.
    ProcessTime,
    /// `time.process_time_ns()` function.
    ProcessTimeNs,
    /// `math.prod()` function.
    Prod,
    /// `itertools.product()` function.
    Product,
    /// `typing.Protocol` marker.
    #[strum(serialize = "Protocol")]
    Protocol,
    /// `statistics.pstdev()` function.
    Pstdev,
    /// `statistics.pvariance()` function.
    Pvariance,
    /// `sys.pycache_prefix` attribute.
    PycachePrefix,
    /// The `pydantic` module.
    Pydantic,
    /// `pydantic.PydanticSchemaGenerationError` exception class.
    #[strum(serialize = "PydanticSchemaGenerationError")]
    PydanticSchemaGenerationError,
    /// `pydantic.PydanticSerializationError` exception class.
    #[strum(serialize = "PydanticSerializationError")]
    PydanticSerializationError,
    /// `pydantic.PydanticUserError` exception class.
    #[strum(serialize = "PydanticUserError")]
    PydanticUserError,
    /// `statistics.quantiles()` function.
    Quantiles,
    /// `Decimal.quantize()` / `Context.quantize()`.
    Quantize,
    /// `sys.flags.quiet` field.
    Quiet,
    /// `csv.QUOTE_ALL` constant.
    #[strum(serialize = "QUOTE_ALL")]
    QuoteAll,
    /// `csv.QUOTE_MINIMAL` constant.
    #[strum(serialize = "QUOTE_MINIMAL")]
    QuoteMinimal,
    /// `csv.QUOTE_NONE` constant.
    #[strum(serialize = "QUOTE_NONE")]
    QuoteNone,
    /// `csv.QUOTE_NONNUMERIC` constant.
    #[strum(serialize = "QUOTE_NONNUMERIC")]
    QuoteNonnumeric,
    /// `csv.QUOTE_NOTNULL` constant.
    #[strum(serialize = "QUOTE_NOTNULL")]
    QuoteNotnull,
    /// `csv.QUOTE_STRINGS` constant.
    #[strum(serialize = "QUOTE_STRINGS")]
    QuoteStrings,
    /// `quotechar` dialect attribute and `csv` format parameter.
    Quotechar,
    /// `quotetabs` parameter of `binascii.b2a_qp()`.
    #[strum(serialize = "quotetabs")]
    Quotetabs,
    /// `quoting` dialect attribute and `csv` format parameter.
    Quoting,
    /// `math.radians()` function.
    Radians,
    /// `sys.float_info.radix` field.
    Radix,
    /// `extrasaction='raise'`, the `csv.DictWriter` default.
    Raise,
    /// `random.randbytes()` function.
    Randbytes,
    /// `random.randint()` function.
    Randint,
    /// Module name for `import random`, and the `random.random()` function.
    Random,
    /// The `random.Random` class.
    #[strum(serialize = "Random")]
    RandomClass,
    /// `Random.VERSION`, the `getstate()` format number.
    #[strum(serialize = "VERSION")]
    RandomVersion,
    /// `random.randrange()` function.
    Randrange,
    /// Module name for `import re`.
    Re,
    /// `file.read()` method.
    Read,
    /// `BytesIO.read1()` method.
    #[strum(serialize = "read1")]
    Read1,
    /// `Path.read_bytes()` method — yields a host call.
    ReadBytes,
    /// `Path.read_text()` method — yields a host call.
    ReadText,
    /// `file.readable()` method.
    Readable,
    /// `csv.reader()` function and `csv.DictReader.reader` attribute.
    Reader,
    /// `file.readline()` method.
    Readline,
    /// `file.readlines()` method.
    Readlines,
    /// `complex.real` attribute.
    Real,
    /// `os.path.realpath()` function.
    Realpath,
    /// Kwarg name `recurse_symlinks` — `Path.glob(recurse_symlinks=...)`.
    RecurseSymlinks,
    /// `functools.reduce()` function.
    Reduce,
    /// Kwarg name `rel_tol` — `math.isclose(rel_tol=...)`.
    RelTol,
    /// `Path.relative_to()` method.
    RelativeTo,
    /// `sys.version_info.releaselevel` field.
    Releaselevel,
    /// `os.path.relpath()` function.
    Relpath,
    /// `math.remainder()` function.
    Remainder,
    /// `Decimal.remainder_near()` / `Context.remainder_near()`.
    RemainderNear,
    /// `remove()` method, shared by `set`, `list` and `deque`.
    Remove,
    /// `removeprefix()` method, shared by `str` and `bytes`.
    Removeprefix,
    /// `removesuffix()` method, shared by `str` and `bytes`.
    Removesuffix,
    /// `Path.rename()` and `os.rename()` — yields a host call.
    Rename,
    /// `itertools.repeat()` function.
    Repeat,
    /// Kwarg name `repl` — `re.sub(repl=...)`.
    Repl,
    /// `replace()` method, shared by `str` and `bytes`.
    Replace,
    /// `@dataclass(repr=...)`.
    Repr,
    /// `bytearray.resize()` method.
    Resize,
    /// `resolution` class constant of the `datetime` classes.
    Resolution,
    /// `Path.resolve()` method — yields a host call.
    Resolve,
    /// `restkey` parameter and attribute of `csv.DictReader`.
    Restkey,
    /// `restval` parameter and attribute of `csv.DictReader` / `csv.DictWriter`.
    Restval,
    /// `result` parameter of `asyncio.sleep()` and `Task.result()` method.
    #[strum(serialize = "result")]
    Result,
    /// Kwarg name `return_exceptions` — `asyncio.gather(return_exceptions=...)`.
    ReturnExceptions,
    /// `return_when` parameter of `asyncio.wait()`.
    ReturnWhen,
    /// `list.reverse()` method.
    Reverse,
    /// `rfind()` method, shared by `str` and `bytes`.
    Rfind,
    /// `Path.rglob()` method — yields a host scan.
    Rglob,
    /// `rindex()` method, shared by `str` and `bytes`.
    Rindex,
    /// `rjust()` method, shared by `str` and `bytes`.
    Rjust,
    /// `Path.rmdir()` and `os.rmdir()` — yields a host call.
    Rmdir,
    /// `Path.root` property.
    Root,
    /// `deque.rotate()` method.
    Rotate,
    /// `decimal.ROUND_05UP` rounding mode.
    #[strum(serialize = "ROUND_05UP")]
    Round05up,
    /// `decimal.ROUND_CEILING` rounding mode.
    #[strum(serialize = "ROUND_CEILING")]
    RoundCeiling,
    /// `decimal.ROUND_DOWN` rounding mode.
    #[strum(serialize = "ROUND_DOWN")]
    RoundDown,
    /// `decimal.ROUND_FLOOR` rounding mode.
    #[strum(serialize = "ROUND_FLOOR")]
    RoundFloor,
    /// `decimal.ROUND_HALF_DOWN` rounding mode.
    #[strum(serialize = "ROUND_HALF_DOWN")]
    RoundHalfDown,
    /// `decimal.ROUND_HALF_EVEN` rounding mode.
    #[strum(serialize = "ROUND_HALF_EVEN")]
    RoundHalfEven,
    /// `decimal.ROUND_HALF_UP` rounding mode.
    #[strum(serialize = "ROUND_HALF_UP")]
    RoundHalfUp,
    /// Kwarg name `round_trip` — `TypeAdapter.dump_*`.
    RoundTrip,
    /// `decimal.ROUND_UP` rounding mode.
    #[strum(serialize = "ROUND_UP")]
    RoundUp,
    /// `decimal.Rounded` signal.
    #[strum(serialize = "Rounded")]
    Rounded,
    /// Kwarg name `rounding` — `Decimal.quantize()` and friends.
    Rounding,
    /// `sys.float_info.rounds` field.
    Rounds,
    /// `rpartition()` method, shared by `str` and `bytes`.
    Rpartition,
    /// `rsplit()` method, shared by `str` and `bytes`.
    Rsplit,
    /// `rstrip()` method, shared by `str` and `bytes`.
    Rstrip,
    /// `asyncio.run()` function.
    Run,
    /// Kwarg name `s1` — `os.path.samestat(s1=...)`.
    S1,
    /// Kwarg name `s2` — `os.path.samestat(s2=...)`.
    S2,
    /// `sys.flags.safe_path` field.
    SafePath,
    /// `salt` parameter of `hashlib.blake2b()` and `pbkdf2_hmac()`.
    Salt,
    /// `blake2b.SALT_SIZE` class constant.
    #[strum(serialize = "SALT_SIZE")]
    SaltSize,
    /// `Decimal.same_quantum()` / `Context.same_quantum()`.
    SameQuantum,
    /// `os.path.samefile()` function.
    Samefile,
    /// `os.path.samestat()` function.
    Samestat,
    /// `random.sample()` function.
    Sample,
    /// `Decimal.scaleb()` / `Context.scaleb()`.
    Scaleb,
    /// `os.scandir()` function — yields a host scan.
    Scandir,
    /// `re.search()` / `pattern.search()` method
    Search,
    /// `datetime` / `time` `second` attribute and constructor kwarg.
    Second,
    /// `timedelta.seconds` attribute and constructor kwarg.
    Seconds,
    /// `random.seed()` function.
    Seed,
    /// `file.seek()` method.
    Seek,
    /// `io.SEEK_CUR` constant.
    #[strum(serialize = "SEEK_CUR")]
    SeekCur,
    /// `io.SEEK_END` constant.
    #[strum(serialize = "SEEK_END")]
    SeekEnd,
    /// `io.SEEK_SET` constant.
    #[strum(serialize = "SEEK_SET")]
    SeekSet,
    /// `file.seekable()` method.
    Seekable,
    /// `selectors` keyword argument of `itertools.compress()`.
    Selectors,
    /// `typing.Self` marker.
    #[strum(serialize = "Self")]
    SelfType,
    /// `generator.send`.
    Send,
    /// Kwarg name `sep` — `str.split(sep=...)`, `print(sep=...)`, etc.
    Sep,
    /// `json.dumps(separators=...)` keyword.
    Separators,
    /// `seq` parameter of `random.choice()`.
    Seq,
    /// `typing.Sequence` marker.
    #[strum(serialize = "Sequence")]
    Sequence,
    /// `sys.version_info.serial` field.
    Serial,
    /// Kwarg name `serialize_as_any` — `TypeAdapter.dump_*`.
    SerializeAsAny,
    /// `asyncio.Task.set_name()` method.
    SetName,
    /// `typing.Set` marker.
    #[strum(serialize = "Set")]
    SetType,
    /// `decimal.setcontext()` function.
    Setcontext,
    /// `dict.setdefault()` method.
    Setdefault,
    /// `sys.setrecursionlimit()` function (only callable under `test-hooks`).
    Setrecursionlimit,
    /// `random.setstate()` function.
    Setstate,
    /// `property.setter()` method.
    Setter,
    /// `hashlib.sha1()` function and hash name.
    Sha1,
    /// `hashlib.sha224()` function and hash name.
    Sha224,
    /// `hashlib.sha256()` function and hash name.
    Sha256,
    /// `hashlib.sha384()` function and hash name.
    Sha384,
    /// `hashlib.sha3_224()` function and hash name.
    #[strum(serialize = "sha3_224")]
    Sha3_224,
    /// `hashlib.sha3_256()` function and hash name.
    #[strum(serialize = "sha3_256")]
    Sha3_256,
    /// `hashlib.sha3_384()` function and hash name.
    #[strum(serialize = "sha3_384")]
    Sha3_384,
    /// `hashlib.sha3_512()` function and hash name.
    #[strum(serialize = "sha3_512")]
    Sha3_512,
    /// `hashlib.sha512()` function and hash name.
    Sha512,
    /// `hashlib.shake_128()` function and hash name.
    #[strum(serialize = "shake_128")]
    Shake128,
    /// `hashlib.shake_256()` function and hash name.
    #[strum(serialize = "shake_256")]
    Shake256,
    /// `Decimal.shift()` / `Context.shift()`.
    Shift,
    /// The value of `sys.float_repr_style`.
    Short,
    /// `random.shuffle()` function.
    Shuffle,
    /// `sigma` parameter of `random.gauss()` and the other normal variates.
    Sigma,
    /// `DecimalTuple.sign` field.
    Sign,
    /// `signed` parameter of `int.to_bytes()` / `int.from_bytes()`.
    Signed,
    /// `math.sin()` function.
    Sin,
    /// `math.sinh()` function.
    Sinh,
    /// `size` parameter of `os.urandom()`.
    Size,
    /// `skipinitialspace` dialect attribute and `csv` format parameter.
    Skipinitialspace,
    /// `json.dumps(skipkeys=...)` keyword.
    Skipkeys,
    /// `time.sleep()` and `asyncio.sleep()`.
    Sleep,
    /// `@dataclass(slots=...)`.
    Slots,
    /// `list.sort()` method.
    Sort,
    /// `json.dumps(sort_keys=...)` keyword.
    #[strum(serialize = "sort_keys")]
    SortKeys,
    /// Kwarg name `source` — `bytes(source=...)`, `bytearray(source=...)`.
    Source,
    /// `match.span()` method
    Span,
    /// `split()` method, shared by `str` and `bytes`; also `re.split()`.
    Split,
    /// `os.path.splitdrive()` function.
    Splitdrive,
    /// `os.path.splitext()` function.
    Splitext,
    /// `splitlines()` method, shared by `str` and `bytes`.
    Splitlines,
    /// `os.path.splitroot()` function.
    Splitroot,
    /// `math.sqrt()` function.
    Sqrt,
    /// Kwarg name `src` — `os.rename(src=...)`, `os.replace(src=...)`.
    Src,
    /// Kwarg name `src_dir_fd` — `os.rename(src_dir_fd=...)`.
    SrcDirFd,
    /// `os.stat_result.st_atime` field.
    StAtime,
    /// `os.stat_result.st_ctime` field.
    StCtime,
    /// `os.stat_result.st_dev` field.
    StDev,
    /// `os.stat_result.st_gid` field.
    StGid,
    /// `os.stat_result.st_ino` field.
    StIno,
    /// `os.stat_result.st_mode` field.
    StMode,
    /// `os.stat_result.st_mtime` field.
    StMtime,
    /// `os.stat_result.st_nlink` field.
    StNlink,
    /// `os.stat_result.st_size` field.
    StSize,
    /// `os.stat_result.st_uid` field.
    StUid,
    /// `base64.standard_b64decode()` function.
    #[strum(serialize = "standard_b64decode")]
    StandardB64Decode,
    /// `base64.standard_b64encode()` function.
    #[strum(serialize = "standard_b64encode")]
    StandardB64Encode,
    /// `itertools.starmap()` function.
    Starmap,
    /// `slice.start` attribute; also the `start` kwarg of `itertools.count()`.
    Start,
    /// `startswith()` method, shared by `str` and `bytes`.
    Startswith,
    /// `Path.stat()` and `os.stat()` — yields a host call.
    #[strum(serialize = "stat")]
    StatMethod,
    /// `state` parameter of `Random.setstate()`.
    State,
    /// Module name for `import statistics`.
    Statistics,
    /// `statistics.StatisticsError` exception class.
    #[strum(serialize = "StatisticsError")]
    StatisticsError,
    /// `sys.stderr` attribute and the marker it holds.
    Stderr,
    /// `statistics.stdev()` function.
    Stdev,
    /// `sys.stdin` attribute.
    Stdin,
    /// `sys.stdout` attribute and the marker it holds.
    Stdout,
    /// `Path.stem` property.
    Stem,
    /// `slice.step` attribute; also the `step` kwarg of `itertools.count()`.
    Step,
    /// `steps` kwarg of `math.nextafter()`.
    Steps,
    /// `slice.stop` attribute.
    Stop,
    /// Private cache insertion primitive.
    Store,
    /// `date.strftime()` / `datetime.strftime()` method.
    Strftime,
    /// Kwarg name `strict` — `zip(strict=...)`.
    Strict,
    /// `strict_mode` parameter of `binascii.a2b_base64()`.
    #[strum(serialize = "strict_mode")]
    StrictMode,
    /// `match.string`
    #[strum(serialize = "string")]
    StringAttr,
    /// `annotationlib.Format.STRING` member.
    #[strum(serialize = "STRING")]
    StringFormat,
    /// `io.StringIO` in-memory text stream.
    #[strum(serialize = "StringIO")]
    StringIo,
    /// `strip()` method, shared by `str` and `bytes`.
    Strip,
    /// `datetime.strptime()` classmethod.
    Strptime,
    /// Named-tuple type name of a `time` module `struct_time`.
    #[strum(serialize = "time.struct_time")]
    StructTime,
    /// `re.sub()` / `pattern.sub()` method
    Sub,
    /// `decimal.Subnormal` signal.
    #[strum(serialize = "Subnormal")]
    Subnormal,
    /// `Counter.subtract()` method.
    Subtract,
    /// `Path.suffix` property.
    Suffix,
    /// `Path.suffixes` property.
    Suffixes,
    /// `math.sumprod()` function.
    Sumprod,
    /// `os.path.supports_unicode_filenames` constant name.
    SupportsUnicodeFilenames,
    /// `swapcase()` method, shared by `str` and `bytes`.
    Swapcase,
    /// `set.symmetric_difference()` method.
    SymmetricDifference,
    /// `set.symmetric_difference_update()` method.
    SymmetricDifferenceUpdate,
    /// Module name for `import sys`.
    Sys,
    /// Named-tuple type name of `sys.flags`.
    #[strum(serialize = "sys.flags")]
    SysFlags,
    /// Named-tuple type name of `sys.float_info`.
    #[strum(serialize = "sys.float_info")]
    SysFloatInfo,
    /// Named-tuple type name of `sys.version_info`.
    #[strum(serialize = "sys.version_info")]
    SysVersionInfo,
    /// Kwarg name `tabsize` — `str.expandtabs(tabsize=...)`.
    Tabsize,
    /// `itertools.takewhile()` function.
    Takewhile,
    /// `math.tan()` function.
    Tan,
    /// `math.tanh()` function.
    Tanh,
    /// Destination keyword for Path.rename and Path.replace.
    Target,
    /// `asyncio.Task` class.
    #[strum(serialize = "Task")]
    Task,
    /// `math.tau` constant
    Tau,
    /// `itertools.tee()` function.
    Tee,
    /// `itertools._tee_dataobject`, the buffer those iterators share.
    #[strum(serialize = "_tee_dataobject")]
    TeeDataObject,
    /// `itertools._tee`, the iterator `tee()` hands out.
    #[strum(serialize = "_tee")]
    TeeType,
    /// `file.tell()` method.
    Tell,
    /// `io.text_encoding()` function.
    TextEncoding,
    /// `io.TextIOWrapper` file class.
    #[strum(serialize = "TextIOWrapper")]
    TextIoWrapper,
    /// Kwarg name `third` — `Decimal.fma()`.
    Third,
    /// `time.thread_time()` function.
    ThreadTime,
    /// `time.thread_time_ns()` function.
    ThreadTimeNs,
    /// `datetime.time` class name.
    Time,
    /// `time.time_ns()` function.
    TimeNs,
    /// The `datetime.timedelta` type.
    Timedelta,
    /// `timeout` parameter of `asyncio.wait()`.
    Timeout,
    /// `times` keyword argument of `itertools.repeat()`.
    Times,
    /// `timespec` keyword of `time.isoformat()` and `datetime.isoformat()`.
    Timespec,
    /// `datetime.timestamp()` method.
    Timestamp,
    /// `date.timetuple()` method.
    Timetuple,
    /// `datetime.timetz` method name.
    Timetz,
    /// The `datetime.timezone` type.
    Timezone,
    /// `title()` method, shared by `str` and `bytes`.
    Title,
    /// `struct_time.tm_gmtoff` field.
    TmGmtoff,
    /// `struct_time.tm_hour` field.
    TmHour,
    /// `struct_time.tm_isdst` field.
    TmIsdst,
    /// `struct_time.tm_mday` field.
    TmMday,
    /// `struct_time.tm_min` field.
    TmMin,
    /// `struct_time.tm_mon` field.
    TmMon,
    /// `struct_time.tm_sec` field.
    TmSec,
    /// `struct_time.tm_wday` field.
    TmWday,
    /// `struct_time.tm_yday` field.
    TmYday,
    /// `struct_time.tm_year` field.
    TmYear,
    /// `struct_time.tm_zone` field.
    TmZone,
    /// `int.to_bytes()` method.
    ToBytes,
    /// `Decimal.to_eng_string()` / `Context.to_eng_string()`.
    ToEngString,
    /// `Decimal.to_integral()` / `Context.to_integral()`.
    ToIntegral,
    /// `Decimal.to_integral_exact()` / `Context.to_integral_exact()`.
    ToIntegralExact,
    /// `Decimal.to_integral_value()` / `Context.to_integral_value()`.
    ToIntegralValue,
    /// `Context.to_sci_string()`.
    ToSciString,
    /// `date.today()` / `datetime.today()` classmethod.
    Today,
    /// `tomllib.TOMLDecodeError` exception.
    #[strum(serialize = "TOMLDecodeError")]
    TomlDecodeError,
    /// Module name for `import tomllib`.
    Tomllib,
    /// `date.toordinal()` / `datetime.toordinal()` method.
    Toordinal,
    /// Kwarg name `top` — `os.walk(top=...)`.
    Top,
    /// Kwarg name `top_down` — `Path.walk(top_down=...)`.
    TopDown,
    /// Kwarg name `topdown` — `os.walk(topdown=...)`.
    Topdown,
    /// `Counter.total()` method.
    Total,
    /// `timedelta.total_seconds()` method.
    TotalSeconds,
    /// `fnmatch.translate()` function and `str.translate()` method.
    Translate,
    /// Kwarg name `traps` — `decimal.Context()`.
    Traps,
    /// `random.triangular()` function.
    Triangular,
    /// `repr()`/`str()` text of `True`, interned so rendering allocates nothing.
    #[strum(serialize = "True")]
    TrueRepr,
    /// `math.trunc()` function.
    Trunc,
    /// `truncate()` method of the io classes.
    Truncate,
    /// `typing.Tuple` marker.
    #[strum(serialize = "Tuple")]
    TupleType,
    /// `typ` parameter of `typing.cast()`.
    Typ,
    /// `typing.Type` marker.
    #[strum(serialize = "Type")]
    Type,
    /// `pydantic.TypeAdapter` class.
    #[strum(serialize = "TypeAdapter")]
    TypeAdapter,
    /// `typing.TYPE_CHECKING` constant.
    #[strum(serialize = "TYPE_CHECKING")]
    TypeChecking,
    /// `type` key of a `ValidationError.errors()` entry.
    #[strum(serialize = "type")]
    TypeKey,
    /// `type_params` parameter of `ForwardRef.evaluate()`.
    TypeParams,
    /// `typing.TypeVar` marker.
    #[strum(serialize = "TypeVar")]
    TypeVar,
    /// Whether argument types distinguish cache keys.
    Typed,
    /// `namedtuple(typename=...)` keyword argument.
    Typename,
    /// Module name for `import typing`.
    Typing,
    /// `datetime.now(tz=...)` kwarg.
    Tz,
    /// `datetime.tzinfo` attribute and constructor kwarg.
    Tzinfo,
    /// `tzname()` method of `time`, `datetime` and `timezone`. (`dst()` reuses
    /// the `Dst` variant already interned for the `os` kwarg of the same name.)
    Tzname,
    /// `math.ulp()` function.
    Ulp,
    /// `Context.under_apply()`.
    #[strum(serialize = "_apply")]
    UnderApply,
    /// `NamedTuple._asdict()` method.
    #[strum(serialize = "_asdict")]
    UnderAsdict,
    /// `NamedTuple._field_defaults` — dict of defaulted field names to values.
    #[strum(serialize = "_field_defaults")]
    UnderFieldDefaults,
    /// `NamedTuple._fields` — tuple of field names.
    #[strum(serialize = "_fields")]
    UnderFields,
    /// Module name for `import _io`, the native half of `io`.
    #[strum(serialize = "_io")]
    UnderIo,
    /// `NamedTuple._make(iterable)` classmethod.
    #[strum(serialize = "_make")]
    UnderMake,
    /// `NamedTuple._replace(**kwargs)` method.
    #[strum(serialize = "_replace")]
    UnderReplace,
    /// `decimal.Underflow` signal.
    #[strum(serialize = "Underflow")]
    Underflow,
    /// `binascii.unhexlify()` function.
    #[strum(serialize = "unhexlify")]
    Unhexlify,
    /// Module name for `import unicodedata`.
    Unicodedata,
    /// `unicodedata.unidata_version` constant.
    #[strum(serialize = "unidata_version")]
    UnidataVersion,
    /// `random.uniform()` function.
    Uniform,
    /// `set.union()` method.
    Union,
    /// `typing.Union` marker.
    #[strum(serialize = "Union")]
    UnionType,
    /// `csv.unix_dialect` dialect.
    UnixDialect,
    /// `Path.unlink()` and `os.unlink()` — yields a host call.
    Unlink,
    /// `@dataclass(unsafe_hash=...)`.
    UnsafeHash,
    /// `io.UnsupportedOperation` exception class.
    #[strum(serialize = "UnsupportedOperation")]
    UnsupportedOperation,
    /// `update()` method, shared by `set` and `dict`.
    Update,
    /// `upper()` method, shared by `str` and `bytes`.
    Upper,
    /// `os.urandom()` function.
    Urandom,
    /// `url` key of a `ValidationError.errors()` entry.
    Url,
    /// `base64.urlsafe_b64decode()` function.
    #[strum(serialize = "urlsafe_b64decode")]
    UrlsafeB64Decode,
    /// `base64.urlsafe_b64encode()` function.
    #[strum(serialize = "urlsafe_b64encode")]
    UrlsafeB64Encode,
    /// `usedforsecurity` keyword of the `hashlib` constructors.
    Usedforsecurity,
    /// Callable accepted by caching decorators.
    UserFunction,
    /// `timezone.utc` class constant.
    Utc,
    /// `datetime.utcfromtimestamp()` classmethod.
    Utcfromtimestamp,
    /// `datetime.utcnow()` classmethod.
    Utcnow,
    /// `utcoffset()` method of `time`, `datetime` and `timezone`.
    Utcoffset,
    /// `sys.flags.utf8_mode` field.
    #[strum(serialize = "utf8_mode")]
    Utf8Mode,
    /// `val` parameter of `typing.cast()` and `typing.assert_type()`.
    Val,
    /// `validate` parameter of `base64.b64decode()`.
    #[strum(serialize = "validate")]
    Validate,
    /// `validate_json()` method of `pydantic.TypeAdapter`.
    ValidateJson,
    /// `validate_python()` method of `pydantic.TypeAdapter`.
    ValidatePython,
    /// `validate_strings()` method of `pydantic.TypeAdapter`.
    ValidateStrings,
    /// `pydantic.ValidationError` exception class.
    #[strum(serialize = "ValidationError")]
    ValidationError,
    /// Kwarg name `value` — `decimal.Decimal()`; also `StopIteration.value`.
    Value,
    /// `annotationlib.Format.VALUE` member.
    #[strum(serialize = "VALUE")]
    ValueFormat,
    /// `annotationlib.Format.VALUE_WITH_FAKE_GLOBALS` member.
    #[strum(serialize = "VALUE_WITH_FAKE_GLOBALS")]
    ValueWithFakeGlobals,
    /// `dict.values()` method.
    Values,
    /// `statistics.variance()` function.
    Variance,
    /// `sys.flags.verbose` field.
    Verbose,
    /// `re.VERBOSE` flag constant.
    #[strum(serialize = "VERBOSE")]
    VerboseFlag,
    /// `sys.version` attribute.
    Version,
    /// `sys.version_info` attribute.
    VersionInfo,
    /// `random.vonmisesvariate()` function.
    Vonmisesvariate,
    /// `asyncio.wait()` function.
    Wait,
    /// `os.walk()` / `Path.walk()` — yields a host scan.
    Walk,
    /// Kwarg name `walk_up` — `Path.relative_to(walk_up=...)`.
    WalkUp,
    /// `sys.flags.warn_default_encoding` field.
    WarnDefaultEncoding,
    /// Kwarg name `warnings` — `TypeAdapter.dump_*`.
    Warnings,
    /// `@dataclass(weakref_slot=...)`.
    WeakrefSlot,
    /// `IsoCalendarDate.week` field.
    Week,
    /// `date.weekday()` / `datetime.weekday()` method.
    Weekday,
    /// `timedelta(weeks=...)` constructor kwarg.
    Weeks,
    /// `random.weibullvariate()` function.
    Weibullvariate,
    /// `weights` parameter of `random.choices()`.
    Weights,
    /// `Path.with_name()` method, answered without host I/O.
    WithName,
    /// `Path.with_stem()` method, answered without host I/O.
    WithStem,
    /// `Path.with_suffix()` method, answered without host I/O.
    WithSuffix,
    /// `wrapcol` parameter of `base64.a85encode()`.
    #[strum(serialize = "wrapcol")]
    Wrapcol,
    /// `file.writable()` method.
    Writable,
    /// `file.write()` method.
    Write,
    /// `Path.write_bytes()` method — yields a host call.
    WriteBytes,
    /// `Path.write_text()` method — yields a host call.
    WriteText,
    /// `csv.DictWriter.writeheader()` method.
    Writeheader,
    /// `writelines()` method of the io classes.
    Writelines,
    /// `csv.writer()` function and `csv.DictWriter.writer` attribute.
    Writer,
    /// `writerow()` method of the `csv` writers.
    Writerow,
    /// `writerows()` method of the `csv` writers.
    Writerows,
    /// `xbar` parameter of `statistics.variance()`.
    Xbar,
    /// `date` / `datetime` `year` attribute and constructor kwarg.
    Year,
    /// `base64.z85decode()` function.
    #[strum(serialize = "z85decode")]
    Z85Decode,
    /// `base64.z85encode()` function.
    #[strum(serialize = "z85encode")]
    Z85Encode,
    /// `zfill()` method, shared by `str` and `bytes`.
    Zfill,
    /// `itertools.zip_longest()` function.
    ZipLongest,
}

/// One immutable interned string with directly accessible dispatch metadata.
/// Snapshots store only text; loading reconstructs the tag, character length and cached hash.
#[derive(Debug, Clone)]
pub(crate) struct InternedString {
    /// Runtime classification, independent of the string's executor-local ID.
    static_tag: Option<StaticStrings>,
    /// Cached code-point count; empty strings and counts above `u32::MAX` are recounted.
    char_len: Option<NonZeroU32>,
    /// Text and its eagerly computed Python hash.
    text: WithHash<InternedText>,
}

/// Ownership of interned text, independent of its dispatch metadata.
#[derive(Debug, Clone)]
enum InternedText {
    /// Text recognized by this build, requiring no owned allocation.
    Static(&'static str),
    /// Source or snapshot text shared with its reverse lookup key.
    Owned(Arc<str>),
}

impl AsRef<str> for InternedText {
    fn as_ref(&self) -> &str {
        match self {
            Self::Static(text) => text,
            Self::Owned(text) => text,
        }
    }
}

impl InternedString {
    /// Fits the count beside the static tag without enlarging each storage slot.
    fn count_chars(text: &str) -> Option<NonZeroU32> {
        let char_len = if text.is_ascii() {
            text.len()
        } else {
            bytecount::num_chars(text.as_bytes())
        };
        u32::try_from(char_len).ok().and_then(NonZeroU32::new)
    }

    /// Creates an entry for compile-time-known text.
    pub(crate) fn static_string(value: StaticStrings) -> Self {
        Self {
            static_tag: Some(value),
            char_len: Self::count_chars(value.into()),
            text: WithHash::for_str(InternedText::Static(value.into())),
        }
    }

    /// Creates an entry owning text not present in the static registry.
    pub(crate) fn owned(value: Arc<str>) -> Self {
        Self {
            static_tag: None,
            char_len: Self::count_chars(&value),
            text: WithHash::for_str(InternedText::Owned(value)),
        }
    }

    /// Returns the shared lookup key for a non-static entry.
    pub(crate) fn owned_text(&self) -> &Arc<str> {
        let InternedText::Owned(text) = self.text.value() else {
            unreachable!("static entries are indexed by tag");
        };
        text
    }

    /// Returns the interned text.
    pub(crate) fn as_str(&self) -> &str {
        self.text.value().as_ref()
    }

    pub(crate) fn known_char_len(&self) -> Option<usize> {
        self.char_len.map(|len| len.get() as usize)
    }

    /// Returns the cached Python hash.
    pub(crate) fn hash(&self) -> HashValue {
        self.text.hash()
    }

    /// Returns the static tag when this build recognizes the text.
    pub(crate) fn static_value(&self) -> Option<StaticStrings> {
        self.static_tag
    }
}

impl serde::Serialize for InternedString {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(self.as_str(), serializer)
    }
}

impl<'de> serde::Deserialize<'de> for InternedString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Borrow the CBOR text until it resolves to a static tag or its final allocation.
        #[derive(serde::Deserialize)]
        #[serde(transparent)]
        struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

        let Text(value) = Text::deserialize(deserializer)?;
        Ok(match StaticStrings::from_str(&value) {
            Ok(static_string) => Self::static_string(static_string),
            Err(_) => Self::owned(Arc::from(value.as_ref())),
        })
    }
}

/// Index into the bytes interner's storage.
///
/// Separate from `StringId` to distinguish string vs bytes literals at the type level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct BytesId(u32);

impl BytesId {
    /// Returns the raw index value.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Builds a vendored `BytesId` from a zero-based store offset.
    #[inline]
    pub(crate) const fn vendored(offset: u32) -> Self {
        Self(VENDORED_BYTES_BIT | offset)
    }

    /// True for shared vendored stdlib bytes literals.
    #[inline]
    pub(crate) const fn is_vendored(self) -> bool {
        (self.0 & VENDORED_BYTES_BIT) != 0
    }

    /// Zero-based offset into the vendored bytes store.
    #[inline]
    pub(crate) const fn vendored_offset(self) -> usize {
        (self.0 & !VENDORED_BYTES_BIT) as usize
    }
}

/// Index into the long integer interner's storage.
///
/// Used for integer literals that exceed i64 range. The actual `BigInt` values
/// are stored in the `Interns` table and looked up by index at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct LongIntId(u32);

impl LongIntId {
    /// Returns the raw index value.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// Builds a vendored `LongIntId` from a zero-based store offset.
    #[inline]
    pub(crate) const fn vendored(offset: u32) -> Self {
        Self(VENDORED_LONG_INT_BIT | offset)
    }

    /// True for shared vendored stdlib long-int literals.
    #[inline]
    pub(crate) const fn is_vendored(self) -> bool {
        (self.0 & VENDORED_LONG_INT_BIT) != 0
    }

    /// Zero-based offset into the vendored long-int store.
    #[inline]
    pub(crate) const fn vendored_offset(self) -> usize {
        (self.0 & !VENDORED_LONG_INT_BIT) as usize
    }
}

/// Unique identifier for functions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct FunctionId(u32);

impl FunctionId {
    /// Creates a FunctionId from a raw index value.
    ///
    /// Used by the bytecode VM to reconstruct FunctionIds from operands stored
    /// in bytecode. The caller is responsible for ensuring the index is valid.
    #[inline]
    pub fn from_index(index: u16) -> Self {
        Self(u32::from(index))
    }

    /// Returns the raw index value.
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// True for shared vendored stdlib functions (`0x8000..=0xFFFF`).
    #[inline]
    pub(crate) const fn is_vendored(self) -> bool {
        self.0 >= 0x8000
    }

    /// Zero-based offset into the vendored function store.
    #[inline]
    pub(crate) const fn vendored_offset(self) -> usize {
        (self.0 as usize) - VENDORED_FUNCTION_ID_BASE
    }
}

/// Prehashed core strings reused when constructing independent interners.
static CORE_ENTRIES: LazyLock<Vec<InternedString>> = LazyLock::new(|| {
    CORE_STATIC_STRINGS
        .iter()
        .copied()
        .map(InternedString::static_string)
        .collect()
});

/// Interns a static tag into an append-only executor-local table.
fn intern_static(
    static_string_ids: &RefCell<AHashMap<StaticStrings, StringId>>,
    strings: &Entries<InternedString>,
    value: StaticStrings,
) -> StringId {
    let text: &'static str = value.into();
    if text.is_empty() {
        StringId::EMPTY
    } else if text.len() == 1 {
        StringId::from_ascii(text.as_bytes()[0])
    } else {
        let existing = static_string_ids.borrow().get(&value).copied();
        if let Some(id) = existing {
            id
        } else {
            let id = next_string_id(strings.len());
            strings.push(InternedString::static_string(value));
            static_string_ids.borrow_mut().insert(value, id);
            id
        }
    }
}

/// Returns the next session-local string ID, skipping `0x8000..=0xFFFF` (vendored range).
fn next_string_id(strings_len: usize) -> StringId {
    let raw = if strings_len < SESSION_BYTECODE_STRING_LIMIT {
        strings_len + INTERN_STRING_ID_OFFSET
    } else {
        strings_len + INTERN_STRING_ID_OFFSET + VENDORED_STRING_ID_BASE
    };
    assert!(raw < SOURCE_ID_BASE, "StringId overflow");
    StringId(raw.try_into().expect("StringId overflow"))
}

/// Maps a session-local `StringId` (either `129..0x8000` or `0x1_0000..SOURCE_ID_BASE`)
/// back to its dense index in `Interns::strings`.
#[inline]
fn session_string_slot(id: StringId) -> usize {
    let idx = id.index();
    if idx < VENDORED_STRING_ID_BASE {
        idx - INTERN_STRING_ID_OFFSET
    } else {
        debug_assert!((SESSION_STRING_OVERFLOW_BASE..SOURCE_ID_BASE).contains(&idx));
        idx - INTERN_STRING_ID_OFFSET - VENDORED_STRING_ID_BASE
    }
}

/// Reverse of [`get_str`]: the `StringId` for `s`, or `None` if never interned.
fn get_string_id_by_name(
    string_map: &AHashMap<Arc<str>, StringId>,
    static_string_ids: &RefCell<AHashMap<StaticStrings, StringId>>,
    s: &str,
) -> Option<StringId> {
    if s.is_empty() {
        Some(StringId::EMPTY)
    } else if s.len() == 1 {
        Some(StringId::from_ascii(s.as_bytes()[0]))
    } else if let Ok(value) = StaticStrings::from_str(s) {
        static_string_ids.borrow().get(&value).copied()
    } else {
        string_map.get(s).copied()
    }
}

/// Looks up a string by its `StringId`, dispatching vendored IDs to `captured` or `VendoredStore`.
///
/// # Panics
///
/// Panics if the ID is neither reserved, vendored, nor a slot in this interner.
fn get_str<'a>(strings: &'a Entries<InternedString>, captured: Option<&'a CapturedVendored>, id: StringId) -> &'a str {
    let idx = id.index();
    if let Some(text) = RESERVED_STRS.get(idx) {
        text
    } else if id.is_vendored() {
        match captured {
            Some(c) => c.get_str(id).as_str(),
            None => VendoredStore::get_str(id).as_str(),
        }
    } else {
        strings[session_string_slot(id)].as_str()
    }
}

/// Returns the static tag stored at `id`, if any.
#[inline]
fn get_static_string(
    strings: &Entries<InternedString>,
    captured: Option<&CapturedVendored>,
    id: StringId,
) -> Option<StaticStrings> {
    if id == StringId::EMPTY {
        Some(StaticStrings::EmptyString)
    } else if id.index() < INTERN_STRING_ID_OFFSET {
        StaticStrings::from_repr(u16::try_from(id.index()).expect("ASCII ID fits u16"))
    } else if id.is_vendored() {
        match captured {
            Some(c) => c.get_str(id).static_value(),
            None => VendoredStore::get_str(id).static_value(),
        }
    } else {
        strings[session_string_slot(id)].static_tag
    }
}

/// Bitset of `sources::SOURCES` indices loaded in a session via `VendoredStore`.
/// Supports up to 128 vendored modules with zero heap allocation.
#[derive(Debug, Default)]
pub(crate) struct VendoredModuleSet([Cell<u64>; 2]);

impl VendoredModuleSet {
    pub(crate) const CAPACITY: usize = 128;

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.0[0].get() == 0 && self.0[1].get() == 0
    }

    #[inline]
    pub(crate) fn insert(&self, module_index: usize) {
        let word = module_index / 64;
        let bit = module_index % 64;
        self.0[word].set(self.0[word].get() | (1u64 << bit));
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> {
        let w0 = self.0[0].get();
        let w1 = self.0[1].get();
        (0..64)
            .filter(move |&b| (w0 & (1u64 << b)) != 0)
            .chain((0..64).filter(move |&b| (w1 & (1u64 << b)) != 0).map(|b| b + 64))
    }
}

impl Clone for VendoredModuleSet {
    fn clone(&self) -> Self {
        Self([Cell::new(self.0[0].get()), Cell::new(self.0[1].get())])
    }
}

/// Self-contained snapshot of only the vendored stdlib entries referenced by a dumped session.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CapturedVendored {
    /// Sorted by raw vendored `StringId` (`0x8000..=0xFFFE`).
    #[serde(rename = "S", default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) strings: Vec<(u16, InternedString)>,
    /// Sorted by vendored `BytesId` offset (bit 31 cleared).
    #[serde(rename = "B", default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) bytes: Vec<(u32, WithHash<Vec<u8>>)>,
    /// Sorted by vendored `LongIntId` offset (bit 31 cleared).
    #[serde(rename = "L", default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) long_ints: Vec<(u32, WithHash<BigInt>)>,
    /// Sorted by raw vendored `FunctionId` (`0x8000..=0xFFFF`).
    #[serde(rename = "F", default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) functions: Vec<(u16, Box<Function>)>,
    /// Sorted by vendored source offset (`filename_id - VENDORED_SOURCE_ID_BASE`).
    #[serde(rename = "R", default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) sources: Vec<(u32, FileSource)>,
}

impl CapturedVendored {
    fn get_str(&self, id: StringId) -> &InternedString {
        let key = u16::try_from(id.raw()).expect("vendored StringId fits u16");
        let idx = self
            .strings
            .binary_search_by_key(&key, |(k, _)| *k)
            .expect("missing captured vendored string");
        &self.strings[idx].1
    }

    fn get_bytes(&self, id: BytesId) -> &WithHash<Vec<u8>> {
        let key = u32::try_from(id.vendored_offset()).expect("vendored BytesId offset fits u32");
        let idx = self
            .bytes
            .binary_search_by_key(&key, |(k, _)| *k)
            .expect("missing captured vendored bytes");
        &self.bytes[idx].1
    }

    fn get_long_int(&self, id: LongIntId) -> &WithHash<BigInt> {
        let key = u32::try_from(id.vendored_offset()).expect("vendored LongIntId offset fits u32");
        let idx = self
            .long_ints
            .binary_search_by_key(&key, |(k, _)| *k)
            .expect("missing captured vendored long int");
        &self.long_ints[idx].1
    }

    fn get_function(&self, id: FunctionId) -> &Function {
        let key = u16::try_from(id.index()).expect("vendored FunctionId fits u16");
        let idx = self
            .functions
            .binary_search_by_key(&key, |(k, _)| *k)
            .expect("missing captured vendored function");
        &self.functions[idx].1
    }

    fn get_source(&self, offset: u32) -> Option<&FileSource> {
        let idx = self.sources.binary_search_by_key(&offset, |(k, _)| *k).ok()?;
        Some(&self.sources[idx].1)
    }
}

/// Committed strings, literals, functions and snippet sources.
/// Entries never move or disappear; existing sessions publish private compilation overlays on success.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(try_from = "InternsWire")]
pub(crate) struct Interns {
    strings: Entries<InternedString>,
    #[serde(skip)]
    string_access_caches: AccessCacheStore,
    bytes: Entries<WithHash<Vec<u8>>>,
    long_ints: Entries<WithHash<BigInt>>,
    /// Boxes keep a mostly empty storage page from reserving hundreds of function bodies.
    functions: Entries<Box<Function>>,
    /// Installed internal implementations by identity, ordered for stable dump bytes.
    frozen_functions: RefCell<BTreeMap<FrozenFunction, FunctionId>>,
    eval_sources: Entries<Arc<str>>,
    /// Sources of imported `.py` files, with the virtual paths tracebacks name.
    #[serde(default)]
    file_sources: Entries<FileSource>,
    /// Present only on sessions restored from a dump that imported vendored modules.
    /// Stored in `Arc` so `MontyRun::clone()` is O(1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    captured_vendored: Option<Arc<CapturedVendored>>,
    /// Bitset of `sources::SOURCES` indices loaded in this session via `VendoredStore`.
    #[serde(skip)]
    vendored_modules: VendoredModuleSet,
    #[serde(skip)]
    string_id_by_name: RefCell<AHashMap<Arc<str>, StringId>>,
    #[serde(skip)]
    static_string_ids: RefCell<AHashMap<StaticStrings, StringId>>,
    /// Prevents runtime insertion or a second compiler from consuming provisional IDs.
    #[serde(skip)]
    compiling: Cell<bool>,
    /// Committed `typing.get_type_hints()` snippets by mode and annotation text.
    #[serde(skip)]
    hint_snippets: RefCell<AHashMap<(SnippetNames, Arc<str>), FunctionId>>,
}

impl serde::Serialize for Interns {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct InternsRef<'a> {
            strings: &'a Entries<InternedString>,
            bytes: &'a Entries<WithHash<Vec<u8>>>,
            long_ints: &'a Entries<WithHash<BigInt>>,
            functions: &'a Entries<Box<Function>>,
            frozen_functions: &'a RefCell<BTreeMap<FrozenFunction, FunctionId>>,
            eval_sources: &'a Entries<Arc<str>>,
            file_sources: &'a Entries<FileSource>,
            #[serde(skip_serializing_if = "Option::is_none")]
            captured_vendored: Option<&'a CapturedVendored>,
        }

        let owned_capture = if self.captured_vendored.is_none() && !self.vendored_modules.is_empty() {
            Some(VendoredStore::capture_modules(&self.vendored_modules))
        } else {
            None
        };
        let captured_vendored = self.captured_vendored.as_deref().or(owned_capture.as_ref());

        InternsRef {
            strings: &self.strings,
            bytes: &self.bytes,
            long_ints: &self.long_ints,
            functions: &self.functions,
            frozen_functions: &self.frozen_functions,
            eval_sources: &self.eval_sources,
            file_sources: &self.file_sources,
            captured_vendored,
        }
        .serialize(serializer)
        // drop-lint: ignore drop std::option::Option<intern::CapturedVendored> -- Captured snapshot holds no session heap refs.
    }
}

impl Default for Interns {
    fn default() -> Self {
        Self::new("")
    }
}

/// Serialized tables without the derived lookup maps or compilation lock.
#[derive(serde::Deserialize)]
struct InternsWire {
    strings: Entries<InternedString>,
    bytes: Entries<WithHash<Vec<u8>>>,
    long_ints: Entries<WithHash<BigInt>>,
    functions: Entries<Box<Function>>,
    #[serde(default)]
    frozen_functions: RefCell<BTreeMap<FrozenFunction, FunctionId>>,
    eval_sources: Entries<Arc<str>>,
    #[serde(default)]
    file_sources: Entries<FileSource>,
    #[serde(default)]
    captured_vendored: Option<Arc<CapturedVendored>>,
}

impl TryFrom<InternsWire> for Interns {
    type Error = String;

    fn try_from(wire: InternsWire) -> Result<Self, Self::Error> {
        let strings = &wire.strings;
        let static_count = strings.iter().filter(|entry| entry.static_value().is_some()).count();
        let mut string_id_by_name = AHashMap::with_capacity(strings.len() - static_count);
        let mut static_string_ids = AHashMap::with_capacity(static_count);

        for (index, entry) in strings.iter().enumerate() {
            let text = entry.as_str();
            let invalid_entry = || format!("duplicate or reserved interned string {text:?}");
            if text.len() <= 1 {
                return Err(invalid_entry());
            }

            let id = next_string_id(index);
            // The decoded tag partitions the text, so duplicates hit the same map.
            let previous = match entry.static_value() {
                Some(value) => static_string_ids.insert(value, id),
                None => string_id_by_name.insert(Arc::clone(entry.owned_text()), id),
            };
            if previous.is_some() {
                return Err(invalid_entry());
            }
        }

        Ok(Self {
            strings: wire.strings,
            string_access_caches: AccessCacheStore::default(),
            bytes: wire.bytes,
            long_ints: wire.long_ints,
            functions: wire.functions,
            frozen_functions: wire.frozen_functions,
            eval_sources: wire.eval_sources,
            file_sources: wire.file_sources,
            captured_vendored: wire.captured_vendored,
            vendored_modules: VendoredModuleSet::default(),
            string_id_by_name: RefCell::new(string_id_by_name),
            static_string_ids: RefCell::new(static_string_ids),
            compiling: Cell::new(false),
            hint_snippets: RefCell::default(),
        })
    }
}

/// An imported module file: its virtual path and text, for tracebacks.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileSource {
    path: Arc<str>,
    source: Arc<str>,
}

impl FileSource {
    pub(crate) fn new(path: Arc<str>, source: Arc<str>) -> Self {
        Self { path, source }
    }
}

impl Interns {
    /// Moves session ownership without initializing another interner.
    pub(crate) fn take(&mut self) -> Self {
        mem::replace(self, Self::placeholder())
    }

    /// Empty replacement used while the executor owns the session's tables.
    fn placeholder() -> Self {
        Self {
            strings: Entries::default(),
            string_access_caches: AccessCacheStore::default(),
            bytes: Entries::default(),
            long_ints: Entries::default(),
            functions: Entries::default(),
            frozen_functions: RefCell::default(),
            eval_sources: Entries::default(),
            file_sources: Entries::default(),
            captured_vendored: None,
            vendored_modules: VendoredModuleSet::default(),
            string_id_by_name: RefCell::default(),
            static_string_ids: RefCell::default(),
            compiling: Cell::new(false),
            hint_snippets: RefCell::default(),
        }
    }

    /// Initializes the core static strings; other entries are appended on demand.
    pub fn new(code: &str) -> Self {
        let capacity = code.bytes().filter(|&b| b == b'"' || b == b'\'').count() >> 1;
        let interns = Self {
            strings: Entries::with_capacity(capacity + CORE_STATIC_STRINGS.len()),
            string_access_caches: AccessCacheStore::default(),
            bytes: Entries::default(),
            long_ints: Entries::default(),
            functions: Entries::default(),
            frozen_functions: RefCell::default(),
            eval_sources: Entries::default(),
            file_sources: Entries::default(),
            captured_vendored: None,
            vendored_modules: VendoredModuleSet::default(),
            string_id_by_name: RefCell::new(AHashMap::with_capacity(capacity)),
            static_string_ids: RefCell::new(AHashMap::with_capacity(CORE_STATIC_STRINGS.len())),
            compiling: Cell::new(false),
            hint_snippets: RefCell::default(),
        };
        for entry in CORE_ENTRIES.iter() {
            let value = entry.static_value().expect("core entries are static");
            let id = next_string_id(interns.strings.len());
            interns.strings.push(entry.clone());
            interns.static_string_ids.borrow_mut().insert(value, id);
        }
        interns
    }

    /// Interns runtime static text without invalidating existing string borrows.
    pub(crate) fn intern_static(&self, value: StaticStrings) -> StringId {
        assert!(!self.compiling.get(), "runtime interning during compilation");
        intern_static(&self.static_string_ids, &self.strings, value)
    }

    /// Interns a name only known at runtime, reusing its ID if already interned.
    ///
    /// For `from m import *` binding a module global slot, which code compiled
    /// later must find by this same ID. Existing string borrows stay valid.
    pub(crate) fn intern_runtime(&self, text: &str) -> StringId {
        assert!(!self.compiling.get(), "runtime interning during compilation");
        if let Some(id) = self.get_string_id_by_name(text) {
            id
        } else if let Ok(value) = text.parse::<StaticStrings>() {
            intern_static(&self.static_string_ids, &self.strings, value)
        } else {
            let id = next_string_id(self.strings.len());
            let text: Arc<str> = Arc::from(text);
            self.strings.push(InternedString::owned(Arc::clone(&text)));
            self.string_id_by_name.borrow_mut().insert(text, id);
            id
        }
    }

    /// Number of session-local interned strings (excluding reserved ASCII/empty).
    #[inline]
    pub(crate) fn strings_len(&self) -> usize {
        self.strings.len()
    }

    /// Number of session-local functions.
    #[inline]
    pub(crate) fn functions_len(&self) -> usize {
        self.functions.len()
    }

    /// Whether this session may load vendored stdlib modules from the shared `VendoredStore`.
    /// False for sessions restored from a dump with captured vendored entries, so new
    /// vendored imports compile into session-local IDs without colliding with `0x8000..`.
    #[inline]
    pub(crate) fn uses_shared_vendored(&self) -> bool {
        self.captured_vendored.is_none()
    }

    /// Records that `module_index` was loaded in this session via `VendoredStore`.
    #[inline]
    pub(crate) fn record_vendored_module(&self, module_index: usize) {
        self.vendored_modules.insert(module_index);
    }

    /// Compares two `StringId`s by value, handling mixed session/vendored pairs.
    #[inline]
    pub(crate) fn str_id_eq(&self, a: StringId, b: StringId) -> bool {
        if a == b {
            true
        } else {
            a.is_vendored() != b.is_vendored()
                && self.str_hash(a) == self.str_hash(b)
                && self.get_str(a) == self.get_str(b)
        }
    }

    /// Looks up a Python string; filename identities use `get_filename` instead.
    #[inline]
    pub fn get_str(&self, id: StringId) -> &str {
        get_str(&self.strings, self.captured_vendored.as_deref(), id)
    }

    /// Resolves a traceback filename: a snippet displays as `<string>`, an imported file as its path.
    pub(crate) fn get_filename(&self, id: StringId) -> &str {
        let idx = id.index();
        if idx >= FILE_SOURCE_ID_BASE {
            &self.file_sources[idx - FILE_SOURCE_ID_BASE].path
        } else if idx >= VENDORED_SOURCE_ID_BASE {
            let offset = idx - VENDORED_SOURCE_ID_BASE;
            match self.captured_vendored.as_deref() {
                Some(c) => {
                    &c.get_source(u32::try_from(offset).expect("vendored source offset fits u32"))
                        .expect("missing captured vendored source")
                        .path
                }
                None => VendoredStore::get_filename(offset),
            }
        } else if idx >= SOURCE_ID_BASE {
            assert!(
                idx - SOURCE_ID_BASE < self.eval_sources.len(),
                "invalid snippet source ID"
            );
            "<string>"
        } else {
            get_str(&self.strings, self.captured_vendored.as_deref(), id)
        }
    }

    /// Returns dispatch metadata independent of the executor-local ID.
    pub(crate) fn static_string(&self, id: StringId) -> Option<StaticStrings> {
        get_static_string(&self.strings, self.captured_vendored.as_deref(), id)
    }

    /// Borrows a committed bytes literal.
    #[inline]
    pub fn get_bytes(&self, id: BytesId) -> &[u8] {
        if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_bytes(id).value(),
                None => VendoredStore::get_bytes(id).value(),
            }
        } else {
            self.bytes[id.index()].value()
        }
    }

    /// Borrows a committed integer literal.
    #[inline]
    pub fn get_long_int(&self, id: LongIntId) -> &BigInt {
        if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_long_int(id).value(),
                None => VendoredStore::get_long_int(id).value(),
            }
        } else {
            self.long_ints[id.index()].value()
        }
    }

    /// Borrows a function; later compilation cannot invalidate this reference.
    #[inline]
    pub fn get_function(&self, id: FunctionId) -> &Function {
        if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_function(id),
                None => VendoredStore::get_function(id),
            }
        } else {
            &self.functions[id.index()]
        }
    }

    /// Looks up snippet source by its filename-only ID, never by the displayed text.
    pub(crate) fn eval_source(&self, filename: StringId) -> Option<&str> {
        let index = filename.index();
        (index < VENDORED_SOURCE_ID_BASE)
            .then(|| index.checked_sub(SOURCE_ID_BASE))
            .flatten()
            .and_then(|index| self.eval_sources.get(index))
            .map(AsRef::as_ref)
    }

    /// Every snippet source with its filename-only ID, for a dump upgrade that rewrites positions.
    pub(crate) fn eval_sources(&self) -> impl Iterator<Item = (StringId, &str)> {
        self.eval_sources.iter().enumerate().map(|(index, source)| {
            let id = StringId((SOURCE_ID_BASE + index).try_into().expect("source ID overflow"));
            (id, source.as_ref())
        })
    }

    /// Mutates every committed function. Only a dump upgrade may call this:
    /// a running session borrows function code from these entries.
    pub(crate) fn for_each_function_mut(&mut self, mut f: impl FnMut(&mut Function)) {
        self.functions.for_each_mut(|function| f(function));
    }

    /// Looks up an imported file's source by its filename-only ID.
    pub(crate) fn file_source(&self, filename: StringId) -> Option<&str> {
        let index = filename.index();
        if index >= FILE_SOURCE_ID_BASE {
            self.file_sources
                .get(index - FILE_SOURCE_ID_BASE)
                .map(|file| &*file.source)
        } else if index >= VENDORED_SOURCE_ID_BASE {
            let offset = index - VENDORED_SOURCE_ID_BASE;
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_source(u32::try_from(offset).ok()?).map(|file| &*file.source),
                None => VendoredStore::file_source(offset),
            }
        } else {
            None
        }
    }

    /// Compares character and byte lengths, using the cached count when available.
    #[inline]
    pub fn str_is_ascii(&self, id: StringId) -> bool {
        let text = self.get_str(id);
        self.known_str_char_len(id)
            .map_or_else(|| text.is_ascii(), |len| len == text.len())
    }

    /// Returns the Unicode code-point count when cached.
    #[inline]
    pub fn known_str_char_len(&self, id: StringId) -> Option<usize> {
        if id.index() < RESERVED_STRS.len() {
            Some(RESERVED_STRS[id.index()].len())
        } else if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_str(id).known_char_len(),
                None => VendoredStore::get_str(id).known_char_len(),
            }
        } else {
            self.strings[session_string_slot(id)].known_char_len()
        }
    }

    /// Returns a Unicode cursor cache when its optional allocation fits the resource budget.
    pub(crate) fn str_access_cache(&self, id: StringId, tracker: &ResourceTracker) -> Option<&AccessCache> {
        let index = id.index().checked_sub(INTERN_STRING_ID_OFFSET)?;
        if self.str_is_ascii(id) {
            return None;
        }
        self.string_access_caches.get(index, tracker)
    }

    /// Returns the same hash as an equal heap string.
    #[inline]
    pub fn str_hash(&self, id: StringId) -> HashValue {
        if id.index() < RESERVED_STRS.len() {
            RESERVED_STRING_HASHES.get_or_compute(id.index(), || hash_python_str(RESERVED_STRS[id.index()]))
        } else if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_str(id).hash(),
                None => VendoredStore::get_str(id).hash(),
            }
        } else {
            self.strings[session_string_slot(id)].hash()
        }
    }

    /// Returns the cached Python hash of a bytes literal.
    #[inline]
    pub fn bytes_hash(&self, id: BytesId) -> HashValue {
        if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_bytes(id).hash(),
                None => VendoredStore::get_bytes(id).hash(),
            }
        } else {
            self.bytes[id.index()].hash()
        }
    }

    /// Returns the cached Python hash of an integer literal.
    #[inline]
    pub fn long_int_hash(&self, id: LongIntId) -> HashValue {
        if id.is_vendored() {
            match self.captured_vendored.as_deref() {
                Some(c) => c.get_long_int(id).hash(),
                None => VendoredStore::get_long_int(id).hash(),
            }
        } else {
            self.long_ints[id.index()].hash()
        }
    }

    /// Returns the captured implementation if this session has already compiled it.
    pub(crate) fn frozen_function(&self, function: FrozenFunction) -> Option<FunctionId> {
        self.frozen_functions.borrow().get(&function).copied()
    }

    /// Records an admitted implementation after its compilation overlay is committed.
    pub(crate) fn set_frozen_function(&self, function: FrozenFunction, id: FunctionId) {
        self.frozen_functions.borrow_mut().insert(function, id);
    }

    /// The committed snippet that evaluates annotation `text` in mode `names`, if compiled before.
    pub(crate) fn hint_snippet(&self, names: SnippetNames, text: &Arc<str>) -> Option<FunctionId> {
        self.hint_snippets.borrow().get(&(names, Arc::clone(text))).copied()
    }

    /// Records a committed annotation snippet for [`Self::hint_snippet`].
    pub(crate) fn set_hint_snippet(&self, names: SnippetNames, text: Arc<str>, id: FunctionId) {
        self.hint_snippets.borrow_mut().insert((names, text), id);
    }

    /// Identifies implementation frames hidden from tracebacks and namespace introspection.
    pub(crate) fn is_internal_function(&self, id: FunctionId) -> bool {
        !id.is_vendored() && self.frozen_functions.borrow().values().any(|&function| function == id)
    }

    /// Finds canonical text already interned, excluding snippet filename IDs.
    pub fn get_string_id_by_name(&self, s: &str) -> Option<StringId> {
        get_string_id_by_name(&self.string_id_by_name.borrow(), &self.static_string_ids, s)
    }
}

#[cfg(test)]
#[path = "../tests/unit/string_metadata.rs"]
mod string_metadata_tests;

#[cfg(test)]
#[path = "../tests/unit/intern_access_cache.rs"]
mod cache_layout_tests;
