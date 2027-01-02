//! The realm image (DESIGN.md §6.4): every intrinsic object is a static block
//! in the data segment, laid out by the compiler from ONE registry of
//! `(intrinsic, key, attrs, value)` entries, so every intrinsic address is a
//! compile-time constant and costs nothing at startup.
//!
//! The image holds, per [`Intrinsic`] in [`intrinsics`] order, its
//! object-family block (a `TYPE_FUNCTION` block for a callable intrinsic)
//! directly followed by a full `TYPE_PROPS` table of its registry entries, and
//! then one static `TYPE_FUNCTION` block per builtin method ([`Value::Method`]):
//! `LAZY`, no properties, `proto = %Function.prototype%`, `env = undefined`,
//! and the funcref-table slot of its uniform-ABI wasm body
//! ([`super::builtins`]), and finally one static `TYPE_ACCESSOR` block per
//! [`Value::Accessor`] entry, holding its getter/setter method blocks, and
//! last one static `TYPE_SYMBOL` block per [`WellKnown`] symbol. A static
//! table that a user mutation overflows is rebuilt on the heap by `__define`
//! like any other.

#[allow(clippy::wildcard_imports)]
use super::*;

use std::cell::Cell;
use std::sync::OnceLock;

thread_local! {
    /// Whether the module being emitted can reach explicit resource
    /// management ([`Helpers::disposal`](super::Helpers), DESIGN.md
    /// §7.10.5). `true` outside [`DisposalScope`], the sound default (the
    /// full image).
    static DISPOSAL: Cell<bool> = const { Cell::new(true) };
}

/// Publishes the disposal gate to [`registry`] and [`intrinsics`] for the
/// emission of one module: while it is closed the image carries no
/// [`Intrinsic::is_disposal`] object, nor the entries on or naming one
/// (and so no method or accessor block of theirs, nor their key strings).
/// Dropping it restores the gate it replaced, so scopes nest (a test that
/// lays a module out under the program's scope around `emit`, whose own
/// scope must not reopen the gate on its way out).
pub(super) struct DisposalScope {
    previous: bool,
}

impl DisposalScope {
    /// Enter the emission of a module whose disposal gate is `open`.
    pub(super) fn enter(open: bool) -> Self {
        Self {
            previous: DISPOSAL.replace(open),
        }
    }

    /// Enter the scope [`emit`](super::emit) enters for `program`, for a
    /// test that lays out its strings, realm or function sections outside
    /// `emit` and must see the same layout.
    #[cfg(test)]
    pub(super) fn of(program: &IrProgram) -> Self {
        Self::enter(program_has_disposal(program))
    }
}

impl Drop for DisposalScope {
    fn drop(&mut self) {
        DISPOSAL.set(self.previous);
    }
}

/// An intrinsic object of the realm image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Intrinsic {
    /// `%Object.prototype%` (`proto` `null`).
    ObjectPrototype,
    /// `%Function.prototype%`: itself a function (it accepts any arguments
    /// and returns `undefined`).
    FunctionPrototype,
    /// `%<Kind>.prototype%` of a builtin error kind.
    ErrorPrototype(ErrorKind),
    /// The global object (`class GLOBAL`).
    Global,
    /// The `Math` namespace object.
    Math,
    /// The `JSON` namespace object.
    Json,
    /// The `console` namespace object.
    Console,
    /// A builtin constructor function.
    Ctor(BuiltinCtor),
    /// `%<Ctor>.prototype%` of a constructor without a dedicated variant
    /// (`Array`, `String`, `Number`, `Boolean`, `Map`, `Set`, `Promise`,
    /// `Date`, `Symbol`): `constructor` and the prototype methods.
    Prototype(BuiltinCtor),
    /// `%IteratorPrototype%`: `[@@iterator]() { return this }`; the `proto`
    /// of every iterator prototype and of `%GeneratorPrototype%`.
    IteratorPrototype,
    /// `%ArrayIteratorPrototype%` / `%StringIteratorPrototype%` /
    /// `%MapIteratorPrototype%` / `%SetIteratorPrototype%`: the `next` of the
    /// family's `CLASS_ITERATOR` objects.
    IterPrototype(IterFamily),
    /// `%AsyncIteratorPrototype%`: `[@@asyncIterator]() { return this }`;
    /// `%AsyncGeneratorPrototype%`'s `proto`.
    AsyncIteratorPrototype,
    /// `%AsyncFromSyncIteratorPrototype%` (DESIGN.md §7.8):
    /// the promise-returning `next`, `return`, `throw` of the
    /// `CreateAsyncFromSyncIterator` objects; not reachable from the global
    /// object.
    AsyncFromSyncIteratorPrototype,
    /// `%GeneratorPrototype%`: `next`, `return`, `throw`; every generator
    /// object's `proto`.
    GeneratorPrototype,
    /// `%AsyncGeneratorPrototype%`: the promise-returning `next`, `return`,
    /// `throw` of every async generator object.
    AsyncGeneratorPrototype,
    /// The hidden `Symbol.for` registry (`proto` `null`, unreachable from
    /// the global object): its table maps interned key strings to the
    /// registered symbols.
    SymbolRegistry,
    /// `Array.prototype[@@unscopables]`: a `null`-prototype object whose
    /// own data properties (each `true`) name the methods `with` skips.
    ArrayUnscopables,
    /// `%WrapForValidIteratorPrototype%`: the `next` / `return` of the
    /// wrappers `Iterator.from` creates (DESIGN.md §7.9).
    WrapForValidIteratorPrototype,
    /// `%IteratorHelperPrototype%`: the `next` / `return` of the helper
    /// objects the lazy `Iterator.prototype` methods create (DESIGN.md §7.9).
    IteratorHelperPrototype,
    /// `%OutOfMemoryError%` (design/runtime-memory.md §5.8): the one
    /// preallocated `RangeError` every out-of-memory condition throws, a
    /// `CLASS_ERROR` object with the own non-enumerable `message` and
    /// `stack`; not reachable from the global object.
    OutOfMemoryError,
    /// `%BigInt.prototype%` (DESIGN.md §6.10.7): the `proto` of a `BigInt`
    /// receiver and of its `CLASS_BIGINT` wrapper, an ordinary object holding
    /// `constructor`, the [`BigIntOp`] methods and `[@@toStringTag]`.
    BigIntPrototype,
    /// `%Proxy%` (DESIGN.md §6.11): a constructor without `prototype`, its
    /// one static `revocable`.
    Proxy,
    /// `%Reflect%` (DESIGN.md §6.11): an ordinary namespace object holding
    /// the thirteen `Reflect` functions and `@@toStringTag` `"Reflect"`.
    Reflect,
    /// `%RegExp%` (design/regexp.md §6.1): the constructor (`length` 2), its
    /// `prototype`, `escape` and `get [@@species]`.
    RegExp,
    /// `%RegExp.prototype%` (design/regexp.md §6.1): an ordinary object, not
    /// a `RegExp` instance, holding `constructor`, `exec`, `test`,
    /// `toString`, `[@@match]`, `[@@matchAll]`, `[@@search]` and the
    /// `flags` / `source` / flag getters.
    RegExpPrototype,
    /// `%RegExpStringIteratorPrototype%` (design/regexp.md §6.1, §6.5): the
    /// `next` and `@@toStringTag` `"RegExp String Iterator"` of the
    /// `CLASS_ITERATOR` kind-22 objects `[@@matchAll]` creates; not
    /// reachable from the global object.
    RegExpStringIteratorPrototype,
    /// `%DisposableStack%` (`false`) / `%AsyncDisposableStack%` (`true`)
    /// (DESIGN.md §7.10.4): the constructor (`length` 0) and its
    /// `prototype`.
    DisposableStack(bool),
    /// `%DisposableStack.prototype%` (`false`) /
    /// `%AsyncDisposableStack.prototype%` (`true`): an ordinary object
    /// holding the stack methods, `get disposed`, the dispose alias and
    /// `@@toStringTag`.
    DisposableStackPrototype(bool),
}

/// A builtin iterator family: the receivers of one iterator prototype's
/// `next` (DESIGN.md §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum IterFamily {
    Array,
    String,
    Map,
    Set,
}

impl IterFamily {
    /// Every family, in image order.
    pub(super) const ALL: [IterFamily; 4] = [Self::Array, Self::String, Self::Map, Self::Set];
}

/// What an Array, Map or Set iterator yields per step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum IterKind {
    Keys,
    Values,
    Entries,
}

impl IterKind {
    /// The creating method's name.
    fn name(self) -> &'static str {
        match self {
            Self::Keys => "keys",
            Self::Values => "values",
            Self::Entries => "entries",
        }
    }
}

/// The constructors whose prototype is an [`Intrinsic::Prototype`].
const PLAIN_PROTOTYPES: [BuiltinCtor; 13] = [
    BuiltinCtor::Array,
    BuiltinCtor::String,
    BuiltinCtor::Number,
    BuiltinCtor::Boolean,
    BuiltinCtor::Map,
    BuiltinCtor::Set,
    BuiltinCtor::Promise,
    BuiltinCtor::Date,
    BuiltinCtor::Symbol,
    BuiltinCtor::WeakMap,
    BuiltinCtor::WeakSet,
    BuiltinCtor::WeakRef,
    BuiltinCtor::FinalizationRegistry,
];

/// A well-known symbol (DESIGN.md §6.4): a static
/// `TYPE_SYMBOL` block of the image whose description is
/// `"Symbol.<name>"`, the value of the non-writable, non-configurable
/// `Symbol.<name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WellKnown {
    AsyncIterator,
    HasInstance,
    IsConcatSpreadable,
    Iterator,
    Match,
    MatchAll,
    Replace,
    Search,
    Species,
    Split,
    ToPrimitive,
    ToStringTag,
    Unscopables,
    Dispose,
    AsyncDispose,
}

impl WellKnown {
    /// Every well-known symbol, in image order.
    const ALL: [WellKnown; 15] = [
        Self::AsyncIterator,
        Self::HasInstance,
        Self::IsConcatSpreadable,
        Self::Iterator,
        Self::Match,
        Self::MatchAll,
        Self::Replace,
        Self::Search,
        Self::Species,
        Self::Split,
        Self::ToPrimitive,
        Self::ToStringTag,
        Self::Unscopables,
        Self::Dispose,
        Self::AsyncDispose,
    ];

    /// The `Symbol` static's key.
    fn name(self) -> &'static str {
        match self {
            Self::AsyncIterator => "asyncIterator",
            Self::HasInstance => "hasInstance",
            Self::IsConcatSpreadable => "isConcatSpreadable",
            Self::Iterator => "iterator",
            Self::Match => "match",
            Self::MatchAll => "matchAll",
            Self::Replace => "replace",
            Self::Search => "search",
            Self::Species => "species",
            Self::Split => "split",
            Self::ToPrimitive => "toPrimitive",
            Self::ToStringTag => "toStringTag",
            Self::Unscopables => "unscopables",
            Self::Dispose => "dispose",
            Self::AsyncDispose => "asyncDispose",
        }
    }

    /// The symbol's `description`.
    fn description(self) -> &'static str {
        match self {
            Self::AsyncIterator => "Symbol.asyncIterator",
            Self::HasInstance => "Symbol.hasInstance",
            Self::IsConcatSpreadable => "Symbol.isConcatSpreadable",
            Self::Iterator => "Symbol.iterator",
            Self::Match => "Symbol.match",
            Self::MatchAll => "Symbol.matchAll",
            Self::Replace => "Symbol.replace",
            Self::Search => "Symbol.search",
            Self::Species => "Symbol.species",
            Self::Split => "Symbol.split",
            Self::ToPrimitive => "Symbol.toPrimitive",
            Self::ToStringTag => "Symbol.toStringTag",
            Self::Unscopables => "Symbol.unscopables",
            Self::Dispose => "Symbol.dispose",
            Self::AsyncDispose => "Symbol.asyncDispose",
        }
    }

    /// The symbol's position in [`Self::ALL`].
    fn index(self) -> u32 {
        (0u32..)
            .zip(Self::ALL)
            .find_map(|(index, w)| (w == self).then_some(index))
            .unwrap_or(0)
    }
}

/// The `prototype` intrinsic of `ctor`.
pub(super) fn prototype_of(ctor: BuiltinCtor) -> Intrinsic {
    match ctor {
        BuiltinCtor::Object => Intrinsic::ObjectPrototype,
        BuiltinCtor::Function => Intrinsic::FunctionPrototype,
        BuiltinCtor::Error(kind) => Intrinsic::ErrorPrototype(kind),
        BuiltinCtor::Iterator => Intrinsic::IteratorPrototype,
        BuiltinCtor::BigInt => Intrinsic::BigIntPrototype,
        _ => Intrinsic::Prototype(ctor),
    }
}

impl From<GlobalIntrinsic> for Intrinsic {
    fn from(global: GlobalIntrinsic) -> Self {
        match global {
            GlobalIntrinsic::Global => Self::Global,
            GlobalIntrinsic::Math => Self::Math,
            GlobalIntrinsic::Json => Self::Json,
            GlobalIntrinsic::Console => Self::Console,
            GlobalIntrinsic::Ctor(ctor) => Self::Ctor(ctor),
        }
    }
}

impl Intrinsic {
    /// The intrinsic's `proto` (`None` = `null`).
    pub(super) fn proto(self) -> Option<Intrinsic> {
        match self {
            Self::ObjectPrototype | Self::SymbolRegistry | Self::ArrayUnscopables => None,
            // The concrete typed-array prototypes inherit from
            // `%TypedArray.prototype%` (DESIGN.md §7.9).
            Self::Prototype(BuiltinCtor::Typed(_)) => {
                Some(Self::Prototype(BuiltinCtor::TypedArray))
            }
            Self::FunctionPrototype
            | Self::ErrorPrototype(ErrorKind::Error)
            | Self::Global
            | Self::Math
            | Self::Json
            | Self::Console
            | Self::Prototype(_)
            | Self::IteratorPrototype
            | Self::AsyncIteratorPrototype
            | Self::BigIntPrototype
            | Self::Reflect
            | Self::RegExpPrototype
            | Self::DisposableStackPrototype(_) => Some(Self::ObjectPrototype),
            Self::IterPrototype(_)
            | Self::GeneratorPrototype
            | Self::WrapForValidIteratorPrototype
            | Self::IteratorHelperPrototype
            | Self::RegExpStringIteratorPrototype => Some(Self::IteratorPrototype),
            Self::AsyncGeneratorPrototype | Self::AsyncFromSyncIteratorPrototype => {
                Some(Self::AsyncIteratorPrototype)
            }
            Self::ErrorPrototype(_) => Some(Self::ErrorPrototype(ErrorKind::Error)),
            Self::OutOfMemoryError => Some(Self::ErrorPrototype(ErrorKind::RangeError)),
            // The native error constructors inherit from `Error`.
            Self::Ctor(BuiltinCtor::Error(kind)) if kind != ErrorKind::Error => {
                Some(Self::Ctor(BuiltinCtor::Error(ErrorKind::Error)))
            }
            // The concrete typed-array constructors inherit from
            // `%TypedArray%` (DESIGN.md §7.9).
            Self::Ctor(BuiltinCtor::Typed(_)) => Some(Self::Ctor(BuiltinCtor::TypedArray)),
            Self::Ctor(_) | Self::Proxy | Self::RegExp | Self::DisposableStack(_) => {
                Some(Self::FunctionPrototype)
            }
        }
    }

    /// The builtin body a callable intrinsic runs, or `None` for an ordinary
    /// object.
    pub(super) fn call(self) -> Option<Builtin> {
        match self {
            Self::FunctionPrototype => Some(Builtin::FunctionPrototype),
            Self::Ctor(ctor) => Some(Builtin::Ctor(ctor)),
            Self::Proxy => Some(Builtin::Proxy(ProxyOp::Ctor)),
            Self::RegExp => Some(Builtin::RegExp(RegExpOp::Ctor)),
            Self::DisposableStack(is_async) => Some(stack_builtin(is_async, StackOp::Ctor)),
            _ => None,
        }
    }

    /// The header `flags` of a callable intrinsic: a constructor is
    /// `CONSTRUCTOR`, and `SELF_ALLOC` when it allocates its own kind of
    /// object from `new.target` (DESIGN.md §7.6, §7.7; the wrapper
    /// constructors too, so the construct site does not read
    /// `new.target.prototype` a second time, DESIGN.md §6.11).
    fn flags(self) -> u8 {
        match self {
            Self::Ctor(
                BuiltinCtor::Array
                | BuiltinCtor::String
                | BuiltinCtor::Number
                | BuiltinCtor::Boolean
                | BuiltinCtor::Error(_)
                | BuiltinCtor::Map
                | BuiltinCtor::Set
                | BuiltinCtor::Promise
                | BuiltinCtor::Date
                | BuiltinCtor::WeakMap
                | BuiltinCtor::WeakSet
                | BuiltinCtor::WeakRef
                | BuiltinCtor::FinalizationRegistry
                | BuiltinCtor::ArrayBuffer
                | BuiltinCtor::DataView
                | BuiltinCtor::TypedArray
                | BuiltinCtor::Typed(_),
            )
            | Self::Proxy
            | Self::RegExp
            | Self::DisposableStack(_) => abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_SELF_ALLOC,
            Self::Ctor(_) => abi::FUNC_FLAG_CONSTRUCTOR,
            _ => 0,
        }
    }

    /// The dirty-bit index of a watched intrinsic (DESIGN.md §6.4), or `None`.
    pub(super) fn watch_bit(self) -> Option<u8> {
        Some(match self {
            Self::ObjectPrototype => 0,
            Self::Prototype(BuiltinCtor::Array) => 1,
            Self::Prototype(BuiltinCtor::String) => 2,
            Self::Prototype(BuiltinCtor::Number) => 3,
            Self::Prototype(BuiltinCtor::Boolean) => 4,
            Self::FunctionPrototype => 5,
            Self::Prototype(BuiltinCtor::Promise) => 6,
            Self::Prototype(BuiltinCtor::Map) => 7,
            Self::Prototype(BuiltinCtor::Set) => 8,
            Self::Prototype(BuiltinCtor::Date) => 9,
            Self::Math => 10,
            Self::Json => 11,
            Self::Console => 12,
            Self::GeneratorPrototype => 13,
            Self::Prototype(BuiltinCtor::Symbol) => 14,
            Self::IteratorPrototype => 15,
            Self::IterPrototype(IterFamily::Array) => 16,
            Self::IterPrototype(IterFamily::String) => 17,
            Self::IterPrototype(IterFamily::Map) => 18,
            Self::IterPrototype(IterFamily::Set) => 19,
            // `%Array%[@@species]` / `%Promise%[@@species]`
            // (DESIGN.md §6.4).
            Self::Ctor(BuiltinCtor::Array) => 20,
            Self::Ctor(BuiltinCtor::Promise) => 21,
            _ => return None,
        })
    }

    /// The `TYPE_OBJECT` class byte of a non-callable intrinsic.
    fn class(self) -> u8 {
        if self == Self::Global {
            abi::CLASS_GLOBAL
        } else if self == Self::OutOfMemoryError {
            abi::CLASS_ERROR
        } else {
            abi::CLASS_ORDINARY
        }
    }

    /// `%Array.prototype%` is an Array exotic object (`IsArray` is true,
    /// `length` 0): a `TYPE_ARRAY` handle in dictionary mode, so every
    /// element written to it lands in its watched table and sets its dirty
    /// bit like any other property write.
    fn is_array(self) -> bool {
        self == Self::Prototype(BuiltinCtor::Array)
    }

    /// The header of the intrinsic's block.
    fn header(self) -> [u8; 4] {
        if self.call().is_some() {
            [abi::TYPE_FUNCTION, 0, self.flags(), 0]
        } else if self.is_array() {
            [
                abi::TYPE_ARRAY,
                0,
                abi::ARRAY_FLAG_SPARSE | abi::ARRAY_FLAG_DICTIONARY,
                0,
            ]
        } else {
            [abi::TYPE_OBJECT, 0, 0, self.class()]
        }
    }

    /// The byte size of the intrinsic's block before its `TYPE_PROPS` table.
    fn prefix_size(self) -> u32 {
        if self.call().is_some() {
            abi::FUNC_BLOCK_SIZE
        } else if self.is_array() {
            abi::ARRAY_BLOCK_SIZE
        } else {
            abi::OBJ_PREFIX_SIZE
        }
    }
}

/// Every intrinsic, in image order.
pub(super) fn intrinsics() -> impl Iterator<Item = Intrinsic> {
    [Intrinsic::ObjectPrototype, Intrinsic::FunctionPrototype]
        .into_iter()
        .chain(ErrorKind::ALL.map(Intrinsic::ErrorPrototype))
        .chain([
            Intrinsic::Global,
            Intrinsic::Math,
            Intrinsic::Json,
            Intrinsic::Console,
        ])
        .chain(
            BuiltinCtor::ALL
                .into_iter()
                .filter(|ctor| !BINARY_CTORS.contains(ctor))
                .map(Intrinsic::Ctor),
        )
        .chain(PLAIN_PROTOTYPES.map(Intrinsic::Prototype))
        .chain([Intrinsic::IteratorPrototype])
        .chain(IterFamily::ALL.map(Intrinsic::IterPrototype))
        .chain([
            Intrinsic::AsyncIteratorPrototype,
            Intrinsic::AsyncFromSyncIteratorPrototype,
            Intrinsic::GeneratorPrototype,
            Intrinsic::AsyncGeneratorPrototype,
            Intrinsic::SymbolRegistry,
            Intrinsic::ArrayUnscopables,
            Intrinsic::WrapForValidIteratorPrototype,
            Intrinsic::IteratorHelperPrototype,
            Intrinsic::OutOfMemoryError,
            Intrinsic::Proxy,
            Intrinsic::Reflect,
        ])
        .chain(
            BINARY_CTORS
                .into_iter()
                .flat_map(|ctor| [Intrinsic::Ctor(ctor), Intrinsic::Prototype(ctor)]),
        )
        .chain([
            Intrinsic::BigIntPrototype,
            Intrinsic::RegExp,
            Intrinsic::RegExpPrototype,
            Intrinsic::RegExpStringIteratorPrototype,
        ])
        .chain(DSTACK_INTRINSICS)
        .filter(|intrinsic| DISPOSAL.get() || !intrinsic.is_disposal())
}

/// The stack intrinsics (DESIGN.md §7.10.4), which close the image.
const DSTACK_INTRINSICS: [Intrinsic; 4] = [
    Intrinsic::DisposableStack(false),
    Intrinsic::DisposableStackPrototype(false),
    Intrinsic::DisposableStack(true),
    Intrinsic::DisposableStackPrototype(true),
];

/// The binary-data constructors (DESIGN.md §7.9), whose constructor and
/// prototype intrinsics follow every other intrinsic in the image but
/// `%BigInt.prototype%`, `%RegExp%`, `%RegExp.prototype%` and
/// `%RegExpStringIteratorPrototype%`.
const BINARY_CTORS: [BuiltinCtor; 15] = [
    BuiltinCtor::ArrayBuffer,
    BuiltinCtor::DataView,
    BuiltinCtor::TypedArray,
    BuiltinCtor::Typed(ElementKind::Int8),
    BuiltinCtor::Typed(ElementKind::Uint8),
    BuiltinCtor::Typed(ElementKind::Uint8Clamped),
    BuiltinCtor::Typed(ElementKind::Int16),
    BuiltinCtor::Typed(ElementKind::Uint16),
    BuiltinCtor::Typed(ElementKind::Int32),
    BuiltinCtor::Typed(ElementKind::Uint32),
    BuiltinCtor::Typed(ElementKind::Float16),
    BuiltinCtor::Typed(ElementKind::Float32),
    BuiltinCtor::Typed(ElementKind::Float64),
    BuiltinCtor::Typed(ElementKind::BigInt64),
    BuiltinCtor::Typed(ElementKind::BigUint64),
];

/// A builtin function body with the uniform ABI (see [`super::builtins`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Builtin {
    /// `%Function.prototype%` itself: returns `undefined`.
    FunctionPrototype,
    /// `Object.prototype.hasOwnProperty`.
    HasOwnProperty,
    /// `Object.prototype.toString`.
    ObjectToString,
    /// `Object.prototype.valueOf`.
    ValueOf,
    /// `Object.prototype.isPrototypeOf`.
    IsPrototypeOf,
    /// `Object.prototype.propertyIsEnumerable`.
    PropertyIsEnumerable,
    /// `Object.prototype.toLocaleString`.
    ToLocaleString,
    /// `Object.prototype.__defineGetter__` / `__defineSetter__`.
    DefineAccessor {
        /// `__defineSetter__` rather than `__defineGetter__`.
        set: bool,
    },
    /// `Object.prototype.__lookupGetter__` / `__lookupSetter__`.
    LookupAccessor {
        /// `__lookupSetter__` rather than `__lookupGetter__`.
        set: bool,
    },
    /// The getter of `Object.prototype.__proto__`.
    ProtoGet,
    /// The setter of `Object.prototype.__proto__`.
    ProtoSet,
    /// `Function.prototype.call`.
    Call,
    /// `Function.prototype.apply`.
    Apply,
    /// `Function.prototype.bind`.
    Bind,
    /// `Function.prototype.toString`.
    FunctionToString,
    /// `Function.prototype[@@hasInstance]` (`OrdinaryHasInstance`).
    FunctionHasInstance,
    /// The call/construct trampoline of every bound function (DESIGN.md
    /// §5.5): `env` is the `[target, boundThis, ...boundArgs]` array. Not
    /// installed on any intrinsic.
    BoundCall,
    /// `Error.prototype.toString`.
    ErrorToString,
    /// `Error.isError`.
    ErrorIsError,
    /// A `Math` method (`Math.floor`, `Math.max`, ..).
    Math(MathOp),
    /// `JSON.stringify`.
    JsonStringify,
    /// `JSON.parse`.
    JsonParse,
    /// `JSON.rawJSON`.
    JsonRawJson,
    /// `JSON.isRawJSON`.
    JsonIsRawJson,
    /// `console.log`.
    ConsoleLog,
    /// A constructor's body (called or constructed).
    Ctor(BuiltinCtor),
    /// `Object.keys` / `Object.values` / `Object.entries`.
    ObjectStatic(ObjectBuiltinOp),
    /// An `Object` static over property descriptors and integrity levels.
    ObjectReflect(ReflectOp),
    /// `Array.isArray`.
    IsArray,
    /// `Array.of`.
    ArrayOf,
    /// `Array.from`.
    ArrayFrom,
    /// A `Promise` static.
    PromiseStatic(PromiseStaticOp),
    /// `Math.sumPrecise`.
    MathSumPrecise,
    /// `Date.now`.
    DateNow,
    /// `Array.prototype.push`.
    ArrayPush,
    /// `Array.prototype.pop`.
    ArrayPop,
    /// `Array.prototype.map` / `filter` / `reduce` / `forEach`.
    ArrayHof(ArrayHofOp),
    /// `Array.prototype.indexOf`.
    ArrayIndexOf,
    /// `Array.prototype.includes`.
    ArrayIncludes,
    /// `Array.prototype.join`.
    ArrayJoin,
    /// `Array.prototype.slice`.
    ArraySlice,
    /// `Array.prototype.toString`.
    ArrayToString,
    /// `Array.prototype.toLocaleString`.
    ArrayToLocaleString,
    /// `Array.prototype.at`.
    ArrayAt,
    /// `Array.prototype.find` / `findIndex` / `findLast` / `findLastIndex` /
    /// `some` / `every`.
    ArrayFind(ArrayFindOp),
    /// `Array.prototype.reduceRight`.
    ArrayReduceRight,
    /// `Array.prototype.lastIndexOf`.
    ArrayLastIndexOf,
    /// `Array.prototype.concat`.
    ArrayConcat,
    /// `Array.prototype.flat` (`map == false`) / `flatMap`.
    ArrayFlat {
        /// `flatMap`: map each top-level element first.
        map: bool,
    },
    /// `Array.prototype.splice`.
    ArraySplice,
    /// `Array.prototype.sort`.
    ArraySort,
    /// `Array.prototype.reverse`.
    ArrayReverse,
    /// `Array.prototype.shift`.
    ArrayShift,
    /// `Array.prototype.unshift`.
    ArrayUnshift,
    /// `Array.prototype.fill`.
    ArrayFill,
    /// `Array.prototype.copyWithin`.
    ArrayCopyWithin,
    /// `Array.prototype.with` / `toReversed` / `toSorted` / `toSpliced`.
    ArrayCopy(ArrayCopyOp),
    /// A generic `String.prototype` method ([`StringOp`]).
    StringMethod(StringOp),
    /// `String.prototype.toString`.
    StringToString,
    /// `String.prototype.valueOf`.
    StringValueOf,
    /// `String.fromCharCode`.
    StringFromCharCode,
    /// `String.fromCodePoint`.
    StringFromCodePoint,
    /// `String.raw`.
    StringRaw,
    /// `Number.prototype.toString`.
    NumberToString,
    /// `Number.prototype.valueOf`.
    NumberValueOf,
    /// `Number.prototype.toFixed`.
    NumberToFixed,
    /// `Number.prototype.toExponential`.
    NumberToExponential,
    /// `Number.prototype.toPrecision`.
    NumberToPrecision,
    /// `Number.prototype.toLocaleString`: `toString()` (no locale data).
    NumberToLocaleString,
    /// A `Number` predicate static (`Number.isInteger`, ..): no coercion.
    NumberIs(NumberTest),
    /// `Boolean.prototype.toString`.
    BooleanToString,
    /// `Boolean.prototype.valueOf`.
    BooleanValueOf,
    /// A `Date.prototype` method (`toString`, `getTime`, `valueOf`, ..).
    DateMethod(DateOp),
    /// Any other `Date` builtin with a hand-written body.
    DateBody(DateBodyOp),
    /// A `%Map.prototype%` (`set == false`) / `%Set.prototype%` method with
    /// an inline body.
    CollectionOp {
        /// `%Set.prototype%` rather than `%Map.prototype%`.
        set: bool,
        /// The method.
        op: MapOp,
    },
    /// `Map.prototype.forEach` / `Set.prototype.forEach`.
    CollectionForEach {
        /// `%Set.prototype%` rather than `%Map.prototype%`.
        set: bool,
    },
    /// The `size` getter of `%Map.prototype%` / `%Set.prototype%`.
    CollectionSize {
        /// `%Set.prototype%` rather than `%Map.prototype%`.
        set: bool,
    },
    /// A `%Set.prototype%` set method taking a set-like argument
    /// (`emit/builtins/set_methods.rs`).
    SetMethod(SetMethodOp),
    /// A `%WeakMap.prototype%` (`set == false`: `delete`, `get`, `has`,
    /// `set`) / `%WeakSet.prototype%` (`add`, `delete`, `has`) method
    /// (`emit/builtins/weak.rs`).
    WeakOp {
        /// `%WeakSet.prototype%` rather than `%WeakMap.prototype%`.
        set: bool,
        /// The method.
        op: MapOp,
    },
    /// A `%WeakRef.prototype%` / `%FinalizationRegistry.prototype%` method
    /// (`emit/builtins/weak.rs`).
    WeakCell(WeakCellOp),
    /// `getOrInsert` (`computed == false`) / `getOrInsertComputed` of
    /// `%Map.prototype%` (`emit/builtins/map_set.rs`) or, with `weak`,
    /// `%WeakMap.prototype%` (`emit/builtins/weak.rs`).
    MapUpsert {
        /// `%WeakMap.prototype%` rather than `%Map.prototype%`.
        weak: bool,
        /// `getOrInsertComputed`: the value comes from a callback.
        computed: bool,
    },
    /// `Object.groupBy` (`map == false`) / `Map.groupBy`
    /// (`emit/builtins/object_static.rs`).
    GroupBy {
        /// `Map.groupBy`: zero-canonicalized keys into a `%Map%`.
        map: bool,
    },
    /// `Promise.prototype.then`.
    PromiseThen,
    /// `Promise.prototype.catch`.
    PromiseCatch,
    /// `Promise.prototype.finally`.
    PromiseFinally,
    /// `%GeneratorPrototype%.next`.
    GeneratorNext,
    /// `%GeneratorPrototype%.return`.
    GeneratorReturn,
    /// `%GeneratorPrototype%.throw`.
    GeneratorThrow,
    /// `%AsyncGeneratorPrototype%.next` / `return` / `throw`: queue the
    /// request and return its promise.
    AsyncGeneratorMethod(AsyncGenRequest),
    /// Serve an async generator's queued requests (argument 0 is the
    /// generator) until it suspends on an `await` or the queue empties. Not
    /// installed on any intrinsic.
    AsyncGeneratorDrain,
    /// Resume an async generator's body once (argument 0 is the generator,
    /// argument 1 the sent value, thrown at the suspend when `env` is
    /// `true`) and settle the front request from the outcome. Not installed
    /// on any intrinsic.
    AsyncGeneratorStep,
    /// A promise reaction of an async generator (`env` is the generator):
    /// the settlement of an `await`, or of a `return()` value. Not installed
    /// on any intrinsic.
    AsyncGeneratorReaction(AsyncGenReaction),
    /// `%ThrowTypeError%`: the poison getter/setter of the strict `caller` /
    /// `arguments` properties (one identity for every installation).
    ThrowTypeError,
    /// The out-of-line generic method call of the guarded builtin call sites
    /// (DESIGN.md §6.4): `this` is the receiver, `env` packs the interned method
    /// key (low half) and the not-a-function message (high half). Not
    /// installed on any intrinsic.
    MethodCall,
    /// An internal builtin of the iteration protocol
    /// (DESIGN.md §7.8). Not installed on any intrinsic.
    Protocol(ProtocolOp),
    /// An explicit-resource-management builtin (DESIGN.md §7.10), gated by
    /// [`Helpers::disposal`](super::Helpers).
    Disposal(DisposalOp),
    /// The global `isNaN`.
    IsNaN,
    /// The global `isFinite`.
    IsFinite,
    /// The global `parseFloat` (also `Number.parseFloat`).
    ParseFloat,
    /// The global `parseInt` (also `Number.parseInt`).
    ParseInt,
    /// A global URI function (DESIGN.md §7.9, `emit/builtins/uri.rs`).
    Uri(UriOp),
    /// A `Symbol` static or `%Symbol.prototype%` builtin.
    Symbol(SymbolOp),
    /// An iteration builtin (DESIGN.md §6.4, §7.8).
    Iter(IterOp),
    /// A `@@species` builtin: a `get [Symbol.species]`, or an internal
    /// closure of the promise `SpeciesConstructor` paths.
    Species(SpeciesOp),
    /// An `Iterator` static, `%WrapForValidIteratorPrototype%` method or
    /// `%IteratorPrototype%` accessor half (DESIGN.md §7.9).
    Iterator(IteratorOp),
    /// An `ArrayBuffer` static, `%ArrayBuffer.prototype%` method or getter
    /// (DESIGN.md §7.9, `emit/builtins/array_buffer.rs`).
    ArrayBuffer(ArrayBufferOp),
    /// A `%DataView.prototype%` method or getter (DESIGN.md §7.9,
    /// `emit/builtins/data_view.rs`).
    DataView(DataViewOp),
    /// A `Proxy` builtin (DESIGN.md §6.11).
    Proxy(ProxyOp),
    /// A `%TypedArray%` static, `%TypedArray.prototype%` getter or iterator
    /// method (DESIGN.md §7.9, `emit/builtins/typed_array.rs`).
    TypedArray(TypedArrayOp),
    /// A `Reflect` function (DESIGN.md §6.11, `emit/builtins/reflect.rs`).
    Reflect(ReflectFn),
    /// A `BigInt` static or `%BigInt.prototype%` method (DESIGN.md §6.10.7).
    BigInt(BigIntOp),
    /// A `Uint8Array` base64 / hex static or prototype method (DESIGN.md
    /// §7.9, `emit/builtins/base64.rs`).
    Base64(Base64Op),
    /// A `RegExp` builtin (design/regexp.md §6, `emit/builtins/regexp.rs`).
    RegExp(RegExpOp),
}

