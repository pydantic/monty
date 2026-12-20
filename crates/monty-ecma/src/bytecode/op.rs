//! The JavaScript opcode set.
//!
//! Bytecode is a `Vec<u8>` of one-byte opcodes followed by their operands,
//! the layout Monty's Python VM uses: no suffix means no operand, `U8`/`I8`
//! one byte, `U16`/`I16` two bytes, and compound shapes are listed per opcode.
//! Jumps are relative `i16` offsets from the end of the instruction.

use strum::FromRepr;

/// Opcode discriminant; operands follow in the byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromRepr)]
#[repr(u8)]
pub(crate) enum Opcode {
    // === Stack ===
    /// Discard the top value.
    Pop = 0,
    /// Duplicate the top value.
    Dup = 1,
    /// Duplicate the top two values (`a b` → `a b a b`).
    Dup2 = 2,
    /// Swap the top two values.
    Swap = 3,
    /// Move the top value under the two below it (`a b c` → `c a b`).
    Rot3 = 4,
    /// Move the top value under the three below it (`a b c d` → `d a b c`).
    Rot4 = 5,

    // === Constants ===
    /// Push a constant. Operand: u16 constant index.
    LoadConst = 10,
    LoadUndefined = 11,
    LoadNull = 12,
    LoadTrue = 13,
    LoadFalse = 14,
    /// Push a small integer. Operand: i8.
    LoadInt = 15,
    /// Push the uninitialised marker, for a `let` without an initializer.
    LoadHole = 16,

    // === Locals and cells ===
    /// Push a local slot. Operand: u16 slot.
    LoadLocal = 20,
    /// Push a local slot, throwing `ReferenceError` on the TDZ hole.
    /// Operands: u16 slot, u16 name atom.
    LoadLocalChecked = 21,
    /// Pop into a local slot. Operand: u16 slot.
    StoreLocal = 22,
    /// Allocate a cell holding the hole into a slot. Operand: u16 slot.
    BuildCell = 23,
    /// Push a cell's contents. Operand: u16 slot.
    LoadCell = 24,
    /// Push a cell's contents, throwing `ReferenceError` on the hole.
    /// Operands: u16 slot, u16 name atom.
    LoadCellChecked = 25,
    /// Pop into a cell. Operand: u16 slot.
    StoreCell = 26,
    /// Replace a slot's cell with a fresh cell holding the same value, so
    /// closures created so far keep the old binding (`for (let …)`).
    /// Operand: u16 slot.
    CopyCell = 27,
    /// Throw `TypeError: Assignment to constant variable.` Operand: u16 name atom.
    ThrowConstAssign = 28,

    // === Globals and script scope ===
    /// Push a `globalThis` property, throwing `ReferenceError` when absent.
    /// Operand: u16 name atom.
    LoadGlobal = 30,
    /// Push a `globalThis` property, or `undefined` when absent (`typeof x`).
    /// Operand: u16 name atom.
    LoadGlobalOrUndefined = 31,
    /// Pop into a `globalThis` property that must exist (strict assignment).
    /// Operand: u16 name atom.
    StoreGlobal = 32,
    /// Pop into a `globalThis` property, creating it (`var` / function
    /// declarations at the top level). Operand: u16 name atom.
    DefineGlobal = 33,
    /// Push a script-scope binding, throwing on the hole. Operands: u16 index, u16 name atom.
    LoadScript = 34,
    /// Pop into a script-scope binding. Operand: u16 index.
    StoreScript = 35,

    // === Operators ===
    Add = 40,
    Sub = 41,
    Mul = 42,
    Div = 43,
    Mod = 44,
    Exp = 45,
    BitAnd = 46,
    BitOr = 47,
    BitXor = 48,
    Shl = 49,
    Shr = 50,
    UShr = 51,
    /// Unary `-`.
    Neg = 52,
    /// Unary `+` (`ToNumber`).
    Plus = 53,
    /// Logical `!`.
    Not = 54,
    /// Bitwise `~`.
    BitNot = 55,
    TypeOf = 56,
    /// `++`/`--` on the top value: `ToNumeric` then add the i8 operand.
    IncDec = 57,
    Eq = 60,
    Ne = 61,
    StrictEq = 62,
    StrictNe = 63,
    Lt = 64,
    Le = 65,
    Gt = 66,
    Ge = 67,
    InstanceOf = 68,
    In = 69,

    // === Jumps (operand: i16 relative offset) ===
    Jump = 70,
    /// Pop and jump when falsy.
    JumpIfFalse = 71,
    /// Pop and jump when truthy.
    JumpIfTrue = 72,
    /// Peek: jump when truthy, else pop (`||`).
    JumpIfTrueKeep = 73,
    /// Peek: jump when falsy, else pop (`&&`).
    JumpIfFalseKeep = 74,
    /// Peek: jump when not nullish, else pop (`??`).
    JumpIfNotNullishKeep = 75,
    /// Peek: jump when nullish (optional chaining short-circuit; the value stays).
    JumpIfNullishKeep = 76,
    /// Peek: jump when `undefined` (default parameters / destructuring defaults).
    JumpIfUndefinedKeep = 77,