/// The `DataView` builtins of DESIGN.md §7.9 other than the constructor.
/// A get / set method carries its element kind (§6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DataViewOp {
    /// The getter of `DataView.prototype.buffer`.
    Buffer,
    /// The getter of `DataView.prototype.byteLength`.
    ByteLength,
    /// The getter of `DataView.prototype.byteOffset`.
    ByteOffset,
    /// `DataView.prototype.get<Kind>(byteOffset, littleEndian)`.
    Get(ElementKind),
    /// `DataView.prototype.set<Kind>(byteOffset, value, littleEndian)`.
    Set(ElementKind),
}

impl DataViewOp {
    /// The element kinds with get / set methods: `(kind, getter name, setter
    /// name)`, in §6.2 kind order (no `Uint8Clamped`).
    pub(super) const KINDS: [(ElementKind, &'static str, &'static str); 11] = [
        (ElementKind::Int8, "getInt8", "setInt8"),
        (ElementKind::Uint8, "getUint8", "setUint8"),
        (ElementKind::Int16, "getInt16", "setInt16"),
        (ElementKind::Uint16, "getUint16", "setUint16"),
        (ElementKind::Int32, "getInt32", "setInt32"),
        (ElementKind::Uint32, "getUint32", "setUint32"),
        (ElementKind::Float16, "getFloat16", "setFloat16"),
        (ElementKind::Float32, "getFloat32", "setFloat32"),
        (ElementKind::Float64, "getFloat64", "setFloat64"),
        (ElementKind::BigInt64, "getBigInt64", "setBigInt64"),
        (ElementKind::BigUint64, "getBigUint64", "setBigUint64"),
    ];

    /// The getters, with their property keys, in installation order.
    pub(super) const GETTERS: [(DataViewOp, &'static str); 3] = [
        (Self::Buffer, "buffer"),
        (Self::ByteLength, "byteLength"),
        (Self::ByteOffset, "byteOffset"),
    ];

    /// The builtin's `name`.
    pub(super) fn name(self) -> &'static str {
        let method = |kind: ElementKind, set: bool| {
            Self::KINDS
                .iter()
                .find(|entry| entry.0 == kind)
                .map_or("", |entry| if set { entry.2 } else { entry.1 })
        };
        match self {
            Self::Buffer => "get buffer",
            Self::ByteLength => "get byteLength",
            Self::ByteOffset => "get byteOffset",
            Self::Get(kind) => method(kind, false),
            Self::Set(kind) => method(kind, true),
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::Buffer | Self::ByteLength | Self::ByteOffset => 0,
            Self::Get(_) => 1,
            Self::Set(_) => 2,
        }
    }

    /// The prototype holding this builtin as a method, if any (the getters
    /// are accessor entries).
    fn prototype(self) -> Option<Intrinsic> {
        match self {
            Self::Get(_) | Self::Set(_) => Some(Intrinsic::Prototype(BuiltinCtor::DataView)),
            Self::Buffer | Self::ByteLength | Self::ByteOffset => None,
        }
    }
}

/// The `%TypedArray%` builtins of DESIGN.md §7.9 other than the
/// constructors and `get [@@species]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum TypedArrayOp {
    /// `%TypedArray%.from(source, mapFn, thisArg)`.
    From,
    /// `%TypedArray%.of(...items)`.
    Of,
    /// The getter of `%TypedArray%.prototype.buffer`.
    Buffer,
    /// The getter of `%TypedArray%.prototype.byteLength`.
    ByteLength,
    /// The getter of `%TypedArray%.prototype.byteOffset`.
    ByteOffset,
    /// The getter of `%TypedArray%.prototype.length`.
    Length,
    /// The getter of `%TypedArray%.prototype[@@toStringTag]`.
    ToStringTag,
    /// `%TypedArray%.prototype.keys()`.
    Keys,
    /// `%TypedArray%.prototype.values()` (also `[@@iterator]`).
    Values,
    /// `%TypedArray%.prototype.entries()`.
    Entries,
    /// `%TypedArray%.prototype.at`.
    At,
    /// `%TypedArray%.prototype.copyWithin`.
    CopyWithin,
    /// `%TypedArray%.prototype.every`.
    Every,
    /// `%TypedArray%.prototype.fill`.
    Fill,
    /// `%TypedArray%.prototype.filter`.
    Filter,
    /// `%TypedArray%.prototype.find`.
    Find,
    /// `%TypedArray%.prototype.findIndex`.
    FindIndex,
    /// `%TypedArray%.prototype.findLast`.
    FindLast,
    /// `%TypedArray%.prototype.findLastIndex`.
    FindLastIndex,
    /// `%TypedArray%.prototype.forEach`.
    ForEach,
    /// `%TypedArray%.prototype.includes`.
    Includes,
    /// `%TypedArray%.prototype.indexOf`.
    IndexOf,
    /// `%TypedArray%.prototype.join`.
    Join,
    /// `%TypedArray%.prototype.lastIndexOf`.
    LastIndexOf,
    /// `%TypedArray%.prototype.map`.
    Map,
    /// `%TypedArray%.prototype.reduce`.
    Reduce,
    /// `%TypedArray%.prototype.reduceRight`.
    ReduceRight,
    /// `%TypedArray%.prototype.reverse`.
    Reverse,
    /// `%TypedArray%.prototype.set`.
    Set,
    /// `%TypedArray%.prototype.slice`.
    Slice,
    /// `%TypedArray%.prototype.some`.
    Some,
    /// `%TypedArray%.prototype.sort`.
    Sort,
    /// `%TypedArray%.prototype.subarray`.
    Subarray,
    /// `%TypedArray%.prototype.toLocaleString`.
    ToLocaleString,
    /// `%TypedArray%.prototype.toReversed`.
    ToReversed,
    /// `%TypedArray%.prototype.toSorted`.
    ToSorted,
    /// `%TypedArray%.prototype.with`.
    With,
}

impl TypedArrayOp {
    /// Every op, in [`Builtin::ALL`] order.
    pub(super) const ALL: [TypedArrayOp; 37] = [
        Self::From,
        Self::Of,
        Self::Buffer,
        Self::ByteLength,
        Self::ByteOffset,
        Self::Length,
        Self::ToStringTag,
        Self::Keys,
        Self::Values,
        Self::Entries,
        Self::At,
        Self::CopyWithin,
        Self::Every,
        Self::Fill,
        Self::Filter,
        Self::Find,
        Self::FindIndex,
        Self::FindLast,
        Self::FindLastIndex,
        Self::ForEach,
        Self::Includes,
        Self::IndexOf,
        Self::Join,
        Self::LastIndexOf,
        Self::Map,
        Self::Reduce,
        Self::ReduceRight,
        Self::Reverse,
        Self::Set,
        Self::Slice,
        Self::Some,
        Self::Sort,
        Self::Subarray,
        Self::ToLocaleString,
        Self::ToReversed,
        Self::ToSorted,
        Self::With,
    ];

    /// The `%TypedArray.prototype%` methods of stage T3b
    /// (`emit/builtins/typed_array_methods.rs`), in [`Self::ALL`] order.
    pub(super) const METHODS: [TypedArrayOp; 27] = [
        Self::At,
        Self::CopyWithin,
        Self::Every,
        Self::Fill,
        Self::Filter,
        Self::Find,
        Self::FindIndex,
        Self::FindLast,
        Self::FindLastIndex,
        Self::ForEach,
        Self::Includes,
        Self::IndexOf,
        Self::Join,
        Self::LastIndexOf,
        Self::Map,
        Self::Reduce,
        Self::ReduceRight,
        Self::Reverse,
        Self::Set,
        Self::Slice,
        Self::Some,
        Self::Sort,
        Self::Subarray,
        Self::ToLocaleString,
        Self::ToReversed,
        Self::ToSorted,
        Self::With,
    ];

    /// The string-keyed getters, with their property keys, in installation
    /// order.
    pub(super) const GETTERS: [(TypedArrayOp, &'static str); 4] = [
        (Self::Buffer, "buffer"),
        (Self::ByteLength, "byteLength"),
        (Self::ByteOffset, "byteOffset"),
        (Self::Length, "length"),
    ];

    /// The builtin's `name`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::From => "from",
            Self::Of => "of",
            Self::Buffer => "get buffer",
            Self::ByteLength => "get byteLength",
            Self::ByteOffset => "get byteOffset",
            Self::Length => "get length",
            Self::ToStringTag => "get [Symbol.toStringTag]",
            Self::Keys => "keys",
            Self::Values => "values",
            Self::Entries => "entries",
            Self::At => "at",
            Self::CopyWithin => "copyWithin",
            Self::Every => "every",
            Self::Fill => "fill",
            Self::Filter => "filter",
            Self::Find => "find",
            Self::FindIndex => "findIndex",
            Self::FindLast => "findLast",
            Self::FindLastIndex => "findLastIndex",
            Self::ForEach => "forEach",
            Self::Includes => "includes",
            Self::IndexOf => "indexOf",
            Self::Join => "join",
            Self::LastIndexOf => "lastIndexOf",
            Self::Map => "map",
            Self::Reduce => "reduce",
            Self::ReduceRight => "reduceRight",
            Self::Reverse => "reverse",
            Self::Set => "set",
            Self::Slice => "slice",
            Self::Some => "some",
            Self::Sort => "sort",
            Self::Subarray => "subarray",
            Self::ToLocaleString => "toLocaleString",
            Self::ToReversed => "toReversed",
            Self::ToSorted => "toSorted",
            Self::With => "with",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::From
            | Self::At
            | Self::Every
            | Self::Fill
            | Self::Filter
            | Self::Find
            | Self::FindIndex
            | Self::FindLast
            | Self::FindLastIndex
            | Self::ForEach
            | Self::Includes
            | Self::IndexOf
            | Self::Join
            | Self::LastIndexOf
            | Self::Map
            | Self::Reduce
            | Self::ReduceRight
            | Self::Set
            | Self::Some
            | Self::Sort
            | Self::ToSorted => 1,
            Self::CopyWithin | Self::Slice | Self::Subarray | Self::With => 2,
            Self::Of
            | Self::Reverse
            | Self::ToLocaleString
            | Self::ToReversed
            | Self::Buffer
            | Self::ByteLength
            | Self::ByteOffset
            | Self::Length
            | Self::ToStringTag
            | Self::Keys
            | Self::Values
            | Self::Entries => 0,
        }
    }

    /// The prototype holding this builtin as a method, if any (the getters
    /// are accessor entries, `from` / `of` statics).
    fn prototype(self) -> Option<Intrinsic> {
        match self {
            Self::Keys | Self::Values | Self::Entries => {
                Some(Intrinsic::Prototype(BuiltinCtor::TypedArray))
            }
            Self::From
            | Self::Of
            | Self::Buffer
            | Self::ByteLength
            | Self::ByteOffset
            | Self::Length
            | Self::ToStringTag => None,
            // The T3b methods.
            _ => Some(Intrinsic::Prototype(BuiltinCtor::TypedArray)),
        }
    }
}

/// The `ArrayBuffer` builtins of DESIGN.md §7.9 other than the
/// constructor and `get [@@species]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ArrayBufferOp {
    /// `ArrayBuffer.isView(arg)`.
    IsView,
    /// The getter of `ArrayBuffer.prototype.byteLength`.
    ByteLength,
    /// The getter of `ArrayBuffer.prototype.maxByteLength`.
    MaxByteLength,
    /// The getter of `ArrayBuffer.prototype.resizable`.
    Resizable,
    /// The getter of `ArrayBuffer.prototype.detached`.
    Detached,
    /// `ArrayBuffer.prototype.resize(newLength)`.
    Resize,
    /// `ArrayBuffer.prototype.slice(start, end)`.
    Slice,
    /// `ArrayBuffer.prototype.transfer(newLength)`.
    Transfer,
    /// `ArrayBuffer.prototype.transferToFixedLength(newLength)`.
    TransferToFixedLength,
}

impl ArrayBufferOp {
    /// Every op, in [`Builtin::ALL`] order.
    pub(super) const ALL: [ArrayBufferOp; 9] = [
        Self::IsView,
        Self::ByteLength,
        Self::MaxByteLength,
        Self::Resizable,
        Self::Detached,
        Self::Resize,
        Self::Slice,
        Self::Transfer,
        Self::TransferToFixedLength,
    ];

    /// The getters, with their property keys, in installation order.
    pub(super) const GETTERS: [(ArrayBufferOp, &'static str); 4] = [
        (Self::ByteLength, "byteLength"),
        (Self::MaxByteLength, "maxByteLength"),
        (Self::Resizable, "resizable"),
        (Self::Detached, "detached"),
    ];

    /// The builtin's `name`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::IsView => "isView",
            Self::ByteLength => "get byteLength",
            Self::MaxByteLength => "get maxByteLength",
            Self::Resizable => "get resizable",
            Self::Detached => "get detached",
            Self::Resize => "resize",
            Self::Slice => "slice",
            Self::Transfer => "transfer",
            Self::TransferToFixedLength => "transferToFixedLength",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::IsView | Self::Resize => 1,
            Self::Slice => 2,
            Self::ByteLength
            | Self::MaxByteLength
            | Self::Resizable
            | Self::Detached
            | Self::Transfer
            | Self::TransferToFixedLength => 0,
        }
    }

    /// The prototype holding this builtin as a method, if any (the getters
    /// are accessor entries, `isView` a static).
    fn prototype(self) -> Option<Intrinsic> {
        match self {
            Self::Resize | Self::Slice | Self::Transfer | Self::TransferToFixedLength => {
                Some(Intrinsic::Prototype(BuiltinCtor::ArrayBuffer))
            }
            Self::IsView
            | Self::ByteLength
            | Self::MaxByteLength
            | Self::Resizable
            | Self::Detached => None,
        }
    }
}

/// The global URI functions of DESIGN.md §7.9 (ES2025 §19.2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum UriOp {
    /// `encodeURI(uri)`.
    EncodeUri,
    /// `encodeURIComponent(uriComponent)`.
    EncodeUriComponent,
    /// `decodeURI(encodedURI)`.
    DecodeUri,
    /// `decodeURIComponent(encodedURIComponent)`.
    DecodeUriComponent,
}

impl UriOp {
    /// Every URI function, in installation order.
    pub(super) const ALL: [UriOp; 4] = [
        Self::DecodeUri,
        Self::DecodeUriComponent,
        Self::EncodeUri,
        Self::EncodeUriComponent,
    ];

    /// The builtin's `name` (also its global key).
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::EncodeUri => "encodeURI",
            Self::EncodeUriComponent => "encodeURIComponent",
            Self::DecodeUri => "decodeURI",
            Self::DecodeUriComponent => "decodeURIComponent",
        }
    }
}

/// The `Uint8Array` base64 / hex builtins of DESIGN.md §7.9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Base64Op {
    /// `Uint8Array.fromBase64(string, options)`.
    FromBase64,
    /// `Uint8Array.fromHex(string)`.
    FromHex,
    /// `Uint8Array.prototype.toBase64(options)`.
    ToBase64,
    /// `Uint8Array.prototype.toHex()`.
    ToHex,
    /// `Uint8Array.prototype.setFromBase64(string, options)`.
    SetFromBase64,
    /// `Uint8Array.prototype.setFromHex(string)`.
    SetFromHex,
}

impl Base64Op {
    /// The statics of `%Uint8Array%`, in installation order.
    pub(super) const STATICS: [Builtin; 2] = [
        Builtin::Base64(Self::FromBase64),
        Builtin::Base64(Self::FromHex),
    ];

    /// The builtin's `name`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::FromBase64 => "fromBase64",
            Self::FromHex => "fromHex",
            Self::ToBase64 => "toBase64",
            Self::ToHex => "toHex",
            Self::SetFromBase64 => "setFromBase64",
            Self::SetFromHex => "setFromHex",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::ToBase64 | Self::ToHex => 0,
            Self::FromBase64 | Self::FromHex | Self::SetFromBase64 | Self::SetFromHex => 1,
        }
    }

    /// The prototype holding this builtin as a method (`None` for the
    /// statics).
    fn prototype(self) -> Option<Intrinsic> {
        match self {
            Self::FromBase64 | Self::FromHex => None,
            Self::ToBase64 | Self::ToHex | Self::SetFromBase64 | Self::SetFromHex => {
                Some(Intrinsic::Prototype(BuiltinCtor::Typed(ElementKind::Uint8)))
            }
        }
    }
}

/// The `Proxy` builtins of DESIGN.md §6.11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ProxyOp {
    /// `%Proxy%` itself: `ProxyCreate`.
    Ctor,
    /// `Proxy.revocable`.
    Revocable,
    /// The revoke function `Proxy.revocable` makes (`env` is the proxy). Not
    /// installed on any intrinsic.
    Revoke,
    /// The `[[Call]]` / `[[Construct]]` trampoline in a callable proxy's
    /// `func_idx` (its `env` is the proxy). Not installed on any intrinsic.
    Call,
}

/// The `RegExp` builtins of design/regexp.md §6 (no `compile`, no legacy
/// statics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum RegExpOp {
    /// `%RegExp%` itself (§22.2.4.1).
    Ctor,
    /// `get RegExp[@@species]`: returns `this`.
    Species,
    /// `RegExp.prototype.exec`.
    Exec,
    /// `RegExp.prototype.test`.
    Test,
    /// `RegExp.prototype.toString`.
    ToString,
    /// `get RegExp.prototype.flags`.
    Flags,
    /// `get RegExp.prototype.source`.
    Source,
    /// The getter of the flag with this bit (`d=1 g=2 i=4 m=8 s=16 u=32
    /// v=64 y=128`): `hasIndices`, `global`, ...
    Flag(i32),
    /// `RegExp.prototype[@@match]` (§22.2.6.8).
    Match,
    /// `RegExp.prototype[@@matchAll]` (§22.2.6.9).
    MatchAll,
    /// `RegExp.prototype[@@search]` (§22.2.6.12).
    Search,
    /// `%RegExpStringIteratorPrototype%.next` (§22.2.9.2.1).
    IteratorNext,
    /// `RegExp.prototype[@@replace]` (§22.2.6.11).
    Replace,
    /// `RegExp.prototype[@@split]` (§22.2.6.14).
    Split,
    /// `RegExp.escape` (§22.2.5.1).
    Escape,
}

impl RegExpOp {
    /// The flag getters `(bit, property name, getter name)`, in the `flags`
    /// getter's read order (`dgimsuvy`, §22.2.6.4).
    pub(super) const FLAGS: [(i32, &'static str, &'static str); 8] = [
        (1, "hasIndices", "get hasIndices"),
        (2, "global", "get global"),
        (4, "ignoreCase", "get ignoreCase"),
        (8, "multiline", "get multiline"),
        (16, "dotAll", "get dotAll"),
        (32, "unicode", "get unicode"),
        (64, "unicodeSets", "get unicodeSets"),
        (128, "sticky", "get sticky"),
    ];

    /// Every op, in [`Builtin::ALL`] order.
    pub(super) const ALL: [RegExpOp; 22] = [
        Self::Ctor,
        Self::Species,
        Self::Exec,
        Self::Test,
        Self::ToString,
        Self::Flags,
        Self::Source,
        Self::Flag(1),
        Self::Flag(2),
        Self::Flag(4),
        Self::Flag(8),
        Self::Flag(16),
        Self::Flag(32),
        Self::Flag(64),
        Self::Flag(128),
        Self::Match,
        Self::MatchAll,
        Self::Search,
        Self::IteratorNext,
        Self::Replace,
        Self::Split,
        Self::Escape,
    ];

    /// The builtin's `name`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ctor => "RegExp",
            Self::Species => "get [Symbol.species]",
            Self::Exec => "exec",
            Self::Test => "test",
            Self::ToString => "toString",
            Self::Flags => "get flags",
            Self::Source => "get source",
            Self::Replace => "[Symbol.replace]",
            Self::Split => "[Symbol.split]",
            Self::Flag(bit) => Self::FLAGS
                .iter()
                .find(|flag| flag.0 == bit)
                .map_or("", |flag| flag.2),
            Self::Match => "[Symbol.match]",
            Self::MatchAll => "[Symbol.matchAll]",
            Self::Search => "[Symbol.search]",
            Self::IteratorNext => "next",
            Self::Escape => "escape",
        }
    }

    /// The builtin's `length`.
    pub(super) fn length(self) -> u32 {
        match self {
            Self::Ctor | Self::Replace | Self::Split => 2,
            Self::Exec
            | Self::Test
            | Self::Match
            | Self::MatchAll
            | Self::Search
            | Self::Escape => 1,
            Self::Species
            | Self::ToString
            | Self::Flags
            | Self::Source
            | Self::Flag(_)
            | Self::IteratorNext => 0,
        }
    }

    /// The property name of a getter (`flags`, `source`, `global`, ..).
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Flags => "flags",
            Self::Source => "source",
            Self::Flag(bit) => Self::FLAGS
                .iter()
                .find(|flag| flag.0 == bit)
                .map_or("", |flag| flag.1),
            _ => self.name(),
        }
    }
}

/// The thirteen `Reflect` functions of DESIGN.md §6.11 (distinct from
/// [`ReflectOp`], which names `Object` statics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ReflectFn {
    Apply,
    Construct,
    DefineProperty,
    DeleteProperty,
    Get,
    GetOwnPropertyDescriptor,
    GetPrototypeOf,
    Has,
    IsExtensible,
    OwnKeys,
    PreventExtensions,
    Set,
    SetPrototypeOf,
}

impl ReflectFn {
    /// Every function, in [`Builtin::ALL`] and slot order.
    pub(super) const ALL: [ReflectFn; 13] = [
        Self::Apply,
        Self::Construct,
        Self::DefineProperty,
        Self::DeleteProperty,
        Self::Get,
        Self::GetOwnPropertyDescriptor,
        Self::GetPrototypeOf,
        Self::Has,
        Self::IsExtensible,
        Self::OwnKeys,
        Self::PreventExtensions,
        Self::Set,
        Self::SetPrototypeOf,
    ];

    /// The function's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Construct => "construct",
            Self::DefineProperty => "defineProperty",
            Self::DeleteProperty => "deleteProperty",
            Self::Get => "get",
            Self::GetOwnPropertyDescriptor => "getOwnPropertyDescriptor",
            Self::GetPrototypeOf => "getPrototypeOf",
            Self::Has => "has",
            Self::IsExtensible => "isExtensible",
            Self::OwnKeys => "ownKeys",
            Self::PreventExtensions => "preventExtensions",
            Self::Set => "set",
            Self::SetPrototypeOf => "setPrototypeOf",
        }
    }

    /// The function's `length`.
    fn length(self) -> u32 {
        match self {
            Self::Apply | Self::DefineProperty | Self::Set => 3,
            Self::Construct
            | Self::DeleteProperty
            | Self::Get
            | Self::GetOwnPropertyDescriptor
            | Self::Has
            | Self::SetPrototypeOf => 2,
            Self::GetPrototypeOf | Self::IsExtensible | Self::OwnKeys | Self::PreventExtensions => {
                1
            }
        }
    }
}

/// The `%Set.prototype%` set methods (`union` ..), each taking one set-like
/// argument read through `GetSetRecord` (DESIGN.md §7.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SetMethodOp {
    /// `Set.prototype.union`.
    Union,
    /// `Set.prototype.intersection`.
    Intersection,
    /// `Set.prototype.difference`.
    Difference,
    /// `Set.prototype.symmetricDifference`.
    SymmetricDifference,
    /// `Set.prototype.isSubsetOf`.
    IsSubsetOf,
    /// `Set.prototype.isSupersetOf`.
    IsSupersetOf,
    /// `Set.prototype.isDisjointFrom`.
    IsDisjointFrom,
}

impl SetMethodOp {
    /// Every set method, in `%Set.prototype%` installation order.
    pub(super) const ALL: [SetMethodOp; 7] = [
        Self::Union,
        Self::Intersection,
        Self::Difference,
        Self::SymmetricDifference,
        Self::IsSubsetOf,
        Self::IsSupersetOf,
        Self::IsDisjointFrom,
    ];

    /// The method's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Union => "union",
            Self::Intersection => "intersection",
            Self::Difference => "difference",
            Self::SymmetricDifference => "symmetricDifference",
            Self::IsSubsetOf => "isSubsetOf",
            Self::IsSupersetOf => "isSupersetOf",
            Self::IsDisjointFrom => "isDisjointFrom",
        }
    }
}

/// The `Iterator` builtins of DESIGN.md §7.9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum IteratorOp {
    /// `Iterator.from`.
    From,
    /// `%WrapForValidIteratorPrototype%.next`.
    WrapNext,
    /// `%WrapForValidIteratorPrototype%.return`.
    WrapReturn,
    /// The getter of `Iterator.prototype.constructor`: `%Iterator%`.
    ConstructorGet,
    /// The setter of `Iterator.prototype.constructor`
    /// (`SetterThatIgnoresPrototypeProperties`).
    ConstructorSet,
    /// The getter of `Iterator.prototype[@@toStringTag]`: `"Iterator"`.
    TagGet,
    /// The setter of `Iterator.prototype[@@toStringTag]`
    /// (`SetterThatIgnoresPrototypeProperties`).
    TagSet,
    /// A lazy `Iterator.prototype` helper: a fresh helper object.
    Helper(HelperKind),
    /// `%IteratorHelperPrototype%.next`.
    HelperNext,
    /// `%IteratorHelperPrototype%.return`.
    HelperReturn,
    /// An eager `Iterator.prototype` helper: consumes the iterator.
    Eager(EagerKind),
    /// `Iterator.concat(...items)`: a helper object sequencing the items.
    Concat,
    /// `Iterator.zip(iterables[, options])`: a helper object yielding arrays.
    Zip,
    /// `Iterator.zipKeyed(iterables[, options])`: a helper object yielding
    /// null-prototype objects.
    ZipKeyed,
}

/// The eager `Iterator.prototype` helpers (DESIGN.md §7.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum EagerKind {
    /// `reduce(reducer[, initialValue])`.
    Reduce,
    /// `toArray()`.
    ToArray,
    /// `forEach(fn)`.
    ForEach,
    /// `some(predicate)`.
    Some,
    /// `every(predicate)`.
    Every,
    /// `find(predicate)`.
    Find,
    /// `includes(searchElement[, skippedElements])`.
    Includes,
    /// `join(separator)`.
    Join,
}

impl EagerKind {
    /// The method's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::Reduce => "reduce",
            Self::ToArray => "toArray",
            Self::ForEach => "forEach",
            Self::Some => "some",
            Self::Every => "every",
            Self::Find => "find",
            Self::Includes => "includes",
            Self::Join => "join",
        }
    }
}

/// The lazy `Iterator.prototype` helpers (DESIGN.md §7.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum HelperKind {
    /// `map(mapper)`.
    Map,
    /// `filter(predicate)`.
    Filter,
    /// `take(limit)`.
    Take,
    /// `drop(limit)`.
    Drop,
    /// `flatMap(mapper)`.
    FlatMap,
    /// `chunks(chunkSize)`.
    Chunks,
    /// `windows(windowSize[, undersized])`.
    Windows,
}

impl HelperKind {
    /// The method's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::Map => "map",
            Self::Filter => "filter",
            Self::Take => "take",
            Self::Drop => "drop",
            Self::FlatMap => "flatMap",
            Self::Chunks => "chunks",
            Self::Windows => "windows",
        }
    }
}

impl IteratorOp {
    /// Every op, in [`Builtin::ALL`] order.
    const ALL: [IteratorOp; 27] = [
        Self::From,
        Self::WrapNext,
        Self::WrapReturn,
        Self::ConstructorGet,
        Self::ConstructorSet,
        Self::TagGet,
        Self::TagSet,
        Self::Helper(HelperKind::Map),
        Self::Helper(HelperKind::Filter),
        Self::Helper(HelperKind::Take),
        Self::Helper(HelperKind::Drop),
        Self::Helper(HelperKind::FlatMap),
        Self::HelperNext,
        Self::HelperReturn,
        Self::Eager(EagerKind::Reduce),
        Self::Eager(EagerKind::ToArray),
        Self::Eager(EagerKind::ForEach),
        Self::Eager(EagerKind::Some),
        Self::Eager(EagerKind::Every),
        Self::Eager(EagerKind::Find),
        Self::Concat,
        Self::Zip,
        Self::ZipKeyed,
        Self::Helper(HelperKind::Chunks),
        Self::Helper(HelperKind::Windows),
        Self::Eager(EagerKind::Includes),
        Self::Eager(EagerKind::Join),
    ];

    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::From => "from",
            Self::WrapNext | Self::HelperNext => "next",
            Self::WrapReturn | Self::HelperReturn => "return",
            Self::ConstructorGet => "get constructor",
            Self::ConstructorSet => "set constructor",
            Self::TagGet => "get [Symbol.toStringTag]",
            Self::TagSet => "set [Symbol.toStringTag]",
            Self::Helper(kind) => kind.name(),
            Self::Eager(kind) => kind.name(),
            Self::Concat => "concat",
            Self::Zip => "zip",
            Self::ZipKeyed => "zipKeyed",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::From
            | Self::ConstructorSet
            | Self::TagSet
            | Self::Helper(_)
            | Self::Zip
            | Self::ZipKeyed => 1,
            Self::Eager(kind) => u32::from(kind != EagerKind::ToArray),
            Self::WrapNext
            | Self::WrapReturn
            | Self::ConstructorGet
            | Self::TagGet
            | Self::HelperNext
            | Self::HelperReturn
            | Self::Concat => 0,
        }
    }

    /// The prototype holding this builtin under its [`Self::name`].
    fn prototype(self) -> Option<Intrinsic> {
        match self {
            Self::WrapNext | Self::WrapReturn => Some(Intrinsic::WrapForValidIteratorPrototype),
            Self::Helper(_) | Self::Eager(_) => Some(Intrinsic::IteratorPrototype),
            Self::HelperNext | Self::HelperReturn => Some(Intrinsic::IteratorHelperPrototype),
            _ => None,
        }
    }
}

/// The `Iterator` statics, in installation order.
const ITERATOR_STATICS: [Builtin; 4] = [
    Builtin::Iterator(IteratorOp::From),
    Builtin::Iterator(IteratorOp::Concat),
    Builtin::Iterator(IteratorOp::Zip),
    Builtin::Iterator(IteratorOp::ZipKeyed),
];

/// The `Promise` statics, in installation order.
const PROMISE_STATICS: [Builtin; 9] = [
    Builtin::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::All)),
    Builtin::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::AllKeyed)),
    Builtin::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::AllSettled)),
    Builtin::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::AllSettledKeyed)),
    Builtin::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::Any)),
    Builtin::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::Race)),
    Builtin::PromiseStatic(PromiseStaticOp::Resolve),
    Builtin::PromiseStatic(PromiseStaticOp::Reject),
    Builtin::PromiseStatic(PromiseStaticOp::Try),
];

/// The `Promise` statics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PromiseStaticOp {
    /// `Promise.resolve`.
    Resolve,
    /// `Promise.reject`.
    Reject,
    /// `Promise.try`.
    Try,
    /// `Promise.all` / `allSettled` / `any` / `race` / `allKeyed` /
    /// `allSettledKeyed`.
    Combinator(CombinatorOp),
}

impl PromiseStaticOp {
    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::Resolve => "resolve",
            Self::Reject => "reject",
            Self::Try => "try",
            Self::Combinator(op) => op.name(),
        }
    }
}

/// The `Promise` combinators over an iterable, and the keyed ones over the
/// own enumerable properties of an object (DESIGN.md §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum CombinatorOp {
    /// `Promise.all`.
    All,
    /// `Promise.allSettled`.
    AllSettled,
    /// `Promise.any`.
    Any,
    /// `Promise.race`.
    Race,
    /// `Promise.allKeyed`.
    AllKeyed,
    /// `Promise.allSettledKeyed`.
    AllSettledKeyed,
}

impl CombinatorOp {
    /// Every op, in [`Builtin::ALL`] order.
    const ALL: [CombinatorOp; 6] = [
        Self::All,
        Self::AllSettled,
        Self::Any,
        Self::Race,
        Self::AllKeyed,
        Self::AllSettledKeyed,
    ];

    /// The builtin's `name`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::AllSettled => "allSettled",
            Self::Any => "any",
            Self::Race => "race",
            Self::AllKeyed => "allKeyed",
            Self::AllSettledKeyed => "allSettledKeyed",
        }
    }

    /// Whether the combinator walks the own enumerable properties of an
    /// object rather than an iterable.
    pub(super) fn keyed(self) -> bool {
        matches!(self, Self::AllKeyed | Self::AllSettledKeyed)
    }

    /// Whether the combinator records `{ status, value | reason }` objects.
    pub(super) fn settled(self) -> bool {
        matches!(self, Self::AllSettled | Self::AllSettledKeyed)
    }
}

/// The `@@species` builtins: the `get [Symbol.species]` accessors, and the
/// internal closures of the `SpeciesConstructor` paths of
/// `Promise.prototype.then` / `finally` and of the `Promise` combinators
/// (each a fresh function block whose `env` holds its captured values; not
/// installed on any intrinsic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SpeciesOp {
    /// The `get [Symbol.species]` of `%Array%` / `%Map%` / `%Set%` /
    /// `%Promise%`: returns `this`.
    Getter(BuiltinCtor),
    /// `GetCapabilitiesExecutor(resolve, reject)`: `env` is the capability
    /// record array `[resolve, reject]`.
    Executor,
    /// The reaction of a `then` whose result promise is a species instance:
    /// `env` is `[handler, resolve, reject]` (`reject` = the rejection
    /// reaction).
    Reaction {
        /// The rejection reaction rather than the fulfillment one.
        reject: bool,
    },
    /// `thenFinally` / `catchFinally` (`reject`) of `finally`: `env` is
    /// `[onFinally, C]`.
    Finally {
        /// `catchFinally` rather than `thenFinally`.
        reject: bool,
    },
    /// The `() => value` / `() => throw reason` (`throw`) closure of
    /// `thenFinally` / `catchFinally`: `env` is the value.
    Thunk {
        /// Throw the value rather than return it.
        throw: bool,
    },
    /// A resolve / reject element function of a `Promise` combinator: `env`
    /// is `[state, index, alreadyCalled]`, `state` the combinator's shared
    /// `[values, remainingElements, settle]` (`settle` the capability's
    /// `resolve`, or its `reject` for `any`; a keyed combinator appends its
    /// `keys`).
    Element {
        /// The combinator (`all`, `allSettled`, `any`, `allKeyed` or
        /// `allSettledKeyed`).
        combinator: CombinatorOp,
        /// The rejection element (`allSettled`'s `onRejected`, `any`'s
        /// reject element) rather than the fulfillment one.
        reject: bool,
    },
}

impl SpeciesOp {
    /// Every op, in [`Builtin::ALL`] order.
    const ALL: [SpeciesOp; 18] = [
        Self::Getter(BuiltinCtor::Array),
        Self::Getter(BuiltinCtor::Map),
        Self::Getter(BuiltinCtor::Set),
        Self::Getter(BuiltinCtor::Promise),
        Self::Executor,
        Self::Reaction { reject: false },
        Self::Reaction { reject: true },
        Self::Finally { reject: false },
        Self::Finally { reject: true },
        Self::Thunk { throw: false },
        Self::Thunk { throw: true },
        Self::Element {
            combinator: CombinatorOp::All,
            reject: false,
        },
        Self::Element {
            combinator: CombinatorOp::AllSettled,
            reject: false,
        },
        Self::Element {
            combinator: CombinatorOp::AllSettled,
            reject: true,
        },
        Self::Element {
            combinator: CombinatorOp::Any,
            reject: true,
        },
        Self::Element {
            combinator: CombinatorOp::AllKeyed,
            reject: false,
        },
        Self::Element {
            combinator: CombinatorOp::AllSettledKeyed,
            reject: false,
        },
        Self::Element {
            combinator: CombinatorOp::AllSettledKeyed,
            reject: true,
        },
    ];

    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::Getter(_) => "get [Symbol.species]",
            _ => "",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::Executor => 2,
            Self::Reaction { .. } | Self::Finally { .. } | Self::Element { .. } => 1,
            Self::Getter(_) | Self::Thunk { .. } => 0,
        }
    }
}

/// `Array.fromAsync` (DESIGN.md §7.8) and the internal
/// builtins of its promise-reaction state machine (not installed on any
/// intrinsic), whose `env` is the loop's state block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum FromAsyncOp {
    /// `Array.fromAsync(items, mapFn, thisArg)`: returns a promise.
    Entry,
    /// One step of the loop, resumed at the phase the state block records;
    /// a throw is left pending for the caller to reject (or close) with.
    Run,
    /// The fulfillment reaction of each await: stores the value, then runs.
    Resume,
    /// The rejection reaction of each await: rejects the result promise,
    /// closing the iterator first while a mapped value is in flight.
    Reject,
    /// The reaction of the awaited `return()` result of a close: rejects the
    /// result promise with the stored reason.
    Rethrow,
}

impl FromAsyncOp {
    /// Every op, in [`Builtin::ALL`] order.
    const ALL: [FromAsyncOp; 5] = [
        Self::Entry,
        Self::Run,
        Self::Resume,
        Self::Reject,
        Self::Rethrow,
    ];

    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::Entry => "fromAsync",
            _ => "",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::Run => 0,
            _ => 1,
        }
    }
}

/// An async iteration builtin (DESIGN.md §7.8): the
/// `%AsyncFromSyncIteratorPrototype%` methods, and the internal builtins
/// behind the async record nodes and their promise reactions (not installed
/// on any intrinsic), called with `this` and `env` as below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AsyncIterOp {
    /// `GetIterator(this, async)`: `this` is the iterated value; returns
    /// its async iterator (an async-from-sync wrapper over its sync
    /// iterator when it has no `@@asyncIterator`).
    Open,
    /// The call of an async `IteratorStep`: `this` is the iterator, `env`
    /// its cached `next`; returns the (unawaited) call result.
    Step,
    /// The check of an async `IteratorStep`: `this` is the awaited step
    /// result; a `TypeError` unless an object, else the hole when
    /// `ToBoolean(this.done)`, else `this`.
    Complete,
    /// The call of `AsyncIteratorClose`: `this` is the iterator;
    /// `GetMethod(this, "return")` (the hole when absent) and its
    /// (unawaited) call result.
    Return,
    /// `%AsyncFromSyncIteratorPrototype%.next` / `return` / `throw`.
    FromSync(AsyncGenRequest),
    /// The fulfillment reaction of `AsyncFromSyncIteratorContinuation`
    /// (`env` is `done`): `v => ({ value: v, done })`.
    Unwrap,
    /// The rejection reaction of `AsyncFromSyncIteratorContinuation`
    /// (`env` is the sync iterator): close it, then rethrow the reason.
    CloseRejected,
    /// `Array.fromAsync` and its internal builtins.
    FromAsync(FromAsyncOp),
}

impl AsyncIterOp {
    /// The builtin's `name` (the internal ones are anonymous).
    fn name(self) -> &'static str {
        match self {
            Self::FromSync(request) => request.name(),
            Self::FromAsync(op) => op.name(),
            _ => "",
        }
    }

    /// Every op, in [`Builtin::ALL`] order.
    const ALL: [AsyncIterOp; 14] = [
        Self::Open,
        Self::Step,
        Self::Complete,
        Self::Return,
        Self::FromSync(AsyncGenRequest::Next),
        Self::FromSync(AsyncGenRequest::Return),
        Self::FromSync(AsyncGenRequest::Throw),
        Self::Unwrap,
        Self::CloseRejected,
        Self::FromAsync(FromAsyncOp::ALL[0]),
        Self::FromAsync(FromAsyncOp::ALL[1]),
        Self::FromAsync(FromAsyncOp::ALL[2]),
        Self::FromAsync(FromAsyncOp::ALL[3]),
        Self::FromAsync(FromAsyncOp::ALL[4]),
    ];
}

/// An internal builtin of the iteration protocol (DESIGN.md
/// §7.8), called by the record nodes and the consumers with `this` and
/// `env` as below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ProtocolOp {
    /// The protocol half of `GetIterator`: `this` is the iterated value,
    /// `env` its `@@iterator` method (`<x> is not iterable` unless
    /// callable); returns the iterator the call yields (a `TypeError` unless
    /// an object).
    Open,
    /// `IteratorStep`: `this` is the iterator, `env` its cached `next`;
    /// returns the result object, or the hole once `done`.
    Step,
    /// `IteratorClose` of a non-throw completion: `this` is the iterator;
    /// `GetMethod(this, "return")`, its call and the object check of its
    /// result.
    Close,
    /// `IterableToList`: `this` is the iterated value; returns a fresh array
    /// of the values its iterator yields.
    ToList,
}

/// An explicit-resource-management builtin (DESIGN.md §7.10.2, §7.10.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DisposalOp {
    /// `__dispose_method`: `GetDisposeMethod` of the resource in `this` for
    /// the lookup. Not installed on any intrinsic.
    Method(DisposeLookup),
    /// `%IteratorPrototype%[@@dispose]`.
    IteratorDispose,
    /// `%AsyncIteratorPrototype%[@@asyncDispose]`.
    AsyncIteratorDispose,
    /// A `DisposableStack` (`is_async` `false`) or `AsyncDisposableStack`
    /// constructor or prototype member.
    Stack { is_async: bool, op: StackOp },
    /// A step of the `disposeAsync()` state machine (`env` its state
    /// block). Not installed on any intrinsic.
    AsyncStep(AsyncDisposeStep),
}

/// A `DisposableStack` / `AsyncDisposableStack` member (DESIGN.md §7.10.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum StackOp {
    /// The constructor.
    Ctor,
    /// `get disposed`.
    Disposed,
    /// `use(value)`.
    Use,
    /// `adopt(value, onDispose)`.
    Adopt,
    /// `defer(onDispose)`.
    Defer,
    /// `move()`.
    Move,
    /// `dispose()` / `disposeAsync()` (also `@@dispose` / `@@asyncDispose`).
    Dispose,
}

impl StackOp {
    /// Every member, in builtin order.
    pub(super) const ALL: [StackOp; 7] = [
        Self::Ctor,
        Self::Disposed,
        Self::Use,
        Self::Adopt,
        Self::Defer,
        Self::Move,
        Self::Dispose,
    ];

    /// The member's key on the prototype (the constructor's global name).
    pub(super) fn key(self, is_async: bool) -> &'static str {
        match (self, is_async) {
            (Self::Ctor, false) => "DisposableStack",
            (Self::Ctor, true) => "AsyncDisposableStack",
            (Self::Disposed, _) => "disposed",
            (Self::Use, _) => "use",
            (Self::Adopt, _) => "adopt",
            (Self::Defer, _) => "defer",
            (Self::Move, _) => "move",
            (Self::Dispose, false) => "dispose",
            (Self::Dispose, true) => "disposeAsync",
        }
    }

    /// The function's `length`.
    fn length(self) -> u32 {
        match self {
            Self::Use | Self::Defer => 1,
            Self::Adopt => 2,
            Self::Ctor | Self::Disposed | Self::Move | Self::Dispose => 0,
        }
    }
}

/// A step of the `disposeAsync()` state machine (DESIGN.md §7.10.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AsyncDisposeStep {
    /// Dispose records from the top until one awaits, or settle the result
    /// promise.
    Run,
    /// The fulfillment reaction of an await: run on.
    Resume,
    /// The rejection reaction of an await: record the reason, run on.
    Reject,
}

/// The stack builtin `op` of the family `is_async`.
pub(super) const fn stack_builtin(is_async: bool, op: StackOp) -> Builtin {
    Builtin::Disposal(DisposalOp::Stack { is_async, op })
}

/// An iteration builtin: an iterator-creating method, a builtin iterator
/// prototype's `next`, or a `[@@iterator]` returning `this`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum IterOp {
    /// `%IteratorPrototype%[@@iterator]`: returns `this`.
    IteratorSelf,
    /// `%AsyncIteratorPrototype%[@@asyncIterator]`: returns `this`.
    AsyncIteratorSelf,
    /// `Array.prototype.keys` / `values` (also `[@@iterator]`) / `entries`.
    ArrayIter(IterKind),
    /// `Map.prototype.keys` / `values` / `entries` (also `[@@iterator]`), or
    /// `Set.prototype.values` (also `keys` and `[@@iterator]`) / `entries`.
    CollectionIter {
        /// `%Set.prototype%` rather than `%Map.prototype%`.
        set: bool,
        /// What the iterator yields.
        kind: IterKind,
    },
    /// `String.prototype[@@iterator]`.
    StringIterator,
    /// The `next` of a builtin iterator prototype.
    Next(IterFamily),
    /// An async iteration builtin (DESIGN.md §7.8).
    Async(AsyncIterOp),
}

impl IterOp {
    /// Every op but [`Self::Async`], in [`Builtin::ALL`] order.
    const ALL: [IterOp; 15] = [
        Self::IteratorSelf,
        Self::AsyncIteratorSelf,
        Self::ArrayIter(IterKind::Keys),
        Self::ArrayIter(IterKind::Values),
        Self::ArrayIter(IterKind::Entries),
        Self::CollectionIter {
            set: false,
            kind: IterKind::Keys,
        },
        Self::CollectionIter {
            set: false,
            kind: IterKind::Values,
        },
        Self::CollectionIter {
            set: false,
            kind: IterKind::Entries,
        },
        Self::CollectionIter {
            set: true,
            kind: IterKind::Values,
        },
        Self::CollectionIter {
            set: true,
            kind: IterKind::Entries,
        },
        Self::StringIterator,
        Self::Next(IterFamily::Array),
        Self::Next(IterFamily::String),
        Self::Next(IterFamily::Map),
        Self::Next(IterFamily::Set),
    ];

    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::IteratorSelf | Self::StringIterator => "[Symbol.iterator]",
            Self::AsyncIteratorSelf => "[Symbol.asyncIterator]",
            Self::ArrayIter(kind) | Self::CollectionIter { kind, .. } => kind.name(),
            Self::Next(_) => "next",
            Self::Async(op) => op.name(),
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::Async(
                AsyncIterOp::FromSync(_) | AsyncIterOp::Unwrap | AsyncIterOp::CloseRejected,
            ) => 1,
            Self::Async(AsyncIterOp::FromAsync(op)) => op.length(),
            _ => 0,
        }
    }

    /// The prototype holding this builtin under its string [`Self::name`]
    /// (the `[@@iterator]` ones are installed by `iterator_entries`).
    fn prototype(self) -> Option<Intrinsic> {
        match self {
            Self::ArrayIter(_) => Some(Intrinsic::Prototype(BuiltinCtor::Array)),
            Self::CollectionIter { set, .. } => Some(Intrinsic::Prototype(collection(set))),
            Self::Next(family) => Some(Intrinsic::IterPrototype(family)),
            Self::Async(AsyncIterOp::FromSync(_)) => {
                Some(Intrinsic::AsyncFromSyncIteratorPrototype)
            }
            Self::IteratorSelf
            | Self::AsyncIteratorSelf
            | Self::StringIterator
            | Self::Async(_) => None,
        }
    }
}

/// A `Date` builtin other than a field method ([`DateOp`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DateBodyOp {
    /// `Date.prototype.toJSON` (generic over any receiver).
    ToJson,
    /// `Date.prototype[@@toPrimitive]` (generic over any object; installed
    /// under its symbol key).
    ToPrimitive,
    /// The `Date.UTC` static.
    Utc,
    /// The `Date.parse` static: `ToString` of its argument, then
    /// [`Self::ParseString`].
    Parse,
    /// The internal string parser (not installed) behind `Date.parse` and
    /// `new Date(string)`: `this` is a string; returns its `TimeClip`ped time
    /// value, `NaN` for a format it does not accept.
    ParseString,
    /// A `Date.prototype` setter; `utc` for its `setUTC*` twin (the same
    /// body: the local time zone is UTC).
    Set {
        /// The field (or fields) the setter replaces.
        op: DateSetOp,
        /// Whether this is the `setUTC*` function.
        utc: bool,
    },
}

impl DateBodyOp {
    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::ToJson => "toJSON",
            Self::ToPrimitive => "[Symbol.toPrimitive]",
            Self::Utc => "UTC",
            Self::Parse => "parse",
            Self::ParseString => "",
            Self::Set { op, utc } => op.name(utc),
        }
    }
}

/// A `%Date.prototype%` setter, by the first field it replaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum DateSetOp {
    /// `setMilliseconds(ms)`.
    Milliseconds,
    /// `setSeconds(sec [, ms])`.
    Seconds,
    /// `setMinutes(min [, sec [, ms]])`.
    Minutes,
    /// `setHours(hour [, min [, sec [, ms]]])`.
    Hours,
    /// `setDate(date)`.
    Date,
    /// `setMonth(month [, date])`.
    Month,
    /// `setFullYear(year [, month [, date]])`.
    FullYear,
    /// `setTime(time)` (no `setUTC*` twin).
    Time,
    /// Annex B `setYear(year)` (no `setUTC*` twin).
    Year,
}

impl DateSetOp {
    /// The builtin's `name` (the `setUTC*` one for `utc`).
    fn name(self, utc: bool) -> &'static str {
        match (self, utc) {
            (Self::Milliseconds, false) => "setMilliseconds",
            (Self::Milliseconds, true) => "setUTCMilliseconds",
            (Self::Seconds, false) => "setSeconds",
            (Self::Seconds, true) => "setUTCSeconds",
            (Self::Minutes, false) => "setMinutes",
            (Self::Minutes, true) => "setUTCMinutes",
            (Self::Hours, false) => "setHours",
            (Self::Hours, true) => "setUTCHours",
            (Self::Date, false) => "setDate",
            (Self::Date, true) => "setUTCDate",
            (Self::Month, false) => "setMonth",
            (Self::Month, true) => "setUTCMonth",
            (Self::FullYear, false) => "setFullYear",
            (Self::FullYear, true) => "setUTCFullYear",
            (Self::Time, _) => "setTime",
            (Self::Year, _) => "setYear",
        }
    }

    /// The builtin's `length`: the number of fields it takes.
    pub(super) fn length(self) -> u32 {
        match self {
            Self::Milliseconds | Self::Date | Self::Time | Self::Year => 1,
            Self::Seconds | Self::Month => 2,
            Self::Minutes | Self::FullYear => 3,
            Self::Hours => 4,
        }
    }
}

/// A `Symbol` static or `%Symbol.prototype%` builtin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SymbolOp {
    /// `Symbol.for`.
    For,
    /// `Symbol.keyFor`.
    KeyFor,
    /// `Symbol.prototype.toString`.
    ToString,
    /// `Symbol.prototype.valueOf`.
    ValueOf,
    /// The getter of `Symbol.prototype.description`.
    Description,
    /// `Symbol.prototype[@@toPrimitive]`.
    ToPrimitive,
}

impl SymbolOp {
    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::For => "for",
            Self::KeyFor => "keyFor",
            Self::ToString => "toString",
            Self::ValueOf => "valueOf",
            Self::Description => "get description",
            Self::ToPrimitive => "[Symbol.toPrimitive]",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::For | Self::KeyFor | Self::ToPrimitive => 1,
            Self::ToString | Self::ValueOf | Self::Description => 0,
        }
    }
}

/// A `BigInt` static or `%BigInt.prototype%` method (DESIGN.md §6.10.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum BigIntOp {
    /// `BigInt.asIntN`.
    AsIntN,
    /// `BigInt.asUintN`.
    AsUintN,
    /// `BigInt.prototype.toString`.
    ToString,
    /// `BigInt.prototype.toLocaleString`.
    ToLocaleString,
    /// `BigInt.prototype.valueOf`.
    ValueOf,
}

impl BigIntOp {
    /// The builtin's `name`.
    fn name(self) -> &'static str {
        match self {
            Self::AsIntN => "asIntN",
            Self::AsUintN => "asUintN",
            Self::ToString => "toString",
            Self::ToLocaleString => "toLocaleString",
            Self::ValueOf => "valueOf",
        }
    }

    /// The builtin's `length`.
    fn length(self) -> u32 {
        match self {
            Self::AsIntN | Self::AsUintN => 2,
            Self::ToString | Self::ToLocaleString | Self::ValueOf => 0,
        }
    }
}

/// An async generator request (`%AsyncGeneratorPrototype%` method).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AsyncGenRequest {
    /// `next(v)`.
    Next,
    /// `throw(e)`.
    Throw,
    /// `return(v)`.
    Return,
}

impl AsyncGenRequest {
    /// The method's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Throw => "throw",
            Self::Return => "return",
        }
    }
}
/// A `Number` predicate static.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum NumberTest {
    /// `Number.isInteger`.
    Integer,
    /// `Number.isSafeInteger`.
    SafeInteger,
    /// `Number.isFinite`.
    Finite,
    /// `Number.isNaN`.
    NaN,
}

impl NumberTest {
    /// The static's name.
    fn name(self) -> &'static str {
        match self {
            Self::Integer => "isInteger",
            Self::SafeInteger => "isSafeInteger",
            Self::Finite => "isFinite",
            Self::NaN => "isNaN",
        }
    }
}

/// The name of a `%Function.prototype%` method.
fn function_name(builtin: Builtin) -> &'static str {
    match builtin {
        Builtin::Call => "call",
        Builtin::Apply => "apply",
        Builtin::Bind => "bind",
        Builtin::FunctionHasInstance => "[Symbol.hasInstance]",
        _ => "",
    }
}

/// The name of a `Math` method.
fn math_name(op: MathOp) -> &'static str {
    match op {
        MathOp::Floor => "floor",
        MathOp::Ceil => "ceil",
        MathOp::Round => "round",
        MathOp::Trunc => "trunc",
        MathOp::Abs => "abs",
        MathOp::Sqrt => "sqrt",
        MathOp::Min => "min",
        MathOp::Max => "max",
        MathOp::Pow => "pow",
        MathOp::Sign => "sign",
        MathOp::Hypot => "hypot",
        MathOp::Clz32 => "clz32",
        MathOp::Fround => "fround",
        MathOp::Imul => "imul",
        MathOp::Cbrt => "cbrt",
        MathOp::Log => "log",
        MathOp::Log2 => "log2",
        MathOp::Log10 => "log10",
        MathOp::Log1p => "log1p",
        MathOp::Exp => "exp",
        MathOp::Expm1 => "expm1",
        MathOp::Sin => "sin",
        MathOp::Cos => "cos",
        MathOp::Tan => "tan",
        MathOp::Asin => "asin",
        MathOp::Acos => "acos",
        MathOp::Atan => "atan",
        MathOp::Atan2 => "atan2",
        MathOp::Sinh => "sinh",
        MathOp::Cosh => "cosh",
        MathOp::Tanh => "tanh",
        MathOp::Asinh => "asinh",
        MathOp::Acosh => "acosh",
        MathOp::Atanh => "atanh",
        MathOp::Random => "random",
        MathOp::F16round => "f16round",
    }
}

/// An `Array.prototype` method that calls a predicate per index until it
/// decides the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ArrayFindOp {
    Find,
    FindIndex,
    FindLast,
    FindLastIndex,
    Some,
    Every,
}