    // === Properties ===
    /// `obj` → `value`. Operand: u16 name atom.
    GetProp = 80,
    /// `obj` → `obj value`, for method calls. Operand: u16 name atom.
    GetPropKeep = 81,
    /// `obj value` → `value`. Operand: u16 name atom.
    SetProp = 82,
    /// `obj key` → `value`.
    GetElem = 83,
    /// `obj key` → `obj key value`, for `obj[k]++` and compound assignment.
    GetElemKeep = 84,
    /// `obj key value` → `value`.
    SetElem = 85,
    /// `obj` → `bool`. Operand: u16 name atom.
    DeleteProp = 86,
    /// `obj key` → `bool`.
    DeleteElem = 87,
    /// Define an own data property on a literal: `obj value` → `obj`. Operand: u16 name atom.
    DefineOwn = 88,
    /// `obj key value` → `obj`.
    DefineOwnElem = 89,
    /// Define a getter or setter: `obj key fn` → `obj`. Operand: u8 flags
    /// (bit 0: setter, bit 1: non-enumerable, as class accessors are).
    DefineAccessor = 90,
    /// Copy own enumerable properties: `obj source` → `obj` (`{...x}`).
    CopyDataProperties = 91,
    /// Define `__proto__: v` in a literal: `obj proto` → `obj`.
    SetPrototype = 92,
    /// Define a non-enumerable method (class bodies): `obj fn` → `obj`. Operand: u16 name atom.
    DefineMethod = 93,
    /// `obj key fn` → `obj`.
    DefineMethodElem = 94,
    /// Record a class's instance field initializer: `class fn` → `class`.
    SetFieldInitializer = 95,
    /// Push `Object.getPrototypeOf(home object)` for `super.x`.
    LoadSuperBase = 96,

    // === Objects, arrays, functions ===
    /// Push a new empty object with `Object.prototype`.
    NewObject = 100,
    /// Push a new array of the top u16 values (in push order). Operand: u16 count.
    NewArray = 101,
    /// `arr value` → `arr`, appending.
    ArrayPush = 102,
    /// `arr` → `arr`, appending a hole.
    ArrayPushHole = 103,
    /// `arr iterable` → `arr`, appending every element (`[...x]`).
    ArraySpread = 104,
    /// Push a closure of a compiled function. Operand: u16 function id.
    MakeClosure = 105,
    /// Push a closure whose `home_object` is the object under it: `obj` → `obj fn`.
    /// Operand: u16 function id.
    MakeMethod = 106,
    /// Push `this` (the frame's receiver slot). Operand: u16 slot.
    LoadThis = 107,
    /// Build a template string from the top u8 values with `ToString`. Operand: u8 count.
    TemplateConcat = 108,
    /// Build a class: `parent ctor_fn` → `class`, where `parent` is the hole
    /// for a class without `extends`.
    MakeClass = 109,

    // === Calls ===
    /// `callee this arg…` → `result`. Operand: u8 argument count.
    Call = 110,
    /// `callee this args_array` → `result` (a call with spread).
    CallSpread = 111,
    /// `callee arg…` → `result`. Operand: u8 argument count.
    New = 112,
    /// `callee args_array` → `result`.
    NewSpread = 113,
    /// Return the top value.
    Return = 114,
    /// Return `undefined`.
    ReturnUndefined = 115,
    /// `this` of a `super(...)` call in a derived constructor: `args…` → `this`. Operand: u8 argument count.
    SuperCall = 116,
    /// `super(...args)`: `args_array` → `this`.
    SuperCallSpread = 117,

    // === Exceptions ===
    /// Throw the top value.
    Throw = 120,
    /// Throw a builtin error. Operands: u8 error kind, u16 message atom.
    ThrowError = 121,
    /// Push the caught exception (handler entry).
    PushException = 122,
    /// Rethrow the exception a `finally` block saved.
    Rethrow = 123,

    // === Iteration ===
    /// `iterable` → `iterator`: `GetIterator` through `Symbol.iterator`.
    /// Operand: u16 atom naming the iterable in the error (empty: describe the value).
    GetIterator = 130,
    /// `iterator` → `iterator value`, or jump when done (popping the iterator). Operand: i16 offset.
    IteratorNext = 131,
    /// `iterator` → (nothing): calls `return` if present.
    IteratorClose = 132,
    /// `obj` → `keys_iterator` for `for…in`.
    ForInStart = 133,
    /// Destructuring: `iterator` → `iterator value`, `undefined` once the
    /// iterator is done (which also replaces it with `undefined`, so the
    /// final `IteratorClose` knows not to call `return`).
    IteratorStep = 134,
    /// Destructuring rest: `iterator` → `undefined array` of the remaining values.
    IteratorRest = 135,