impl ArrayFindOp {
    /// The method's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Find => "find",
            Self::FindIndex => "findIndex",
            Self::FindLast => "findLast",
            Self::FindLastIndex => "findLastIndex",
            Self::Some => "some",
            Self::Every => "every",
        }
    }
}

/// An `Object` static over property descriptors, integrity levels,
/// prototypes and own keys (DESIGN.md §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ReflectOp {
    DefineProperty,
    DefineProperties,
    GetOwnPropertyDescriptor,
    GetOwnPropertyDescriptors,
    PreventExtensions,
    IsExtensible,
    Seal,
    Freeze,
    IsSealed,
    IsFrozen,
    Create,
    GetPrototypeOf,
    SetPrototypeOf,
    GetOwnPropertyNames,
    GetOwnPropertySymbols,
    Assign,
    HasOwn,
    Is,
    FromEntries,
}

impl ReflectOp {
    /// Every op, in [`Builtin::ALL`] order.
    const ALL: [ReflectOp; 19] = [
        Self::DefineProperty,
        Self::DefineProperties,
        Self::GetOwnPropertyDescriptor,
        Self::GetOwnPropertyDescriptors,
        Self::PreventExtensions,
        Self::IsExtensible,
        Self::Seal,
        Self::Freeze,
        Self::IsSealed,
        Self::IsFrozen,
        Self::Create,
        Self::GetPrototypeOf,
        Self::SetPrototypeOf,
        Self::GetOwnPropertyNames,
        Self::GetOwnPropertySymbols,
        Self::Assign,
        Self::HasOwn,
        Self::Is,
        Self::FromEntries,
    ];

    /// The static's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::DefineProperty => "defineProperty",
            Self::DefineProperties => "defineProperties",
            Self::GetOwnPropertyDescriptor => "getOwnPropertyDescriptor",
            Self::GetOwnPropertyDescriptors => "getOwnPropertyDescriptors",
            Self::PreventExtensions => "preventExtensions",
            Self::IsExtensible => "isExtensible",
            Self::Seal => "seal",
            Self::Freeze => "freeze",
            Self::IsSealed => "isSealed",
            Self::IsFrozen => "isFrozen",
            Self::Create => "create",
            Self::GetPrototypeOf => "getPrototypeOf",
            Self::SetPrototypeOf => "setPrototypeOf",
            Self::GetOwnPropertyNames => "getOwnPropertyNames",
            Self::GetOwnPropertySymbols => "getOwnPropertySymbols",
            Self::Assign => "assign",
            Self::HasOwn => "hasOwn",
            Self::Is => "is",
            Self::FromEntries => "fromEntries",
        }
    }

    /// The static's `length`.
    fn length(self) -> u32 {
        match self {
            Self::DefineProperty => 3,
            Self::DefineProperties
            | Self::GetOwnPropertyDescriptor
            | Self::Create
            | Self::SetPrototypeOf
            | Self::Assign
            | Self::HasOwn
            | Self::Is => 2,
            _ => 1,
        }
    }
}
/// A `%WeakRef.prototype%` or `%FinalizationRegistry.prototype%` method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum WeakCellOp {
    /// `WeakRef.prototype.deref`.
    Deref,
    /// `FinalizationRegistry.prototype.register`.
    Register,
    /// `FinalizationRegistry.prototype.unregister`.
    Unregister,
}

/// An `Array.prototype` method that returns a changed copy of its receiver as
/// a plain array.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum ArrayCopyOp {
    With,
    ToReversed,
    ToSorted,
    ToSpliced,
}

impl ArrayCopyOp {
    /// The method's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::With => "with",
            Self::ToReversed => "toReversed",
            Self::ToSorted => "toSorted",
            Self::ToSpliced => "toSpliced",
        }
    }
}

/// The promise reactions an async generator registers (see
/// [`Builtin::AsyncGeneratorReaction`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum AsyncGenReaction {
    /// An awaited value fulfilled: resume the body with it.
    AwaitFulfilled,
    /// An awaited value rejected: throw the reason at the `await`.
    AwaitRejected,
    /// A `return(v)` value fulfilled: the request completes `{ v, done }`.
    ReturnFulfilled,
    /// A `return(v)` value rejected: the request rejects.
    ReturnRejected,
}

/// A generic `String.prototype` method, run in the guest on code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum StringOp {
    IndexOf,
    Includes,
    Slice,
    ToUpperCase,
    ToLowerCase,
    ToLocaleUpperCase,
    ToLocaleLowerCase,
    CharAt,
    Trim,
    TrimStart,
    TrimEnd,
    Repeat,
    StartsWith,
    EndsWith,
    PadStart,
    PadEnd,
    Substring,
    Split,
    At,
    CharCodeAt,
    CodePointAt,
    Concat,
    LastIndexOf,
    LocaleCompare,
    Normalize,
    Search,
    Match,
    MatchAll,
    Replace,
    ReplaceAll,
    IsWellFormed,
    ToWellFormed,
}

impl StringOp {
    /// The method's name.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::IndexOf => "indexOf",
            Self::Includes => "includes",
            Self::Slice => "slice",
            Self::ToUpperCase => "toUpperCase",
            Self::ToLowerCase => "toLowerCase",
            Self::ToLocaleUpperCase => "toLocaleUpperCase",
            Self::ToLocaleLowerCase => "toLocaleLowerCase",
            Self::CharAt => "charAt",
            Self::Trim => "trim",
            Self::TrimStart => "trimStart",
            Self::TrimEnd => "trimEnd",
            Self::Repeat => "repeat",
            Self::StartsWith => "startsWith",
            Self::EndsWith => "endsWith",
            Self::PadStart => "padStart",
            Self::PadEnd => "padEnd",
            Self::Substring => "substring",
            Self::Split => "split",
            Self::At => "at",
            Self::CharCodeAt => "charCodeAt",
            Self::CodePointAt => "codePointAt",
            Self::Concat => "concat",
            Self::LastIndexOf => "lastIndexOf",
            Self::LocaleCompare => "localeCompare",
            Self::Normalize => "normalize",
            Self::Search => "search",
            Self::Match => "match",
            Self::MatchAll => "matchAll",
            Self::Replace => "replace",
            Self::ReplaceAll => "replaceAll",
            Self::IsWellFormed => "isWellFormed",
            Self::ToWellFormed => "toWellFormed",
        }
    }

    /// The method's `length`.
    fn length(self) -> u32 {
        match self {
            Self::ToUpperCase
            | Self::ToLowerCase
            | Self::ToLocaleUpperCase
            | Self::ToLocaleLowerCase
            | Self::Trim
            | Self::TrimStart
            | Self::TrimEnd
            | Self::Normalize
            | Self::IsWellFormed
            | Self::ToWellFormed => 0,
            Self::Slice | Self::Substring | Self::Split | Self::Replace | Self::ReplaceAll => 2,
            _ => 1,
        }
    }
}

impl Builtin {
    /// Every builtin, in funcref-table (and `__fn_info`) order.
    pub(super) const ALL: [Builtin; 562] = [
        Self::FunctionPrototype,
        Self::HasOwnProperty,
        Self::ObjectToString,
        Self::ValueOf,
        Self::IsPrototypeOf,
        Self::PropertyIsEnumerable,
        Self::ToLocaleString,
        Self::DefineAccessor { set: false },
        Self::DefineAccessor { set: true },
        Self::LookupAccessor { set: false },
        Self::LookupAccessor { set: true },
        Self::ProtoGet,
        Self::ProtoSet,
        Self::Call,
        Self::Apply,
        Self::Bind,
        Self::FunctionToString,
        Self::FunctionHasInstance,
        Self::BoundCall,
        Self::ErrorToString,
        Self::Math(MathOp::Floor),
        Self::Math(MathOp::Ceil),
        Self::Math(MathOp::Round),
        Self::Math(MathOp::Trunc),
        Self::Math(MathOp::Abs),
        Self::Math(MathOp::Sqrt),
        Self::Math(MathOp::Min),
        Self::Math(MathOp::Max),
        Self::Math(MathOp::Pow),
        Self::Math(MathOp::Sign),
        Self::Math(MathOp::Hypot),
        Self::Math(MathOp::Clz32),
        Self::Math(MathOp::Fround),
        Self::Math(MathOp::Imul),
        Self::Math(MathOp::Cbrt),
        Self::Math(MathOp::Log),
        Self::Math(MathOp::Log2),
        Self::Math(MathOp::Log10),
        Self::Math(MathOp::Log1p),
        Self::Math(MathOp::Exp),
        Self::Math(MathOp::Expm1),
        Self::Math(MathOp::Sin),
        Self::Math(MathOp::Cos),
        Self::Math(MathOp::Tan),
        Self::Math(MathOp::Asin),
        Self::Math(MathOp::Acos),
        Self::Math(MathOp::Atan),
        Self::Math(MathOp::Atan2),
        Self::Math(MathOp::Sinh),
        Self::Math(MathOp::Cosh),
        Self::Math(MathOp::Tanh),
        Self::Math(MathOp::Asinh),
        Self::Math(MathOp::Acosh),
        Self::Math(MathOp::Atanh),
        Self::Math(MathOp::Random),
        Self::JsonStringify,
        Self::JsonParse,
        Self::ConsoleLog,
        Self::Ctor(BuiltinCtor::Object),
        Self::Ctor(BuiltinCtor::Function),
        Self::Ctor(BuiltinCtor::Array),
        Self::Ctor(BuiltinCtor::String),
        Self::Ctor(BuiltinCtor::Number),
        Self::Ctor(BuiltinCtor::Boolean),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::Error)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::TypeError)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::RangeError)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::ReferenceError)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::SyntaxError)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::EvalError)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::UriError)),
        Self::Ctor(BuiltinCtor::Error(ErrorKind::AggregateError)),
        Self::Ctor(BuiltinCtor::Map),
        Self::Ctor(BuiltinCtor::Set),
        Self::Ctor(BuiltinCtor::Promise),
        Self::Ctor(BuiltinCtor::Date),
        Self::Ctor(BuiltinCtor::Symbol),
        Self::Ctor(BuiltinCtor::Iterator),
        Self::Ctor(BuiltinCtor::WeakMap),
        Self::Ctor(BuiltinCtor::WeakSet),
        Self::Ctor(BuiltinCtor::WeakRef),
        Self::Ctor(BuiltinCtor::FinalizationRegistry),
        Self::ObjectStatic(ObjectBuiltinOp::Keys),
        Self::ObjectStatic(ObjectBuiltinOp::Values),
        Self::ObjectStatic(ObjectBuiltinOp::Entries),
        Self::ObjectReflect(ReflectOp::ALL[0]),
        Self::ObjectReflect(ReflectOp::ALL[1]),
        Self::ObjectReflect(ReflectOp::ALL[2]),
        Self::ObjectReflect(ReflectOp::ALL[3]),
        Self::ObjectReflect(ReflectOp::ALL[4]),
        Self::ObjectReflect(ReflectOp::ALL[5]),
        Self::ObjectReflect(ReflectOp::ALL[6]),
        Self::ObjectReflect(ReflectOp::ALL[7]),
        Self::ObjectReflect(ReflectOp::ALL[8]),
        Self::ObjectReflect(ReflectOp::ALL[9]),
        Self::ObjectReflect(ReflectOp::ALL[10]),
        Self::ObjectReflect(ReflectOp::ALL[11]),
        Self::ObjectReflect(ReflectOp::ALL[12]),
        Self::ObjectReflect(ReflectOp::ALL[13]),
        Self::ObjectReflect(ReflectOp::ALL[14]),
        Self::ObjectReflect(ReflectOp::ALL[15]),
        Self::ObjectReflect(ReflectOp::ALL[16]),
        Self::ObjectReflect(ReflectOp::ALL[17]),
        Self::ObjectReflect(ReflectOp::ALL[18]),
        Self::IsArray,
        Self::ArrayOf,
        Self::ArrayFrom,
        Self::PromiseStatic(PromiseStaticOp::Resolve),
        Self::PromiseStatic(PromiseStaticOp::Reject),
        Self::DateNow,
        Self::DateBody(DateBodyOp::Utc),
        Self::DateBody(DateBodyOp::Parse),
        Self::DateBody(DateBodyOp::ParseString),
        Self::ArrayPush,
        Self::ArrayPop,
        Self::ArrayHof(ArrayHofOp::Map),
        Self::ArrayHof(ArrayHofOp::Filter),
        Self::ArrayHof(ArrayHofOp::Reduce),
        Self::ArrayHof(ArrayHofOp::ForEach),
        Self::ArrayIndexOf,
        Self::ArrayIncludes,
        Self::ArrayJoin,
        Self::ArraySlice,
        Self::ArrayToString,
        Self::ArrayToLocaleString,
        Self::ArrayAt,
        Self::ArrayFind(ArrayFindOp::Find),
        Self::ArrayFind(ArrayFindOp::FindIndex),
        Self::ArrayFind(ArrayFindOp::FindLast),
        Self::ArrayFind(ArrayFindOp::FindLastIndex),
        Self::ArrayFind(ArrayFindOp::Some),
        Self::ArrayFind(ArrayFindOp::Every),
        Self::ArrayReduceRight,
        Self::ArrayLastIndexOf,
        Self::ArrayConcat,
        Self::ArrayFlat { map: false },
        Self::ArrayFlat { map: true },
        Self::ArraySplice,
        Self::ArraySort,
        Self::ArrayReverse,
        Self::ArrayShift,
        Self::ArrayUnshift,
        Self::ArrayFill,
        Self::ArrayCopyWithin,
        Self::ArrayCopy(ArrayCopyOp::With),
        Self::ArrayCopy(ArrayCopyOp::ToReversed),
        Self::ArrayCopy(ArrayCopyOp::ToSorted),
        Self::ArrayCopy(ArrayCopyOp::ToSpliced),
        Self::StringMethod(StringOp::IndexOf),
        Self::StringMethod(StringOp::Includes),
        Self::StringMethod(StringOp::Slice),
        Self::StringMethod(StringOp::ToUpperCase),
        Self::StringMethod(StringOp::ToLowerCase),
        Self::StringMethod(StringOp::ToLocaleUpperCase),
        Self::StringMethod(StringOp::ToLocaleLowerCase),
        Self::StringMethod(StringOp::CharAt),
        Self::StringMethod(StringOp::Trim),
        Self::StringMethod(StringOp::TrimStart),
        Self::StringMethod(StringOp::TrimEnd),
        Self::StringMethod(StringOp::Repeat),
        Self::StringMethod(StringOp::StartsWith),
        Self::StringMethod(StringOp::EndsWith),
        Self::StringMethod(StringOp::PadStart),
        Self::StringMethod(StringOp::PadEnd),
        Self::StringMethod(StringOp::Substring),
        Self::StringMethod(StringOp::Split),
        Self::StringMethod(StringOp::At),
        Self::StringMethod(StringOp::CharCodeAt),
        Self::StringMethod(StringOp::CodePointAt),
        Self::StringMethod(StringOp::Concat),
        Self::StringMethod(StringOp::LastIndexOf),
        Self::StringMethod(StringOp::LocaleCompare),
        Self::StringMethod(StringOp::Normalize),
        Self::StringMethod(StringOp::Search),
        Self::StringMethod(StringOp::Match),
        Self::StringMethod(StringOp::MatchAll),
        Self::StringMethod(StringOp::Replace),
        Self::StringMethod(StringOp::ReplaceAll),
        Self::StringMethod(StringOp::IsWellFormed),
        Self::StringMethod(StringOp::ToWellFormed),
        Self::StringToString,
        Self::StringValueOf,
        Self::StringFromCharCode,
        Self::StringFromCodePoint,
        Self::StringRaw,
        Self::NumberToString,
        Self::NumberValueOf,
        Self::NumberToFixed,
        Self::NumberToExponential,
        Self::NumberToPrecision,
        Self::NumberToLocaleString,
        Self::NumberIs(NumberTest::Integer),
        Self::NumberIs(NumberTest::SafeInteger),
        Self::NumberIs(NumberTest::Finite),
        Self::NumberIs(NumberTest::NaN),
        Self::BooleanToString,
        Self::BooleanValueOf,
        Self::DateMethod(DateOp::ToString),
        Self::DateMethod(DateOp::GetTime),
        Self::DateMethod(DateOp::ValueOf),
        Self::DateMethod(DateOp::GetFullYear),
        Self::DateMethod(DateOp::GetMonth),
        Self::DateMethod(DateOp::GetDate),
        Self::DateMethod(DateOp::GetDay),
        Self::DateMethod(DateOp::GetHours),
        Self::DateMethod(DateOp::GetMinutes),
        Self::DateMethod(DateOp::GetSeconds),
        Self::DateMethod(DateOp::GetMilliseconds),
        Self::DateMethod(DateOp::GetTimezoneOffset),
        Self::DateMethod(DateOp::GetUtcFullYear),
        Self::DateMethod(DateOp::GetUtcMonth),
        Self::DateMethod(DateOp::GetUtcDate),
        Self::DateMethod(DateOp::GetUtcDay),
        Self::DateMethod(DateOp::GetUtcHours),
        Self::DateMethod(DateOp::GetUtcMinutes),
        Self::DateMethod(DateOp::GetUtcSeconds),
        Self::DateMethod(DateOp::GetUtcMilliseconds),
        Self::DateMethod(DateOp::GetYear),
        Self::DateMethod(DateOp::ToIsoString),
        Self::DateMethod(DateOp::ToDateString),
        Self::DateMethod(DateOp::ToTimeString),
        Self::DateMethod(DateOp::ToUtcString),
        Self::DateMethod(DateOp::ToLocaleString),
        Self::DateMethod(DateOp::ToLocaleDateString),
        Self::DateMethod(DateOp::ToLocaleTimeString),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Milliseconds,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Seconds,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Minutes,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Hours,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Date,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Month,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::FullYear,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Milliseconds,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Seconds,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Minutes,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Hours,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Date,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Month,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::FullYear,
            utc: true,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Time,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::Set {
            op: DateSetOp::Year,
            utc: false,
        }),
        Self::DateBody(DateBodyOp::ToJson),
        Self::DateBody(DateBodyOp::ToPrimitive),
        Self::CollectionOp {
            set: false,
            op: MapOp::Get,
        },
        Self::CollectionOp {
            set: false,
            op: MapOp::Set,
        },
        Self::CollectionOp {
            set: false,
            op: MapOp::Has,
        },
        Self::CollectionOp {
            set: false,
            op: MapOp::Delete,
        },
        Self::CollectionOp {
            set: false,
            op: MapOp::Clear,
        },
        Self::CollectionForEach { set: false },
        Self::CollectionSize { set: false },
        Self::CollectionOp {
            set: true,
            op: MapOp::Add,
        },
        Self::CollectionOp {
            set: true,
            op: MapOp::Has,
        },
        Self::CollectionOp {
            set: true,
            op: MapOp::Delete,
        },
        Self::CollectionOp {
            set: true,
            op: MapOp::Clear,
        },
        Self::CollectionForEach { set: true },
        Self::CollectionSize { set: true },
        Self::SetMethod(SetMethodOp::ALL[0]),
        Self::SetMethod(SetMethodOp::ALL[1]),
        Self::SetMethod(SetMethodOp::ALL[2]),
        Self::SetMethod(SetMethodOp::ALL[3]),
        Self::SetMethod(SetMethodOp::ALL[4]),
        Self::SetMethod(SetMethodOp::ALL[5]),
        Self::SetMethod(SetMethodOp::ALL[6]),
        Self::WeakOp {
            set: false,
            op: MapOp::Delete,
        },
        Self::WeakOp {
            set: false,
            op: MapOp::Get,
        },
        Self::WeakOp {
            set: false,
            op: MapOp::Has,
        },
        Self::WeakOp {
            set: false,
            op: MapOp::Set,
        },
        Self::WeakOp {
            set: true,
            op: MapOp::Add,
        },
        Self::WeakOp {
            set: true,
            op: MapOp::Delete,
        },
        Self::WeakOp {
            set: true,
            op: MapOp::Has,
        },
        Self::WeakCell(WeakCellOp::Deref),
        Self::WeakCell(WeakCellOp::Register),
        Self::WeakCell(WeakCellOp::Unregister),
        Self::PromiseThen,
        Self::PromiseCatch,
        Self::PromiseFinally,
        Self::GeneratorNext,
        Self::GeneratorReturn,
        Self::GeneratorThrow,
        Self::AsyncGeneratorMethod(AsyncGenRequest::Next),
        Self::AsyncGeneratorMethod(AsyncGenRequest::Return),
        Self::AsyncGeneratorMethod(AsyncGenRequest::Throw),
        Self::AsyncGeneratorDrain,
        Self::AsyncGeneratorStep,
        Self::AsyncGeneratorReaction(AsyncGenReaction::AwaitFulfilled),
        Self::AsyncGeneratorReaction(AsyncGenReaction::AwaitRejected),
        Self::AsyncGeneratorReaction(AsyncGenReaction::ReturnFulfilled),
        Self::AsyncGeneratorReaction(AsyncGenReaction::ReturnRejected),
        Self::ThrowTypeError,
        Self::MethodCall,
        Self::Protocol(ProtocolOp::Open),
        Self::Protocol(ProtocolOp::Step),
        Self::Protocol(ProtocolOp::Close),
        Self::Protocol(ProtocolOp::ToList),
        Self::IsNaN,
        Self::IsFinite,
        Self::ParseFloat,
        Self::ParseInt,
        Self::Uri(UriOp::ALL[0]),
        Self::Uri(UriOp::ALL[1]),
        Self::Uri(UriOp::ALL[2]),
        Self::Uri(UriOp::ALL[3]),
        Self::Symbol(SymbolOp::For),
        Self::Symbol(SymbolOp::KeyFor),
        Self::Symbol(SymbolOp::ToString),
        Self::Symbol(SymbolOp::ValueOf),
        Self::Symbol(SymbolOp::Description),
        Self::Symbol(SymbolOp::ToPrimitive),
        Self::Iter(IterOp::ALL[0]),
        Self::Iter(IterOp::ALL[1]),
        Self::Iter(IterOp::ALL[2]),
        Self::Iter(IterOp::ALL[3]),
        Self::Iter(IterOp::ALL[4]),
        Self::Iter(IterOp::ALL[5]),
        Self::Iter(IterOp::ALL[6]),
        Self::Iter(IterOp::ALL[7]),
        Self::Iter(IterOp::ALL[8]),
        Self::Iter(IterOp::ALL[9]),
        Self::Iter(IterOp::ALL[10]),
        Self::Iter(IterOp::ALL[11]),
        Self::Iter(IterOp::ALL[12]),
        Self::Iter(IterOp::ALL[13]),
        Self::Iter(IterOp::ALL[14]),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[0])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[1])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[2])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[3])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[4])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[5])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[6])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[7])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[8])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[9])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[10])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[11])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[12])),
        Self::Iter(IterOp::Async(AsyncIterOp::ALL[13])),
        Self::Species(SpeciesOp::ALL[0]),
        Self::Species(SpeciesOp::ALL[1]),
        Self::Species(SpeciesOp::ALL[2]),
        Self::Species(SpeciesOp::ALL[3]),
        Self::Species(SpeciesOp::ALL[4]),
        Self::Species(SpeciesOp::ALL[5]),
        Self::Species(SpeciesOp::ALL[6]),
        Self::Species(SpeciesOp::ALL[7]),
        Self::Species(SpeciesOp::ALL[8]),
        Self::Species(SpeciesOp::ALL[9]),
        Self::Species(SpeciesOp::ALL[10]),
        Self::Iterator(IteratorOp::ALL[0]),
        Self::Iterator(IteratorOp::ALL[1]),
        Self::Iterator(IteratorOp::ALL[2]),
        Self::Iterator(IteratorOp::ALL[3]),
        Self::Iterator(IteratorOp::ALL[4]),
        Self::Iterator(IteratorOp::ALL[5]),
        Self::Iterator(IteratorOp::ALL[6]),
        Self::Iterator(IteratorOp::ALL[7]),
        Self::Iterator(IteratorOp::ALL[8]),
        Self::Iterator(IteratorOp::ALL[9]),
        Self::Iterator(IteratorOp::ALL[10]),
        Self::Iterator(IteratorOp::ALL[11]),
        Self::Iterator(IteratorOp::ALL[12]),
        Self::Iterator(IteratorOp::ALL[13]),
        Self::Iterator(IteratorOp::ALL[14]),
        Self::Iterator(IteratorOp::ALL[15]),
        Self::Iterator(IteratorOp::ALL[16]),
        Self::Iterator(IteratorOp::ALL[17]),
        Self::Iterator(IteratorOp::ALL[18]),
        Self::Iterator(IteratorOp::ALL[19]),
        Self::Iterator(IteratorOp::ALL[20]),
        Self::Iterator(IteratorOp::ALL[21]),
        Self::Iterator(IteratorOp::ALL[22]),
        Self::Iterator(IteratorOp::ALL[23]),
        Self::Iterator(IteratorOp::ALL[24]),
        Self::Iterator(IteratorOp::ALL[25]),
        Self::Iterator(IteratorOp::ALL[26]),
        Self::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::ALL[0])),
        Self::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::ALL[1])),
        Self::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::ALL[2])),
        Self::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::ALL[3])),
        Self::Species(SpeciesOp::ALL[11]),
        Self::Species(SpeciesOp::ALL[12]),
        Self::Species(SpeciesOp::ALL[13]),
        Self::Species(SpeciesOp::ALL[14]),
        Self::MathSumPrecise,
        Self::Ctor(BuiltinCtor::ArrayBuffer),
        Self::ArrayBuffer(ArrayBufferOp::ALL[0]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[1]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[2]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[3]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[4]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[5]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[6]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[7]),
        Self::ArrayBuffer(ArrayBufferOp::ALL[8]),
        Self::Species(SpeciesOp::Getter(BuiltinCtor::ArrayBuffer)),
        Self::Ctor(BuiltinCtor::DataView),
        Self::DataView(DataViewOp::Buffer),
        Self::DataView(DataViewOp::ByteLength),
        Self::DataView(DataViewOp::ByteOffset),
        Self::DataView(DataViewOp::Get(ElementKind::Int8)),
        Self::DataView(DataViewOp::Set(ElementKind::Int8)),
        Self::DataView(DataViewOp::Get(ElementKind::Uint8)),
        Self::DataView(DataViewOp::Set(ElementKind::Uint8)),
        Self::DataView(DataViewOp::Get(ElementKind::Int16)),
        Self::DataView(DataViewOp::Set(ElementKind::Int16)),
        Self::DataView(DataViewOp::Get(ElementKind::Uint16)),
        Self::DataView(DataViewOp::Set(ElementKind::Uint16)),
        Self::DataView(DataViewOp::Get(ElementKind::Int32)),
        Self::DataView(DataViewOp::Set(ElementKind::Int32)),
        Self::DataView(DataViewOp::Get(ElementKind::Uint32)),
        Self::DataView(DataViewOp::Set(ElementKind::Uint32)),
        Self::DataView(DataViewOp::Get(ElementKind::Float32)),
        Self::DataView(DataViewOp::Set(ElementKind::Float32)),
        Self::DataView(DataViewOp::Get(ElementKind::Float64)),
        Self::DataView(DataViewOp::Set(ElementKind::Float64)),
        Self::Proxy(ProxyOp::Ctor),
        Self::Proxy(ProxyOp::Revocable),
        Self::Proxy(ProxyOp::Revoke),
        Self::Proxy(ProxyOp::Call),
        Self::Ctor(BuiltinCtor::TypedArray),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Int8)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Uint8)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Uint8Clamped)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Int16)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Uint16)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Int32)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Uint32)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Float32)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Float64)),
        Self::TypedArray(TypedArrayOp::ALL[0]),
        Self::TypedArray(TypedArrayOp::ALL[1]),
        Self::TypedArray(TypedArrayOp::ALL[2]),
        Self::TypedArray(TypedArrayOp::ALL[3]),
        Self::TypedArray(TypedArrayOp::ALL[4]),
        Self::TypedArray(TypedArrayOp::ALL[5]),
        Self::TypedArray(TypedArrayOp::ALL[6]),
        Self::TypedArray(TypedArrayOp::ALL[7]),
        Self::TypedArray(TypedArrayOp::ALL[8]),
        Self::TypedArray(TypedArrayOp::ALL[9]),
        Self::Species(SpeciesOp::Getter(BuiltinCtor::TypedArray)),
        Self::Reflect(ReflectFn::ALL[0]),
        Self::Reflect(ReflectFn::ALL[1]),
        Self::Reflect(ReflectFn::ALL[2]),
        Self::Reflect(ReflectFn::ALL[3]),
        Self::Reflect(ReflectFn::ALL[4]),
        Self::Reflect(ReflectFn::ALL[5]),
        Self::Reflect(ReflectFn::ALL[6]),
        Self::Reflect(ReflectFn::ALL[7]),
        Self::Reflect(ReflectFn::ALL[8]),
        Self::Reflect(ReflectFn::ALL[9]),
        Self::Reflect(ReflectFn::ALL[10]),
        Self::Reflect(ReflectFn::ALL[11]),
        Self::Reflect(ReflectFn::ALL[12]),
        Self::Ctor(BuiltinCtor::BigInt),
        Self::BigInt(BigIntOp::AsIntN),
        Self::BigInt(BigIntOp::AsUintN),
        Self::BigInt(BigIntOp::ToString),
        Self::BigInt(BigIntOp::ToLocaleString),
        Self::BigInt(BigIntOp::ValueOf),
        Self::TypedArray(TypedArrayOp::ALL[10]),
        Self::TypedArray(TypedArrayOp::ALL[11]),
        Self::TypedArray(TypedArrayOp::ALL[12]),
        Self::TypedArray(TypedArrayOp::ALL[13]),
        Self::TypedArray(TypedArrayOp::ALL[14]),
        Self::TypedArray(TypedArrayOp::ALL[15]),
        Self::TypedArray(TypedArrayOp::ALL[16]),
        Self::TypedArray(TypedArrayOp::ALL[17]),
        Self::TypedArray(TypedArrayOp::ALL[18]),
        Self::TypedArray(TypedArrayOp::ALL[19]),
        Self::TypedArray(TypedArrayOp::ALL[20]),
        Self::TypedArray(TypedArrayOp::ALL[21]),
        Self::TypedArray(TypedArrayOp::ALL[22]),
        Self::TypedArray(TypedArrayOp::ALL[23]),
        Self::TypedArray(TypedArrayOp::ALL[24]),
        Self::TypedArray(TypedArrayOp::ALL[25]),
        Self::TypedArray(TypedArrayOp::ALL[26]),
        Self::TypedArray(TypedArrayOp::ALL[27]),
        Self::TypedArray(TypedArrayOp::ALL[28]),
        Self::TypedArray(TypedArrayOp::ALL[29]),
        Self::TypedArray(TypedArrayOp::ALL[30]),
        Self::TypedArray(TypedArrayOp::ALL[31]),
        Self::TypedArray(TypedArrayOp::ALL[32]),
        Self::TypedArray(TypedArrayOp::ALL[33]),
        Self::TypedArray(TypedArrayOp::ALL[34]),
        Self::TypedArray(TypedArrayOp::ALL[35]),
        Self::TypedArray(TypedArrayOp::ALL[36]),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::BigInt64)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::BigUint64)),
        Self::DataView(DataViewOp::Get(ElementKind::BigInt64)),
        Self::DataView(DataViewOp::Set(ElementKind::BigInt64)),
        Self::DataView(DataViewOp::Get(ElementKind::BigUint64)),
        Self::DataView(DataViewOp::Set(ElementKind::BigUint64)),
        Self::Ctor(BuiltinCtor::Typed(ElementKind::Float16)),
        Self::DataView(DataViewOp::Get(ElementKind::Float16)),
        Self::DataView(DataViewOp::Set(ElementKind::Float16)),
        Self::Math(MathOp::F16round),
        Self::Base64(Base64Op::FromBase64),
        Self::Base64(Base64Op::FromHex),
        Self::Base64(Base64Op::ToBase64),
        Self::Base64(Base64Op::ToHex),
        Self::Base64(Base64Op::SetFromBase64),
        Self::Base64(Base64Op::SetFromHex),
        Self::RegExp(RegExpOp::ALL[0]),
        Self::RegExp(RegExpOp::ALL[1]),
        Self::RegExp(RegExpOp::ALL[2]),
        Self::RegExp(RegExpOp::ALL[3]),
        Self::RegExp(RegExpOp::ALL[4]),
        Self::RegExp(RegExpOp::ALL[5]),
        Self::RegExp(RegExpOp::ALL[6]),
        Self::RegExp(RegExpOp::ALL[7]),
        Self::RegExp(RegExpOp::ALL[8]),
        Self::RegExp(RegExpOp::ALL[9]),
        Self::RegExp(RegExpOp::ALL[10]),
        Self::RegExp(RegExpOp::ALL[11]),
        Self::RegExp(RegExpOp::ALL[12]),
        Self::RegExp(RegExpOp::ALL[13]),
        Self::RegExp(RegExpOp::ALL[14]),
        Self::RegExp(RegExpOp::ALL[15]),
        Self::RegExp(RegExpOp::ALL[16]),
        Self::RegExp(RegExpOp::ALL[17]),
        Self::RegExp(RegExpOp::ALL[18]),
        Self::RegExp(RegExpOp::ALL[19]),
        Self::RegExp(RegExpOp::ALL[20]),
        Self::RegExp(RegExpOp::ALL[21]),
        Self::PromiseStatic(PromiseStaticOp::Try),
        Self::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::ALL[4])),
        Self::PromiseStatic(PromiseStaticOp::Combinator(CombinatorOp::ALL[5])),
        Self::Species(SpeciesOp::ALL[15]),
        Self::Species(SpeciesOp::ALL[16]),
        Self::Species(SpeciesOp::ALL[17]),
        Self::ErrorIsError,
        Self::Ctor(BuiltinCtor::Error(ErrorKind::SuppressedError)),
        Self::Disposal(DisposalOp::Method(DisposeLookup::ALL[0])),
        Self::Disposal(DisposalOp::Method(DisposeLookup::ALL[1])),
        Self::Disposal(DisposalOp::Method(DisposeLookup::ALL[2])),
        Self::Disposal(DisposalOp::IteratorDispose),
        Self::Disposal(DisposalOp::AsyncIteratorDispose),
        Self::JsonRawJson,
        Self::JsonIsRawJson,
        Self::MapUpsert {
            weak: false,
            computed: false,
        },
        Self::MapUpsert {
            weak: false,
            computed: true,
        },
        Self::MapUpsert {
            weak: true,
            computed: false,
        },
        Self::MapUpsert {
            weak: true,
            computed: true,
        },
        Self::GroupBy { map: false },
        Self::GroupBy { map: true },
        stack_builtin(false, StackOp::ALL[0]),
        stack_builtin(false, StackOp::ALL[1]),
        stack_builtin(false, StackOp::ALL[2]),
        stack_builtin(false, StackOp::ALL[3]),
        stack_builtin(false, StackOp::ALL[4]),
        stack_builtin(false, StackOp::ALL[5]),
        stack_builtin(false, StackOp::ALL[6]),
        stack_builtin(true, StackOp::ALL[0]),
        stack_builtin(true, StackOp::ALL[1]),
        stack_builtin(true, StackOp::ALL[2]),
        stack_builtin(true, StackOp::ALL[3]),
        stack_builtin(true, StackOp::ALL[4]),
        stack_builtin(true, StackOp::ALL[5]),
        stack_builtin(true, StackOp::ALL[6]),
        Self::Disposal(DisposalOp::AsyncStep(AsyncDisposeStep::Run)),
        Self::Disposal(DisposalOp::AsyncStep(AsyncDisposeStep::Resume)),
        Self::Disposal(DisposalOp::AsyncStep(AsyncDisposeStep::Reject)),
    ];

    /// The function's `name`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::FunctionPrototype
            | Self::ThrowTypeError
            | Self::MethodCall
            | Self::BoundCall
            | Self::Protocol(_)
            | Self::Disposal(DisposalOp::Method(_) | DisposalOp::AsyncStep(_))
            | Self::AsyncGeneratorDrain
            | Self::AsyncGeneratorStep
            | Self::AsyncGeneratorReaction(_)
            | Self::Proxy(ProxyOp::Revoke | ProxyOp::Call) => "",
            Self::Disposal(DisposalOp::IteratorDispose) => "[Symbol.dispose]",
            Self::Disposal(DisposalOp::AsyncIteratorDispose) => "[Symbol.asyncDispose]",
            Self::Disposal(DisposalOp::Stack {
                op: StackOp::Disposed,
                ..
            }) => "get disposed",
            Self::Disposal(DisposalOp::Stack { is_async, op }) => op.key(is_async),
            Self::ProtoGet => "get __proto__",
            Self::ProtoSet => "set __proto__",
            Self::CollectionSize { .. } => "get size",
            Self::Species(op) => op.name(),
            Self::Iterator(op) => op.name(),
            Self::ArrayBuffer(op) => op.name(),
            Self::DataView(op) => op.name(),
            Self::TypedArray(op) => op.name(),
            Self::Reflect(op) => op.name(),
            Self::RegExp(op) => op.name(),
            Self::JsonRawJson => "rawJSON",
            Self::JsonIsRawJson => "isRawJSON",
            Self::MapUpsert {
                computed: false, ..
            } => "getOrInsert",
            Self::MapUpsert { computed: true, .. } => "getOrInsertComputed",
            Self::GroupBy { .. } => "groupBy",
            method => method.method_name(),
        }
    }

    /// The `name` of a builtin installed as a method, static or constructor
    /// (the anonymous and accessor builtins are named by [`Self::name`]).
    fn method_name(self) -> &'static str {
        match self {
            Self::HasOwnProperty => "hasOwnProperty",
            Self::IsPrototypeOf => "isPrototypeOf",
            Self::PropertyIsEnumerable => "propertyIsEnumerable",
            Self::DefineAccessor { set: false } => "__defineGetter__",
            Self::DefineAccessor { set: true } => "__defineSetter__",
            Self::LookupAccessor { set: false } => "__lookupGetter__",
            Self::LookupAccessor { set: true } => "__lookupSetter__",
            Self::ObjectToString
            | Self::ErrorToString
            | Self::ArrayToString
            | Self::StringToString
            | Self::NumberToString
            | Self::BooleanToString
            | Self::FunctionToString => "toString",
            Self::ValueOf | Self::StringValueOf | Self::NumberValueOf | Self::BooleanValueOf => {
                "valueOf"
            }
            Self::Symbol(op) => op.name(),
            Self::BigInt(op) => op.name(),
            Self::Base64(op) => op.name(),
            Self::Uri(op) => op.name(),
            Self::DateMethod(op) => op.name(),
            Self::DateBody(op) => op.name(),
            Self::CollectionOp { op, .. } | Self::WeakOp { op, .. } => op.name(),
            Self::SetMethod(op) => op.name(),
            Self::WeakCell(WeakCellOp::Deref) => "deref",
            Self::WeakCell(WeakCellOp::Register) => "register",
            Self::WeakCell(WeakCellOp::Unregister) => "unregister",
            Self::PromiseThen => "then",
            Self::PromiseCatch => "catch",
            Self::PromiseFinally => "finally",
            Self::GeneratorNext => "next",
            Self::GeneratorReturn => "return",
            Self::GeneratorThrow => "throw",
            Self::AsyncGeneratorMethod(request) => request.name(),
            Self::StringMethod(op) => op.name(),
            Self::StringFromCharCode => "fromCharCode",
            Self::StringFromCodePoint => "fromCodePoint",
            Self::StringRaw => "raw",
            Self::Call | Self::Apply | Self::Bind | Self::FunctionHasInstance => {
                function_name(self)
            }
            Self::Math(op) => math_name(op),
            Self::NumberToFixed => "toFixed",
            Self::NumberToExponential => "toExponential",
            Self::NumberToPrecision => "toPrecision",
            Self::ToLocaleString | Self::NumberToLocaleString | Self::ArrayToLocaleString => {
                "toLocaleString"
            }
            Self::NumberIs(test) => test.name(),
            Self::ParseFloat => "parseFloat",
            Self::ParseInt => "parseInt",
            Self::JsonStringify => "stringify",
            Self::JsonParse => "parse",
            Self::ConsoleLog => "log",
            Self::Ctor(ctor) => ctor.name(),
            Self::ObjectStatic(ObjectBuiltinOp::Keys | ObjectBuiltinOp::ForInKeys) => "keys",
            Self::ObjectStatic(ObjectBuiltinOp::Values) => "values",
            Self::ObjectStatic(ObjectBuiltinOp::Entries) => "entries",
            Self::ObjectReflect(op) => op.name(),
            Self::IsArray => "isArray",
            Self::ErrorIsError => "isError",
            Self::ArrayOf => "of",
            Self::ArrayFrom => "from",
            Self::PromiseStatic(op) => op.name(),
            Self::MathSumPrecise => "sumPrecise",
            Self::Proxy(ProxyOp::Ctor) => "Proxy",
            Self::Proxy(ProxyOp::Revocable) => "revocable",
            Self::DateNow => "now",
            Self::ArrayPush => "push",
            Self::ArrayPop => "pop",
            Self::ArrayHof(ArrayHofOp::Map) => "map",
            Self::ArrayHof(ArrayHofOp::Filter) => "filter",
            Self::ArrayHof(ArrayHofOp::Reduce) => "reduce",
            Self::ArrayHof(ArrayHofOp::ForEach) | Self::CollectionForEach { .. } => "forEach",
            Self::ArrayIndexOf => "indexOf",
            Self::ArrayIncludes => "includes",
            Self::ArrayJoin => "join",
            Self::ArraySlice => "slice",
            Self::ArrayAt => "at",
            Self::ArrayFind(op) => op.name(),
            Self::ArrayReduceRight => "reduceRight",
            Self::ArrayLastIndexOf => "lastIndexOf",
            Self::ArrayConcat => "concat",
            Self::ArrayFlat { map: false } => "flat",
            Self::ArrayFlat { map: true } => "flatMap",
            Self::ArraySplice => "splice",
            Self::ArraySort => "sort",
            Self::ArrayReverse => "reverse",
            Self::ArrayShift => "shift",
            Self::ArrayUnshift => "unshift",
            Self::ArrayFill => "fill",
            Self::ArrayCopyWithin => "copyWithin",
            Self::ArrayCopy(op) => op.name(),
            Self::IsNaN => "isNaN",
            Self::IsFinite => "isFinite",
            Self::Iter(op) => op.name(),
            _ => "",
        }
    }

    /// The function's `length`.
    pub(super) fn length(self) -> u32 {
        match self {
            Self::FunctionPrototype
            | Self::ThrowTypeError
            | Self::MethodCall
            | Self::BoundCall
            | Self::Protocol(_)
            | Self::Disposal(
                DisposalOp::Method(_)
                | DisposalOp::IteratorDispose
                | DisposalOp::AsyncIteratorDispose
                | DisposalOp::AsyncStep(AsyncDisposeStep::Run),
            )
            | Self::AsyncGeneratorDrain
            | Self::AsyncGeneratorStep
            | Self::Proxy(ProxyOp::Revoke | ProxyOp::Call)
            | Self::FunctionToString
            | Self::StringToString
            | Self::StringValueOf
            | Self::NumberValueOf
            | Self::NumberToLocaleString
            | Self::Math(MathOp::Random)
            | Self::BooleanToString
            | Self::BooleanValueOf
            | Self::ObjectToString
            | Self::ValueOf
            | Self::ToLocaleString
            | Self::ErrorToString
            | Self::ArrayToString
            | Self::ArrayToLocaleString
            | Self::DateMethod(_)
            | Self::CollectionSize { .. }
            | Self::WeakCell(WeakCellOp::Deref)
            | Self::ProtoGet
            | Self::CollectionOp {
                op: MapOp::Clear, ..
            }
            | Self::ConsoleLog
            | Self::DateNow
            | Self::ArrayPop
            | Self::ArrayOf
            | Self::ArrayFlat { map: false }
            | Self::ArrayReverse
            | Self::ArrayShift
            | Self::ArrayCopy(ArrayCopyOp::ToReversed)
            | Self::Ctor(
                BuiltinCtor::Map
                | BuiltinCtor::Set
                | BuiltinCtor::Symbol
                | BuiltinCtor::Iterator
                | BuiltinCtor::WeakMap
                | BuiltinCtor::WeakSet
                | BuiltinCtor::TypedArray,
            ) => 0,
            Self::Iter(op) => op.length(),
            Self::Ctor(BuiltinCtor::Date) | Self::DateBody(DateBodyOp::Utc) => 7,
            Self::DateBody(DateBodyOp::Set { op, .. }) => op.length(),
            Self::Math(
                MathOp::Min
                | MathOp::Max
                | MathOp::Pow
                | MathOp::Hypot
                | MathOp::Atan2
                | MathOp::Imul,
            )
            | Self::Ctor(BuiltinCtor::Error(ErrorKind::AggregateError))
            | Self::ParseInt
            | Self::Apply
            | Self::JsonParse
            | Self::ArraySlice
            | Self::ArraySplice
            | Self::ArrayCopyWithin
            | Self::ArrayCopy(ArrayCopyOp::With | ArrayCopyOp::ToSpliced)
            | Self::CollectionOp { op: MapOp::Set, .. }
            | Self::WeakOp { op: MapOp::Set, .. }
            | Self::MapUpsert { .. }
            | Self::GroupBy { .. }
            | Self::WeakCell(WeakCellOp::Register)
            | Self::PromiseThen
            | Self::DefineAccessor { .. }
            | Self::Proxy(ProxyOp::Ctor | ProxyOp::Revocable) => 2,
            Self::StringMethod(op) => op.length(),
            Self::ObjectReflect(op) => op.length(),
            Self::Symbol(op) => op.length(),
            Self::BigInt(op) => op.length(),
            Self::Base64(op) => op.length(),
            Self::Species(op) => op.length(),
            Self::Iterator(op) => op.length(),
            Self::ArrayBuffer(op) => op.length(),
            Self::DataView(op) => op.length(),
            Self::TypedArray(op) => op.length(),
            Self::Reflect(op) => op.length(),
            Self::RegExp(op) => op.length(),
            Self::Disposal(DisposalOp::Stack { op, .. }) => op.length(),
            Self::JsonStringify
            | Self::Ctor(BuiltinCtor::Typed(_) | BuiltinCtor::Error(ErrorKind::SuppressedError)) => {
                3
            }
            // Every other builtin takes one argument.
            _ => 1,
        }
    }

    /// The prototype holding this builtin as a method (installed under its
    /// [`Self::name`]), if any.
    fn prototype(self) -> Option<Intrinsic> {
        let ctor = match self {
            Self::ArrayPush
            | Self::ArrayPop
            | Self::ArrayHof(_)
            | Self::ArrayIndexOf
            | Self::ArrayIncludes
            | Self::ArrayJoin
            | Self::ArraySlice
            | Self::ArrayToString
            | Self::ArrayToLocaleString
            | Self::ArrayAt
            | Self::ArrayFind(_)
            | Self::ArrayReduceRight
            | Self::ArrayLastIndexOf
            | Self::ArrayConcat
            | Self::ArrayFlat { .. }
            | Self::ArraySplice
            | Self::ArraySort
            | Self::ArrayReverse
            | Self::ArrayShift
            | Self::ArrayUnshift
            | Self::ArrayFill
            | Self::ArrayCopyWithin
            | Self::ArrayCopy(_) => Some(BuiltinCtor::Array),
            Self::StringMethod(_) | Self::StringToString | Self::StringValueOf => {
                Some(BuiltinCtor::String)
            }
            Self::NumberToString
            | Self::NumberValueOf
            | Self::NumberToFixed
            | Self::NumberToExponential
            | Self::NumberToPrecision
            | Self::NumberToLocaleString => Some(BuiltinCtor::Number),
            Self::BooleanToString | Self::BooleanValueOf => Some(BuiltinCtor::Boolean),
            Self::DateMethod(_) | Self::DateBody(DateBodyOp::Set { .. } | DateBodyOp::ToJson) => {
                Some(BuiltinCtor::Date)
            }
            Self::Symbol(SymbolOp::ToString | SymbolOp::ValueOf) => Some(BuiltinCtor::Symbol),
            Self::CollectionOp { set, .. } | Self::CollectionForEach { set } => {
                Some(collection(set))
            }
            Self::WeakOp { set: false, .. } | Self::MapUpsert { weak: true, .. } => {
                Some(BuiltinCtor::WeakMap)
            }
            Self::MapUpsert { weak: false, .. } => Some(BuiltinCtor::Map),
            Self::WeakOp { set: true, .. } => Some(BuiltinCtor::WeakSet),
            Self::WeakCell(WeakCellOp::Deref) => Some(BuiltinCtor::WeakRef),
            Self::WeakCell(_) => Some(BuiltinCtor::FinalizationRegistry),
            Self::PromiseThen | Self::PromiseCatch | Self::PromiseFinally => {
                Some(BuiltinCtor::Promise)
            }
            Self::GeneratorNext | Self::GeneratorReturn | Self::GeneratorThrow => {
                return Some(Intrinsic::GeneratorPrototype);
            }
            Self::AsyncGeneratorMethod(_) => return Some(Intrinsic::AsyncGeneratorPrototype),
            Self::Iter(op) => return op.prototype(),
            Self::Iterator(op) => return op.prototype(),
            Self::ArrayBuffer(op) => return op.prototype(),
            Self::DataView(op) => return op.prototype(),
            Self::TypedArray(op) => return op.prototype(),
            Self::Base64(op) => return op.prototype(),
            Self::BigInt(BigIntOp::ToString | BigIntOp::ToLocaleString | BigIntOp::ValueOf) => {
                return Some(Intrinsic::BigIntPrototype);
            }
            _ => None,
        };
        ctor.map(Intrinsic::Prototype)
    }

    /// The builtin's position in [`Self::ALL`]: its offset from the first
    /// builtin funcref-table slot and wasm function index.
    pub(super) fn index(self) -> u32 {
        static INDEX: OnceLock<HashMap<Builtin, u32>> = OnceLock::new();
        let index = INDEX.get_or_init(|| Self::ALL.into_iter().zip(0..).collect());
        index.get(&self).copied().unwrap_or(0)
    }
}

/// A registry entry's value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Value {
    /// A builtin method: its static function block.
    Method(Builtin),
    /// A static string.
    Str(&'static str),
    /// A number.
    Num(f64),
    /// `undefined`.
    Undefined,
    /// A boolean.
    Bool(bool),
    /// Another intrinsic object.
    Intrinsic(Intrinsic),
    /// A well-known symbol: its static `TYPE_SYMBOL` block.
    Symbol(WellKnown),
    /// An accessor property: its static `TYPE_ACCESSOR` block holding the
    /// method blocks of `get` and `set` (the entry has [`abi::ATTR_ACCESSOR`]).
    Accessor {
        /// The getter.
        get: Builtin,
        /// The setter (`undefined` when absent).
        set: Option<Builtin>,
    },
}

/// A registry entry's property key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Key {
    /// An interned string key.
    Str(&'static str),
    /// A well-known symbol key: its static block.
    Symbol(WellKnown),
}

/// One own property of an intrinsic.
#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    /// The intrinsic owning the property.
    pub(super) intrinsic: Intrinsic,
    /// The property key.
    pub(super) key: Key,
    /// The property attributes ([`abi::ATTR_WRITABLE`] ..).
    pub(super) attrs: u32,
    /// The property value.
    pub(super) value: Value,
}

impl Entry {
    /// Whether the entry belongs to explicit resource management (DESIGN.md
    /// §7.10.5): an own property of `%SuppressedError%`, a stack intrinsic
    /// or their prototypes, a disposal builtin (the symbol-keyed iterator
    /// dispose methods), or the global binding of one of those
    /// constructors. Runtime shaking ignores such an entry while the
    /// disposal gate is closed.
    pub(super) fn is_disposal(&self) -> bool {
        self.intrinsic.is_disposal()
            || matches!(self.value, Value::Method(builtin) if builtin.is_disposal())
            || matches!(
                self.value,
                Value::Accessor { get, .. } if get.is_disposal()
            )
            || matches!(self.value, Value::Intrinsic(intrinsic) if intrinsic.is_disposal())
    }

    /// Whether the entry belongs to binary data (DESIGN.md §6.4): it is an
    /// own property of a binary-data constructor or prototype, or its value
    /// is one, or a builtin of a binary-data family. Runtime shaking ignores
    /// such an entry in a program that cannot reach binary data.
    pub(super) fn is_binary(&self) -> bool {
        self.intrinsic.is_binary()
            || match self.value {
                Value::Method(builtin) => builtin.is_binary(),
                Value::Intrinsic(intrinsic) => intrinsic.is_binary(),
                Value::Accessor { get, set } => {
                    get.is_binary() || set.is_some_and(Builtin::is_binary)
                }
                Value::Str(_)
                | Value::Num(_)
                | Value::Undefined
                | Value::Bool(_)
                | Value::Symbol(_) => false,
            }
    }
}

/// Whether `ctor` is a binary-data constructor: `ArrayBuffer`, `DataView`,
/// `%TypedArray%` or a typed-array constructor of any element kind.
fn is_binary_ctor(ctor: BuiltinCtor) -> bool {
    matches!(
        ctor,
        BuiltinCtor::ArrayBuffer
            | BuiltinCtor::DataView
            | BuiltinCtor::TypedArray
            | BuiltinCtor::Typed(_)
    )
}

impl Intrinsic {
    /// Whether this is a binary-data constructor or its prototype.
    pub(super) fn is_binary(self) -> bool {
        matches!(self, Self::Ctor(ctor) | Self::Prototype(ctor) if is_binary_ctor(ctor))
    }

    /// Whether this is `%SuppressedError%`, its prototype, or a stack
    /// intrinsic (DESIGN.md §7.10.5): reachable only through the disposal
    /// gate's names, the global object or a `using` scope, so the image
    /// leaves them out while the gate is closed ([`DisposalScope`]).
    pub(super) fn is_disposal(self) -> bool {
        let suppressed = ErrorKind::SuppressedError;
        self == Self::Ctor(BuiltinCtor::Error(suppressed))
            || self == Self::ErrorPrototype(suppressed)
            || DSTACK_INTRINSICS.contains(&self)
    }
}

impl Builtin {
    /// Whether this belongs to a binary-data family: an `ArrayBuffer`,
    /// `DataView`, typed-array or `Uint8Array` base64 / hex builtin, a
    /// binary-data constructor, or the `get [@@species]` of one.
    pub(super) fn is_binary(self) -> bool {
        match self {
            Self::ArrayBuffer(_) | Self::DataView(_) | Self::TypedArray(_) | Self::Base64(_) => {
                true
            }
            Self::Ctor(ctor) | Self::Species(SpeciesOp::Getter(ctor)) => is_binary_ctor(ctor),
            _ => false,
        }
    }

    /// Whether this is the `BigInt` constructor, a `BigInt` static or a
    /// `%BigInt.prototype%` method (DESIGN.md §6.10.7, §6.10.9).
    pub(super) fn is_bigint(self) -> bool {
        matches!(self, Self::BigInt(_) | Self::Ctor(BuiltinCtor::BigInt))
    }

    /// Whether this is a `RegExp` builtin (design/regexp.md §6), gated by
    /// [`Helpers::regexp`].
    pub(super) fn is_regexp(self) -> bool {
        matches!(self, Self::RegExp(_))
    }

    /// Whether this is an explicit-resource-management builtin (DESIGN.md
    /// §7.10.5): `%SuppressedError%` or a [`DisposalOp`], gated by
    /// [`Helpers::disposal`](super::Helpers).
    pub(super) fn is_disposal(self) -> bool {
        matches!(
            self,
            Self::Disposal(_) | Self::Ctor(BuiltinCtor::Error(ErrorKind::SuppressedError))
        )
    }

    /// The name gate of this builtin (DESIGN.md §6.4), if it has one.
    pub(super) fn name_gate(self) -> Option<NameGate> {
        match self {
            Self::SetMethod(_) => Some(NameGate::SetMethods),
            Self::Uri(_) => Some(NameGate::Uri),
            Self::PromiseStatic(
                PromiseStaticOp::Try
                | PromiseStaticOp::Combinator(CombinatorOp::AllKeyed | CombinatorOp::AllSettledKeyed),
            ) => Some(NameGate::PromiseKeyed),
            Self::Iterator(IteratorOp::Concat | IteratorOp::Zip | IteratorOp::ZipKeyed) => {
                Some(NameGate::IteratorZip)
            }
            Self::Iterator(IteratorOp::Helper(HelperKind::Chunks | HelperKind::Windows)) => {
                Some(NameGate::IteratorChunks)
            }
            Self::Iterator(IteratorOp::Eager(EagerKind::Includes | EagerKind::Join)) => {
                Some(NameGate::IteratorSearch)
            }
            Self::MapUpsert { .. } => Some(NameGate::Upsert),
            Self::GroupBy { .. } => Some(NameGate::GroupBy),
            _ => None,
        }
    }
}

/// A built-in family reachable only by the keys of its builtins (DESIGN.md
/// §6.4 name gates): unless the program names one of [`Self::names`] (an
/// identifier, a member or property key, a string) or meets a condition that
/// leaves the module whole, the family's builtins are `unreachable` stubs,
/// its static strings are not interned and its helper arms are left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NameGate {
    /// The `%Set.prototype%` set methods.
    SetMethods,
    /// The global URI functions.
    Uri,
    /// `Promise.try`, `Promise.allKeyed` and `Promise.allSettledKeyed`.
    PromiseKeyed,
    /// `Iterator.concat`, `Iterator.zip` and `Iterator.zipKeyed`, with the
    /// concat / zip arms of `%IteratorHelperPrototype%`'s `next` / `return`.
    IteratorZip,
    /// `Iterator.prototype.chunks` / `windows`, with their arms of
    /// `%IteratorHelperPrototype%`'s `next` / `return`.
    IteratorChunks,
    /// `Iterator.prototype.includes` / `join`.
    IteratorSearch,
    /// `getOrInsert` / `getOrInsertComputed` of `%Map.prototype%` and
    /// `%WeakMap.prototype%`.
    Upsert,
    /// `Object.groupBy` / `Map.groupBy`.
    GroupBy,
}

impl NameGate {
    /// Every name gate.
    pub(super) const ALL: [Self; 8] = [
        Self::SetMethods,
        Self::Uri,
        Self::PromiseKeyed,
        Self::IteratorZip,
        Self::IteratorChunks,
        Self::IteratorSearch,
        Self::Upsert,
        Self::GroupBy,
    ];

    /// The keys of the gate's builtins: naming one opens the gate.
    pub(super) fn names(self) -> &'static [&'static str] {
        match self {
            Self::SetMethods => &[
                "union",
                "intersection",
                "difference",
                "symmetricDifference",
                "isSubsetOf",
                "isSupersetOf",
                "isDisjointFrom",
            ],
            Self::Uri => &[
                "decodeURI",
                "decodeURIComponent",
                "encodeURI",
                "encodeURIComponent",
            ],
            Self::PromiseKeyed => &["try", "allKeyed", "allSettledKeyed"],
            Self::IteratorZip => &["concat", "zip", "zipKeyed"],
            Self::IteratorChunks => &["chunks", "windows"],
            Self::IteratorSearch => &["includes", "join"],
            Self::Upsert => &["getOrInsert", "getOrInsertComputed"],
            Self::GroupBy => &["groupBy"],
        }
    }

    /// The gate's bit in a [`NameGates`] set.
    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// The open [`NameGate`]s of a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NameGates(u8);

impl NameGates {
    /// Every gate open (a program left whole).
    pub(super) const ALL: Self = Self(u8::MAX);

    /// The set of the gates for which `open` is true.
    pub(super) fn from_fn(open: impl Fn(NameGate) -> bool) -> Self {
        Self(
            NameGate::ALL
                .into_iter()
                .filter(|&gate| open(gate))
                .fold(0, |bits, gate| bits | gate.bit()),
        )
    }

    /// Whether `gate` is open.
    pub(super) const fn open(self, gate: NameGate) -> bool {
        self.0 & gate.bit() != 0
    }
}

/// Builtin methods and error `name`/`message`: writable, configurable, not
/// enumerable.
const METHOD_ATTRS: u32 = abi::ATTR_WRITABLE | abi::ATTR_CONFIGURABLE;

/// A function's `length`/`name`: configurable only.
const FN_FACT_ATTRS: u32 = abi::ATTR_CONFIGURABLE;

/// `AddRestrictedFunctionProperties`: the `caller` / `arguments` accessors of
/// `%Function.prototype%`, configurable only.
const POISON_ATTRS: u32 = abi::ATTR_ACCESSOR | abi::ATTR_CONFIGURABLE;