    // === Misc ===
    /// `value` → `string`.
    ToString = 140,
    /// `value` → `property key` (`ToPropertyKey`, for computed members).
    ToPropertyKey = 141,
    /// No-op (`debugger`).
    Nop = 142,
    /// Create the `arguments` object into a slot. Operand: u16 slot.
    CreateArguments = 143,
    /// `value` → `value`: throw `TypeError` when nullish (destructuring `null`).
    /// Operand: u16 atom of the first property destructured (empty: none).
    RequireObjectCoercible = 144,
    /// Push a new `RegExp` object for a literal. Operands: u16 pattern atom, u16 flags atom.
    MakeRegExp = 145,
    /// Push a global for a call: the property when `globalThis` has it, else
    /// a host function of that name (`FunctionCall` when called). Operand: u16 atom.
    LoadGlobalCallable = 146,
    /// Push a global for `typeof`: asks the host for an unknown name and
    /// pushes `undefined` when it has none. Operand: u16 atom.
    LoadGlobalTypeof = 147,
    /// Pushes a realm intrinsic (`realm::Intrinsic` operand): the `jsx`
    /// function or `Fragment`, which JSX lowers to and no binding can shadow.
    LoadIntrinsic = 148,
    /// A JSX element: pops the type, the props and `operand` children. A
    /// function type is called from bytecode with its props (so a host call
    /// inside a component can suspend); anything else goes to the `jsx` native.
    JsxElement = 149,

    // === Generators ===
    /// End of a generator's prologue: suspend the frame into a new generator
    /// object, which the call returns. On resume: `` → `sent mode`.
    InitialYield = 150,
    /// `value` → (suspended) → `sent mode`. Operand: u8: 0 wraps `value` in an
    /// iterator result, 1 hands it to the caller as is (`yield*`), 2 is
    /// `await` (the frame resumes when the value settles).
    Yield = 151,
    /// `value mode` → `value`: jump when the generator was resumed with
    /// `next`, fall through for `return` (the return path follows), throw
    /// `value` for `throw`.
    ResumeGenerator = 152,
    /// One `yield*` step: `iter sent mode` → `iter result` (fall through to
    /// yield `result` as is), or `value mode` with a jump once the inner
    /// iterator is done.
    DelegateStep = 153,

    // === Modules ===
    /// Push the namespace of the module a specifier names, reading and
    /// running the module first if it is new. Operand: u16 specifier constant.
    ImportModule = 160,
    /// Pop a namespace and push one of its exports. Operand: u16 export name atom.
    ImportGet = 161,
    /// Throw `SyntaxError` unless the namespace on top exports a name.
    /// Operands: u16 export name atom, u16 specifier constant.
    ImportCheck = 162,
    /// Export a cell slot of the module body under a name.
    /// Operands: u16 slot, u16 export name atom.
    ExportCell = 163,
    /// Pop a value into the module's own cell for an export name (`export default`).
    /// Operand: u16 export name atom.
    ExportValue = 164,
    /// Pop a namespace and re-export one of its names.
    /// Operands: u16 name in that module, u16 export name atom.
    ExportFrom = 165,
    /// Pop a namespace and re-export all its names (`export * from`).
    ExportStar = 166,
    /// `import(specifier)`: pop the specifier and push a promise of the
    /// module's namespace, reading and running the module if it is new.
    ImportDynamic = 167,
    /// Push a fresh private name for a class body. Operand: u16 name atom (`#x`).
    PrivateName = 168,
    /// A `super` property with the current `this` as receiver: `base key this`
    /// (plus the value for a write). Operand: u8 [`super_prop`] flags.
    SuperProp = 169,
}

/// [`Opcode::SuperProp`] flags: a plain read pops `base key this` and pushes the value.
pub(crate) mod super_prop {
    /// Read, keeping `base key this` under the value (compound assignment).
    pub const KEEP: u8 = 1;
    /// Write: `base key this value` → `value`.
    pub const SET: u8 = 2;
    /// With `SET`: `base key this result value` → `result` (postfix update).
    pub const UNDER: u8 = 4;
    /// `delete super.x`: throws a `ReferenceError`.
    pub const DELETE: u8 = 8;
}

impl Opcode {
    /// Decodes an opcode byte through a table built at compile time, which the
    /// dispatch loop reads faster than `from_repr`'s `match`.
    #[inline]
    pub fn decode(byte: u8) -> Option<Self> {
        DECODE[usize::from(byte)]
    }
}