/// A builtin accessor property (`Map.prototype.size`): configurable, not
/// enumerable.
const ACCESSOR_ATTRS: u32 = abi::ATTR_ACCESSOR | abi::ATTR_CONFIGURABLE;

/// The `%ThrowTypeError%` getter and setter pair.
const POISON: Value = Value::Accessor {
    get: Builtin::ThrowTypeError,
    set: Some(Builtin::ThrowTypeError),
};

/// The `Map`/`Set` constructor of a collection.
fn collection(set: bool) -> BuiltinCtor {
    if set {
        BuiltinCtor::Set
    } else {
        BuiltinCtor::Map
    }
}

/// A constant (`Math.PI`, the global `NaN`/`Infinity`/`undefined`): no
/// attributes.
const CONST_ATTRS: u32 = 0;

/// The `Math` value properties.
const MATH_CONSTANTS: [(&str, f64); 8] = [
    ("E", std::f64::consts::E),
    ("LN10", std::f64::consts::LN_10),
    ("LN2", std::f64::consts::LN_2),
    ("LOG10E", std::f64::consts::LOG10_E),
    ("LOG2E", std::f64::consts::LOG2_E),
    ("PI", std::f64::consts::PI),
    ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
    ("SQRT2", std::f64::consts::SQRT_2),
];

/// The `Number` value properties.
const NUMBER_CONSTANTS: [(&str, f64); 8] = [
    ("EPSILON", f64::EPSILON),
    ("MAX_SAFE_INTEGER", 9_007_199_254_740_991.0),
    ("MIN_SAFE_INTEGER", -9_007_199_254_740_991.0),
    ("MAX_VALUE", f64::MAX),
    ("MIN_VALUE", 5e-324),
    ("NaN", f64::NAN),
    ("POSITIVE_INFINITY", f64::INFINITY),
    ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
];

/// The global object's own properties, one line per global binding (design
/// 4.2).
const GLOBALS: [(&str, u32, Value); 60] = [
    (
        "globalThis",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Global),
    ),
    ("Infinity", CONST_ATTRS, Value::Num(f64::INFINITY)),
    ("NaN", CONST_ATTRS, Value::Num(f64::NAN)),
    ("undefined", CONST_ATTRS, Value::Undefined),
    ("Math", METHOD_ATTRS, Value::Intrinsic(Intrinsic::Math)),
    ("JSON", METHOD_ATTRS, Value::Intrinsic(Intrinsic::Json)),
    (
        "console",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Console),
    ),
    (
        "Object",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Object)),
    ),
    (
        "Function",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Function)),
    ),
    (
        "Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Array)),
    ),
    (
        "String",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::String)),
    ),
    (
        "Number",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Number)),
    ),
    (
        "Boolean",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Boolean)),
    ),
    (
        "Error",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(ErrorKind::Error))),
    ),
    (
        "TypeError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(ErrorKind::TypeError))),
    ),
    (
        "RangeError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(ErrorKind::RangeError))),
    ),
    (
        "ReferenceError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(
            ErrorKind::ReferenceError,
        ))),
    ),
    (
        "SyntaxError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(ErrorKind::SyntaxError))),
    ),
    (
        "EvalError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(ErrorKind::EvalError))),
    ),
    (
        "URIError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(ErrorKind::UriError))),
    ),
    (
        "AggregateError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(
            ErrorKind::AggregateError,
        ))),
    ),
    (
        "SuppressedError",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Error(
            ErrorKind::SuppressedError,
        ))),
    ),
    (
        "Map",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Map)),
    ),
    (
        "Set",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Set)),
    ),
    (
        "Promise",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Promise)),
    ),
    (
        "Date",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Date)),
    ),
    (
        "Symbol",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Symbol)),
    ),
    (
        "Iterator",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Iterator)),
    ),
    (
        "WeakMap",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::WeakMap)),
    ),
    (
        "WeakSet",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::WeakSet)),
    ),
    (
        "WeakRef",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::WeakRef)),
    ),
    (
        "FinalizationRegistry",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::FinalizationRegistry)),
    ),
    ("isNaN", METHOD_ATTRS, Value::Method(Builtin::IsNaN)),
    ("isFinite", METHOD_ATTRS, Value::Method(Builtin::IsFinite)),
    (
        "parseFloat",
        METHOD_ATTRS,
        Value::Method(Builtin::ParseFloat),
    ),
    ("parseInt", METHOD_ATTRS, Value::Method(Builtin::ParseInt)),
    (
        "decodeURI",
        METHOD_ATTRS,
        Value::Method(Builtin::Uri(UriOp::DecodeUri)),
    ),
    (
        "decodeURIComponent",
        METHOD_ATTRS,
        Value::Method(Builtin::Uri(UriOp::DecodeUriComponent)),
    ),
    (
        "encodeURI",
        METHOD_ATTRS,
        Value::Method(Builtin::Uri(UriOp::EncodeUri)),
    ),
    (
        "encodeURIComponent",
        METHOD_ATTRS,
        Value::Method(Builtin::Uri(UriOp::EncodeUriComponent)),
    ),
    (
        "ArrayBuffer",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::ArrayBuffer)),
    ),
    (
        "DataView",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::DataView)),
    ),
    ("Proxy", METHOD_ATTRS, Value::Intrinsic(Intrinsic::Proxy)),
    (
        "Int8Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Int8))),
    ),
    (
        "Uint8Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Uint8))),
    ),
    (
        "Uint8ClampedArray",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(
            ElementKind::Uint8Clamped,
        ))),
    ),
    (
        "Int16Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Int16))),
    ),
    (
        "Uint16Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Uint16))),
    ),
    (
        "Int32Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Int32))),
    ),
    (
        "Uint32Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Uint32))),
    ),
    (
        "Float16Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Float16))),
    ),
    (
        "Float32Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Float32))),
    ),
    (
        "Float64Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Float64))),
    ),
    (
        "Reflect",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Reflect),
    ),
    (
        "BigInt",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::BigInt)),
    ),
    (
        "BigInt64Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::BigInt64))),
    ),
    (
        "BigUint64Array",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::BigUint64))),
    ),
    ("RegExp", METHOD_ATTRS, Value::Intrinsic(Intrinsic::RegExp)),
    (
        "DisposableStack",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::DisposableStack(false)),
    ),
    (
        "AsyncDisposableStack",
        METHOD_ATTRS,
        Value::Intrinsic(Intrinsic::DisposableStack(true)),
    ),
];

/// The `%Object.prototype%` methods, in slot order.
const OBJECT_PROTOTYPE_METHODS: [Builtin; 10] = [
    Builtin::HasOwnProperty,
    Builtin::ObjectToString,
    Builtin::ValueOf,
    Builtin::IsPrototypeOf,
    Builtin::PropertyIsEnumerable,
    Builtin::ToLocaleString,
    Builtin::DefineAccessor { set: false },
    Builtin::DefineAccessor { set: true },
    Builtin::LookupAccessor { set: false },
    Builtin::LookupAccessor { set: true },
];

/// The registry: every own property of every intrinsic of the image, in
/// slot order per intrinsic. Behind the closed disposal gate
/// ([`DisposalScope`]) nothing can reach an [`Intrinsic::is_disposal`]
/// object, so neither its entries nor the entries naming it are in it (the
/// iterator dispose methods stay, their symbol keys listable).
pub(super) fn registry() -> &'static [Entry] {
    &layout().registry
}

/// The registry and the block offsets it implies, from the image base.
struct Layout {
    registry: Vec<Entry>,
    /// Each intrinsic's block offset and entry count, in image order.
    intrinsics: Vec<(Intrinsic, u32, u32)>,
    /// The builtins with a static method block (a method or an accessor
    /// half), in image order.
    methods: Vec<Builtin>,
    /// Per [`Builtin::ALL`] index: the method block offset (`u32::MAX`: none).
    method_offsets: Vec<u32>,
    /// The registry indices of the accessor entries, in image order.
    accessors: Vec<usize>,
    /// The offset of the first accessor block.
    accessors_offset: u32,
    /// The offset of the first well-known symbol block.
    symbols_offset: u32,
}

/// The layout under the current disposal gate. It depends on nothing else, so
/// each of the two is computed once per process.
fn layout() -> &'static Layout {
    static LAYOUTS: [OnceLock<Layout>; 2] = [const { OnceLock::new() }; 2];
    LAYOUTS[usize::from(DISPOSAL.get())].get_or_init(Layout::new)
}

impl Layout {
    fn new() -> Self {
        let mut registry = full_registry();
        if !DISPOSAL.get() {
            registry.retain(|e| {
                !e.intrinsic.is_disposal()
                    && !matches!(e.value, Value::Intrinsic(intrinsic) if intrinsic.is_disposal())
            });
        }
        let mut at = 0;
        let intrinsics = intrinsics()
            .map(|intrinsic| {
                let entries = registry.iter().filter(|e| e.intrinsic == intrinsic);
                let count = u32::try_from(entries.count()).unwrap_or(u32::MAX);
                let offset = at;
                at +=
                    intrinsic.prefix_size() + abi::PROPS_HEADER_SIZE + abi::PROP_ENTRY_SIZE * count;
                (intrinsic, offset, count)
            })
            .collect();
        let mut has_block = vec![false; Builtin::ALL.len()];
        for entry in &registry {
            let halves = match entry.value {
                Value::Method(method) => [Some(method), None],
                Value::Accessor { get, set } => [Some(get), set],
                _ => [None, None],
            };
            for builtin in halves.into_iter().flatten() {
                has_block[builtin.index() as usize] = true;
            }
        }
        let mut methods = Vec::new();
        let mut method_offsets = vec![u32::MAX; Builtin::ALL.len()];
        for (i, builtin) in Builtin::ALL.into_iter().enumerate() {
            if has_block[i] {
                methods.push(builtin);
                method_offsets[i] = at;
                at += abi::FUNC_BLOCK_SIZE;
            }
        }
        let accessors: Vec<usize> = (0..registry.len())
            .filter(|&i| matches!(registry[i].value, Value::Accessor { .. }))
            .collect();
        let accessors_offset = at;
        let blocks = u32::try_from(accessors.len()).unwrap_or(0);
        Self {
            registry,
            intrinsics,
            methods,
            method_offsets,
            accessors,
            accessors_offset,
            symbols_offset: at + abi::ACCESSOR_BLOCK_SIZE * blocks,
        }
    }

    /// The offset and entry count of `intrinsic`.
    fn intrinsic(&self, intrinsic: Intrinsic) -> (u32, u32) {
        self.intrinsics
            .iter()
            .find(|(i, ..)| *i == intrinsic)
            .map_or((self.accessors_offset, 0), |&(_, offset, count)| {
                (offset, count)
            })
    }
}

/// Every own property of every intrinsic, in slot order per intrinsic.
fn full_registry() -> Vec<Entry> {
    use Intrinsic::{FunctionPrototype, ObjectPrototype};
    let entry = |intrinsic, key, attrs, value| Entry {
        intrinsic,
        key: Key::Str(key),
        attrs,
        value,
    };
    let mut entries: Vec<Entry> = OBJECT_PROTOTYPE_METHODS
        .into_iter()
        .map(|b| entry(ObjectPrototype, b.name(), METHOD_ATTRS, Value::Method(b)))
        .collect();
    let proto = Value::Accessor {
        get: Builtin::ProtoGet,
        set: Some(Builtin::ProtoSet),
    };
    entries.push(entry(ObjectPrototype, "__proto__", ACCESSOR_ATTRS, proto));
    entries.extend([
        entry(FunctionPrototype, "length", FN_FACT_ATTRS, Value::Num(0.0)),
        entry(FunctionPrototype, "name", FN_FACT_ATTRS, Value::Str("")),
        entry(
            FunctionPrototype,
            "call",
            METHOD_ATTRS,
            Value::Method(Builtin::Call),
        ),
        entry(
            FunctionPrototype,
            "apply",
            METHOD_ATTRS,
            Value::Method(Builtin::Apply),
        ),
        entry(
            FunctionPrototype,
            "bind",
            METHOD_ATTRS,
            Value::Method(Builtin::Bind),
        ),
        entry(
            FunctionPrototype,
            "toString",
            METHOD_ATTRS,
            Value::Method(Builtin::FunctionToString),
        ),
        entry(FunctionPrototype, "caller", POISON_ATTRS, POISON),
        entry(FunctionPrototype, "arguments", POISON_ATTRS, POISON),
        // Non-writable, non-enumerable, non-configurable: `instanceof` relies
        // on it never changing (the builtin `instanceof` fast paths).
        Entry {
            intrinsic: FunctionPrototype,
            key: Key::Symbol(WellKnown::HasInstance),
            attrs: CONST_ATTRS,
            value: Value::Method(Builtin::FunctionHasInstance),
        },
    ]);
    for kind in ErrorKind::ALL {
        let proto = Intrinsic::ErrorPrototype(kind);
        entries.push(entry(proto, "name", METHOD_ATTRS, Value::Str(kind.name())));
        entries.push(entry(proto, "message", METHOD_ATTRS, Value::Str("")));
        if kind == ErrorKind::Error {
            entries.push(entry(
                proto,
                "toString",
                METHOD_ATTRS,
                Value::Method(Builtin::ErrorToString),
            ));
        }
    }
    for (key, value) in [
        ("message", "out of memory"),
        ("stack", "RangeError: out of memory"),
    ] {
        let oom = Intrinsic::OutOfMemoryError;
        entries.push(entry(oom, key, METHOD_ATTRS, Value::Str(value)));
    }
    for (key, value) in MATH_CONSTANTS {
        entries.push(entry(Intrinsic::Math, key, CONST_ATTRS, Value::Num(value)));
    }
    for builtin in Builtin::ALL {
        let namespace = match builtin {
            Builtin::Math(_) | Builtin::MathSumPrecise => Intrinsic::Math,
            Builtin::JsonStringify
            | Builtin::JsonParse
            | Builtin::JsonRawJson
            | Builtin::JsonIsRawJson => Intrinsic::Json,
            Builtin::ConsoleLog => Intrinsic::Console,
            _ => continue,
        };
        let method = Value::Method(builtin);
        entries.push(entry(namespace, builtin.name(), METHOD_ATTRS, method));
    }
    constructor_entries(&mut entries);
    set_method_entries(&mut entries);
    array_buffer_entries(&mut entries);
    data_view_entries(&mut entries);
    proxy_entries(&mut entries);
    typed_array_entries(&mut entries);
    reflect_entries(&mut entries);
    bigint_entries(&mut entries);
    regexp_entries(&mut entries);
    disposable_stack_entries(&mut entries);
    entries.extend(GLOBALS.map(|(key, attrs, value)| entry(Intrinsic::Global, key, attrs, value)));
    entries
}

/// The static methods installed on the constructor `ctor`.
fn ctor_statics(ctor: BuiltinCtor) -> &'static [Builtin] {
    match ctor {
        BuiltinCtor::Object => &OBJECT_STATICS,
        BuiltinCtor::Array => &[
            Builtin::IsArray,
            Builtin::ArrayOf,
            Builtin::ArrayFrom,
            Builtin::Iter(IterOp::Async(AsyncIterOp::FromAsync(FromAsyncOp::Entry))),
        ],
        BuiltinCtor::String => &[
            Builtin::StringFromCharCode,
            Builtin::StringFromCodePoint,
            Builtin::StringRaw,
        ],
        BuiltinCtor::Promise => &PROMISE_STATICS,
        BuiltinCtor::Error(ErrorKind::Error) => &[Builtin::ErrorIsError],
        BuiltinCtor::Map => &[Builtin::GroupBy { map: true }],
        BuiltinCtor::Date => &[
            Builtin::DateNow,
            Builtin::DateBody(DateBodyOp::Utc),
            Builtin::DateBody(DateBodyOp::Parse),
        ],
        BuiltinCtor::Iterator => &ITERATOR_STATICS,
        BuiltinCtor::Symbol => &[
            Builtin::Symbol(SymbolOp::For),
            Builtin::Symbol(SymbolOp::KeyFor),
        ],
        BuiltinCtor::Number => &[
            Builtin::NumberIs(NumberTest::Integer),
            Builtin::NumberIs(NumberTest::SafeInteger),
            Builtin::NumberIs(NumberTest::Finite),
            Builtin::NumberIs(NumberTest::NaN),
            Builtin::ParseFloat,
            Builtin::ParseInt,
        ],
        _ => &[],
    }
}

/// The constructors' own properties (`length`, `name`, the non-writable
/// `prototype`, statics), each prototype's `constructor` back-link, and the
/// prototype methods ([`Builtin::prototype`]).
fn constructor_entries(entries: &mut Vec<Entry>) {
    let entry = |intrinsic, key, attrs, value| Entry {
        intrinsic,
        key: Key::Str(key),
        attrs,
        value,
    };
    for ctor in BuiltinCtor::ALL {
        let (intrinsic, prototype) = (Intrinsic::Ctor(ctor), prototype_of(ctor));
        let length = f64::from(Builtin::Ctor(ctor).length());
        entries.push(entry(
            intrinsic,
            "length",
            FN_FACT_ATTRS,
            Value::Num(length),
        ));
        entries.push(entry(
            intrinsic,
            "name",
            FN_FACT_ATTRS,
            Value::Str(ctor.name()),
        ));
        entries.push(entry(
            intrinsic,
            "prototype",
            CONST_ATTRS,
            Value::Intrinsic(prototype),
        ));
        let statics = ctor_statics(ctor);
        for &builtin in statics {
            let method = Value::Method(builtin);
            entries.push(entry(intrinsic, builtin.name(), METHOD_ATTRS, method));
        }
        if ctor == BuiltinCtor::Number {
            for (key, value) in NUMBER_CONSTANTS {
                entries.push(entry(intrinsic, key, CONST_ATTRS, Value::Num(value)));
            }
        }
        if ctor == BuiltinCtor::Symbol {
            for symbol in WellKnown::ALL {
                let value = Value::Symbol(symbol);
                entries.push(entry(intrinsic, symbol.name(), CONST_ATTRS, value));
            }
        }
        // `%IteratorPrototype%`'s `constructor` is an accessor
        // ([`iterator_prototype_entries`]).
        if ctor != BuiltinCtor::Iterator {
            let ctor = Value::Intrinsic(intrinsic);
            entries.push(entry(prototype, "constructor", METHOD_ATTRS, ctor));
        }
    }
    for builtin in Builtin::ALL {
        if let Some(prototype) = builtin.prototype() {
            let method = Value::Method(builtin);
            entries.push(entry(prototype, builtin.name(), METHOD_ATTRS, method));
        }
    }
    for set in [false, true] {
        let size = Value::Accessor {
            get: Builtin::CollectionSize { set },
            set: None,
        };
        let prototype = Intrinsic::Prototype(collection(set));
        entries.push(entry(prototype, "size", ACCESSOR_ATTRS, size));
    }
    symbol_prototype_entries(entries);
    iterator_entries(entries);
    iterator_prototype_entries(entries);
    well_known_entries(entries);
    species_entries(entries);
}

/// The set methods of `%Set.prototype%` (DESIGN.md §7.9), last in its table
/// so the lookups of its other keys scan as far as before.
fn set_method_entries(entries: &mut Vec<Entry>) {
    for op in SetMethodOp::ALL {
        entries.push(Entry {
            intrinsic: Intrinsic::Prototype(BuiltinCtor::Set),
            key: Key::Str(op.name()),
            attrs: METHOD_ATTRS,
            value: Value::Method(Builtin::SetMethod(op)),
        });
    }
}

/// The own properties of `%Proxy%` (DESIGN.md §6.11).
fn proxy_entries(entries: &mut Vec<Entry>) {
    let entry = |key, attrs, value| Entry {
        intrinsic: Intrinsic::Proxy,
        key: Key::Str(key),
        attrs,
        value,
    };
    entries.extend([
        entry("length", FN_FACT_ATTRS, Value::Num(2.0)),
        entry("name", FN_FACT_ATTRS, Value::Str("Proxy")),
        entry(
            "revocable",
            METHOD_ATTRS,
            Value::Method(Builtin::Proxy(ProxyOp::Revocable)),
        ),
    ]);
}

/// The own properties of `%DisposableStack%` / `%AsyncDisposableStack%`
/// (`length`, `name`, the non-writable `prototype`) and of their prototypes
/// (DESIGN.md §7.10.4), in the spec's section order: `adopt`,
/// `constructor`, `defer`, `dispose` / `disposeAsync`, `get disposed`,
/// `move`, `use`, then `@@dispose` / `@@asyncDispose` (the same method
/// block as `dispose` / `disposeAsync`) and `@@toStringTag`.
fn disposable_stack_entries(entries: &mut Vec<Entry>) {
    for is_async in [false, true] {
        let ctor = Intrinsic::DisposableStack(is_async);
        let proto = Intrinsic::DisposableStackPrototype(is_async);
        let entry = |intrinsic, key, attrs, value| Entry {
            intrinsic,
            key,
            attrs,
            value,
        };
        let method = |op: StackOp| {
            entry(
                proto,
                Key::Str(op.key(is_async)),
                METHOD_ATTRS,
                Value::Method(stack_builtin(is_async, op)),
            )
        };
        let (dispose_symbol, tag) = if is_async {
            (WellKnown::AsyncDispose, "AsyncDisposableStack")
        } else {
            (WellKnown::Dispose, "DisposableStack")
        };
        entries.extend([
            entry(ctor, Key::Str("length"), FN_FACT_ATTRS, Value::Num(0.0)),
            entry(ctor, Key::Str("name"), FN_FACT_ATTRS, Value::Str(tag)),
            entry(
                ctor,
                Key::Str("prototype"),
                CONST_ATTRS,
                Value::Intrinsic(proto),
            ),
            method(StackOp::Adopt),
            entry(
                proto,
                Key::Str("constructor"),
                METHOD_ATTRS,
                Value::Intrinsic(ctor),
            ),
            method(StackOp::Defer),
            method(StackOp::Dispose),
            entry(
                proto,
                Key::Str("disposed"),
                ACCESSOR_ATTRS,
                Value::Accessor {
                    get: stack_builtin(is_async, StackOp::Disposed),
                    set: None,
                },
            ),
            method(StackOp::Move),
            method(StackOp::Use),
            entry(
                proto,
                Key::Symbol(dispose_symbol),
                METHOD_ATTRS,
                Value::Method(stack_builtin(is_async, StackOp::Dispose)),
            ),
            entry(
                proto,
                Key::Symbol(WellKnown::ToStringTag),
                FN_FACT_ATTRS,
                Value::Str(tag),
            ),
        ]);
    }
}

/// The own properties of `%RegExp%` (`length`, `name`, the non-writable
/// `prototype`, `escape`, `get [@@species]`), of `%RegExp.prototype%` (`constructor`,
/// `exec`, the getters, `test`, `toString`, then the Symbol methods) and of
/// `%RegExpStringIteratorPrototype%` (`next`, `@@toStringTag`), in the
/// spec's property order (design/regexp.md §6.1, §6.4, §6.5).
fn regexp_entries(entries: &mut Vec<Entry>) {
    let ctor = Intrinsic::RegExp;
    let proto = Intrinsic::RegExpPrototype;
    let entry = |intrinsic, key, attrs, value| Entry {
        intrinsic,
        key: Key::Str(key),
        attrs,
        value,
    };
    let getter = |op: RegExpOp| Entry {
        intrinsic: proto,
        key: Key::Str(op.key()),
        attrs: ACCESSOR_ATTRS,
        value: Value::Accessor {
            get: Builtin::RegExp(op),
            set: None,
        },
    };
    let method = |op: RegExpOp| {
        entry(
            proto,
            op.name(),
            METHOD_ATTRS,
            Value::Method(Builtin::RegExp(op)),
        )
    };
    entries.extend([
        entry(ctor, "length", FN_FACT_ATTRS, Value::Num(2.0)),
        entry(ctor, "name", FN_FACT_ATTRS, Value::Str("RegExp")),
        entry(ctor, "prototype", CONST_ATTRS, Value::Intrinsic(proto)),
        entry(
            ctor,
            RegExpOp::Escape.name(),
            METHOD_ATTRS,
            Value::Method(Builtin::RegExp(RegExpOp::Escape)),
        ),
        Entry {
            intrinsic: ctor,
            key: Key::Symbol(WellKnown::Species),
            attrs: ACCESSOR_ATTRS,
            value: Value::Accessor {
                get: Builtin::RegExp(RegExpOp::Species),
                set: None,
            },
        },
        entry(proto, "constructor", METHOD_ATTRS, Value::Intrinsic(ctor)),
        method(RegExpOp::Exec),
        getter(RegExpOp::Flag(16)),
        getter(RegExpOp::Flags),
        getter(RegExpOp::Flag(2)),
        getter(RegExpOp::Flag(1)),
        getter(RegExpOp::Flag(4)),
        getter(RegExpOp::Flag(8)),
        getter(RegExpOp::Source),
        getter(RegExpOp::Flag(128)),
        method(RegExpOp::Test),
        method(RegExpOp::ToString),
        getter(RegExpOp::Flag(32)),
        getter(RegExpOp::Flag(64)),
    ]);
    entries.extend(
        [
            (WellKnown::Match, RegExpOp::Match),
            (WellKnown::MatchAll, RegExpOp::MatchAll),
            (WellKnown::Replace, RegExpOp::Replace),
            (WellKnown::Search, RegExpOp::Search),
            (WellKnown::Split, RegExpOp::Split),
        ]
        .map(|(symbol, op)| Entry {
            intrinsic: proto,
            key: Key::Symbol(symbol),
            attrs: METHOD_ATTRS,
            value: Value::Method(Builtin::RegExp(op)),
        }),
    );
    let iter = Intrinsic::RegExpStringIteratorPrototype;
    entries.extend([
        entry(
            iter,
            RegExpOp::IteratorNext.name(),
            METHOD_ATTRS,
            Value::Method(Builtin::RegExp(RegExpOp::IteratorNext)),
        ),
        Entry {
            intrinsic: iter,
            key: Key::Symbol(WellKnown::ToStringTag),
            attrs: FN_FACT_ATTRS,
            value: Value::Str("RegExp String Iterator"),
        },
    ]);
}

/// The own properties of `%Reflect%` (DESIGN.md §6.11): the thirteen
/// functions, then `@@toStringTag` `"Reflect"` (configurable only).
fn reflect_entries(entries: &mut Vec<Entry>) {
    entries.extend(ReflectFn::ALL.map(|op| Entry {
        intrinsic: Intrinsic::Reflect,
        key: Key::Str(op.name()),
        attrs: METHOD_ATTRS,
        value: Value::Method(Builtin::Reflect(op)),
    }));
    entries.push(Entry {
        intrinsic: Intrinsic::Reflect,
        key: Key::Symbol(WellKnown::ToStringTag),
        attrs: FN_FACT_ATTRS,
        value: Value::Str("Reflect"),
    });
}

/// `ArrayBuffer.isView` and the `%ArrayBuffer.prototype%` getters
/// (configurable, non-enumerable accessors without a setter).
fn array_buffer_entries(entries: &mut Vec<Entry>) {
    let is_view = Builtin::ArrayBuffer(ArrayBufferOp::IsView);
    entries.push(Entry {
        intrinsic: Intrinsic::Ctor(BuiltinCtor::ArrayBuffer),
        key: Key::Str(is_view.name()),
        attrs: METHOD_ATTRS,
        value: Value::Method(is_view),
    });
    entries.extend(ArrayBufferOp::GETTERS.map(|(op, key)| Entry {
        intrinsic: Intrinsic::Prototype(BuiltinCtor::ArrayBuffer),
        key: Key::Str(key),
        attrs: ACCESSOR_ATTRS,
        value: Value::Accessor {
            get: Builtin::ArrayBuffer(op),
            set: None,
        },
    }));
}

/// The `%TypedArray%` entries past [`constructor_entries`] (DESIGN.md
/// §7.9): its statics `from` / `of` and `get [@@species]`; the `%TypedArray.prototype%` getters,
/// `get [@@toStringTag]` (configurable, non-enumerable accessors without a
/// setter) and `[@@iterator]` (the `values` function object); the
/// `Uint8Array` base64 / hex statics; and each concrete constructor's and
/// prototype's constant `BYTES_PER_ELEMENT`.
fn typed_array_entries(entries: &mut Vec<Entry>) {
    let (ctor, proto) = (
        Intrinsic::Ctor(BuiltinCtor::TypedArray),
        Intrinsic::Prototype(BuiltinCtor::TypedArray),
    );
    let getter = |op| Value::Accessor {
        get: Builtin::TypedArray(op),
        set: None,
    };
    for op in [TypedArrayOp::From, TypedArrayOp::Of] {
        let builtin = Builtin::TypedArray(op);
        entries.push(Entry {
            intrinsic: ctor,
            key: Key::Str(builtin.name()),
            attrs: METHOD_ATTRS,
            value: Value::Method(builtin),
        });
    }
    entries.push(Entry {
        intrinsic: ctor,
        key: Key::Symbol(WellKnown::Species),
        attrs: ACCESSOR_ATTRS,
        value: Value::Accessor {
            get: Builtin::Species(SpeciesOp::Getter(BuiltinCtor::TypedArray)),
            set: None,
        },
    });
    entries.extend(TypedArrayOp::GETTERS.map(|(op, key)| Entry {
        intrinsic: proto,
        key: Key::Str(key),
        attrs: ACCESSOR_ATTRS,
        value: getter(op),
    }));
    entries.push(Entry {
        intrinsic: proto,
        key: Key::Symbol(WellKnown::ToStringTag),
        attrs: ACCESSOR_ATTRS,
        value: getter(TypedArrayOp::ToStringTag),
    });
    entries.push(Entry {
        intrinsic: proto,
        key: Key::Symbol(WellKnown::Iterator),
        attrs: METHOD_ATTRS,
        value: Value::Method(Builtin::TypedArray(TypedArrayOp::Values)),
    });
    // `%TypedArray%.prototype.toString` is `%Array.prototype.toString%`.
    entries.push(Entry {
        intrinsic: proto,
        key: Key::Str("toString"),
        attrs: METHOD_ATTRS,
        value: Value::Method(Builtin::ArrayToString),
    });
    entries.extend(Base64Op::STATICS.map(|builtin| Entry {
        intrinsic: Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Uint8)),
        key: Key::Str(builtin.name()),
        attrs: METHOD_ATTRS,
        value: Value::Method(builtin),
    }));
    for kind in ElementKind::ALL {
        let ctor = BuiltinCtor::Typed(kind);
        for intrinsic in [Intrinsic::Ctor(ctor), Intrinsic::Prototype(ctor)] {
            entries.push(Entry {
                intrinsic,
                key: Key::Str("BYTES_PER_ELEMENT"),
                attrs: CONST_ATTRS,
                value: Value::Num(f64::from(kind.size())),
            });
        }
    }
}

/// The `%DataView.prototype%` getters (configurable, non-enumerable
/// accessors without a setter).
fn data_view_entries(entries: &mut Vec<Entry>) {
    entries.extend(DataViewOp::GETTERS.map(|(op, key)| Entry {
        intrinsic: Intrinsic::Prototype(BuiltinCtor::DataView),
        key: Key::Str(key),
        attrs: ACCESSOR_ATTRS,
        value: Value::Accessor {
            get: Builtin::DataView(op),
            set: None,
        },
    }));
}

/// The method names `Array.prototype[@@unscopables]` lists.
const UNSCOPABLES: [&str; 16] = [
    "at",
    "copyWithin",
    "entries",
    "fill",
    "find",
    "findIndex",
    "findLast",
    "findLastIndex",
    "flat",
    "flatMap",
    "includes",
    "keys",
    "toReversed",
    "toSorted",
    "toSpliced",
    "values",
];

/// The `get [@@species]` accessors (configurable only) of `%Array%`,
/// `%Map%`, `%Set%`, `%Promise%` and `%ArrayBuffer%`, and `Array.prototype[@@unscopables]`
/// (configurable only) with its `null`-prototype list object (each entry a
/// writable, enumerable, configurable `true`).
fn species_entries(entries: &mut Vec<Entry>) {
    let ctors = [
        BuiltinCtor::Array,
        BuiltinCtor::Map,
        BuiltinCtor::Set,
        BuiltinCtor::Promise,
        BuiltinCtor::ArrayBuffer,
    ];
    entries.extend(ctors.map(|ctor| Entry {
        intrinsic: Intrinsic::Ctor(ctor),
        key: Key::Symbol(WellKnown::Species),
        attrs: ACCESSOR_ATTRS,
        value: Value::Accessor {
            get: Builtin::Species(SpeciesOp::Getter(ctor)),
            set: None,
        },
    }));
    entries.push(Entry {
        intrinsic: Intrinsic::Prototype(BuiltinCtor::Array),
        key: Key::Symbol(WellKnown::Unscopables),
        attrs: FN_FACT_ATTRS,
        value: Value::Intrinsic(Intrinsic::ArrayUnscopables),
    });
    let all = abi::ATTR_WRITABLE | abi::ATTR_ENUMERABLE | abi::ATTR_CONFIGURABLE;
    entries.extend(UNSCOPABLES.map(|key| Entry {
        intrinsic: Intrinsic::ArrayUnscopables,
        key: Key::Str(key),
        attrs: all,
        value: Value::Bool(true),
    }));
}

/// `%Date.prototype%[@@toPrimitive]`, Annex B `%Date.prototype%.toGMTString`
/// (B.2.3.3: the `toUTCString` function object) and the builtin
/// `[@@toStringTag]`s (configurable only) `Object.prototype.toString` reads;
/// `%Symbol.prototype%`'s is in [`symbol_prototype_entries`].
fn well_known_entries(entries: &mut Vec<Entry>) {
    entries.push(Entry {
        intrinsic: Intrinsic::Prototype(BuiltinCtor::Date),
        key: Key::Str("toGMTString"),
        attrs: METHOD_ATTRS,
        value: Value::Method(Builtin::DateMethod(DateOp::ToUtcString)),
    });
    entries.push(Entry {
        intrinsic: Intrinsic::Prototype(BuiltinCtor::Date),
        key: Key::Symbol(WellKnown::ToPrimitive),
        attrs: FN_FACT_ATTRS,
        value: Value::Method(Builtin::DateBody(DateBodyOp::ToPrimitive)),
    });
    let tags = [
        (Intrinsic::Prototype(BuiltinCtor::Map), "Map"),
        (Intrinsic::Prototype(BuiltinCtor::Set), "Set"),
        (Intrinsic::Prototype(BuiltinCtor::WeakMap), "WeakMap"),
        (Intrinsic::Prototype(BuiltinCtor::WeakSet), "WeakSet"),
        (Intrinsic::Prototype(BuiltinCtor::WeakRef), "WeakRef"),
        (
            Intrinsic::Prototype(BuiltinCtor::FinalizationRegistry),
            "FinalizationRegistry",
        ),
        (Intrinsic::Prototype(BuiltinCtor::Promise), "Promise"),
        (Intrinsic::GeneratorPrototype, "Generator"),
        (Intrinsic::AsyncGeneratorPrototype, "AsyncGenerator"),
        (Intrinsic::Math, "Math"),
        (Intrinsic::Json, "JSON"),
        (
            Intrinsic::IterPrototype(IterFamily::Array),
            "Array Iterator",
        ),
        (
            Intrinsic::IterPrototype(IterFamily::String),
            "String Iterator",
        ),
        (Intrinsic::IterPrototype(IterFamily::Map), "Map Iterator"),
        (Intrinsic::IterPrototype(IterFamily::Set), "Set Iterator"),
        (Intrinsic::IteratorHelperPrototype, "Iterator Helper"),
        (
            Intrinsic::Prototype(BuiltinCtor::ArrayBuffer),
            "ArrayBuffer",
        ),
        (Intrinsic::Prototype(BuiltinCtor::DataView), "DataView"),
    ];
    entries.extend(tags.map(|(intrinsic, tag)| Entry {
        intrinsic,
        key: Key::Symbol(WellKnown::ToStringTag),
        attrs: FN_FACT_ATTRS,
        value: Value::Str(tag),
    }));
}

/// The iteration entries (DESIGN.md §6.4) past the methods
/// [`Builtin::prototype`] installs: the `[@@iterator]` of `%Array.prototype%`
/// (`=== values`), `%Map.prototype%` (`=== entries`), `%Set.prototype%`
/// (`=== values`, as is `keys`) and `%String.prototype%`, and the
/// `[@@iterator]` / `[@@asyncIterator]` returning `this` of
/// `%IteratorPrototype%` / `%AsyncIteratorPrototype%`, and their
/// `[@@dispose]` / `[@@asyncDispose]` (DESIGN.md §7.10.4).
fn iterator_entries(entries: &mut Vec<Entry>) {
    let symbol = |intrinsic, symbol, builtin| Entry {
        intrinsic,
        key: Key::Symbol(symbol),
        attrs: METHOD_ATTRS,
        value: Value::Method(builtin),
    };
    let set_values = Builtin::Iter(IterOp::CollectionIter {
        set: true,
        kind: IterKind::Values,
    });
    entries.extend([
        Entry {
            intrinsic: Intrinsic::Prototype(BuiltinCtor::Set),
            key: Key::Str("keys"),
            attrs: METHOD_ATTRS,
            value: Value::Method(set_values),
        },
        symbol(
            Intrinsic::Prototype(BuiltinCtor::Array),
            WellKnown::Iterator,
            Builtin::Iter(IterOp::ArrayIter(IterKind::Values)),
        ),
        symbol(
            Intrinsic::Prototype(BuiltinCtor::Map),
            WellKnown::Iterator,
            Builtin::Iter(IterOp::CollectionIter {
                set: false,
                kind: IterKind::Entries,
            }),
        ),
        symbol(
            Intrinsic::Prototype(BuiltinCtor::Set),
            WellKnown::Iterator,
            set_values,
        ),
        symbol(
            Intrinsic::Prototype(BuiltinCtor::String),
            WellKnown::Iterator,
            Builtin::Iter(IterOp::StringIterator),
        ),
        symbol(
            Intrinsic::IteratorPrototype,
            WellKnown::Iterator,
            Builtin::Iter(IterOp::IteratorSelf),
        ),
        symbol(
            Intrinsic::AsyncIteratorPrototype,
            WellKnown::AsyncIterator,
            Builtin::Iter(IterOp::AsyncIteratorSelf),
        ),
        symbol(
            Intrinsic::IteratorPrototype,
            WellKnown::Dispose,
            Builtin::Disposal(DisposalOp::IteratorDispose),
        ),
        symbol(
            Intrinsic::AsyncIteratorPrototype,
            WellKnown::AsyncDispose,
            Builtin::Disposal(DisposalOp::AsyncIteratorDispose),
        ),
    ]);
}

/// The `constructor` and `[@@toStringTag]` accessors (configurable only) of
/// `%IteratorPrototype%` (DESIGN.md §6.4): the getters return
/// `%Iterator%` / `"Iterator"`, the setters are
/// `SetterThatIgnoresPrototypeProperties`.
fn iterator_prototype_entries(entries: &mut Vec<Entry>) {
    let accessor = |key, get, set| Entry {
        intrinsic: Intrinsic::IteratorPrototype,
        key,
        attrs: ACCESSOR_ATTRS,
        value: Value::Accessor {
            get: Builtin::Iterator(get),
            set: Some(Builtin::Iterator(set)),
        },
    };
    entries.extend([
        accessor(
            Key::Str("constructor"),
            IteratorOp::ConstructorGet,
            IteratorOp::ConstructorSet,
        ),
        accessor(
            Key::Symbol(WellKnown::ToStringTag),
            IteratorOp::TagGet,
            IteratorOp::TagSet,
        ),
    ]);
}

/// The `%Symbol.prototype%` entries past `constructor` / `toString` /
/// `valueOf`: the `description` getter, `[@@toPrimitive]` and
/// `[@@toStringTag]` (both configurable only).
fn symbol_prototype_entries(entries: &mut Vec<Entry>) {
    let intrinsic = Intrinsic::Prototype(BuiltinCtor::Symbol);
    let description = Value::Accessor {
        get: Builtin::Symbol(SymbolOp::Description),
        set: None,
    };
    entries.extend([
        Entry {
            intrinsic,
            key: Key::Str("description"),
            attrs: ACCESSOR_ATTRS,
            value: description,
        },
        Entry {
            intrinsic,
            key: Key::Symbol(WellKnown::ToPrimitive),
            attrs: FN_FACT_ATTRS,
            value: Value::Method(Builtin::Symbol(SymbolOp::ToPrimitive)),
        },
        Entry {
            intrinsic,
            key: Key::Symbol(WellKnown::ToStringTag),
            attrs: FN_FACT_ATTRS,
            value: Value::Str("Symbol"),
        },
    ]);
}

/// The `BigInt` statics `asIntN` / `asUintN` and `%BigInt.prototype%`'s
/// `[@@toStringTag]` `"BigInt"` (configurable only), past the entries
/// [`constructor_entries`] gives every constructor (DESIGN.md §6.10.7).
fn bigint_entries(entries: &mut Vec<Entry>) {
    let ctor = Intrinsic::Ctor(BuiltinCtor::BigInt);
    entries.extend([BigIntOp::AsIntN, BigIntOp::AsUintN].map(|op| Entry {
        intrinsic: ctor,
        key: Key::Str(op.name()),
        attrs: METHOD_ATTRS,
        value: Value::Method(Builtin::BigInt(op)),
    }));
    entries.push(Entry {
        intrinsic: Intrinsic::BigIntPrototype,
        key: Key::Symbol(WellKnown::ToStringTag),
        attrs: FN_FACT_ATTRS,
        value: Value::Str("BigInt"),
    });
}

/// The statics of `Object`, in slot order.
const OBJECT_STATICS: [Builtin; 23] = [
    Builtin::ObjectStatic(ObjectBuiltinOp::Keys),
    Builtin::ObjectStatic(ObjectBuiltinOp::Values),
    Builtin::ObjectStatic(ObjectBuiltinOp::Entries),
    Builtin::ObjectReflect(ReflectOp::ALL[0]),
    Builtin::ObjectReflect(ReflectOp::ALL[1]),
    Builtin::ObjectReflect(ReflectOp::ALL[2]),
    Builtin::ObjectReflect(ReflectOp::ALL[3]),
    Builtin::ObjectReflect(ReflectOp::ALL[4]),
    Builtin::ObjectReflect(ReflectOp::ALL[5]),
    Builtin::ObjectReflect(ReflectOp::ALL[6]),
    Builtin::ObjectReflect(ReflectOp::ALL[7]),
    Builtin::ObjectReflect(ReflectOp::ALL[8]),
    Builtin::ObjectReflect(ReflectOp::ALL[9]),
    Builtin::ObjectReflect(ReflectOp::ALL[10]),
    Builtin::ObjectReflect(ReflectOp::ALL[11]),
    Builtin::ObjectReflect(ReflectOp::ALL[12]),
    Builtin::ObjectReflect(ReflectOp::ALL[13]),
    Builtin::ObjectReflect(ReflectOp::ALL[14]),
    Builtin::ObjectReflect(ReflectOp::ALL[15]),
    Builtin::ObjectReflect(ReflectOp::ALL[16]),
    Builtin::ObjectReflect(ReflectOp::ALL[17]),
    Builtin::ObjectReflect(ReflectOp::ALL[18]),
    Builtin::GroupBy { map: false },
];

/// The builtin method `intrinsic.key` of the registry, if any.
pub(super) fn method_of(intrinsic: Intrinsic, key: &str) -> Option<Builtin> {
    registry().iter().find_map(|e| match e.value {
        Value::Method(builtin)
            if e.intrinsic == intrinsic && matches!(e.key, Key::Str(k) if k == key) =>
        {
            Some(builtin)
        }
        _ => None,
    })
}

/// Every static string the image references (keys, string values, builtin
/// names). Interned in every program; the disposal builtins' names only
/// while the disposal gate is open ([`DisposalScope`]).
pub(super) fn strings() -> impl Iterator<Item = &'static str> {
    registry()
        .iter()
        .flat_map(|e| {
            let value = match e.value {
                Value::Str(s) => Some(s),
                Value::Method(_)
                | Value::Num(_)
                | Value::Undefined
                | Value::Bool(_)
                | Value::Intrinsic(_)
                | Value::Symbol(_)
                | Value::Accessor { .. } => None,
            };
            let key = match e.key {
                Key::Str(key) => Some(key),
                Key::Symbol(_) => None,
            };
            [key, value]
        })
        .flatten()
        .chain(
            Builtin::ALL
                .into_iter()
                .filter(|b| DISPOSAL.get() || !b.is_disposal())
                .map(Builtin::name),
        )
        .chain(WellKnown::ALL.map(WellKnown::description))
}

/// The number of registry entries of `intrinsic`.
fn entry_count(intrinsic: Intrinsic) -> u32 {
    layout().intrinsic(intrinsic).1
}

/// The builtins with a static method block (a method or an accessor half), in
/// image order.
fn methods() -> impl Iterator<Item = Builtin> {
    layout().methods.iter().copied()
}

/// The byte offset of `intrinsic`'s block from the image base.
fn intrinsic_offset(intrinsic: Intrinsic) -> u32 {
    layout().intrinsic(intrinsic).0
}

/// The byte offset of the method block of `builtin` from the image base (the
/// end of the method blocks when it has none).
fn method_offset(builtin: Builtin) -> u32 {
    let layout = layout();
    layout.method_offsets[builtin.index() as usize].min(layout.accessors_offset)
}

/// The byte offset of the accessor block of registry entry `entry` from the
/// image base.
fn accessor_offset(entry: usize) -> u32 {
    let layout = layout();
    let before = layout.accessors.partition_point(|i| *i < entry);
    layout.accessors_offset + abi::ACCESSOR_BLOCK_SIZE * u32::try_from(before).unwrap_or(0)
}

/// The byte offset of the well-known symbol block of `symbol` from the image
/// base.
fn symbol_offset(symbol: WellKnown) -> u32 {
    layout().symbols_offset + abi::SYMBOL_BLOCK_SIZE * symbol.index()
}

/// The byte size of the whole image (a multiple of 8, like every block).
pub(super) fn image_size() -> i32 {
    let symbols = u32::try_from(WellKnown::ALL.len()).unwrap_or(0);
    (layout().symbols_offset + abi::SYMBOL_BLOCK_SIZE * symbols).cast_signed()
}

/// The addresses of the image's object-family blocks at `base`, for the
/// collector's static root list (design/runtime-memory.md §5.4): every
/// intrinsic (the `Symbol.for` registry included), then every builtin
/// method block. The accessor and symbol blocks are immutable and left out.
pub(super) fn static_objects(base: i32) -> Vec<u32> {
    let base = base.cast_unsigned();
    intrinsics()
        .map(|intrinsic| base + intrinsic_offset(intrinsic))
        .chain(methods().map(|builtin| base + method_offset(builtin)))
        .collect()
}

/// The heap-pointer jsval of `intrinsic` in the image at `base`.
pub(super) fn intrinsic_addr_bits(base: i32, intrinsic: Intrinsic) -> i64 {
    let addr = base.cast_unsigned() + intrinsic_offset(intrinsic);
    HEAP_BITS | i64::from(addr)
}

/// The heap-pointer jsval of `intrinsic` (a compile-time constant).
pub(super) fn intrinsic_bits(intrinsic: Intrinsic, helpers: Helpers<'_>) -> i64 {
    shake::note_intrinsic(intrinsic);
    intrinsic_addr_bits(helpers.realm(), intrinsic)
}

/// The address of `symbol`'s static `TYPE_SYMBOL` block: its property key (a
/// compile-time constant).
pub(super) fn symbol_addr(symbol: WellKnown, helpers: Helpers<'_>) -> i32 {
    (helpers.realm().cast_unsigned() + symbol_offset(symbol)).cast_signed()
}

/// The heap-pointer jsval of `builtin`'s static method block (a
/// compile-time constant).
pub(super) fn method_bits(builtin: Builtin, helpers: Helpers<'_>) -> i64 {
    shake::note_builtin(builtin);
    let addr = helpers.realm().cast_unsigned() + method_offset(builtin);
    HEAP_BITS | i64::from(addr)
}