/// Every byte's opcode, `None` for bytes that name none.
static DECODE: [Option<Opcode>; 256] = {
    let mut table = [None; 256];
    let mut byte = 0;
    while byte < 256 {
        #[expect(clippy::cast_possible_truncation, reason = "byte is below 256")]
        let opcode = Opcode::from_repr(byte as u8);
        table[byte] = opcode;
        byte += 1;
    }
    table
};

/// How many operand bytes follow an opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperandShape {
    None,
    U8,
    I8,
    U16,
    I16,
    U16U16,
    U8U16,
}

impl Opcode {
    /// The operand layout of this opcode.
    pub fn operand_shape(self) -> OperandShape {
        match self {
            Self::Pop
            | Self::Dup
            | Self::Dup2
            | Self::Swap
            | Self::Rot3
            | Self::Rot4
            | Self::LoadUndefined
            | Self::LoadNull
            | Self::LoadTrue
            | Self::LoadFalse
            | Self::LoadHole
            | Self::Add
            | Self::Sub
            | Self::Mul
            | Self::Div
            | Self::Mod
            | Self::Exp
            | Self::BitAnd
            | Self::BitOr
            | Self::BitXor
            | Self::Shl
            | Self::Shr
            | Self::UShr
            | Self::Neg
            | Self::Plus
            | Self::Not
            | Self::BitNot
            | Self::TypeOf
            | Self::Eq
            | Self::Ne
            | Self::StrictEq
            | Self::StrictNe
            | Self::Lt
            | Self::Le
            | Self::Gt
            | Self::Ge
            | Self::InstanceOf
            | Self::In
            | Self::GetElem
            | Self::GetElemKeep
            | Self::SetElem
            | Self::DeleteElem
            | Self::DefineOwnElem
            | Self::CopyDataProperties
            | Self::SetPrototype
            | Self::DefineMethodElem
            | Self::SetFieldInitializer
            | Self::LoadSuperBase
            | Self::MakeClass
            | Self::SuperCallSpread
            | Self::NewObject
            | Self::ArrayPush
            | Self::ArrayPushHole
            | Self::ArraySpread
            | Self::CallSpread
            | Self::NewSpread
            | Self::Return
            | Self::ReturnUndefined
            | Self::Throw
            | Self::PushException
            | Self::Rethrow
            | Self::IteratorClose
            | Self::IteratorStep
            | Self::IteratorRest
            | Self::ForInStart
            | Self::ToString
            | Self::ToPropertyKey
            | Self::InitialYield
            | Self::ExportStar
            | Self::ImportDynamic
            | Self::Nop => OperandShape::None,
            Self::LoadInt | Self::IncDec => OperandShape::I8,
            Self::DefineAccessor | Self::TemplateConcat | Self::Call | Self::New | Self::Yield => OperandShape::U8,
            Self::LoadIntrinsic | Self::JsxElement => OperandShape::U8,
            Self::SuperCall | Self::SuperProp => OperandShape::U8,
            Self::LoadConst
            | Self::LoadLocal
            | Self::StoreLocal
            | Self::BuildCell
            | Self::LoadCell
            | Self::StoreCell
            | Self::CopyCell
            | Self::ThrowConstAssign
            | Self::LoadGlobal
            | Self::LoadGlobalOrUndefined
            | Self::StoreGlobal
            | Self::DefineGlobal
            | Self::StoreScript
            | Self::GetProp
            | Self::GetPropKeep
            | Self::SetProp
            | Self::DeleteProp
            | Self::DefineOwn
            | Self::DefineMethod
            | Self::NewArray
            | Self::MakeClosure
            | Self::MakeMethod
            | Self::LoadThis
            | Self::CreateArguments
            | Self::GetIterator
            | Self::LoadGlobalCallable
            | Self::LoadGlobalTypeof
            | Self::RequireObjectCoercible
            | Self::ImportModule
            | Self::ImportGet
            | Self::PrivateName
            | Self::ExportValue => OperandShape::U16,
            Self::Jump
            | Self::JumpIfFalse
            | Self::JumpIfTrue
            | Self::JumpIfTrueKeep
            | Self::JumpIfFalseKeep
            | Self::JumpIfNotNullishKeep
            | Self::JumpIfNullishKeep
            | Self::JumpIfUndefinedKeep
            | Self::IteratorNext
            | Self::ResumeGenerator
            | Self::DelegateStep => OperandShape::I16,
            Self::LoadLocalChecked
            | Self::LoadCellChecked
            | Self::LoadScript
            | Self::MakeRegExp
            | Self::ImportCheck
            | Self::ExportCell
            | Self::ExportFrom => OperandShape::U16U16,
            Self::ThrowError => OperandShape::U8U16,
        }
    }

    /// Whether the opcode is a relative jump whose operand needs patching.
    pub fn is_jump(self) -> bool {
        self.operand_shape() == OperandShape::I16
    }
}