/// Build the image bytes for `base`: `first_slot` is the funcref-table slot
/// of [`Builtin::ALL`]'s first entry, `strings` the static-string offsets.
pub(super) fn image(base: i32, first_slot: u32, strings: &StrOffsets) -> Vec<u8> {
    let registry = registry();
    let at = |s: &str| strings.get(s).copied().unwrap_or(HEAP_BASE).cast_unsigned();
    let heap = |addr: u32| abi::HEAP | u64::from(addr);
    let base = base.cast_unsigned();
    let function_proto = heap(base + intrinsic_offset(Intrinsic::FunctionPrototype));
    let mut blob = Vec::new();
    // A `TYPE_FUNCTION` block's payload after its prefix: the funcref slot, a
    // reserved word, and an `undefined` environment.
    let fn_payload = |blob: &mut Vec<u8>, builtin: Builtin| {
        blob.extend_from_slice(&(first_slot + builtin.index()).to_le_bytes());
        blob.extend_from_slice(&0u32.to_le_bytes());
        blob.extend_from_slice(&abi::UNDEFINED.to_le_bytes());
    };
    for intrinsic in intrinsics() {
        let addr = base + intrinsic_offset(intrinsic);
        let proto = intrinsic
            .proto()
            .map_or(abi::NULL, |p| heap(base + intrinsic_offset(p)));
        blob.extend_from_slice(&intrinsic.header());
        blob.extend_from_slice(&(addr + intrinsic.prefix_size()).to_le_bytes());
        blob.extend_from_slice(&proto.to_le_bytes());
        if let Some(builtin) = intrinsic.call() {
            fn_payload(&mut blob, builtin);
        } else if intrinsic.is_array() {
            // `length` 0, no element store.
            blob.extend_from_slice(&0u64.to_le_bytes());
        }
        let count = entry_count(intrinsic);
        let (watched, bit) = intrinsic
            .watch_bit()
            .map_or((0, 0), |bit| (abi::PROPS_WATCHED, bit));
        let symbol_keys = registry
            .iter()
            .any(|e| e.intrinsic == intrinsic && matches!(e.key, Key::Symbol(_)));
        let tflags = abi::PROPS_HAS_NON_ENUM
            | watched
            | if symbol_keys {
                abi::PROPS_HAS_SYMBOL_KEYS
            } else {
                0
            };
        blob.extend_from_slice(&[abi::TYPE_PROPS, 0, tflags, bit]);
        for field in [count, count, count] {
            blob.extend_from_slice(&field.to_le_bytes());
        }
        for (i, e) in registry
            .iter()
            .enumerate()
            .filter(|(_, e)| e.intrinsic == intrinsic)
        {
            let value = match e.value {
                Value::Method(b) => heap(base + method_offset(b)),
                Value::Str(s) => heap(at(s)),
                Value::Num(n) if n.is_nan() => abi::QNAN,
                Value::Num(n) => n.to_bits(),
                Value::Undefined => abi::UNDEFINED,
                Value::Bool(true) => abi::TRUE,
                Value::Bool(false) => abi::FALSE,
                Value::Intrinsic(i) => heap(base + intrinsic_offset(i)),
                Value::Symbol(symbol) => heap(base + symbol_offset(symbol)),
                Value::Accessor { .. } => heap(base + accessor_offset(i)),
            };
            let key = match e.key {
                Key::Str(key) => at(key),
                Key::Symbol(symbol) => base + symbol_offset(symbol),
            };
            blob.extend_from_slice(&key.to_le_bytes());
            blob.extend_from_slice(&e.attrs.to_le_bytes());
            blob.extend_from_slice(&value.to_le_bytes());
        }
    }
    for builtin in methods() {
        blob.extend_from_slice(&[abi::TYPE_FUNCTION, 0, abi::FUNC_FLAG_LAZY, 0]);
        blob.extend_from_slice(&0u32.to_le_bytes());
        blob.extend_from_slice(&function_proto.to_le_bytes());
        fn_payload(&mut blob, builtin);
    }
    for &i in &layout().accessors {
        if let Value::Accessor { get, set } = registry[i].value {
            blob.extend_from_slice(&[abi::TYPE_ACCESSOR, 0, 0, 0]);
            blob.extend_from_slice(&0u32.to_le_bytes());
            for half in [Some(get), set] {
                let method = half.map_or(abi::UNDEFINED, |half| heap(base + method_offset(half)));
                blob.extend_from_slice(&method.to_le_bytes());
            }
        }
    }
    for symbol in WellKnown::ALL {
        blob.extend_from_slice(&[abi::TYPE_SYMBOL, 0, 0, 0]);
        blob.extend_from_slice(&0u32.to_le_bytes());
        blob.extend_from_slice(&heap(at(symbol.description())).to_le_bytes());
    }
    blob
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name gate's names are exactly the names of its builtins, so naming
    /// any of them, and only them, opens it (DESIGN.md §6.4).
    #[test]
    fn name_gates_list_their_builtins_names() {
        for gate in NameGate::ALL {
            let mut builtins: Vec<&str> = Builtin::ALL
                .into_iter()
                .filter(|b| b.name_gate() == Some(gate))
                .map(Builtin::name)
                .collect();
            builtins.sort_unstable();
            builtins.dedup();
            let mut listed = gate.names().to_vec();
            listed.sort_unstable();
            assert_eq!(builtins, listed, "{gate:?}");
        }
        let gates = NameGates::from_fn(|gate| gate == NameGate::Uri);
        assert!(gates.open(NameGate::Uri));
        assert!(!gates.open(NameGate::SetMethods));
        assert!(NameGate::ALL.into_iter().all(|g| NameGates::ALL.open(g)));
    }

    /// Static-string offsets for every realm string, as `collect_strings`
    /// would assign them.
    fn offsets() -> StrOffsets {
        (0..)
            .zip(strings())
            .map(|(i, s)| (JsStr::from(s), HEAP_BASE + 16 * i))
            .collect()
    }

    fn u32_at(image: &[u8], at: u32) -> u32 {
        let at = at as usize;
        u32::from_le_bytes([image[at], image[at + 1], image[at + 2], image[at + 3]])
    }

    fn u64_at(image: &[u8], at: u32) -> u64 {
        u64::from(u32_at(image, at)) | u64::from(u32_at(image, at + 4)) << 32
    }

    #[test]
    fn image_is_deterministic_and_addresses_are_constant() {
        let base = 4096;
        let strings = offsets();
        let image = image(base, 9, &strings);
        assert_eq!(
            image,
            super::image(base, 9, &strings),
            "deterministic bytes"
        );
        assert_eq!(image.len(), usize::try_from(image_size()).unwrap_or(0));
        assert_eq!(image_size() % 8, 0, "8-aligned size");
        let registry = registry();
        for intrinsic in intrinsics() {
            let offset = intrinsic_offset(intrinsic);
            assert_eq!(offset % 8, 0, "{intrinsic:?}: 8-aligned");
            // The address is the base plus a layout-only offset.
            let bits = intrinsic_addr_bits(base, intrinsic);
            assert_eq!(intrinsic_addr_bits(base + 64, intrinsic), bits + 64);
            assert_eq!(bits, HEAP_BITS | i64::from(base + offset.cast_signed()));
            // Header, `props` right behind the prefix, `proto` per the registry.
            let kind = if intrinsic.call().is_some() {
                abi::TYPE_FUNCTION
            } else if intrinsic.is_array() {
                abi::TYPE_ARRAY
            } else {
                abi::TYPE_OBJECT
            };
            assert_eq!(image[offset as usize], kind, "{intrinsic:?}: kind");
            let prefix = intrinsic.prefix_size();
            let props = u32_at(&image, offset + abi::OBJ_PROPS_OFFSET);
            assert_eq!(props, base.cast_unsigned() + offset + prefix);
            let proto = u64_at(&image, offset + abi::OBJ_PROTO_OFFSET);
            let expected = intrinsic
                .proto()
                .map_or(abi::NULL, |p| intrinsic_addr_bits(base, p).cast_unsigned());
            assert_eq!(proto, expected, "{intrinsic:?}: proto");
            // A full table of the intrinsic's entries, keyed by interned strings.
            let table = offset + prefix;
            let count = entry_count(intrinsic);
            assert_eq!(image[table as usize], abi::TYPE_PROPS);
            let tflags = image[(table + abi::PROPS_TFLAGS_OFFSET) as usize];
            let bit = image[(table + abi::PROPS_WATCH_BIT_OFFSET) as usize];
            match intrinsic.watch_bit() {
                Some(expected) => {
                    assert_ne!(tflags & abi::PROPS_WATCHED, 0, "{intrinsic:?}: watched");
                    assert_eq!(bit, expected, "{intrinsic:?}: dirty bit");
                }
                None => assert_eq!((tflags & abi::PROPS_WATCHED, bit), (0, 0)),
            }
            assert_eq!(u32_at(&image, table + abi::PROPS_CAP_OFFSET), count);
            for (k, e) in (0..).zip(registry.iter().filter(|e| e.intrinsic == intrinsic)) {
                let entry = table + abi::PROPS_HEADER_SIZE + abi::PROP_ENTRY_SIZE * k;
                let key = u32_at(&image, entry + abi::PROP_KEY_OFFSET);
                let expected = match e.key {
                    Key::Str(key) => strings.get(key).copied(),
                    Key::Symbol(symbol) => {
                        Some((base.cast_unsigned() + symbol_offset(symbol)).cast_signed())
                    }
                };
                assert_eq!(Some(key.cast_signed()), expected);
            }
        }
        // Every method block is a lazy function inheriting %Function.prototype%,
        // pointing at its builtin's funcref slot.
        let function_proto = intrinsic_addr_bits(base, Intrinsic::FunctionPrototype);
        for builtin in methods() {
            let at = method_offset(builtin);
            assert_eq!(
                &image[at as usize..at as usize + 4],
                &[abi::TYPE_FUNCTION, 0, abi::FUNC_FLAG_LAZY, 0]
            );
            assert_eq!(
                u64_at(&image, at + abi::OBJ_PROTO_OFFSET),
                function_proto.cast_unsigned()
            );
            assert_eq!(
                u32_at(&image, at + abi::FUNC_INDEX_OFFSET),
                9 + builtin.index()
            );
        }
    }

    #[test]
    fn restricted_function_properties_share_one_throw_type_error() {
        let (base, strings) = (4096, offsets());
        let image = image(base, 9, &strings);
        let registry = registry();
        let thrower = (HEAP_BITS
            | i64::from(base + method_offset(Builtin::ThrowTypeError).cast_signed()))
        .cast_unsigned();
        let table = intrinsic_offset(Intrinsic::FunctionPrototype) + abi::FUNC_BLOCK_SIZE;
        let mut found = Vec::new();
        for (k, e) in (0..).zip(
            registry
                .iter()
                .filter(|e| e.intrinsic == Intrinsic::FunctionPrototype),
        ) {
            let Key::Str(key @ ("caller" | "arguments")) = e.key else {
                continue;
            };
            let entry = table + abi::PROPS_HEADER_SIZE + abi::PROP_ENTRY_SIZE * k;
            assert_eq!(
                u32_at(&image, entry + abi::PROP_ATTRS_OFFSET),
                abi::ATTR_ACCESSOR | abi::ATTR_CONFIGURABLE,
                "{key}: attrs"
            );
            let block = u32_at(&image, entry + abi::PROP_VALUE_OFFSET) - base.cast_unsigned();
            assert_eq!(image[block as usize], abi::TYPE_ACCESSOR);
            // get === set === the one %ThrowTypeError% for both properties.
            assert_eq!(u64_at(&image, block + abi::ACCESSOR_GET_OFFSET), thrower);
            assert_eq!(u64_at(&image, block + abi::ACCESSOR_SET_OFFSET), thrower);
            found.push(key);
        }
        assert_eq!(found, ["caller", "arguments"]);
        // %ThrowTypeError% is a plain (non-constructor) function: length 0, name "".
        assert_eq!(Builtin::ThrowTypeError.length(), 0);
        assert_eq!(Builtin::ThrowTypeError.name(), "");
        let at = method_offset(Builtin::ThrowTypeError) as usize;
        assert_eq!(image[at + 2] & abi::FUNC_FLAG_CONSTRUCTOR, 0);
    }

    #[test]
    fn well_known_symbols_are_static_symbol_blocks() {
        let (base, strings) = (4096, offsets());
        let image = image(base, 9, &strings);
        let registry = registry();
        for symbol in WellKnown::ALL {
            let at = symbol_offset(symbol);
            assert_eq!(at % 8, 0, "{symbol:?}: 8-aligned");
            assert_eq!(
                &image[at as usize..at as usize + 8],
                &[abi::TYPE_SYMBOL, 0, 0, 0, 0, 0, 0, 0]
            );
            let description = u64_at(&image, at + abi::SYMBOL_DESCRIPTION_OFFSET);
            let expected = strings.get(symbol.description()).copied().unwrap_or(0);
            assert_eq!(description, abi::HEAP | u64::from(expected.cast_unsigned()));
            // `Symbol.<name>` holds the block, non-writable/enumerable/configurable.
            let entry = registry
                .iter()
                .find(|e| {
                    e.intrinsic == Intrinsic::Ctor(BuiltinCtor::Symbol)
                        && e.key == Key::Str(symbol.name())
                })
                .map(|e| (e.attrs, e.value));
            assert_eq!(entry, Some((CONST_ATTRS, Value::Symbol(symbol))));
        }
        // Only a table holding a symbol key is flagged HAS_SYMBOL_KEYS.
        for intrinsic in intrinsics() {
            let table = intrinsic_offset(intrinsic) + intrinsic.prefix_size();
            let tflags = image[(table + abi::PROPS_TFLAGS_OFFSET) as usize];
            let symbol_keys = matches!(
                intrinsic,
                Intrinsic::Prototype(
                    BuiltinCtor::Symbol
                        | BuiltinCtor::Array
                        | BuiltinCtor::String
                        | BuiltinCtor::Map
                        | BuiltinCtor::Set
                        | BuiltinCtor::WeakMap
                        | BuiltinCtor::WeakSet
                        | BuiltinCtor::WeakRef
                        | BuiltinCtor::FinalizationRegistry
                        | BuiltinCtor::Promise
                        | BuiltinCtor::Date
                        | BuiltinCtor::ArrayBuffer
                        | BuiltinCtor::DataView
                        | BuiltinCtor::TypedArray
                ) | Intrinsic::Ctor(
                    BuiltinCtor::Array
                        | BuiltinCtor::Map
                        | BuiltinCtor::Set
                        | BuiltinCtor::Promise
                        | BuiltinCtor::ArrayBuffer
                        | BuiltinCtor::TypedArray
                ) | Intrinsic::FunctionPrototype
                    | Intrinsic::IteratorPrototype
                    | Intrinsic::AsyncIteratorPrototype
                    | Intrinsic::IterPrototype(_)
                    | Intrinsic::IteratorHelperPrototype
                    | Intrinsic::GeneratorPrototype
                    | Intrinsic::AsyncGeneratorPrototype
                    | Intrinsic::Math
                    | Intrinsic::Json
                    | Intrinsic::Reflect
                    | Intrinsic::BigIntPrototype
                    | Intrinsic::RegExp
                    | Intrinsic::RegExpPrototype
                    | Intrinsic::RegExpStringIteratorPrototype
                    | Intrinsic::DisposableStackPrototype(_)
            );
            assert_eq!(
                tflags & abi::PROPS_HAS_SYMBOL_KEYS != 0,
                symbol_keys,
                "{intrinsic:?}: HAS_SYMBOL_KEYS"
            );
        }
        assert_eq!(
            Intrinsic::Prototype(BuiltinCtor::Symbol).watch_bit(),
            Some(14)
        );
        assert_eq!(Intrinsic::SymbolRegistry.proto(), None);
    }

    #[test]
    fn async_from_sync_iterator_prototype_is_hidden() {
        // `%AsyncFromSyncIteratorPrototype%` (DESIGN.md §7.8): unreachable from the
        // global object, holding the promise-returning `next` / `return` /
        // `throw` of the async-from-sync wrappers.
        assert_eq!(
            Intrinsic::AsyncFromSyncIteratorPrototype.proto(),
            Some(Intrinsic::AsyncIteratorPrototype)
        );
        assert_eq!(Intrinsic::AsyncFromSyncIteratorPrototype.watch_bit(), None);
        for request in [
            AsyncGenRequest::Next,
            AsyncGenRequest::Return,
            AsyncGenRequest::Throw,
        ] {
            let builtin = Builtin::Iter(IterOp::Async(AsyncIterOp::FromSync(request)));
            assert_eq!(
                method_of(Intrinsic::AsyncFromSyncIteratorPrototype, request.name()),
                Some(builtin)
            );
            assert_eq!(builtin.length(), 1);
        }
        assert!(
            registry()
                .iter()
                .all(|e| e.value != Value::Intrinsic(Intrinsic::AsyncFromSyncIteratorPrototype))
        );
    }

    #[test]
    fn iterator_prototypes_form_the_spec_chain() {
        use Intrinsic::{
            AsyncGeneratorPrototype, AsyncIteratorPrototype, GeneratorPrototype, IterPrototype,
            IteratorPrototype, ObjectPrototype,
        };
        assert_eq!(IteratorPrototype.proto(), Some(ObjectPrototype));
        assert_eq!(AsyncIteratorPrototype.proto(), Some(ObjectPrototype));
        assert_eq!(GeneratorPrototype.proto(), Some(IteratorPrototype));
        assert_eq!(
            AsyncGeneratorPrototype.proto(),
            Some(AsyncIteratorPrototype)
        );
        for family in IterFamily::ALL {
            assert_eq!(IterPrototype(family).proto(), Some(IteratorPrototype));
            assert!(IterPrototype(family).watch_bit().is_some());
        }
        // `Iterator.prototype` is `%IteratorPrototype%`, whose `constructor`
        // and `@@toStringTag` are accessors; the wrappers inherit it.
        assert_eq!(prototype_of(BuiltinCtor::Iterator), IteratorPrototype);
        assert_eq!(
            Intrinsic::WrapForValidIteratorPrototype.proto(),
            Some(IteratorPrototype)
        );
        let registry = registry();
        let own = |key| {
            registry
                .iter()
                .filter(|e| e.intrinsic == IteratorPrototype && e.key == key)
                .map(|e| (e.attrs, e.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            own(Key::Str("constructor")),
            [(
                ACCESSOR_ATTRS,
                Value::Accessor {
                    get: Builtin::Iterator(IteratorOp::ConstructorGet),
                    set: Some(Builtin::Iterator(IteratorOp::ConstructorSet)),
                }
            )]
        );
        assert_eq!(
            own(Key::Symbol(WellKnown::ToStringTag)),
            [(
                ACCESSOR_ATTRS,
                Value::Accessor {
                    get: Builtin::Iterator(IteratorOp::TagGet),
                    set: Some(Builtin::Iterator(IteratorOp::TagSet)),
                }
            )]
        );
        // The iterator prototypes' bits (15..=19) and the `%Array%` /
        // `%Promise%` ones (20, 21), all distinct.
        let mut bits: Vec<u8> = intrinsics().filter_map(Intrinsic::watch_bit).collect();
        bits.sort_unstable();
        bits.dedup();
        assert_eq!(bits, (0..=21).collect::<Vec<u8>>());
        // The `[@@iterator]` aliases share one method block.
        let symbol_method = |intrinsic, symbol| {
            registry.iter().find_map(|e| {
                (e.intrinsic == intrinsic && e.key == Key::Symbol(symbol)).then_some(e.value)
            })
        };
        assert_eq!(
            symbol_method(
                Intrinsic::Prototype(BuiltinCtor::Array),
                WellKnown::Iterator
            ),
            Some(Value::Method(Builtin::Iter(IterOp::ArrayIter(
                IterKind::Values
            ))))
        );
        let set_values = Builtin::Iter(IterOp::CollectionIter {
            set: true,
            kind: IterKind::Values,
        });
        assert_eq!(
            method_of(Intrinsic::Prototype(BuiltinCtor::Set), "keys"),
            Some(set_values)
        );
        assert_eq!(
            symbol_method(Intrinsic::Prototype(BuiltinCtor::Map), WellKnown::Iterator),
            Some(Value::Method(Builtin::Iter(IterOp::CollectionIter {
                set: false,
                kind: IterKind::Entries,
            })))
        );
    }

    #[test]
    fn array_buffer_intrinsics_follow_every_other() {
        // DESIGN.md §7.9: `%ArrayBuffer%` and its prototype are appended
        // to the image; the constructor is `SELF_ALLOC`, `length` 1.
        let all: Vec<Intrinsic> = intrinsics().collect();
        let ctor = Intrinsic::Ctor(BuiltinCtor::ArrayBuffer);
        let proto = Intrinsic::Prototype(BuiltinCtor::ArrayBuffer);
        // The binary pairs, then `%BigInt.prototype%`, `%RegExp%`,
        // `%RegExp.prototype%`, `%RegExpStringIteratorPrototype%` and the
        // stack intrinsics close the image.
        let binary = all.len() - 4 - DSTACK_INTRINSICS.len() - 2 * BINARY_CTORS.len();
        assert_eq!(all[binary..binary + 2], [ctor, proto]);
        assert_eq!(all.iter().filter(|i| **i == ctor).count(), 1);
        assert_eq!(
            ctor.flags(),
            abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_SELF_ALLOC
        );
        assert_eq!(Builtin::Ctor(BuiltinCtor::ArrayBuffer).length(), 1);
        assert_eq!(proto.proto(), Some(Intrinsic::ObjectPrototype));
        assert_eq!(ctor.proto(), Some(Intrinsic::FunctionPrototype));
        let registry = registry();
        let own = |intrinsic, key| {
            registry
                .iter()
                .filter(|e| e.intrinsic == intrinsic && e.key == key)
                .map(|e| (e.attrs, e.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            own(ctor, Key::Str("isView")),
            [(
                METHOD_ATTRS,
                Value::Method(Builtin::ArrayBuffer(ArrayBufferOp::IsView))
            )]
        );
        assert_eq!(
            own(ctor, Key::Symbol(WellKnown::Species)),
            [(
                ACCESSOR_ATTRS,
                Value::Accessor {
                    get: Builtin::Species(SpeciesOp::Getter(BuiltinCtor::ArrayBuffer)),
                    set: None,
                }
            )]
        );
        for (op, key) in ArrayBufferOp::GETTERS {
            assert_eq!(
                own(proto, Key::Str(key)),
                [(
                    ACCESSOR_ATTRS,
                    Value::Accessor {
                        get: Builtin::ArrayBuffer(op),
                        set: None,
                    }
                )]
            );
            assert_eq!(Builtin::ArrayBuffer(op).name(), format!("get {key}"));
            assert_eq!(Builtin::ArrayBuffer(op).length(), 0);
        }
        for (op, length) in [
            (ArrayBufferOp::Resize, 1),
            (ArrayBufferOp::Slice, 2),
            (ArrayBufferOp::Transfer, 0),
            (ArrayBufferOp::TransferToFixedLength, 0),
        ] {
            let builtin = Builtin::ArrayBuffer(op);
            assert_eq!(method_of(proto, builtin.name()), Some(builtin));
            assert_eq!(builtin.length(), length);
        }
        assert_eq!(
            own(proto, Key::Symbol(WellKnown::ToStringTag)),
            [(FN_FACT_ATTRS, Value::Str("ArrayBuffer"))]
        );
        assert_eq!(
            own(Intrinsic::Global, Key::Str("ArrayBuffer")),
            [(METHOD_ATTRS, Value::Intrinsic(ctor))]
        );
        assert_eq!(ctor.watch_bit(), None);
        assert_eq!(proto.watch_bit(), None);
    }

    #[test]
    fn data_view_intrinsics_follow_array_buffer() {
        // DESIGN.md §7.9: `%DataView%` and its prototype follow the
        // `ArrayBuffer` pair; the constructor is `SELF_ALLOC`, `length` 1.
        let all: Vec<Intrinsic> = intrinsics().collect();
        let ctor = Intrinsic::Ctor(BuiltinCtor::DataView);
        let proto = Intrinsic::Prototype(BuiltinCtor::DataView);
        let binary = all
            .iter()
            .position(|i| *i == Intrinsic::Ctor(BuiltinCtor::ArrayBuffer))
            .unwrap_or(all.len());
        assert_eq!(
            all[binary..binary + 4],
            [
                Intrinsic::Ctor(BuiltinCtor::ArrayBuffer),
                Intrinsic::Prototype(BuiltinCtor::ArrayBuffer),
                ctor,
                proto
            ]
        );
        assert_eq!(all.iter().filter(|i| **i == ctor).count(), 1);
        assert_eq!(
            ctor.flags(),
            abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_SELF_ALLOC
        );
        assert_eq!(Builtin::Ctor(BuiltinCtor::DataView).length(), 1);
        assert_eq!(proto.proto(), Some(Intrinsic::ObjectPrototype));
        let registry = registry();
        let own = |intrinsic, key| {
            registry
                .iter()
                .filter(|e| e.intrinsic == intrinsic && e.key == key)
                .map(|e| (e.attrs, e.value))
                .collect::<Vec<_>>()
        };
        for (op, key) in DataViewOp::GETTERS {
            assert_eq!(
                own(proto, Key::Str(key)),
                [(
                    ACCESSOR_ATTRS,
                    Value::Accessor {
                        get: Builtin::DataView(op),
                        set: None,
                    }
                )]
            );
            assert_eq!(Builtin::DataView(op).name(), format!("get {key}"));
            assert_eq!(Builtin::DataView(op).length(), 0);
        }
        for (kind, get, set) in DataViewOp::KINDS {
            for (builtin, name, length) in [
                (Builtin::DataView(DataViewOp::Get(kind)), get, 1),
                (Builtin::DataView(DataViewOp::Set(kind)), set, 2),
            ] {
                assert_eq!(builtin.name(), name);
                assert_eq!(method_of(proto, name), Some(builtin));
                assert_eq!(builtin.length(), length);
            }
        }
        assert_eq!(
            own(proto, Key::Symbol(WellKnown::ToStringTag)),
            [(FN_FACT_ATTRS, Value::Str("DataView"))]
        );
        assert_eq!(
            own(Intrinsic::Global, Key::Str("DataView")),
            [(METHOD_ATTRS, Value::Intrinsic(ctor))]
        );
        assert_eq!(ctor.watch_bit(), None);
        assert_eq!(proto.watch_bit(), None);
    }

    #[test]
    fn typed_array_intrinsics_follow_array_buffer() {
        // DESIGN.md §7.9: `%TypedArray%`, its prototype, then each concrete
        // constructor and prototype in kind order, after `%ArrayBuffer%` and
        // `%DataView%`, before `%BigInt.prototype%` and the `RegExp`
        // intrinsics.
        let all: Vec<Intrinsic> = intrinsics().collect();
        let tail: Vec<Intrinsic> = BINARY_CTORS
            .into_iter()
            .flat_map(|c| [Intrinsic::Ctor(c), Intrinsic::Prototype(c)])
            .chain([
                Intrinsic::BigIntPrototype,
                Intrinsic::RegExp,
                Intrinsic::RegExpPrototype,
                Intrinsic::RegExpStringIteratorPrototype,
            ])
            .chain(DSTACK_INTRINSICS)
            .collect();
        assert_eq!(all[all.len() - tail.len()..], tail[..]);
        assert_eq!(BINARY_CTORS[2], BuiltinCtor::TypedArray);
        let ta = Intrinsic::Ctor(BuiltinCtor::TypedArray);
        let ta_proto = Intrinsic::Prototype(BuiltinCtor::TypedArray);
        assert_eq!(ta.proto(), Some(Intrinsic::FunctionPrototype));
        assert_eq!(ta_proto.proto(), Some(Intrinsic::ObjectPrototype));
        assert_eq!(Builtin::Ctor(BuiltinCtor::TypedArray).length(), 0);
        assert_eq!(BuiltinCtor::from_name("TypedArray"), None);
        let registry = registry();
        let own = |intrinsic, key| {
            registry
                .iter()
                .filter(|e| e.intrinsic == intrinsic && e.key == key)
                .map(|e| (e.attrs, e.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            own(ta, Key::Str("name")),
            [(FN_FACT_ATTRS, Value::Str("TypedArray"))]
        );
        for op in [TypedArrayOp::From, TypedArrayOp::Of] {
            let builtin = Builtin::TypedArray(op);
            assert_eq!(
                own(ta, Key::Str(builtin.name())),
                [(METHOD_ATTRS, Value::Method(builtin))]
            );
        }
        assert_eq!(Builtin::TypedArray(TypedArrayOp::From).length(), 1);
        assert_eq!(Builtin::TypedArray(TypedArrayOp::Of).length(), 0);
        assert_eq!(
            own(ta, Key::Symbol(WellKnown::Species)),
            [(
                ACCESSOR_ATTRS,
                Value::Accessor {
                    get: Builtin::Species(SpeciesOp::Getter(BuiltinCtor::TypedArray)),
                    set: None,
                }
            )]
        );
        for (op, key) in TypedArrayOp::GETTERS {
            assert_eq!(
                own(ta_proto, Key::Str(key)),
                [(
                    ACCESSOR_ATTRS,
                    Value::Accessor {
                        get: Builtin::TypedArray(op),
                        set: None,
                    }
                )]
            );
            assert_eq!(Builtin::TypedArray(op).name(), format!("get {key}"));
        }
        assert_eq!(
            own(ta_proto, Key::Symbol(WellKnown::ToStringTag)),
            [(
                ACCESSOR_ATTRS,
                Value::Accessor {
                    get: Builtin::TypedArray(TypedArrayOp::ToStringTag),
                    set: None,
                }
            )]
        );
    }

    #[test]
    fn typed_array_prototype_entries() {
        // DESIGN.md §7.9: the `%TypedArray.prototype%` iterator methods
        // (`[@@iterator]` is `values`), and each concrete constructor's facts.
        let ta = Intrinsic::Ctor(BuiltinCtor::TypedArray);
        let ta_proto = Intrinsic::Prototype(BuiltinCtor::TypedArray);
        let registry = registry();
        let own = |intrinsic, key| {
            registry
                .iter()
                .filter(|e| e.intrinsic == intrinsic && e.key == key)
                .map(|e| (e.attrs, e.value))
                .collect::<Vec<_>>()
        };
        let values = Builtin::TypedArray(TypedArrayOp::Values);
        assert_eq!(method_of(ta_proto, "values"), Some(values));
        assert_eq!(
            own(ta_proto, Key::Symbol(WellKnown::Iterator)),
            [(METHOD_ATTRS, Value::Method(values))]
        );
        for op in [TypedArrayOp::Keys, TypedArrayOp::Entries] {
            assert_eq!(
                method_of(ta_proto, Builtin::TypedArray(op).name()),
                Some(Builtin::TypedArray(op))
            );
        }
        assert_eq!(
            own(ta_proto, Key::Str("constructor")),
            [(METHOD_ATTRS, Value::Intrinsic(ta))]
        );
        for kind in ElementKind::ALL {
            let ctor = BuiltinCtor::Typed(kind);
            let (c, p) = (Intrinsic::Ctor(ctor), Intrinsic::Prototype(ctor));
            assert_eq!(c.proto(), Some(ta));
            assert_eq!(p.proto(), Some(ta_proto));
            assert_eq!(
                c.flags(),
                abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_SELF_ALLOC
            );
            assert_eq!(Builtin::Ctor(ctor).length(), 3);
            assert_eq!(BuiltinCtor::from_name(kind.name()), Some(ctor));
            let bytes = Value::Num(f64::from(kind.size()));
            assert_eq!(
                own(c, Key::Str("BYTES_PER_ELEMENT")),
                [(CONST_ATTRS, bytes)]
            );
            assert_eq!(
                own(p, Key::Str("BYTES_PER_ELEMENT")),
                [(CONST_ATTRS, bytes)]
            );
            assert_eq!(
                own(p, Key::Str("constructor")),
                [(METHOD_ATTRS, Value::Intrinsic(c))]
            );
            assert_eq!(
                own(Intrinsic::Global, Key::Str(kind.name())),
                [(METHOD_ATTRS, Value::Intrinsic(c))]
            );
            assert_eq!(c.watch_bit(), None);
        }
    }

    #[test]
    fn typed_array_prototype_methods() {
        // DESIGN.md §7.9, stage T3b: every method on `%TypedArray.prototype%`
        // under its name with its spec `length`, and `toString` the very
        // function object of `Array.prototype.toString`.
        let ta_proto = Intrinsic::Prototype(BuiltinCtor::TypedArray);
        let lengths = [
            ("at", 1),
            ("copyWithin", 2),
            ("every", 1),
            ("fill", 1),
            ("filter", 1),
            ("find", 1),
            ("findIndex", 1),
            ("findLast", 1),
            ("findLastIndex", 1),
            ("forEach", 1),
            ("includes", 1),
            ("indexOf", 1),
            ("join", 1),
            ("lastIndexOf", 1),
            ("map", 1),
            ("reduce", 1),
            ("reduceRight", 1),
            ("reverse", 0),
            ("set", 1),
            ("slice", 2),
            ("some", 1),
            ("sort", 1),
            ("subarray", 2),
            ("toLocaleString", 0),
            ("toReversed", 0),
            ("toSorted", 1),
            ("with", 2),
        ];
        assert_eq!(TypedArrayOp::METHODS.len(), lengths.len());
        for (op, (key, length)) in TypedArrayOp::METHODS.into_iter().zip(lengths) {
            let builtin = Builtin::TypedArray(op);
            assert_eq!(builtin.name(), key);
            assert_eq!(builtin.length(), length, "{key}");
            assert_eq!(method_of(ta_proto, key), Some(builtin));
            assert!(Builtin::ALL.contains(&builtin));
        }
        let registry = registry();
        let to_string: Vec<_> = registry
            .iter()
            .filter(|e| e.intrinsic == ta_proto && e.key == Key::Str("toString"))
            .map(|e| (e.attrs, e.value))
            .collect();
        assert_eq!(
            to_string,
            [(METHOD_ATTRS, Value::Method(Builtin::ArrayToString))]
        );
        assert_eq!(
            method_of(Intrinsic::Prototype(BuiltinCtor::Array), "toString"),
            Some(Builtin::ArrayToString)
        );
    }

    #[test]
    fn float16_and_base64_entries() {
        // DESIGN.md §7.9, stage T5a: the base64 / hex statics on
        // `%Uint8Array%` and methods on its prototype (binary builtins), the
        // Float16 `DataView` pair, and `Math.f16round` (not binary).
        let uint8 = BuiltinCtor::Typed(ElementKind::Uint8);
        let float16 = BuiltinCtor::Typed(ElementKind::Float16);
        for (op, owner, length) in [
            (Base64Op::FromBase64, Intrinsic::Ctor(uint8), 1),
            (Base64Op::FromHex, Intrinsic::Ctor(uint8), 1),
            (Base64Op::ToBase64, Intrinsic::Prototype(uint8), 0),
            (Base64Op::ToHex, Intrinsic::Prototype(uint8), 0),
            (Base64Op::SetFromBase64, Intrinsic::Prototype(uint8), 1),
            (Base64Op::SetFromHex, Intrinsic::Prototype(uint8), 1),
        ] {
            let builtin = Builtin::Base64(op);
            assert_eq!(builtin.name(), op.name());
            assert_eq!(builtin.length(), length, "{}", op.name());
            assert_eq!(method_of(owner, op.name()), Some(builtin));
            assert!(Builtin::ALL.contains(&builtin) && builtin.is_binary());
        }
        assert_eq!(
            method_of(
                Intrinsic::Ctor(BuiltinCtor::Typed(ElementKind::Int8)),
                "fromHex"
            ),
            None
        );
        let dv = Intrinsic::Prototype(BuiltinCtor::DataView);
        let get = Builtin::DataView(DataViewOp::Get(ElementKind::Float16));
        let set = Builtin::DataView(DataViewOp::Set(ElementKind::Float16));
        assert_eq!(method_of(dv, "getFloat16"), Some(get));
        assert_eq!(method_of(dv, "setFloat16"), Some(set));
        assert_eq!((get.length(), set.length()), (1, 2));
        let f16round = Builtin::Math(MathOp::F16round);
        assert_eq!(method_of(Intrinsic::Math, "f16round"), Some(f16round));
        assert_eq!(f16round.length(), 1);
        assert!(!f16round.is_binary());
        assert_eq!(BuiltinCtor::from_name("Float16Array"), Some(float16));
        assert_eq!(ElementKind::Float16.kind(), 7);
        assert_eq!(ElementKind::Float16.size(), 2);
        assert!(Intrinsic::Ctor(float16).is_binary());
    }

    #[test]
    fn disposable_stack_intrinsics_close_the_image() {
        // DESIGN.md §7.10.4: both families, `SELF_ALLOC` constructors of
        // `length` 0, their members in the spec's section order, the
        // dispose alias sharing the method block, every entry a disposal
        // entry.
        let all: Vec<Intrinsic> = intrinsics().collect();
        assert_eq!(all[all.len() - 4..], DSTACK_INTRINSICS[..]);
        let registry = registry();
        for is_async in [false, true] {
            let ctor = Intrinsic::DisposableStack(is_async);
            let proto = Intrinsic::DisposableStackPrototype(is_async);
            assert_eq!(
                ctor.flags(),
                abi::FUNC_FLAG_CONSTRUCTOR | abi::FUNC_FLAG_SELF_ALLOC
            );
            assert_eq!(ctor.call(), Some(stack_builtin(is_async, StackOp::Ctor)));
            assert_eq!(ctor.proto(), Some(Intrinsic::FunctionPrototype));
            assert_eq!(proto.proto(), Some(Intrinsic::ObjectPrototype));
            assert_eq!(ctor.watch_bit(), None);
            let keys: Vec<Key> = registry
                .iter()
                .filter(|e| e.intrinsic == proto)
                .map(|e| e.key)
                .collect();
            let (dispose, symbol, tag) = if is_async {
                (
                    "disposeAsync",
                    WellKnown::AsyncDispose,
                    "AsyncDisposableStack",
                )
            } else {
                ("dispose", WellKnown::Dispose, "DisposableStack")
            };
            assert_eq!(
                keys,
                [
                    Key::Str("adopt"),
                    Key::Str("constructor"),
                    Key::Str("defer"),
                    Key::Str(dispose),
                    Key::Str("disposed"),
                    Key::Str("move"),
                    Key::Str("use"),
                    Key::Symbol(symbol),
                    Key::Symbol(WellKnown::ToStringTag),
                ]
            );
            let dispose_builtin = stack_builtin(is_async, StackOp::Dispose);
            assert_eq!(method_of(proto, dispose), Some(dispose_builtin));
            assert_eq!(dispose_builtin.name(), dispose);
            let alias = registry.iter().find_map(|e| {
                (e.intrinsic == proto && e.key == Key::Symbol(symbol)).then_some(e.value)
            });
            assert_eq!(alias, Some(Value::Method(dispose_builtin)));
            for (op, length) in [
                (StackOp::Use, 1),
                (StackOp::Adopt, 2),
                (StackOp::Defer, 1),
                (StackOp::Move, 0),
                (StackOp::Dispose, 0),
                (StackOp::Disposed, 0),
                (StackOp::Ctor, 0),
            ] {
                assert_eq!(stack_builtin(is_async, op).length(), length, "{op:?}");
            }
            assert_eq!(
                stack_builtin(is_async, StackOp::Disposed).name(),
                "get disposed"
            );
            let global = registry
                .iter()
                .find(|e| e.intrinsic == Intrinsic::Global && e.key == Key::Str(tag))
                .map(|e| (e.attrs, e.value));
            assert_eq!(global, Some((METHOD_ATTRS, Value::Intrinsic(ctor))));
            for entry in registry
                .iter()
                .filter(|e| e.intrinsic == ctor || e.intrinsic == proto)
            {
                assert!(entry.is_disposal(), "{entry:?}");
            }
            assert!(
                registry
                    .iter()
                    .filter(|e| e.value == Value::Intrinsic(ctor))
                    .all(Entry::is_disposal)
            );
        }
        // The internal steps of `disposeAsync()` are installed nowhere.
        for step in [
            AsyncDisposeStep::Run,
            AsyncDisposeStep::Resume,
            AsyncDisposeStep::Reject,
        ] {
            let builtin = Builtin::Disposal(DisposalOp::AsyncStep(step));
            assert!(Builtin::ALL.contains(&builtin));
            assert!(builtin.is_disposal());
            assert!(registry.iter().all(|e| e.value != Value::Method(builtin)));
        }
    }

    #[test]
    fn closed_disposal_gate_leaves_the_disposal_objects_out() {
        // DESIGN.md §7.10.5: behind the closed gate the image holds no
        // `%SuppressedError%`, prototype or stack intrinsic, no entry on or
        // naming one, and none of their names; the iterator dispose methods
        // stay (their symbol keys are listable) and every offset stays inside
        // the smaller image.
        let open_size = image_size();
        let open_strings: Vec<&str> = strings().collect();
        let closed = DisposalScope::enter(false);
        assert!(intrinsics().all(|i| !i.is_disposal()));
        let registry = registry();
        assert!(registry.iter().all(|e| {
            !e.intrinsic.is_disposal()
                && !matches!(e.value, Value::Intrinsic(intrinsic) if intrinsic.is_disposal())
        }));
        let iterator_dispose = Builtin::Disposal(DisposalOp::IteratorDispose);
        assert!(methods().any(|b| b == iterator_dispose));
        assert!(methods().all(|b| {
            !matches!(b, Builtin::Disposal(DisposalOp::Stack { .. }))
                && b != Builtin::Ctor(BuiltinCtor::Error(ErrorKind::SuppressedError))
        }));
        let size = image_size();
        assert!(size < open_size, "{size} < {open_size}");
        let closed_strings: Vec<&str> = strings().collect();
        for text in [
            "DisposableStack",
            "AsyncDisposableStack",
            "SuppressedError",
            "disposeAsync",
            "get disposed",
            "adopt",
        ] {
            assert!(open_strings.contains(&text), "{text}");
            assert!(!closed_strings.contains(&text), "{text}");
        }
        let image = image(4096, 9, &offsets());
        assert_eq!(i32::try_from(image.len()).ok(), Some(size));
        for intrinsic in intrinsics() {
            assert!(intrinsic_offset(intrinsic).cast_signed() < size);
        }
        drop(closed);
        assert_eq!(image_size(), open_size, "the scope restores the full image");
    }

    #[test]
    fn emitted_module_is_deterministic() {
        let program = crate::ir::IrProgram {
            entry: crate::ir::EntryKind::Script,
            locals: 0,
            stmts: Vec::new(),
            functions: Vec::new(),
            module_cells: 0,
        };
        let options = super::super::CompileOptions::default();
        assert_eq!(
            super::super::emit(&program, options),
            super::super::emit(&program, options)
        );
    }
}
