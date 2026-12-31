//! In-house intermediate representation between the frontend and the emitter.
//!
//! [`IrNode`] is the expression tree and [`IrStmt`] the statement tree the
//! codegen lowers the AST into and the emitter walks; [`IrFunction`] is one
//! function body and [`IrProgram`] the whole program. Every value is a
//! NaN-boxed `i64` jsval (DESIGN.md §4). These are pure data types with no
//! parsing or codegen behaviour of their own.

/// The flavour of an [`IrNode::IndexOpSet`] read-modify-write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpSetKind {
    /// `obj[index] op= rhs`: combine the current value as-is; yield the new value.
    Compound,
    /// `++obj[index]` / `--obj[index]`: convert the current value with
    /// `ToNumeric` and step it by `rhs` (`±1`) in its own type
    /// ([`IrNode::NumericStep`]); yield the new value.
    PrefixUpdate,
    /// `obj[index]++` / `obj[index]--`: like [`Self::PrefixUpdate`], but yield the
    /// OLD value converted with `ToNumeric`.
    PostfixUpdate,
}

/// A binary operator over jsval operands.
///
/// Arithmetic operators (`Add`..`Mod`, `Exp`) and bitwise and shift operators
/// (`BitAnd`..`UShr`) compute inline on two numbers (`ToInt32`/`ToUint32` for
/// the bitwise ones) and otherwise apply `ToNumeric` (DESIGN.md §6.10.5): two
/// `BigInts` give a `BigInt`, a mix throws; comparison operators (`Lt`..`LooseNe`) produce a boolean jsval
/// (`true`/`false`). Relational operators (`Lt`..`Ge`) compare numerically;
/// `Eq`/`Ne` are strict `===`/`!==` (type-then-value across all jsval types);
/// `LooseEq`/`LooseNe` are loose `==`/`!=` (Abstract Equality with coercion).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// Addition (`+`).
    Add,
    /// Subtraction (`-`).
    Sub,
    /// Multiplication (`*`).
    Mul,
    /// Division (`/`).
    Div,
    /// Remainder (`%`): the `f64` truncated remainder `a - b * trunc(a / b)`,
    /// matching JS `%` sign semantics.
    Mod,
    /// Bitwise AND (`&`) over the operands' `ToInt32`.
    BitAnd,
    /// Bitwise OR (`|`) over the operands' `ToInt32`.
    BitOr,
    /// Bitwise XOR (`^`) over the operands' `ToInt32`.
    BitXor,
    /// Left shift (`<<`): `ToInt32(lhs)` shifted by `ToUint32(rhs) & 31`.
    Shl,
    /// Sign-propagating right shift (`>>`): `ToInt32(lhs)` shifted
    /// arithmetically by `ToUint32(rhs) & 31`.
    Shr,
    /// Zero-fill right shift (`>>>`): `ToUint32(lhs)` shifted logically by
    /// `ToUint32(rhs) & 31`; the result is an unsigned 32-bit number.
    UShr,
    /// Exponentiation (`**`, `**=`): `ToNumeric` both operands; two numbers
    /// compute `Number::exponentiate` (the `Math.pow` code), two `BigInts`
    /// `BigInt::exponentiate`, a mix throws (DESIGN.md §6.10.5).
    Exp,
    /// Less-than (`<`).
    Lt,
    /// Greater-than (`>`).
    Gt,
    /// Less-than-or-equal (`<=`).
    Le,
    /// Greater-than-or-equal (`>=`).
    Ge,
    /// Strict equality (`===`).
    Eq,
    /// Strict inequality (`!==`).
    Ne,
    /// Loose equality (`==`): JS Abstract Equality with number/string/boolean
    /// coercion (`null`/`undefined` mutually equal), falling back to identity for
    /// objects. See `emit_loose_eq`.
    LooseEq,
    /// Loose inequality (`!=`): the negation of [`BinOp::LooseEq`].
    LooseNe,
}

/// A short-circuit logical operator. Unlike [`BinOp`], these evaluate the left
/// operand once and branch, yielding an **operand jsval** (not a coerced
/// boolean): `&&`/`||` branch on JS truthiness, `??` branches on nullishness
/// (`null`/`undefined`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogicalOp {
    /// Logical AND (`&&`): if the left is truthy, yield the right, else the left.
    And,
    /// Logical OR (`||`): if the left is truthy, yield the left, else the right.
    Or,
    /// Nullish coalescing (`??`): if the left is `null`/`undefined`, yield the
    /// right, else the left.
    Nullish,
}

/// A `Math.*` built-in method. The methods through [`MathOp::Pow`] are also
/// recognized syntactically from a `Math.<name>(..)` member callee at codegen and
/// lowered inline to native wasm `f64` ops (or an inline loop, for
/// [`MathOp::Pow`]); the rest are reached through the `Math` object's function
/// values only. Every method converts each argument with `ToNumber`, in order,
/// before computing. The `Math.PI` / `Math.E` constants are property READS and
/// lower directly to [`IrNode::Num`], so they need no variant here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathOp {
    /// `Math.floor(x)` — largest integer ≤ x (wasm `f64.floor`).
    Floor,
    /// `Math.ceil(x)` — smallest integer ≥ x (wasm `f64.ceil`).
    Ceil,
    /// `Math.round(x)` — JS rounding `floor(x + 0.5)` (so `round(2.5) == 3` and
    /// `round(-2.5) == -2`), which differs from wasm's banker's `f64.nearest`.
    Round,
    /// `Math.trunc(x)` — integer part toward zero (wasm `f64.trunc`).
    Trunc,
    /// `Math.abs(x)` — magnitude (wasm `f64.abs`).
    Abs,
    /// `Math.sqrt(x)` — square root (wasm `f64.sqrt`).
    Sqrt,
    /// `Math.min(..)` — variadic minimum; empty args yield `+Infinity`. Folds
    /// wasm `f64.min`, which propagates NaN and orders `-0 < +0` like JS.
    Min,
    /// `Math.max(..)` — variadic maximum; empty args yield `-Infinity`. Folds
    /// wasm `f64.max`, which propagates NaN and orders `+0 > -0` like JS.
    Max,
    /// `Math.pow(base, exp)` — base raised to exp. wasm has no `f64` pow, so it is
    /// emitted inline: a multiply loop over `trunc(|exp|)` (exact for integer
    /// exponents), then the fractional part applied bit by bit via successive
    /// `f64.sqrt` roots of `base`. A negative exponent reciprocates the result; a
    /// negative base with a fractional exponent yields `NaN`.
    Pow,
    /// `Math.sign(x)` — `-1`, `1`, or `x` itself for `±0` / `NaN`.
    Sign,
    /// `Math.hypot(..)` — variadic; `+Infinity` when any argument is infinite,
    /// else `NaN` when any is `NaN`, else the scaled square root of the sum
    /// of squares (`+0` for no arguments).
    Hypot,
    /// `Math.clz32(x)` — leading zero bits of `ToUint32(x)` (wasm `i32.clz`).
    Clz32,
    /// `Math.fround(x)` — nearest `f32` (wasm `f32.demote_f64`).
    Fround,
    /// `Math.imul(a, b)` — the int32 product of `ToInt32(a)` and `ToInt32(b)`.
    Imul,
    /// `Math.cbrt(x)` (host).
    Cbrt,
    /// `Math.log(x)` (host).
    Log,
    /// `Math.log2(x)` (host).
    Log2,
    /// `Math.log10(x)` (host).
    Log10,
    /// `Math.log1p(x)` (host).
    Log1p,
    /// `Math.exp(x)` (host).
    Exp,
    /// `Math.expm1(x)` (host).
    Expm1,
    /// `Math.sin(x)` (host).
    Sin,
    /// `Math.cos(x)` (host).
    Cos,
    /// `Math.tan(x)` (host).
    Tan,
    /// `Math.asin(x)` (host).
    Asin,
    /// `Math.acos(x)` (host).
    Acos,
    /// `Math.atan(x)` (host).
    Atan,
    /// `Math.atan2(y, x)` (host).
    Atan2,
    /// `Math.sinh(x)` (host).
    Sinh,
    /// `Math.cosh(x)` (host).
    Cosh,
    /// `Math.tanh(x)` (host).
    Tanh,
    /// `Math.asinh(x)` (host).
    Asinh,
    /// `Math.acosh(x)` (host).
    Acosh,
    /// `Math.atanh(x)` (host).
    Atanh,
    /// `Math.random()` — a host pseudo-random number in `[0, 1)`.
    Random,
    /// `Math.f16round(x)` — nearest IEEE binary16 value (DESIGN.md §6.2).
    F16round,
}

/// An array higher-order method: `map`/`filter`/`reduce`/`forEach` (see
/// [`IrNode::ArrayHof`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayHofOp {
    /// `arr.map(fn)` — a NEW array of the same length where `result[i] =
    /// fn(element_i, i, arr)`.
    Map,
    /// `arr.filter(fn)` — a NEW array of the elements for which
    /// `fn(element_i, i, arr)` is JS-truthy, grown via the `__array_push` helper.
    Filter,
    /// `arr.reduce(fn[, init])` — folds `acc = fn(acc, element_i, i, arr)`,
    /// yielding the final accumulator.
    Reduce,
    /// `arr.forEach(fn)` — calls `fn(element_i, i, arr)` for side effects and
    /// yields `undefined`.
    ForEach,
}

/// A conversion: `String`/`Number`/`Boolean`/`parseInt`/`parseFloat` called
/// directly by a bare unshadowed name, the `String`/`Number`/`Boolean`
/// constructor bodies, and the internal `ToNumber` of numeric operators (see
/// [`IrNode::ConvertCall`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertOp {
    /// `ToString(x)` in the guest (`__to_string`), so an object's user
    /// `toString`/`valueOf` runs and may throw; a symbol throws.
    ToString,
    /// `String(x)` called (not constructed): [`ConvertOp::ToString`], except
    /// a symbol yields its `SymbolDescriptiveString` (`"Symbol(desc)"`).
    String,
    /// `ToNumber(x)` (unary `+`, the update desugarings): a number passes
    /// through, anything else goes through `__to_number` (`ToPrimitive`, then
    /// `StringToNumber`; a symbol or a `BigInt` throws).
    ToNumber,
    /// `Number(x)` (DESIGN.md §6.10.7): a number passes through inline like
    /// [`ConvertOp::ToNumber`], anything else goes through `__number_value`
    /// (`ToNumeric`, then a `BigInt` converts to its Number value).
    NumberCall,
    /// `Boolean(x)` — JS truthiness (a boolean jsval). Lowered to inline wasm.
    ToBoolean,
    /// `parseInt(s, radix)` — the guest `__parse_int` over `ToString(s)` and the
    /// radix (`undefined` when omitted).
    ParseInt,
    /// `parseFloat(s)` — the leading decimal float of `ToString(s)`, parsed on
    /// the host, or NaN when none.
    ParseFloat,
    /// `ToNumeric(x)` (DESIGN.md §6.10.5): a number passes through, anything
    /// else goes through `__to_numeric` (a `BigInt` is kept). The read of a
    /// non-local `++` / `--`.
    ToNumeric,
}

/// The inline fast path of an `Array.prototype` search/join method on an
/// array receiver (DESIGN.md §6.4), run by the guest `__array_search`
/// (`join`: `__array_join`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodOp {
    /// `arr.indexOf(x)` — first index where element `=== x`, else `-1`.
    IndexOf,
    /// `arr.includes(x)` — `SameValueZero` membership as a boolean.
    Includes,
    /// `arr.join(sep)` — concatenate `String(element)` for each element separated
    /// by the `sep` string (`","` when `sep` is omitted); `null`/`undefined`
    /// elements stringify to `""`. Yields a heap string.
    Join,
}

/// An `Object.*` collection built-in: `Object.keys`/`values`/`entries`.
/// `Object` is not a real binding — these are recognized syntactically from an
/// `Object.<name>(arg)` member callee at codegen (only when nothing named
/// `Object` shadows it) and each takes exactly one object argument, returning a
/// fresh growable array built in-wasm from the object's runtime key table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectBuiltinOp {
    /// `Object.keys(o)` — a NEW array of the object's own enumerable key strings,
    /// integer keys ascending first, then string keys in insertion order.
    Keys,
    /// `Object.values(o)` — a NEW array of the object's own enumerable values, in
    /// [`Self::Keys`] order.
    Values,
    /// `Object.entries(o)` — a NEW array of `[key, value]` two-element arrays, one
    /// per own enumerable property in [`Self::Keys`] order.
    Entries,
    /// The `for-in` key snapshot (not a JS builtin): a NEW array of the
    /// enumerable string keys of `o` and its prototype chain, each listed once
    /// (an own key shadows an inherited one), taken at loop entry.
    ForInKeys,
}

/// A compile-time JS string as UTF-16 code units: the text of a string literal
/// ([`IrNode::Str`]) or a static property key ([`PropKey`]). Unlike a Rust
/// `String` it holds a lone surrogate (`"\uD800"`) as its own unit, so a
/// literal reaches the data section losslessly. Compiler-built text converts
/// with `From<&str>`.
#[derive(Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JsStr(Box<[u16]>);

impl JsStr {
    /// The UTF-16 code units.
    pub fn as_units(&self) -> &[u16] {
        &self.0
    }

    /// The length in code units (the JS `.length`).
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the string is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether every code unit is ASCII.
    pub fn is_ascii(&self) -> bool {
        self.0.iter().all(|&unit| unit < 0x80)
    }

    /// The text as a Rust string, or `None` when it holds a lone surrogate.
    pub fn to_rust_string(&self) -> Option<String> {
        String::from_utf16(&self.0).ok()
    }
}

impl From<&str> for JsStr {
    fn from(text: &str) -> Self {
        Self(text.encode_utf16().collect())
    }
}

impl From<String> for JsStr {
    fn from(text: String) -> Self {
        Self::from(text.as_str())
    }
}

impl FromIterator<u16> for JsStr {
    fn from_iter<I: IntoIterator<Item = u16>>(units: I) -> Self {
        Self(units.into_iter().collect())
    }
}

impl std::borrow::Borrow<[u16]> for JsStr {
    fn borrow(&self) -> &[u16] {
        &self.0
    }
}

impl PartialEq<str> for JsStr {
    fn eq(&self, other: &str) -> bool {
        self.0.iter().copied().eq(other.encode_utf16())
    }
}

impl PartialEq<&str> for JsStr {
    fn eq(&self, other: &&str) -> bool {
        *self == **other
    }
}

/// Diagnostics only: a lone surrogate renders as U+FFFD.
impl std::fmt::Display for JsStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        char::decode_utf16(self.0.iter().copied())
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .try_for_each(|c| std::fmt::Write::write_char(f, c))
    }
}

/// A quoted string literal; a lone surrogate renders as `\u{d800}`.
impl std::fmt::Debug for JsStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"")?;
        for c in char::decode_utf16(self.0.iter().copied()) {
            match c {
                Ok(c) => write!(f, "{}", c.escape_debug())?,
                Err(lone) => write!(f, "\\u{{{:x}}}", lone.unpaired_surrogate())?,
            }
        }
        f.write_str("\"")
    }
}

/// The key of one [`IrNode::Object`] entry.
#[derive(Debug, Clone, PartialEq)]
pub enum PropKey {
    /// A compile-time string key of an enumerable data property.
    Static(JsStr),
    /// A compile-time string key of a NON-enumerable (writable, configurable)
    /// property: class prototype methods/accessors, `constructor`, static
    /// methods, and an error's own `message` / `stack`.
    Hidden(JsStr),
    /// A compile-time string key of a non-writable, non-enumerable,
    /// non-configurable data property: a class's `prototype`.
    Fixed(JsStr),
    /// A computed key (`{[k]: v}`, or a numeric literal key `{1: v}`), converted
    /// with `ToPropertyKey` and interned at run time.
    Computed(IrNode),
    /// A computed key of a NON-enumerable (writable, configurable) property:
    /// a class method or accessor under a computed name (`[k]() {}`).
    HiddenComputed(IrNode),
}

/// The `TypeError` of an [`IrNode::PrivateThrow`] (DESIGN.md §7.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateError {
    /// A read of an accessor without a getter: `'#x' was defined without a
    /// getter`.
    NoGetter,
    /// A write of an accessor without a setter: `'#x' was defined without a
    /// setter`.
    NoSetter,
    /// A write of a private method: `Private method is not writable`.
    MethodNotWritable,
}

/// What the right-hand side of an `instanceof` is (DESIGN.md §7.6). Any expression
/// is accepted: the general case is [`InstanceOfKind::Ctor`]
/// (`InstanceofOperator`). An unshadowed, sealed builtin constructor name is
/// recognized syntactically at codegen and gets a fast arm, which the emitter
/// takes only behind a run-time intact test: every object on the
/// constructor's static chain up to `%Function.prototype%` still has its
/// realm `proto` and no own `@@hasInstance`, so `Get(C, @@hasInstance)` is
/// the immutable `%Function.prototype%[@@hasInstance]`. A failing test runs
/// `InstanceofOperator` on the constructor's realm value instead.
///
/// The fast arms search the receiver's `proto` chain for the constructor's
/// (non-writable, non-configurable) static prototype, so
/// `Object.create(null) instanceof Object` and
/// `Object.setPrototypeOf([], null) instanceof Array` are `false` while
/// `Object.create(Array.prototype) instanceof Array` is `true`.
#[derive(Debug, Clone, PartialEq)]
pub enum InstanceOfKind {
    /// `instanceof Array` — `%Array.prototype%` is on the receiver's `proto`
    /// chain.
    Array,
    /// `instanceof Function` — `%Function.prototype%` is on the receiver's
    /// `proto` chain.
    Function,
    /// `instanceof Date` — `%Date.prototype%` is on the receiver's `proto`
    /// chain.
    Date,
    /// `instanceof Object` — `%Object.prototype%` is on the receiver's `proto`
    /// chain.
    Object,
    /// `instanceof E` for an unshadowed builtin error constructor: some object
    /// on the receiver's `proto` chain must be the SAME object as the static
    /// prototype the carried [`IrNode::ErrorProto`] yields. The walk starts at
    /// the receiver's `proto` slot and follows each prototype's own `proto`
    /// until a match or `null`.
    Proto(Box<IrNode>),
    /// `instanceof C` for any other right-hand side expression:
    /// `InstanceofOperator(x, C)`. A non-object `C` throws a `TypeError`; a
    /// user `C[@@hasInstance]` is called; otherwise `OrdinaryHasInstance`: a
    /// non-callable `C` throws a `TypeError`, a non-object receiver is
    /// `false`, and `Get(C, "prototype")` (a non-object one throws a
    /// `TypeError`) is searched for on the receiver's `proto` chain like
    /// [`InstanceOfKind::Proto`].
    Ctor(Box<IrNode>),
}

/// The lookup of an [`IrNode::DisposeMethod`] (DESIGN.md §7.10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisposeLookup {
    /// A `using` resource: `@@dispose`, which must exist.
    Sync,
    /// An `await using` resource: `@@asyncDispose`, `undefined` when absent.
    Async,
    /// The `@@dispose` fallback of an `await using` resource, which must
    /// exist.
    AsyncFallback,
}

impl DisposeLookup {
    /// Every lookup, in builtin order.
    pub(crate) const ALL: [DisposeLookup; 3] = [Self::Sync, Self::Async, Self::AsyncFallback];
}

/// A builtin error kind with a static prototype object in the realm image
/// (`%Error.prototype%` and the six native-error prototypes inheriting from it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// `Error`.
    Error,
    /// `TypeError`.
    TypeError,
    /// `RangeError`.
    RangeError,
    /// `ReferenceError`.
    ReferenceError,
    /// `SyntaxError`.
    SyntaxError,
    /// `EvalError`.
    EvalError,
    /// `URIError`.
    UriError,
    /// `AggregateError` (`errors` first, then `message`): only ever built by
    /// its constructor body, never by the syntactic `Error(m)` lowering.
    AggregateError,
    /// `SuppressedError` (`error`, `suppressed`, then `message`; DESIGN.md
    /// §7.10.3): built by its constructor body and by disposal, never by the
    /// syntactic `Error(m)` lowering.
    SuppressedError,
}

impl ErrorKind {
    /// Every kind, in realm-image order.
    pub(crate) const ALL: [ErrorKind; 9] = [
        Self::Error,
        Self::TypeError,
        Self::RangeError,
        Self::ReferenceError,
        Self::SyntaxError,
        Self::EvalError,
        Self::UriError,
        Self::AggregateError,
        Self::SuppressedError,
    ];

    /// The kind named by the constructor identifier `name` whose calls and
    /// `new`s lower syntactically (`message` first): every kind but
    /// `AggregateError` and `SuppressedError`, which always run their
    /// constructor bodies.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| {
            !matches!(kind, Self::AggregateError | Self::SuppressedError) && kind.name() == name
        })
    }

    /// The constructor name, which is also the prototype's `name` value.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::TypeError => "TypeError",
            Self::RangeError => "RangeError",
            Self::ReferenceError => "ReferenceError",
            Self::SyntaxError => "SyntaxError",
            Self::EvalError => "EvalError",
            Self::UriError => "URIError",
            Self::AggregateError => "AggregateError",
            Self::SuppressedError => "SuppressedError",
        }
    }
}

/// The `TypeError` a call or `new` site throws when its callee is not callable
/// (or not a constructor), named by codegen after the callee's source text:
/// `x` for an identifier, `o.m` for a member with a static key, `expression`
/// otherwise. Carries the error's `.message` and its single-line `.stack`;
/// both are static strings interned wherever the site can throw.
#[derive(Debug, Clone, PartialEq)]
pub struct CalleeError {
    /// The error's `.message`, e.g. `x is not a function`.
    pub message: String,
    /// The error's `.stack` first line, `TypeError: <message>`.
    pub stack: String,
}

impl CalleeError {
    /// The source name of a callee with no nameable source text.
    pub(crate) const EXPRESSION: &'static str = "expression";

    /// `<name> is not a function`.
    pub(crate) fn not_a_function(name: &str) -> Self {
        Self::with_message(format!("{name} is not a function"))
    }

    /// `<name> is not a constructor`.
    pub(crate) fn not_a_constructor(name: &str) -> Self {
        Self::with_message(format!("{name} is not a constructor"))
    }

    fn with_message(message: String) -> Self {
        let stack = format!("TypeError: {message}");
        Self { message, stack }
    }
}

/// A builtin constructor function of the realm (DESIGN.md §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinCtor {
    /// `Object`.
    Object,
    /// `Function`.
    Function,
    /// `Array`.
    Array,
    /// `String`.
    String,
    /// `Number`.
    Number,
    /// `Boolean`.
    Boolean,
    /// An Error-family constructor.
    Error(ErrorKind),
    /// `Map`.
    Map,
    /// `Set`.
    Set,
    /// `Promise`.
    Promise,
    /// `Date`.
    Date,
    /// `Symbol`.
    Symbol,
    /// `Iterator` (abstract: only a subclass constructs).
    Iterator,
    /// `WeakMap`.
    WeakMap,
    /// `WeakSet`.
    WeakSet,
    /// `WeakRef`.
    WeakRef,
    /// `FinalizationRegistry`.
    FinalizationRegistry,
    /// `ArrayBuffer` (DESIGN.md §7.9).
    ArrayBuffer,
    /// `DataView` (DESIGN.md §7.9).
    DataView,
    /// `%TypedArray%` (DESIGN.md §7.9): abstract, not a global.
    TypedArray,
    /// A concrete typed-array constructor (`Int8Array` .. `BigUint64Array`).
    Typed(ElementKind),
    /// `BigInt` (DESIGN.md §6.10.7): callable, `new` throws.
    BigInt,
}

/// A typed-array element kind (DESIGN.md §6.2), in the spec's Table 71
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElementKind {
    /// `Int8Array`.
    Int8,
    /// `Uint8Array`.
    Uint8,
    /// `Uint8ClampedArray`.
    Uint8Clamped,
    /// `Int16Array`.
    Int16,
    /// `Uint16Array`.
    Uint16,
    /// `Int32Array`.
    Int32,
    /// `Uint32Array`.
    Uint32,
    /// `Float16Array`.
    Float16,
    /// `Float32Array`.
    Float32,
    /// `Float64Array`.
    Float64,
    /// `BigInt64Array`.
    BigInt64,
    /// `BigUint64Array`.
    BigUint64,
}

impl ElementKind {
    /// Every installed kind, in kind order.
    pub(crate) const ALL: [ElementKind; 12] = [
        Self::Int8,
        Self::Uint8,
        Self::Uint8Clamped,
        Self::Int16,
        Self::Uint16,
        Self::Int32,
        Self::Uint32,
        Self::Float16,
        Self::Float32,
        Self::Float64,
        Self::BigInt64,
        Self::BigUint64,
    ];

    /// The kind number stored in a typed array's `kind` byte.
    pub(crate) fn kind(self) -> u8 {
        match self {
            Self::Int8 => 0,
            Self::Uint8 => 1,
            Self::Uint8Clamped => 2,
            Self::Int16 => 3,
            Self::Uint16 => 4,
            Self::Int32 => 5,
            Self::Uint32 => 6,
            Self::Float16 => 7,
            Self::Float32 => 8,
            Self::Float64 => 9,
            Self::BigInt64 => 10,
            Self::BigUint64 => 11,
        }
    }

    /// The constructor's name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Int8 => "Int8Array",
            Self::Uint8 => "Uint8Array",
            Self::Uint8Clamped => "Uint8ClampedArray",
            Self::Int16 => "Int16Array",
            Self::Uint16 => "Uint16Array",
            Self::Int32 => "Int32Array",
            Self::Uint32 => "Uint32Array",
            Self::Float16 => "Float16Array",
            Self::Float32 => "Float32Array",
            Self::Float64 => "Float64Array",
            Self::BigInt64 => "BigInt64Array",
            Self::BigUint64 => "BigUint64Array",
        }
    }

    /// `log2` of the element size.
    pub(crate) fn shift(self) -> u8 {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 0,
            Self::Int16 | Self::Uint16 | Self::Float16 => 1,
            Self::Int32 | Self::Uint32 | Self::Float32 => 2,
            Self::Float64 | Self::BigInt64 | Self::BigUint64 => 3,
        }
    }

    /// The element size in bytes (`BYTES_PER_ELEMENT`).
    pub(crate) fn size(self) -> u32 {
        1 << self.shift()
    }

    /// Whether the kind has the `BigInt` content type (DESIGN.md §6.2).
    pub(crate) fn is_bigint(self) -> bool {
        matches!(self, Self::BigInt64 | Self::BigUint64)
    }
}

impl BuiltinCtor {
    /// Every constructor, in realm-image order.
    pub(crate) const ALL: [BuiltinCtor; 41] = [
        Self::Object,
        Self::Function,
        Self::Array,
        Self::String,
        Self::Number,
        Self::Boolean,
        Self::Error(ErrorKind::Error),
        Self::Error(ErrorKind::TypeError),
        Self::Error(ErrorKind::RangeError),
        Self::Error(ErrorKind::ReferenceError),
        Self::Error(ErrorKind::SyntaxError),
        Self::Error(ErrorKind::EvalError),
        Self::Error(ErrorKind::UriError),
        Self::Error(ErrorKind::AggregateError),
        Self::Error(ErrorKind::SuppressedError),
        Self::Map,
        Self::Set,
        Self::Promise,
        Self::Date,
        Self::Symbol,
        Self::Iterator,
        Self::WeakMap,
        Self::WeakSet,
        Self::WeakRef,
        Self::FinalizationRegistry,
        Self::ArrayBuffer,
        Self::DataView,
        Self::TypedArray,
        Self::Typed(ElementKind::Int8),
        Self::Typed(ElementKind::Uint8),
        Self::Typed(ElementKind::Uint8Clamped),
        Self::Typed(ElementKind::Int16),
        Self::Typed(ElementKind::Uint16),
        Self::Typed(ElementKind::Int32),
        Self::Typed(ElementKind::Uint32),
        Self::Typed(ElementKind::Float16),
        Self::Typed(ElementKind::Float32),
        Self::Typed(ElementKind::Float64),
        Self::BigInt,
        Self::Typed(ElementKind::BigInt64),
        Self::Typed(ElementKind::BigUint64),
    ];

    /// The constructor's global name (also its `name`).
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Object => "Object",
            Self::Function => "Function",
            Self::Array => "Array",
            Self::String => "String",
            Self::Number => "Number",
            Self::Boolean => "Boolean",
            Self::Error(kind) => kind.name(),
            Self::Map => "Map",
            Self::Set => "Set",
            Self::Promise => "Promise",
            Self::Date => "Date",
            Self::Symbol => "Symbol",
            Self::Iterator => "Iterator",
            Self::WeakMap => "WeakMap",
            Self::WeakSet => "WeakSet",
            Self::WeakRef => "WeakRef",
            Self::FinalizationRegistry => "FinalizationRegistry",
            Self::ArrayBuffer => "ArrayBuffer",
            Self::DataView => "DataView",
            Self::TypedArray => "TypedArray",
            Self::Typed(kind) => kind.name(),
            Self::BigInt => "BigInt",
        }
    }

    /// The constructor bound to the global `name` (`%TypedArray%` is not a
    /// global).
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| *c != Self::TypedArray && c.name() == name)
    }
}

/// A global intrinsic whose address is a compile-time constant (DESIGN.md §6.4):
/// the global object, the namespace objects and the constructors reachable
/// from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalIntrinsic {
    /// The global object (`globalThis`, top-level `this`).
    Global,
    /// `Math`.
    Math,
    /// `JSON`.
    Json,
    /// `console`.
    Console,
    /// A builtin constructor.
    Ctor(BuiltinCtor),
}

impl GlobalIntrinsic {
    /// The intrinsic bound to the global property `name`.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "globalThis" => Some(Self::Global),
            "Math" => Some(Self::Math),
            "JSON" => Some(Self::Json),
            "console" => Some(Self::Console),
            _ => BuiltinCtor::from_name(name).map(Self::Ctor),
        }
    }
}

/// A reference to a property of the global object by an unresolved
/// identifier (DESIGN.md §6.4): the property name plus the `.message` and `.stack`
/// of the `ReferenceError` a miss throws (static strings interned at the site).
#[derive(Debug, Clone, PartialEq)]
pub struct GlobalRef {
    /// The identifier, also the property key.
    pub name: String,
    /// `<name> is not defined`.
    pub message: String,
    /// `ReferenceError: <name> is not defined`.
    pub stack: String,
}

impl GlobalRef {
    /// The global reference of identifier `name`.
    pub(crate) fn new(name: &str) -> Self {
        let message = format!("{name} is not defined");
        let stack = format!("ReferenceError: {message}");
        Self {
            name: name.to_owned(),
            message,
            stack,
        }
    }
}

/// The inline body of a `%Map.prototype%` / `%Set.prototype%` method
/// ([`IrNode::CollectionOp`]), run by its builtin and by a guarded call-site
/// fast path (DESIGN.md §6.4) on a `TYPE_MAP`/`TYPE_SET` handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapOp {
    /// `map.set(k, v)` — insert or update the entry for key `k`, yielding the map
    /// (chainable). Linear `SameValueZero` scan; a new key appends `(k, v)` to the
    /// backing.
    Set,
    /// `map.get(k)` — the value stored under `k`, or `undefined`.
    Get,
    /// `map.has(k)` / `set.has(v)` — `true` iff an equal key/value is present.
    Has,
    /// `set.add(v)` — insert `v` (with an `undefined` value slot) if not already
    /// present, yielding the set (chainable).
    Add,
    /// `map.delete(k)` / `set.delete(v)` — remove the matching entry, yielding
    /// `true` iff one was present.
    Delete,
    /// `map.clear()` / `set.clear()` — remove every entry, yielding `undefined`.
    Clear,
}

impl MapOp {
    /// The method's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Get => "get",
            Self::Has => "has",
            Self::Add => "add",
            Self::Delete => "delete",
            Self::Clear => "clear",
        }
    }
}

/// A `%Date.prototype%` field method ([`IrNode::DateField`]), run by its
/// builtin and by a guarded call-site fast path on a `TYPE_DATE` block. All
/// calendar/time fields are **UTC**, derived from the stored milliseconds with
/// the standard civil-from-days algorithm: the local time zone is UTC
/// (`LocalTZA = 0`), so each local getter equals its `getUTC*` twin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateOp {
    /// `d.getTime()` — the stored millisecond timestamp, as a number.
    GetTime,
    /// `d.valueOf()` — the stored millisecond timestamp (identical to
    /// `d.getTime()`), as a number.
    ValueOf,
    /// `d.getFullYear()` — the UTC calendar year (e.g. `1970`).
    GetFullYear,
    /// `d.getMonth()` — the UTC month, **0-based** (`0` = January).
    GetMonth,
    /// `d.getDate()` — the UTC day of the month, 1-based (`1`..`31`).
    GetDate,
    /// `d.getDay()` — the UTC day of the week, `0` = Sunday .. `6` = Saturday.
    GetDay,
    /// `d.getHours()` — the UTC hour of the day (`0`..`23`).
    GetHours,
    /// `d.getMinutes()` — the UTC minute of the hour (`0`..`59`).
    GetMinutes,
    /// `d.getSeconds()` — the UTC second of the minute (`0`..`59`).
    GetSeconds,
    /// `d.getMilliseconds()` — the millisecond of the second (`0`..`999`).
    GetMilliseconds,
    /// `d.getTimezoneOffset()` — always `0` (`LocalTZA = 0`).
    GetTimezoneOffset,
    /// `d.getUTCFullYear()`.
    GetUtcFullYear,
    /// `d.getUTCMonth()`.
    GetUtcMonth,
    /// `d.getUTCDate()`.
    GetUtcDate,
    /// `d.getUTCDay()`.
    GetUtcDay,
    /// `d.getUTCHours()`.
    GetUtcHours,
    /// `d.getUTCMinutes()`.
    GetUtcMinutes,
    /// `d.getUTCSeconds()`.
    GetUtcSeconds,
    /// `d.getUTCMilliseconds()`.
    GetUtcMilliseconds,
    /// Annex B `d.getYear()` — the full year minus `1900`.
    GetYear,
    /// `d.toISOString()` — the ISO 8601 UTC string `YYYY-MM-DDTHH:MM:SS.mmmZ`
    /// (an expanded `±YYYYYY` year outside `0..=9999`), built GUEST-side as a
    /// fresh heap string.
    ToIsoString,
    /// `d.toString()` — `Www Mmm DD YYYY HH:MM:SS GMT+0000 (Coordinated
    /// Universal Time)`, built GUEST-side as a fresh heap string.
    ToString,
    /// `d.toDateString()` — the `Www Mmm DD YYYY` half of `toString()`.
    ToDateString,
    /// `d.toTimeString()` — the `HH:MM:SS GMT+0000 (Coordinated Universal
    /// Time)` half of `toString()`.
    ToTimeString,
    /// `d.toUTCString()` (also Annex B `toGMTString`, the same function
    /// object) — `Www, DD Mmm YYYY HH:MM:SS GMT`.
    ToUtcString,
    /// `d.toLocaleString()` — no `Intl`: the `toString()` text.
    ToLocaleString,
    /// `d.toLocaleDateString()` — no `Intl`: the `toDateString()` text.
    ToLocaleDateString,
    /// `d.toLocaleTimeString()` — no `Intl`: the `toTimeString()` text.
    ToLocaleTimeString,
}

impl DateOp {
    /// Every field method, in `%Date.prototype%` order.
    pub const ALL: [DateOp; 28] = [
        Self::ToString,
        Self::ToDateString,
        Self::ToTimeString,
        Self::ToUtcString,
        Self::ToLocaleString,
        Self::ToLocaleDateString,
        Self::ToLocaleTimeString,
        Self::GetTime,
        Self::ValueOf,
        Self::GetFullYear,
        Self::GetMonth,
        Self::GetDate,
        Self::GetDay,
        Self::GetHours,
        Self::GetMinutes,
        Self::GetSeconds,
        Self::GetMilliseconds,
        Self::GetTimezoneOffset,
        Self::GetUtcFullYear,
        Self::GetUtcMonth,
        Self::GetUtcDate,
        Self::GetUtcDay,
        Self::GetUtcHours,
        Self::GetUtcMinutes,
        Self::GetUtcSeconds,
        Self::GetUtcMilliseconds,
        Self::GetYear,
        Self::ToIsoString,
    ];

    /// The method's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::GetTime => "getTime",
            Self::ValueOf => "valueOf",
            Self::GetFullYear => "getFullYear",
            Self::GetMonth => "getMonth",
            Self::GetDate => "getDate",
            Self::GetDay => "getDay",
            Self::GetHours => "getHours",
            Self::GetMinutes => "getMinutes",
            Self::GetSeconds => "getSeconds",
            Self::GetMilliseconds => "getMilliseconds",
            Self::GetTimezoneOffset => "getTimezoneOffset",
            Self::GetUtcFullYear => "getUTCFullYear",
            Self::GetUtcMonth => "getUTCMonth",
            Self::GetUtcDate => "getUTCDate",
            Self::GetUtcDay => "getUTCDay",
            Self::GetUtcHours => "getUTCHours",
            Self::GetUtcMinutes => "getUTCMinutes",
            Self::GetUtcSeconds => "getUTCSeconds",
            Self::GetUtcMilliseconds => "getUTCMilliseconds",
            Self::GetYear => "getYear",
            Self::ToIsoString => "toISOString",
            Self::ToString => "toString",
            Self::ToDateString => "toDateString",
            Self::ToTimeString => "toTimeString",
            Self::ToUtcString => "toUTCString",
            Self::ToLocaleString => "toLocaleString",
            Self::ToLocaleDateString => "toLocaleDateString",
            Self::ToLocaleTimeString => "toLocaleTimeString",
        }
    }

    /// Whether the op renders a date string (an invalid date's is
    /// `"Invalid Date"`); `toISOString` throws instead.
    #[must_use]
    pub fn is_date_text(self) -> bool {
        matches!(
            self,
            Self::ToString
                | Self::ToDateString
                | Self::ToTimeString
                | Self::ToUtcString
                | Self::ToLocaleString
                | Self::ToLocaleDateString
                | Self::ToLocaleTimeString
        )
    }

    /// The field method named `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.name() == name)
    }
}

/// The method names of the builtins whose run-time key is their second
/// argument: `Reflect.get`, `Reflect` / `Object.getOwnPropertyDescriptor`,
/// `Reflect` / `Object.defineProperty`. A call `o.m(a, key)` with `m` one of
/// these and a constant `key` names no builtin for runtime shaking
/// (DESIGN.md §4.2).
pub const KEY_SECOND: [&str; 3] = ["get", "getOwnPropertyDescriptor", "defineProperty"];

/// The receiver family of a guarded builtin-method fast path
/// ([`IrNode::ProtoGuard`]): the kind byte (or bytes) it tests and the realm
/// prototype the receiver's `proto` must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtoKind {
    /// A `TYPE_ARRAY` handle over `%Array.prototype%`.
    Array,
    /// A `TYPE_MAP` handle over `%Map.prototype%`.
    Map,
    /// A `TYPE_SET` handle over `%Set.prototype%`.
    Set,
    /// A `TYPE_MAP` handle over `%Map.prototype%` or a `TYPE_SET` handle over
    /// `%Set.prototype%` (the methods both share with one body).
    Collection,
    /// A `TYPE_PROMISE` over `%Promise.prototype%`.
    Promise,
    /// A `TYPE_DATE` over `%Date.prototype%`.
    Date,
    /// A `TYPE_GENERATOR` over `%GeneratorPrototype%`.
    Generator,
}

/// One element of a spread-capable sequence — an array literal or a call's
/// argument list — that contains at least one `...` source. The whole sequence
/// is materialized at runtime (its length is not known until then), appending
/// each part left-to-right.
#[derive(Debug, Clone, PartialEq)]
pub enum SpreadElem {
    /// A plain element/argument `e`, appended as a single value.
    Item(IrNode),
    /// A spread source `...e`: every value its iterator yields is appended in
    /// order (`IterableToList`, DESIGN.md §7.8).
    Spread(IrNode),
    /// An internal argument-list array (a bound function's or a builtin
    /// constructor's arguments): its elements are appended as they are,
    /// without the iteration protocol.
    List(IrNode),
}

/// The iterator record of DESIGN.md §7.8, held in four places
/// (each a [`IrNode::Local`], or the frame-cell read a generator promotes it
/// to) that the record nodes read and write: it never escapes, so it is not
/// a heap block.
#[derive(Debug, Clone, PartialEq)]
pub struct IterRecord {
    /// The iterator object, or the iterated source on a fast path.
    pub iter: IrNode,
    /// The cached `next` method, or the fast-path cursor (a number).
    pub next: IrNode,
    /// The record state (a number: done, a fast-path kind, or the protocol).
    pub state: IrNode,
    /// The last step's result object, or its value on a fast path.
    pub result: IrNode,
}

impl IterRecord {
    /// The four places, in evaluation order.
    pub fn places(&self) -> [&IrNode; 4] {
        [&self.iter, &self.next, &self.state, &self.result]
    }

    /// The four places, mutably.
    pub fn places_mut(&mut self) -> [&mut IrNode; 4] {
        [
            &mut self.iter,
            &mut self.next,
            &mut self.state,
            &mut self.result,
        ]
    }
}

/// How a spread call reaches its callee, mirroring the direct/indirect
/// split of [`IrNode::Call`] / [`IrNode::CallIndirect`].
#[derive(Debug, Clone, PartialEq)]
pub enum SpreadCallee {
    /// A direct call to a known function declaration — its codegen function
    /// index (the same value carried by [`IrNode::Call`]'s `func`).
    Direct(u32),
    /// An indirect call through a computed function value, with the
    /// `TypeError` it throws when that value is not callable.
    Indirect(Box<IrNode>, CalleeError),
    /// A method call `obj.m(...args)` / `obj[k](...args)`: `callee` stores the
    /// receiver into `this_local` and then reads the method from it, so the
    /// call binds `this` = the receiver (like [`IrNode::MethodCallUser`]).
    Method {
        /// The receiver store followed by the member read.
        callee: Box<IrNode>,
        /// The local holding the receiver, bound as `this` for the call.
        this_local: u32,
        /// The `TypeError` thrown when the member is not callable.
        not_callable: CalleeError,
    },
}

/// A node in the numeric-expression IR tree.
#[derive(Debug, Clone, PartialEq)]
pub enum IrNode {
    /// A numeric literal, stored as an `f64`.
    Num(f64),
    /// A string literal. It lowers to a heap-pointer jsval (single heap tag
    /// `0b101`) whose payload is the compile-time byte offset of the literal's
    /// block base in the emitted linear memory's static data. The block is
    /// `[type=0][gc][flags][class][len:u32][data]` — a `HEADER_SIZE`-byte
    /// header, the length in UTF-16 code units, then Latin-1 bytes or (with
    /// `STR_FLAG_TWO_BYTE`) UTF-16LE units.
    Str(JsStr),
    /// A `BigInt` literal (DESIGN.md §6.10.1) in canonical form: the magnitude as
    /// little-endian `u32` limbs with a nonzero top limb (empty for `0n`) and
    /// the sign (`false` for `0n`). It lowers to a heap jsval pointing at a
    /// static `TYPE_BIGINT` block (`abi::BIGINT_ZERO` for `0n`).
    BigInt {
        /// The sign: `true` for a negative value.
        neg: bool,
        /// The magnitude limbs, least significant first.
        limbs: Box<[u32]>,
    },
    /// A boolean literal (`true`/`false`).
    Bool(bool),
    /// The `null` literal.
    Null,
    /// The `undefined` value (the global identifier `undefined`).
    Undefined,
    /// An elision in an array literal (`[1, , 3]`): the raw [`crate::abi::HOLE`]
    /// element bits. Only ever an element of [`IrNode::Array`] or an item of
    /// [`IrNode::ArraySpread`], so it never reaches JS as a value.
    ArrayHole,
    /// A binary operation applied to two sub-expressions.
    Binary {
        /// The operator to apply.
        op: BinOp,
        /// The left-hand operand.
        lhs: Box<IrNode>,
        /// The right-hand operand.
        rhs: Box<IrNode>,
    },
    /// Read a local variable by its wasm local index (`local.get`).
    Local(u32),
    /// Assign `value` to a local and yield the assigned value (`local.tee`).
    Assign {
        /// The wasm local index to write.
        local: u32,
        /// The expression whose value is stored and produced.
        value: Box<IrNode>,
    },
    /// Call a statically-known user-defined function by its wasm function index
    /// (a direct `call`, kept as an optimization for calls to a function
    /// *declaration* by name). Under the uniform ABI the callee's wasm
    /// signature is `(a0..a_{K-1}, env) -> i64`, so the backend pushes the
    /// `args` — padded with `undefined` (or truncated) to the fixed `K`
    /// positional slots — then a trailing `env` (`undefined` for a direct call,
    /// since a top-level declaration never captures).
    Call {
        /// The wasm function index of the callee.
        func: u32,
        /// The argument expressions, in source order.
        args: Vec<IrNode>,
    },
    /// A first-class **function value** built from a function declaration named
    /// in value position (`let f = add;`, `return add;`, passing `add` as an
    /// argument), from an arrow, or from a function expression. It lowers to a
    /// heap block (type byte `3`) holding the function's
    /// **funcref-table index** and an environment slot. For a non-capturing
    /// function `captures` is empty and the env slot is `undefined`; for a
    /// **closure** `captures` lists the source expressions — one per env
    /// slot, in slot order — that each yield a boxed-cell pointer, and the env
    /// slot points at a freshly built environment block holding those cells.
    FuncValue {
        /// The index of the function in the module's funcref table (the wasm
        /// function index minus one, since function index `0` is `main`).
        table_index: u32,
        /// The captured-cell source expressions, one per environment slot in
        /// slot order (empty for a non-capturing function). Each yields the
        /// jsval pointer of the boxed cell to store in the environment.
        captures: Vec<IrNode>,
        /// The function's constructor kind (its [`FnInfo::kind`]), selecting the
        /// header `flags` the object is created with.
        kind: FnKind,
    },
    /// The static prototype object of a builtin error kind (a heap-pointer
    /// jsval to a data-segment block, a compile-time constant).
    ErrorProto(ErrorKind),
    /// The static object of a global intrinsic (a compile-time constant).
    Intrinsic(GlobalIntrinsic),
    /// The well-known symbol `@@iterator` (a compile-time constant).
    IteratorSymbol,
    /// `%Array.prototype.values%` (a compile-time constant): the own
    /// `@@iterator` of an `arguments` object.
    ArrayValues,
    /// Read the global-object property of an unresolved identifier: `HasProperty`
    /// then `Get`, throwing the reference's `ReferenceError` on a miss; as a
    /// `typeof` operand (`typeof_operand`) a miss reads `undefined` instead.
    GlobalGet {
        /// The referenced global.
        global: GlobalRef,
        /// Whether a miss reads `undefined` (`typeof x`) instead of throwing.
        typeof_operand: bool,
    },
    /// Assign `value` to the global-object property of an unresolved identifier
    /// (strict `PutValue`): the value is evaluated first, then a missing
    /// property throws the reference's `ReferenceError` and an existing one is
    /// set with `OrdinarySet` (a non-writable one throws a `TypeError`). Yields
    /// the value.
    GlobalSet {
        /// The referenced global.
        global: GlobalRef,
        /// The assigned value.
        value: Box<IrNode>,
    },
    /// Create the global-object property of a top-level declaration
    /// `name` before any statement runs (DESIGN.md §6.4): a function
    /// declaration (`value` = its function object) defines it as
    /// `{value, writable, enumerable, non-configurable}`
    /// (`CreateGlobalFunctionBinding`; redefining a non-configurable property
    /// throws a `TypeError`); a `var` (`value` = `None`) defines
    /// `{undefined, writable, enumerable, non-configurable}` unless the
    /// property already exists (`CreateGlobalVarBinding`). Yields `undefined`.
    GlobalDeclare {
        /// The declared name, also the property key.
        name: String,
        /// A function declaration's function object.
        value: Option<Box<IrNode>>,
    },
    /// The function object of a top-level function declaration (funcref-table
    /// index `.0`). A top-level declaration never captures, so its one object
    /// is a static block in the data segment: every reference yields the same
    /// identity, and properties added to it persist.
    DeclFunc(u32),
    /// Allocate a **boxed cell** (heap block, type byte `5`) holding the value of
    /// the sub-expression, and yield the cell's heap-pointer jsval. A
    /// captured `let`/`const`/parameter binding is stored through such a cell so
    /// that a closure capturing it shares its mutations by reference.
    CellNew(Box<IrNode>),
    /// Read the value stored in a boxed cell: evaluate the sub-expression to a
    /// cell pointer, then load the `jsval` at `cell + HEADER_SIZE`.
    CellGet(Box<IrNode>),
    /// Store `value` into the boxed cell named by `cell` and yield the stored
    /// value. Both sub-expressions are cell/local reads with no side
    /// effects, so evaluating `cell` twice (as some desugarings do) is safe.
    CellSet {
        /// The expression yielding the target cell pointer.
        cell: Box<IrNode>,
        /// The value to store (also the expression's result).
        value: Box<IrNode>,
    },
    /// Load the boxed-cell pointer at environment slot `slot` of the currently
    /// executing closure: the environment jsval is the last wasm
    /// parameter (the uniform ABI's `env` slot); this reads the cell pointer at
    /// `env + HEADER_SIZE + 4 + 8*slot`. Used inside a closure body to reach a
    /// captured binding's cell.
    EnvLoad(u32),
    /// Store the cell pointer `value` into environment slot `slot` of the
    /// currently executing closure, yielding it: an `env_backed` (generator /
    /// async) frame gives a captured loop or block binding a fresh cell per
    /// iteration (DESIGN.md §7.8), so closures created in earlier iterations
    /// keep theirs. `value` is a `CellNew`.
    EnvStore {
        /// The environment slot written.
        slot: u32,
        /// The expression yielding the new cell pointer.
        value: Box<IrNode>,
    },
    /// Load the boxed-cell pointer of **module cell** `slot`: a top-level binding
    /// referenced by a top-level function lives in a cell whose pointer is held in
    /// a dedicated wasm global, so every function — top-level declaration, arrow,
    /// method — reaches it without a closure env. `main`'s prologue allocates each
    /// cell holding the TDZ hole (see [`IrNode::IsHole`]) before any user code.
    ModuleCell(u32),
    /// A module namespace exotic object (DESIGN.md §7.11).
    Namespace {
        /// An object literal: each export name with the pointer of its
        /// binding's cell.
        table: Box<IrNode>,
        /// An array literal of the export names in code unit order.
        keys: Box<IrNode>,
    },
    /// A regular expression literal (design/regexp.md §3.5): each evaluation
    /// is a fresh `RegExp` object over the program cached in module cell
    /// `site` (the TDZ hole until the first evaluation compiles it). `source`
    /// and `flags` are the literal's body and flags, interned as static
    /// strings; `codegen/early.rs` has already validated them.
    RegExp {
        /// The module cell caching the compiled program.
        site: u32,
        /// The pattern text (`[[OriginalSource]]`).
        source: JsStr,
        /// The flags text (`[[OriginalFlags]]`).
        flags: JsStr,
    },
    /// Whether the sub-expression's value is the TDZ hole a module cell holds until
    /// its binding's declaration runs, as a boolean jsval. Guards accesses to a
    /// module binding from a function body, which may run before the declaration.
    IsHole(Box<IrNode>),
    /// The TDZ hole itself: a derived constructor's `this` before `super(..)`.
    Hole,
    /// Whether the value is an object (a heap value other than a string), as a
    /// boolean jsval.
    IsObject(Box<IrNode>),
    /// `IsArray` of the value (`Array.isArray`), as a boolean jsval: whether it
    /// is an Array exotic object (a `TYPE_ARRAY` handle), whatever its `proto`.
    IsArray(Box<IrNode>),
    /// `SetIntegrityLevel(o, frozen)` of the object the sub-expression yields
    /// (a fresh tagged-template array, which cannot reject), yielding it.
    Freeze(Box<IrNode>),
    /// `ToObject` of a non-nullish value: a string, number or boolean becomes a
    /// fresh wrapper object (DESIGN.md §5.2); an object is itself.
    ToObject(Box<IrNode>),
    /// `ToPropertyKey` of the value, as a key jsval: an interned string or a
    /// symbol. An object's user `toString` / `valueOf` throw propagates.
    ToPropertyKey(Box<IrNode>),
    /// `SetFunctionName(func, key, prefix)` at run time for a function value
    /// defined under a computed key (an object literal or class method,
    /// accessor, or anonymous function / arrow / class value, a class field
    /// initializer included): `func` is evaluated into `local`,
    /// its own `name` is redefined (configurable only) as `prefix` followed by
    /// the key — a string key itself, a symbol `"[desc]"` (`""` when the
    /// description is `undefined`) — and `func` is the result.
    SetFunctionName {
        /// The function value.
        func: Box<IrNode>,
        /// The local holding the [`IrNode::ToPropertyKey`] key jsval.
        key: u32,
        /// `""`, `"get "` or `"set "`.
        prefix: &'static str,
        /// Fresh temp local holding the evaluated `func`.
        local: u32,
    },
    /// A class heritage `extends value` (DESIGN.md §7.6): evaluate `value` into
    /// `parent`; unless it is `null` it must be a constructor, and `proto` gets
    /// `Get(parent, "prototype")`, which must be an object or `null` (`proto` is
    /// `null` for a `null` parent); either failure throws a `TypeError` naming
    /// the value. Yields `undefined`.
    ClassHeritage {
        /// The `extends` expression.
        value: Box<IrNode>,
        /// Local receiving the parent constructor (or `null`).
        parent: u32,
        /// Local receiving the parent's `prototype` (or `null`).
        proto: u32,
    },
    /// Store `proto` into the `proto` slot of the object-family value `obj` and
    /// yield `obj`. `obj` is read twice, so it must be side-effect free.
    SetProto {
        /// The object whose prototype is set.
        obj: Box<IrNode>,
        /// The new prototype (an object or `null`).
        proto: Box<IrNode>,
    },
    /// A fresh private name (DESIGN.md §7.6): a `TYPE_SYMBOL` block flagged
    /// [`crate::abi::SYMBOL_FLAG_PRIVATE`] whose description is the static
    /// string (`"#x"`). Minted once per class evaluation into `%penv`.
    PrivateName(JsStr),
    /// Read slot `slot` of a class body's private environment `env` (the
    /// internal dense array `%penv`, which never grows).
    PrivEnvLoad {
        /// The `%penv` array.
        env: Box<IrNode>,
        /// The element index.
        slot: u32,
    },
    /// Store `value` into slot `slot` of the private environment `env`;
    /// yields `undefined`.
    PrivEnvStore {
        /// The `%penv` array.
        env: Box<IrNode>,
        /// The element index.
        slot: u32,
        /// The stored value.
        value: Box<IrNode>,
    },
    /// `PrivateFieldAdd` (`__private_add`): `obj` (an object), then the private
    /// name `key`, then `value` are evaluated; an own entry keyed `key` already
    /// present throws `TypeError: Cannot initialize #x twice on the same
    /// object`, else the entry is added with `attrs` (also to a
    /// non-extensible object). Yields `undefined`.
    PrivateAdd {
        /// The object the entry is added to.
        obj: Box<IrNode>,
        /// The private name symbol.
        key: Box<IrNode>,
        /// The field value.
        value: Box<IrNode>,
        /// The entry's attributes.
        attrs: u32,
        /// The source name (`"#x"`) the `TypeError` names.
        name: JsStr,
    },
    /// `obj.#x` on a field (`__private_get`): the own entry keyed `key`
    /// (no prototype walk), or `TypeError: Cannot read private member #x from
    /// an object whose class did not declare it` (a primitive included).
    PrivateGet {
        /// The receiver.
        obj: Box<IrNode>,
        /// The private name symbol.
        key: Box<IrNode>,
        /// The source name (`"#x"`) the `TypeError` names.
        name: JsStr,
    },
    /// `obj.#x = value` on a field (`__private_set`): `obj`, `key`, `value`
    /// in order, then the own entry's value is replaced (its attrs ignored), or
    /// `TypeError: Cannot write private member #x to an object whose class did
    /// not declare it`. Yields `value`.
    PrivateSet {
        /// The receiver.
        obj: Box<IrNode>,
        /// The private name symbol.
        key: Box<IrNode>,
        /// The stored value.
        value: Box<IrNode>,
        /// The source name (`"#x"`) the `TypeError` names.
        name: JsStr,
    },
    /// The brand check of a private method or accessor access (DESIGN.md
    /// §7.6, `__private_brand`): `obj`, then `value` (a write's right-hand
    /// side), then `brand` are evaluated; `obj` must hold `brand` — an own
    /// entry keyed by it when it is a private symbol (a field or the instance
    /// brand), else be the object `brand` itself (a static member's class) —
    /// or `TypeError: Cannot read private member #x from an object whose class
    /// did not declare it` (`write`: `Cannot write private member #x to ..`).
    /// Yields `value`, or `obj` when there is none.
    PrivateBrand {
        /// The receiver.
        obj: Box<IrNode>,
        /// A write's value, evaluated before the check.
        value: Option<Box<IrNode>>,
        /// The brand: a private symbol or the class value (`%penv` slot `0`).
        brand: Box<IrNode>,
        /// The source name (`"#x"`) the `TypeError` names.
        name: JsStr,
        /// Whether the access is a write (picks the message).
        write: bool,
    },
    /// Throw the private-member `TypeError` `error` naming `name` (`"#x"`);
    /// yields `undefined` (never reached).
    PrivateThrow {
        /// Which `TypeError`.
        error: PrivateError,
        /// The source name (`"#x"`).
        name: JsStr,
    },
    /// `#x in obj` (DESIGN.md §7.6, `__private_in`): a non-object `obj` throws
    /// `TypeError: Cannot use 'in' operator to search for '#x' in <obj>`; else
    /// whether `obj` holds `brand` (as [`IrNode::PrivateBrand`] tests it), no
    /// prototype walk. Yields a boolean.
    PrivateIn {
        /// The right-hand side.
        obj: Box<IrNode>,
        /// The field symbol, the instance brand or the class value.
        brand: Box<IrNode>,
        /// The source name (`"#x"`) the `TypeError` names.
        name: JsStr,
    },
    /// A `yield expr` expression. Produced by lowering a generator
    /// body; the generator segmentation pass CONSUMES every `Yield`, turning it
    /// into a state-machine suspend point, so a `Yield` that survives to the
    /// backend is an unsupported yield position (rejected by codegen before emit).
    Yield(Box<IrNode>),
    /// The operand of the suspend an `await` in an async generator body
    /// lowers to (`Yield(AwaitMark(e))`): evaluate `e`, then flag the running
    /// generator (`gen` is the state machine's local 1) with
    /// [`crate::abi::GEN_AWAIT`], so its driver awaits the suspended value
    /// instead of yielding it.
    AwaitMark(Box<IrNode>),
    /// Read the value passed to the generator's `.next(v)` for the `yield` that is
    /// resuming: the state machine's first wasm parameter (local `0`,
    /// `sent`). Emitted at the start of a resumed segment to bind `x = yield …`.
    SentValue,
    /// Build a `Generator` handle: allocate the [`abi::TYPE_GENERATOR`]
    /// block, fill the `total` frame cells (the first `slots.len()` from
    /// `slots`, the rest fresh cells holding `undefined`), stash them in a
    /// `TYPE_ENV` frame block stored in the handle's
    /// `env` field, set `sm_idx`/`state=0`/`done=0`, and yield the handle jsval.
    /// This is the whole body of a `function*` CONSTRUCTOR.
    MakeGenerator {
        /// The funcref-table index of the state-machine function.
        sm_table_index: u32,
        /// The leading frame cells, in slot order: each an expression yielding
        /// the cell pointer — a fresh `CellNew` (a parameter's argument, the
        /// receiver, `undefined`) or a cell captured from the constructor's
        /// environment (an `EnvLoad`), shared by reference.
        slots: Vec<IrNode>,
        /// The total number of frame cells (parameters plus every body local).
        total: u32,
        /// The initial `limits` bits of the handle ([`crate::abi::GEN_ASYNC`]
        /// for an async generator, [`crate::abi::GEN_DELEGATES`] for a body
        /// with a `yield*`).
        limits: u32,
    },
    /// `GetIterator(value, sync)` (DESIGN.md §7.8): evaluate
    /// `value` and open its iterator into the record `rec`. A source passing
    /// its guarded fast path (DESIGN.md §6.4: a clean array or `arguments`, string,
    /// `Map`, `Set` or generator) is walked directly (`rec.iter` is the source,
    /// `rec.next` its cursor); any other value runs the protocol:
    /// `GetMethod(value, @@iterator)` (`<x> is not iterable` when absent),
    /// the call, the object check, and `rec.next = Get(iterator, "next")`
    /// read once. Yields `undefined`.
    GetIterator {
        /// The iterated value.
        value: Box<IrNode>,
        /// The record the iterator is opened into.
        rec: Box<IterRecord>,
        /// Whether the program is intrinsics-sealed (no dirty-bit test).
        sealed: bool,
    },
    /// `GetIterator(value, sync)` without the fast paths: always open the
    /// protocol iterator (`GetMethod(value, @@iterator)`, the call, the object
    /// check, `rec.next` read once), leaving `rec.iter` the iterator object
    /// and `rec.next` its `next`, for a consumer that calls them itself
    /// (`yield*`). Yields `undefined`.
    ///
    /// With `is_async`, `GetIterator(value, async)` (DESIGN.md
    /// §7.8): `GetMethod(value, @@asyncIterator)`, else
    /// `CreateAsyncFromSyncIterator` over `GetIterator(value, sync)` (a
    /// `%AsyncFromSyncIteratorPrototype%` object), else `<x> is not async
    /// iterable`; then the call, the object check and `rec.next` read once.
    /// An async record has no fast path and is driven only by
    /// [`IrNode::AsyncIteratorNext`] / [`IrNode::AsyncIteratorComplete`] /
    /// [`IrNode::IteratorValue`] and closed by [`IrNode::AsyncIteratorReturn`]
    /// (never by [`IrNode::IteratorStep`] / [`IrNode::IteratorClose`]).
    OpenIterator {
        /// The iterated value.
        value: Box<IrNode>,
        /// The record the iterator is opened into.
        rec: Box<IterRecord>,
        /// `GetIterator(value, async)` rather than `sync`.
        is_async: bool,
    },
    /// The call half of an async `IteratorStep` (DESIGN.md
    /// §7.8): `Call(rec.next, rec.iter)`, yielding its result for the caller
    /// to `Await` (every step is a microtask turn). The record is marked
    /// stepping until [`IrNode::AsyncIteratorComplete`], so a throw from the
    /// call or the await leaves it unclosed.
    ///
    /// A `for await` step lowers to
    /// `AsyncIteratorComplete { rec, result: Await(AsyncIteratorNext(rec)) }`
    /// (`false` ends the loop), then `IteratorValue(rec)`.
    AsyncIteratorNext(Box<IterRecord>),
    /// The check half of an async `IteratorStep`: evaluate `result` (the
    /// awaited [`IrNode::AsyncIteratorNext`] value); a non-object throws
    /// `Iterator result <x> is not an object` (the record stays unclosed);
    /// yields `false` (the record done) when `ToBoolean(result.done)`, else
    /// `true` with `result` left in `rec.result` for [`IrNode::IteratorValue`]
    /// and the record open again (closed on an abrupt exit).
    AsyncIteratorComplete {
        /// The record being stepped.
        rec: Box<IterRecord>,
        /// The awaited step result.
        result: Box<IrNode>,
    },
    /// The call half of `AsyncIteratorClose(rec, completion)`
    /// (DESIGN.md §7.8) of a record not yet done (a done or
    /// stepping record yields the hole): `GetMethod(iterator, "return")`
    /// (the hole when `undefined` / `null`) and its call, yielding the call's
    /// result for the caller to `Await`. The record is done afterwards. With
    /// `throwing` (a throw completion, run from a `catch` that rethrows) a
    /// throw of the `GetMethod` or the call is discarded (the hole).
    ///
    /// A close lowers to `r = AsyncIteratorReturn { rec, throwing }`, then
    /// unless `IsHole(r)`: for a non-throw completion
    /// `IteratorResultCheck(Await(r))`; for a throw completion `Await(r)`
    /// inside a `try` whose `catch` discards (the original throw is
    /// rethrown afterwards either way).
    AsyncIteratorReturn {
        /// The record to close.
        rec: Box<IterRecord>,
        /// Whether the completion being propagated is a throw.
        throwing: bool,
    },
    /// The result check of a non-throw `AsyncIteratorClose`: evaluate the
    /// operand (the awaited `return()` result) and throw `Iterator result
    /// <x> is not an object` unless it is an object; yields `undefined`.
    IteratorResultCheck(Box<IrNode>),
    /// `yield* iterable` in a generator body (DESIGN.md §7.8):
    /// the CFG builder expands it into the delegation loop, forwarding each
    /// `next(v)` / `throw(e)` / `return(v)` to the delegate; its value is the
    /// delegate's return value. Never reaches emit.
    YieldDelegate {
        /// The delegated iterable.
        iterable: Box<IrNode>,
        /// A raw local holding the delegate iterator as `this` of each
        /// forwarded call (see [`IrNode::ThisCall`]).
        this_local: u32,
    },
    /// `IteratorStep` of the record: advance it and yield `true` when it
    /// produced a value (left in `rec.result` for [`IrNode::IteratorValue`]),
    /// `false` once done. A `next` result that is not an object throws; any
    /// throw leaves the record done (never closed afterwards).
    IteratorStep(Box<IterRecord>),
    /// `IteratorValue` of the last successful [`IrNode::IteratorStep`]:
    /// `Get(result, "value")` of a protocol result (which re-arms the
    /// record's close), the value itself on a fast path.
    IteratorValue(Box<IterRecord>),
    /// `IteratorClose(rec, completion)` of a record not yet done (a done
    /// record is left alone): `GetMethod(iterator, "return")`, its call, and
    /// for a non-throw completion the object check of its result. With
    /// `throwing` (a throw completion, run from a `catch` that rethrows) any
    /// throw of the close itself is discarded. The record is done afterwards.
    IteratorClose {
        /// The record to close.
        rec: Box<IterRecord>,
        /// Whether the completion being propagated is a throw.
        throwing: bool,
    },
    /// `GetDisposeMethod` of a `using` / `await using` resource (DESIGN.md
    /// §7.10.2): evaluate `value` and call the guest `__dispose_method` for
    /// `lookup`, yielding the method (`undefined` for an `Async` lookup that
    /// found none). A non-object, a non-callable method or a missing one
    /// throws its `TypeError`.
    DisposeMethod {
        /// The resource (an object, else the call throws).
        value: Box<IrNode>,
        /// Which method is looked up.
        lookup: DisposeLookup,
    },
    /// Drive a generator one step — `gen.next(sent)`. Evaluate `gen` to
    /// a handle, `call_indirect` its state machine with `(sent, gen)`, then build
    /// the `{ value, done }` result object from the returned value and the
    /// handle's `done` flag. A non-generator receiver throws a `TypeError`.
    GenResume {
        /// The expression producing the generator handle.
        handle: Box<IrNode>,
        /// The value passed as the resumed `yield`'s result (`undefined` for a
        /// bare `.next()`).
        sent: Box<IrNode>,
    },
    /// Call a function **value** — an expression yielding a function heap block
    /// (a variable, parameter, or returned value) whose callee cannot be
    /// resolved statically. It lowers to a `call_indirect` against the funcref
    /// table using the table index read from the block, under the same uniform
    /// ABI as [`IrNode::Call`]. Missing arguments become `undefined`; extra
    /// arguments are ignored.
    CallIndirect {
        /// The expression producing the callee function value.
        callee: Box<IrNode>,
        /// The argument expressions, in source order.
        args: Vec<IrNode>,
        /// The `TypeError` thrown when the callee is not callable, named after
        /// the callee's source text.
        not_callable: CalleeError,
    },
    /// The unary `typeof` operator applied to a sub-expression. It yields a
    /// boxed type-string immediate (tag `0b100`) naming the operand's runtime
    /// type (`"number"`/`"boolean"`/`"object"`/`"undefined"`).
    TypeOf(Box<IrNode>),
    /// An array literal `[e0, e1, ..]`. It lowers to a heap array (single heap tag
    /// `0b101`, type byte `1`): a `cap = n` `TYPE_ELEMS` store holding each
    /// element jsval at `store + 8 + 8*k`, then the 24-byte array handle (object
    /// prefix, `len = n`, `elems = store`).
    /// Elements are evaluated left-to-right; an elision is an
    /// [`IrNode::ArrayHole`] element.
    Array(Vec<IrNode>),
    /// An array literal containing at least one spread element `[0, ...a, 9]`.
    /// Built at runtime: start from a fresh empty array and, left-to-
    /// right, append each plain element (via `__array_push`) or every element of
    /// each spread source (via `__array_concat`). Yields the finished array's
    /// heap jsval.
    ArraySpread(Vec<SpreadElem>),
    /// A call whose argument list contains a spread `f(...a)` / `add(1, ...xs)`.
    /// The arguments are first materialized into a heap array (the same
    /// build as [`IrNode::ArraySpread`], carried by `args`); the call then
    /// spreads that array's elements into the uniform ABI's fixed `K` positional
    /// slots (padding with `undefined`) and passes the array's length as the
    /// dynamic `argc`; the array itself is published in `__spread_args` for a
    /// callee gathering the arguments beyond `K` ([`IrNode::SpreadArgsGlobal`]).
    CallSpread {
        /// How to reach the callee (direct index or computed value).
        target: SpreadCallee,
        /// The argument array to spread — an [`IrNode::ArraySpread`].
        args: Box<IrNode>,
    },
    /// `Math.max(...)` / `Math.min(...)` with a spread argument. Builds
    /// the argument array (like [`IrNode::ArraySpread`], carried by `args`) then
    /// folds `f64.max` / `f64.min` over its elements from the identity
    /// (`-Infinity` / `+Infinity`), yielding a number jsval.
    MathSpread {
        /// The fold operation — always [`MathOp::Max`] or [`MathOp::Min`].
        op: MathOp,
        /// The argument array to fold — an [`IrNode::ArraySpread`].
        args: Box<IrNode>,
    },
    /// `console.log(...)` with a spread argument: builds the argument array
    /// (like [`IrNode::ArraySpread`], carried by `args`) then prints its
    /// elements like [`IrNode::ConsoleLog`] prints its arguments; yields
    /// `undefined`. Every argument (the whole spread included) is evaluated
    /// before anything is printed.
    ConsoleLogSpread {
        /// The argument array to print — an [`IrNode::ArraySpread`].
        args: Box<IrNode>,
    },
    /// An object literal `{k0: e0, [k1]: e1, ..}`: a `TYPE_OBJECT` block whose
    /// `TYPE_PROPS` table is sized `max(entries.len(), reserve)` up front. Each
    /// entry's key and value are evaluated left-to-right and defined as an own
    /// property (a later duplicate key overwrites the earlier slot in place). An
    /// [`IrNode::MakeAccessor`] value defines an accessor property. `proto` is
    /// the `proto` slot jsval (`null` when absent), `class` its header `class`
    /// byte.
    Object {
        /// The entries, in source order.
        entries: Vec<(PropKey, IrNode)>,
        /// The prototype link (a class instance's or derived prototype's
        /// parent, an error's kind prototype).
        proto: Option<Box<IrNode>>,
        /// The `class` byte ([`crate::abi::CLASS_ORDINARY`],
        /// [`crate::abi::CLASS_ERROR`] or [`crate::abi::CLASS_ARGUMENTS`]).
        class: u8,
        /// Extra table capacity to reserve beyond the entries (a class
        /// instance's field-scan count).
        reserve: u32,
    },
    /// Define own properties on an existing object: `obj` is evaluated once
    /// into `local`, then each entry is defined (`__define`) in order with the
    /// attributes its [`PropKey`] selects; yields `obj`. Entry values may read
    /// `local` (a class prototype's `constructor` back-link to the class).
    DefineProps {
        /// The object to define the properties on.
        obj: Box<IrNode>,
        /// Fresh temp local holding the evaluated `obj`.
        local: u32,
        /// The entries, in definition order.
        entries: Vec<(PropKey, IrNode)>,
    },
    /// `CopyDataProperties(target, source, exclude)` (ECMA-262 7.3.25): an
    /// object spread `{...source}` (into the literal under construction, an
    /// empty `exclude`) or an object rest `let {a, ...rest} = obj` (into a
    /// fresh ordinary object, `exclude` the statically-known destructured
    /// keys). Evaluates `target`, `source`, then `exclude` (an
    /// [`IrNode::Array`] of [`IrNode::Str`] key names), and lowers to the
    /// `__copy_data` runtime helper, which defines on `target` every own
    /// enumerable string then symbol property of `source` whose key is not
    /// excluded (a getter runs; a nullish or primitive non-string source
    /// copies nothing); yields `target`.
    CopyDataProperties {
        /// The object receiving the properties.
        target: Box<IrNode>,
        /// The source value being copied.
        source: Box<IrNode>,
        /// The excluded keys — an [`IrNode::Array`] of [`IrNode::Str`] names.
        exclude: Box<IrNode>,
    },
    /// The `.length` member, dispatched on the receiver kind (DF2): a string or
    /// array reads its u32 length (a string's at `+ HEADER_SIZE`, an array
    /// handle's at `+ ARRAY_LEN_OFFSET`) as a number jsval; any other heap value reads its `length` property through
    /// `__get`; a primitive yields `undefined`. Codegen wraps the receiver in a
    /// [`IrNode::NullishCheck`].
    StrLen(Box<IrNode>),
    /// The nullish-receiver guard of a builtin member access (`recv.length`,
    /// `recv.push(..)`, `recv.get(..)`, ...): yields `value` unchanged, but throws
    /// the `TypeError` `Cannot read properties of <null|undefined>
    /// (reading '<key>')` when it is `null`/`undefined`. Wrapped around the
    /// receiver by codegen; elided at emit for a statically non-nullish value.
    NullishCheck {
        /// The receiver expression being guarded.
        value: Box<IrNode>,
        /// The property name the access reads (for the error message).
        key: String,
    },
    /// A member read `obj[index]` (static reads `obj.a` lower here as
    /// `obj["a"]`). A string/array with a numeric (or `"length"`) key reads its
    /// character/element/length; every other read is the generic `__get` with
    /// the key converted by `ToPropertyKey` (a static string key is a constant).
    Index {
        /// The receiver.
        obj: Box<IrNode>,
        /// The property key.
        index: Box<IrNode>,
    },
    /// An **accessor** property value (class or object-literal getters/setters):
    /// build a `TYPE_ACCESSOR` heap block holding the getter and setter FUNCTION
    /// VALUES (`undefined` for an absent half). As an [`IrNode::Object`] /
    /// [`IrNode::DefineProps`] entry value it defines an `ATTR_ACCESSOR`
    /// property, so a member READ that resolves to it invokes `getter()` with
    /// `this` = the receiver, and a member WRITE invokes `setter(value)`. Both
    /// halves are ordinary lifted function values that read `this` through the
    /// `this` carrier, exactly like a method.
    MakeAccessor {
        /// The getter function value, or [`IrNode::Undefined`] if the property
        /// declares only a setter.
        getter: Box<IrNode>,
        /// The setter function value, or [`IrNode::Undefined`] if the property
        /// declares only a getter.
        setter: Box<IrNode>,
    },
    /// Member assignment `obj[index] = value`, yielding `value`. An array stores
    /// an in-range element (no growth yet); every other receiver goes through
    /// the generic `__set` (adding the property when absent).
    IndexSet {
        /// The receiver.
        obj: Box<IrNode>,
        /// The property key.
        index: Box<IrNode>,
        /// The jsval stored into the slot; also the expression's result.
        value: Box<IrNode>,
    },
    /// `GetSuperBase` (DESIGN.md §7.6): `home.[[GetPrototypeOf]]()` of a
    /// method's home object `home` (a class or its `prototype`, always an
    /// ordinary object) — its `proto` slot, an object or `null`, read at each
    /// `super` reference.
    SuperBase(Box<IrNode>),
    /// A `super[key]` read (DESIGN.md §7.6): `home.[[Get]](key, this)` — the
    /// lookup starts at the super base `home` (an [`IrNode::SuperBase`]), and
    /// a getter found there is called with `this`. Evaluates `this`, `key`,
    /// `home` in that order, then converts the key (`ToPropertyKey`); a
    /// nullish `home` throws the read `TypeError` first.
    SuperGet {
        /// The `this` value (the receiver).
        this: Box<IrNode>,
        /// The property key operand.
        key: Box<IrNode>,
        /// The super base (the home object's prototype), where the lookup
        /// starts.
        home: Box<IrNode>,
    },
    /// A `super[key] = value` store, yielding `value`: `home.[[Set]](key,
    /// value, this)` (`__super_set`, DESIGN.md §6.3). Evaluates `this`, `key`,
    /// `home`, `value` in that order, then converts the key.
    SuperSet {
        /// The `this` value (the receiver).
        this: Box<IrNode>,
        /// The property key operand.
        key: Box<IrNode>,
        /// The super base (the home object's prototype), where the lookup
        /// starts.
        home: Box<IrNode>,
        /// The stored jsval; also the expression's result.
        value: Box<IrNode>,
    },
    /// Compound element assignment `obj[index] op= rhs` (`+=`/`-=`/`*=`/`/=`/`%=`)
    /// on an array element or object member. `obj` and `index` are each
    /// evaluated EXACTLY ONCE into the fresh temp locals `obj_local`/`idx_local`,
    /// the current member value is read back through those temps, combined with
    /// `rhs` via `op` (reusing the [`IrNode::Binary`] overload — so `+=` on a
    /// string member concatenates), and the result is stored back into the same
    /// member and yielded. The runtime type-byte dispatch mirrors
    /// [`IrNode::IndexSet`]. The new value is staged in `new_local` so the final
    /// store reads its operands from stable temps rather than clobbered scratch.
    IndexOpSet {
        /// The array/object being updated (evaluated once into `obj_local`).
        obj: Box<IrNode>,
        /// The index/key (evaluated once into `idx_local`).
        index: Box<IrNode>,
        /// The arithmetic operator the compound assignment applies.
        op: BinOp,
        /// The right-hand operand combined with the current member value.
        rhs: Box<IrNode>,
        /// Fresh temp local holding the evaluated `obj` pointer.
        obj_local: u32,
        /// Fresh temp local holding the evaluated `index` jsval.
        idx_local: u32,
        /// Fresh temp local holding the computed new member value.
        new_local: u32,
        /// Whether this is a plain compound assignment or a member `++`/`--`.
        kind: OpSetKind,
    },
    /// `array.push(value)` on the array handle held in a wasm local (always a
    /// `TYPE_ARRAY` handle: a compiler-built array or a receiver that passed
    /// its [`IrNode::ProtoGuard`]). Appends `value` to the handle in place
    /// (`__array_push`, amortized store growth; the handle never moves, so
    /// every alias observes it). Yields the new length as a number jsval.
    ArrayPush {
        /// The wasm local holding the array handle.
        local: u32,
        /// The value appended at the new last slot.
        value: Box<IrNode>,
    },
    /// `array.pop()` on the array handle held in a wasm local (as for
    /// [`IrNode::ArrayPush`]). Shrinks the handle in place: its u32 length is
    /// decremented and the removed last element jsval is yielded. An empty
    /// array yields `undefined`.
    ArrayPop {
        /// The wasm local holding the array whose block is decremented in place.
        local: u32,
    },
    /// `Array.prototype.map/filter/reduce/forEach` on an array handle (the
    /// guarded fast path of a call site, and the array path of the builtin
    /// bodies). After the `IsCallable` check of `callback`, a counted wasm loop
    /// over the length read on entry invokes the callback per element present
    /// at the time of the visit (below the current length, not a hole) through
    /// the `call_indirect` ABI with `this = this_arg`: the positional args are
    /// `(element, index, array)` for `Map`/`Filter`/`ForEach` and
    /// `(acc, element, index, array)` for `Reduce`, truncated to the shared
    /// funcref arity. `Map` fills a fresh same-length array (holes stay holes);
    /// `Filter` grows a fresh array via `__array_push` for JS-truthy results;
    /// `Reduce` folds into `acc`, seeded from `init` or, without one, from the
    /// first present element (a `TypeError` when there is none); `ForEach`
    /// discards each result and yields `undefined`.
    ArrayHof {
        /// Which higher-order method this call performs.
        op: ArrayHofOp,
        /// The receiver array expression (evaluated once; not rebound).
        array: Box<IrNode>,
        /// The callback expression.
        callback: Box<IrNode>,
        /// The initial accumulator of [`ArrayHofOp::Reduce`] (`None`: no
        /// initial value; always `None` for the others).
        init: Option<Box<IrNode>>,
        /// The callback's `this` (`None`: `undefined`).
        this_arg: Option<Box<IrNode>>,
    },
    /// The inline fast path `recv.method(arg)` of an `Array.prototype`
    /// search/join method on an array receiver (see [`MethodOp`]); a missing
    /// argument is `undefined`.
    MethodCall {
        /// Which method this call performs.
        op: MethodOp,
        /// The array receiver.
        recv: Box<IrNode>,
        /// The argument (at most one).
        args: Vec<IrNode>,
    },
    /// The unary logical NOT `!operand`. Evaluates `operand` under JS
    /// truthiness and yields the **boolean** jsval that is its inverse
    /// (`!truthy(operand)`). This is the only logical operator that produces a
    /// boolean rather than an operand value.
    Not(Box<IrNode>),
    /// A short-circuit logical operation `lhs op rhs` (`&&`/`||`/`??`). The left
    /// operand is evaluated once into a temp local and tested; the right operand
    /// is evaluated only on the non-short-circuit path. The result is the
    /// selected **operand jsval** (JS value semantics), not a coerced boolean.
    Logical {
        /// The short-circuit operator to apply.
        op: LogicalOp,
        /// The left-hand operand (evaluated once, then tested).
        lhs: Box<IrNode>,
        /// The right-hand operand (evaluated only when not short-circuited).
        rhs: Box<IrNode>,
    },
    /// Increment/decrement a local variable (`++`/`--`), reading and writing the
    /// local exactly once. `inc` selects `+1` (`++`) over `-1` (`--`); the stored
    /// value is always the updated one. `prefix` selects the produced value:
    /// prefix (`++x`/`--x`) yields the NEW value, postfix (`x++`/`x--`) yields the
    /// OLD value. Desugars a compound `x += 1` / `x -= 1` while preserving the
    /// prefix/postfix result distinction.
    IncDec {
        /// The wasm local index to update.
        local: u32,
        /// `true` for `++` (increment), `false` for `--` (decrement).
        inc: bool,
        /// `true` for the prefix form (yields the new value); `false` for postfix
        /// (yields the old value).
        prefix: bool,
    },
    /// Unary minus `-operand` (DESIGN.md §6.10.5): `ToNumeric`, then a number
    /// is negated (`-0 - x`) and a `BigInt` goes through `__bigint_neg`.
    Negate(Box<IrNode>),
    /// Bitwise NOT `~operand`: `ToNumeric`, then a number is `ToInt32(x) ^ -1`
    /// and a `BigInt` is `-x - 1n`.
    BitNot(Box<IrNode>),
    /// `arg ± 1` of `arg`'s own numeric type (`arg` is already a number or a
    /// `BigInt`, the result of a [`ConvertOp::ToNumeric`]): the update step of
    /// a non-local `++` / `--`, and the old value of a postfix one.
    NumericStep {
        /// The numeric operand.
        arg: Box<IrNode>,
        /// `true` for `+ 1`, `false` for `- 1`.
        inc: bool,
    },
    /// A `console.log(a0, a1, ..)` call. It is NOT a user-function call: the
    /// guest renderer formats each argument's jsval into the output buffer,
    /// separating arguments with a single space and terminating the line with
    /// a newline, then yields the `undefined` jsval (its expression value).
    /// `console.log()` with no arguments prints just a newline. Arguments are
    /// evaluated left-to-right, all of them before anything is printed: a
    /// throwing argument prints nothing, and each value renders in its state
    /// after the last argument ran.
    ConsoleLog {
        /// The argument expressions, in source order (0..N).
        args: Vec<IrNode>,
    },
    /// A `Math.<name>(a0, a1, ..)` built-in method call. `Math` is not a
    /// real binding: this is recognized syntactically at codegen and lowered to
    /// native wasm `f64` ops (or an inline loop for [`MathOp::Pow`]). Arguments
    /// are evaluated left-to-right; the numeric result is a reboxed number jsval.
    MathCall {
        /// Which `Math.*` method this call invokes.
        op: MathOp,
        /// The argument expressions, in source order (arity is validated at
        /// codegen: one for the unary ops, two for `pow`, any count for
        /// `min`/`max`).
        args: Vec<IrNode>,
    },
    /// A conversion built-in call `String(x)` / `Number(x)` / `Boolean(x)` /
    /// `parseInt(s)` / `parseFloat(s)`. These are bare global function
    /// names, not real bindings: they are recognized syntactically at codegen
    /// (only when nothing of the same name shadows them) and take exactly one
    /// argument (`parseInt` also an optional radix). `Boolean` lowers to inline
    /// JS-truthiness wasm; `parseInt` calls the guest `__parse_int`; the
    /// other three run the guest conversions (`__to_string`, `__to_number`,
    /// `__parse_float`).
    ConvertCall {
        /// Which conversion this call performs.
        op: ConvertOp,
        /// The first argument expression, evaluated once to a jsval.
        arg: Box<IrNode>,
        /// The `parseInt` radix argument, evaluated after `arg`; `None` for an
        /// omitted radix and for every other conversion.
        radix: Option<Box<IrNode>>,
    },
    /// The conditional (ternary) operator `cond ? then_branch : else_branch`.
    /// `cond` is evaluated under JS truthiness; the selected branch's jsval is
    /// produced (the other branch is not evaluated).
    Ternary {
        /// The condition expression (JS truthiness selects the branch).
        cond: Box<IrNode>,
        /// The expression evaluated when `cond` is truthy.
        then_branch: Box<IrNode>,
        /// The expression evaluated when `cond` is falsy.
        else_branch: Box<IrNode>,
    },
    /// A `throw expr` operation. The sub-expression is evaluated to a
    /// jsval, stashed into the `$exc_value` module global, and the `$exc_pending`
    /// global is set to `1` to mark an exception in flight; control then transfers
    /// to the nearest handler: the enclosing `try` or, absent one, the enclosing
    /// function boundary (an early `return` of the function's dummy result). It
    /// never produces a real value — a `throw` diverges — but as an [`IrNode`] it
    /// nominally leaves an (unreachable) jsval on the stack so it composes in expression position.
    Throw(Box<IrNode>),
    /// The in-flight thrown value: reads the `$exc_value` module global as a jsval.
    /// Only meaningful on a `catch` entry path, where the handler binds it
    /// to the catch parameter (see [`IrStmt::Try`]); the value is written by
    /// [`IrNode::Throw`] and stays valid until the next throw overwrites it.
    ExcValue,
    /// A user method call `obj.m(args)` binding `this = obj`. Distinct from
    /// [`IrNode::CallIndirect`] (which resets `this` to `undefined`) and from the
    /// builtin [`IrNode::MethodCall`] (array host methods). `obj` is
    /// evaluated ONCE into the fresh temp `obj_local`; the callee is the function
    /// value at member `key` of `obj` (an ordinary member read through `__get`);
    /// the `__this` global is set to `obj` immediately before the
    /// `call_indirect`, so the callee's prologue snapshots it into its own `this`
    /// slot. The member is read into `callee_local` BEFORE the arguments run
    /// (ECMA-262 13.3.6.1). Missing arguments become `undefined`; extra
    /// arguments are ignored, as with any indirect call.
    MethodCallUser {
        /// The receiver expression (evaluated once into `obj_local`).
        obj: Box<IrNode>,
        /// The member key naming the method — a heap-string key (`IrNode::Str` for
        /// `obj.m`, or a computed key for `obj[k]`).
        key: Box<IrNode>,
        /// The argument expressions, in source order.
        args: Vec<IrNode>,
        /// Fresh temp local holding the evaluated receiver across argument
        /// evaluation and the `__this` set.
        obj_local: u32,
        /// Fresh temp local holding the method read from the receiver, which
        /// runs before the arguments (ECMA-262 13.3.6.1).
        callee_local: u32,
        /// The `TypeError` thrown when the member is not callable (`o.m is not
        /// a function`).
        not_callable: CalleeError,
    },
    /// `N.key(args)` on a builtin namespace `N` whose value is not the sealed,
    /// non-escaping intrinsic (DESIGN.md §6.4). `obj` (the value of `N`) is
    /// evaluated into `obj_local`, then tested — `obj_local.key` read into
    /// `member_local` and compared with the builtin method — before `args`
    /// run into `arg_locals` (JS reads the callee first); `fast` (the inline
    /// code over `arg_locals`) runs when the test passed, else `slow` (the
    /// call of `member_local` with `this = obj_local`). For a watched
    /// namespace (`Math`, `JSON`, `console`) the test is `obj_local === %N%`
    /// with its dirty bit clear, reading no member.
    NamespaceGuard {
        /// The namespace whose builtin `key` the fast path implements.
        namespace: GlobalIntrinsic,
        /// The member name.
        key: String,
        /// The value of the namespace binding.
        obj: Box<IrNode>,
        /// Scratch local holding `obj`.
        obj_local: u32,
        /// Scratch local holding the member `obj_local.key` once read.
        member_local: u32,
        /// The argument expressions, in source order.
        args: Vec<IrNode>,
        /// Scratch locals holding `args`.
        arg_locals: Vec<u32>,
        /// The inline code over `arg_locals`.
        fast: Box<IrNode>,
        /// The call of `member_local` on `obj_local` over `arg_locals`.
        slow: Box<IrNode>,
    },
    /// A call `recv.key(args)` of a builtin prototype method name (design
    /// 3.2 rows 3-4). Each `fast` path runs while `recv` is of its
    /// [`ProtoKind`]: a heap block of the kind byte with no own properties
    /// (`props == 0`) whose `proto` is the family's realm prototype and
    /// (unless `sealed`) whose dirty bit is clear. Otherwise ONE call of the out-of-line generic method call
    /// (`__get`, `IsCallable`, call with `this = recv`; it also throws for a
    /// nullish `recv`), routed straight to the `String.prototype` builtin
    /// `key` instead when `recv` is a string, `key` names one, and (unless
    /// `sealed`) `%String.prototype%`'s dirty bit is clear (a primitive has
    /// no own properties); a string receiver runs that builtin's host op
    /// inline when the arguments already have the types it coerces to.
    ProtoGuard {
        /// Whether the program is intrinsics-sealed (no dirty-bit test).
        sealed: bool,
        /// The receiver read (a local, evaluated and nullish-checked before
        /// this node).
        recv: Box<IrNode>,
        /// The method name.
        key: String,
        /// The arguments: side-effect-free nodes (locals, literals, function
        /// literals), read by every path.
        args: Vec<IrNode>,
        /// The inline fast paths, by receiver family, tested in order.
        fast: Vec<(ProtoKind, IrNode)>,
        /// With arguments that have side effects, the read of the
        /// [`IrNode::ProtoMethod`] made before they ran (JS reads the callee
        /// first): a fast path then runs only when that read found it (an
        /// array or promise path also tests the receiver again), and every
        /// other receiver calls the read method.
        callee: Option<Box<IrNode>>,
        /// The `TypeError` thrown when `recv.key` is not callable.
        not_callable: CalleeError,
    },
    /// The method `recv.key` of an [`IrNode::ProtoGuard`] call, read before
    /// its arguments run: for a string receiver, or one passing the test of
    /// a fast path, a constant marker naming that path (whose builtin the
    /// method is — no lookup); else the generic `[[Get]]`.
    ProtoMethod {
        /// Whether the program is intrinsics-sealed (no dirty-bit test).
        sealed: bool,
        /// The receiver read (a local, evaluated and, unless `constant_key`,
        /// nullish-checked before this node).
        recv: Box<IrNode>,
        /// The method name.
        key: String,
        /// The receiver families of the call's fast paths, in their order.
        kinds: Vec<ProtoKind>,
        /// Whether `key` is one of [`KEY_SECOND`] and the call's second
        /// argument is a literal: `recv` is then not nullish-checked before
        /// this node, which guards it first, and neither the guard nor the
        /// read names a builtin for runtime shaking (`Reflect.get(o, 'x')`
        /// shakes like `o.x`, DESIGN.md §4.2).
        constant_key: bool,
    },
    /// Read the `__this` wasm global. Emitted ONLY in a function/arrow
    /// prologue to snapshot the current `this` into the function's local `this`
    /// slot, so a nested method call that re-sets the global does not disturb this
    /// frame's already-captured `this`.
    ThisGlobal,
    /// A `super(..)` / `super.m(..)` call inside a derived class (the E-series
    /// `extends`): invoke the function value `callee` with `this` kept as the
    /// CURRENT instance (the enclosing method's snapshotted `this` in `this_local`)
    /// rather than a fresh receiver. `callee` is the parent class value (its
    /// constructor function) for `super(..)` or a parent-prototype method
    /// (`Super.prototype.m`) for `super.m(..)`. Mirrors [`IrNode::MethodCallUser`]'s
    /// call shape — a not-a-function runtime guard, then the `__this` global is set
    /// to `this_local` immediately before the `call_indirect` — but binds the
    /// existing `this` instead of a member receiver, so the parent constructor's
    /// `this.<field> = ..` mutates the SAME instance.
    ThisCall {
        /// The function value to invoke (the parent constructor or a parent method).
        callee: Box<IrNode>,
        /// The argument expressions, in source order.
        args: Vec<IrNode>,
        /// The enclosing method/constructor's `this` snapshot local, rebound as
        /// `__this` for the call.
        this_local: u32,
        /// The `TypeError` thrown when `callee` is not callable.
        not_callable: CalleeError,
    },
    /// `new callee(args)` (DESIGN.md §7.6): evaluate `callee` into `callee_local` and
    /// the arguments, then `IsConstructor(callee)` (a function with
    /// `FUNC_FLAG_CONSTRUCTOR`, else throw `not_constructor`); allocate `this` = a
    /// fresh ordinary object (in `this_local`) whose `proto` is
    /// `Get(callee, "prototype")` when that is an object, else
    /// `%Object.prototype%`; set `__this = this`, `__new_target = callee`, and call
    /// `callee` with the construct marker `argc = -(n + 1)`. The result is the
    /// return value when it is an object, else `this`.
    Construct {
        /// The constructor expression.
        callee: Box<IrNode>,
        /// The argument expressions, in source order (empty with `spread`).
        args: Vec<IrNode>,
        /// The argument array ([`IrNode::ArraySpread`]) when any argument is a
        /// spread; its length is the dynamic argument count.
        spread: Option<Box<IrNode>>,
        /// Fresh temp local holding the callee across the arguments (and then
        /// the call's return value).
        callee_local: u32,
        /// Fresh temp local holding the allocated `this` across the call.
        this_local: u32,
        /// Property-table capacity pre-reserved on `this` (an optimisation only).
        reserve: u32,
        /// The `TypeError` thrown when `callee` is not a constructor.
        not_constructor: CalleeError,
        /// `super(..)` (`__construct_with`): the `new.target` to construct
        /// with (a side-effect-free read) instead of `callee`.
        new_target: Option<Box<IrNode>>,
    },
    /// Read the `__new_target` wasm global. Emitted ONLY in the prologue of a
    /// function that references `new.target`, guarded by the construct marker.
    NewTargetGlobal,
    /// `GetFunctionRealm(C)` of a builtin constructor's
    /// `GetPrototypeFromConstructor` fallback, for the constructor held in
    /// the local (which it clobbers): a revoked proxy on its proxy chain
    /// throws (there is one realm, so nothing else is computed); `undefined`.
    /// A no-op in a program without proxies.
    FunctionRealm(u32),
    /// Whether the `argc` local carries the construct marker `-(n + 1)` (its
    /// number is negative), as a boolean.
    IsConstructCall(u32),
    /// The source argument count `n` held by the `argc` local, decoding the
    /// construct marker `-(n + 1)`, as a number.
    ArgCount(u32),
    /// Read the `__spread_args` wasm global: the argument array of the most
    /// recent spread call or construct, which holds the arguments beyond the
    /// `K` positional slots. Emitted ONLY in the prologue of a function that
    /// gathers its arguments (a rest parameter or `arguments`) or of a builtin
    /// constructor reading an argument past `K`, which reads it only when its
    /// decoded argument count exceeds `K`.
    SpreadArgsGlobal,
    /// Evaluate each expression left to right, discarding every value but the
    /// last, which is the node's value. Built by codegen (never empty) for
    /// operands evaluated only for their side effects: surplus `Error(..)`
    /// arguments, the nullish-guarded receiver of a `push`/`pop`, and the
    /// operand of `void` (followed by `Undefined`).
    Seq(Vec<IrNode>),
    /// Run `stmts` (stack-neutral statements with no `return`, `break` or
    /// `continue` escaping them), then evaluate `value`, the node's value.
    /// Built by codegen for a construct that desugars to statements in
    /// expression position: a destructuring assignment (DESIGN.md §7.3), a
    /// `**=` or logical assignment to a member (DESIGN.md §7.2).
    /// [`Self::any_child`] / [`Self::children_mut`] see every expression of
    /// the statements (recursively) and then `value`.
    Block {
        /// The statements run first.
        stmts: Vec<IrStmt>,
        /// The node's value, evaluated after `stmts`.
        value: Box<IrNode>,
    },
    /// An `Object.keys/values/entries(arg)` collection built-in call (or the
    /// `for-in` key snapshot). The `arg` value is evaluated once and handed to
    /// `__own_keys` (`__for_in_keys`), which builds a fresh array in own-key
    /// order (2.6), returned as a heap jsval.
    ObjectBuiltin {
        /// Which `Object.*` collection method this call performs.
        op: ObjectBuiltinOp,
        /// The single object argument, evaluated once to a heap-object jsval.
        arg: Box<IrNode>,
    },
    /// A `key in obj` membership test, yielding a `true`/`false` jsval. Both
    /// operands are evaluated once; the key is converted with `ToPropertyKey` and
    /// `__has` looks it up on `obj` and then its prototype chain.
    ObjectHas {
        /// The property-key operand (a heap-string jsval).
        key: Box<IrNode>,
        /// The object being probed (a heap-object jsval).
        obj: Box<IrNode>,
    },
    /// An `x instanceof RHS` identity test (E-series), yielding a `true`/`false`
    /// jsval. `value` is evaluated once and — via a runtime OBJECT type-byte
    /// guard — a non-heap or non-object operand (number, string, array, `Map`,
    /// …) yields `false` without trapping. For an object, `kind` selects the
    /// test (see [`InstanceOfKind`]).
    InstanceOf {
        /// The left operand (any value).
        value: Box<IrNode>,
        /// What the right-hand side names.
        kind: InstanceOfKind,
    },
    /// A `delete obj.k` property removal, yielding a `true` jsval. Both operands
    /// are evaluated once; `__delete` tombstones the own property (a
    /// non-configurable one throws a `TypeError`), so a later read yields
    /// `undefined`, `in` yields `false`, and every enumerator skips it.
    ObjectDelete {
        /// The object owning the property (a heap-object jsval).
        obj: Box<IrNode>,
        /// The property-key operand (a heap-string jsval).
        key: Box<IrNode>,
    },
    /// A `JSON.stringify(arg)` serialization call, yielding a heap-string
    /// jsval (or `undefined` when `arg` is itself `undefined`/a function). The
    /// `arg` value is evaluated once and serialized entirely in-wasm by a recursive
    /// runtime helper (`__json_str`): numbers/booleans/`null` render literally
    /// (non-finite numbers as `"null"`), strings are quoted + escaped, arrays and
    /// objects recurse (own enumerable keys in own-key order; `undefined`/function values are omitted as object values
    /// and become `"null"` as array elements). Numbers go through the guest
    /// number formatter. See [`IrNode::JsonParse`]
    /// for the inverse.
    JsonStringify {
        /// The single value argument, evaluated once and serialized.
        arg: Box<IrNode>,
    },
    /// A `JSON.parse(text)` call. `arg` is
    /// coerced to a string (via the guest `__to_string`) and handed to
    /// the in-wasm recursive-descent parser `__json_parse`, which materializes a
    /// guest value tree — including OBJECTS with runtime-unknown keys, each
    /// member interned and defined through `__define`. Malformed
    /// input throws an `Error` (`.name` `SyntaxError`). A call passing a
    /// reviver calls the `JSON.parse` builtin instead.
    JsonParse {
        /// The single text argument, evaluated once and parsed.
        arg: Box<IrNode>,
    },
    /// A `new Map()` / `new Set()` construction. Allocates a fresh handle
    /// block (type byte `TYPE_MAP` or `TYPE_SET`) with a zero `size` header and a
    /// freshly bump-allocated empty growable backing array, and yields the handle
    /// heap jsval. Only the empty-constructor form is in scope — `new Map([[k, v]])`
    /// and other constructor arguments are rejected at codegen.
    MapNew {
        /// `true` for `new Set()` (`TYPE_SET`), `false` for `new Map()`
        /// (`TYPE_MAP`). The backing layout is identical; only the type byte (and
        /// thus the render label) differs.
        set: bool,
    },
    /// The inline body of a `Map`/`Set` method ([`MapOp`]) on the handle in
    /// `handle` (a `TYPE_MAP`/`TYPE_SET` receiver, already checked), over the
    /// `__map_*` runtime helpers. A missing key/value argument is `undefined`;
    /// `.set`/`.add` yield the handle, `.get` the value or `undefined`,
    /// `.has`/`.delete` a boolean, `.clear` `undefined`.
    CollectionOp {
        /// Which collection op runs.
        op: MapOp,
        /// The local holding the receiver handle.
        handle: u32,
        /// The arguments (side-effect-free nodes; only the leading ones are
        /// read).
        args: Vec<IrNode>,
    },
    /// `Promise.resolve(v)`: build a promise already fulfilled with `v`
    /// (or return `v` unchanged when it is itself a promise). Lowers to the
    /// guest promise engine's `__promise_resolve`.
    PromiseResolve(Box<IrNode>),
    /// `Promise.reject(v)`: build a promise already rejected with reason
    /// `v`. Lowers to the guest promise engine's `__promise_reject`.
    PromiseReject(Box<IrNode>),
    /// `p.then(onF, onR)` / `p.catch(onR)`: register the reactions on `p`
    /// and yield the chained result promise. A missing handler is `undefined`
    /// (passthrough). Lowers to the guest promise engine's `__promise_then`.
    PromiseThen {
        /// The receiver promise expression.
        promise: Box<IrNode>,
        /// The fulfillment handler (`undefined` when absent, e.g. `.catch`).
        on_fulfilled: Box<IrNode>,
        /// The rejection handler (`undefined` when absent).
        on_rejected: Box<IrNode>,
    },
    /// `p.finally(fn)` on a `%Promise%` instance: `p.then(thenFinally,
    /// catchFinally)` with the spec's closures over `fn` (a non-callable `fn`
    /// is passed as both). Lowers to the guest promise engine's
    /// `__promise_finally`.
    PromiseFinally {
        /// The receiver promise expression.
        promise: Box<IrNode>,
        /// The finalizer callback, run for its side effect on settlement.
        on_finally: Box<IrNode>,
    },
    /// `new Promise(executor)`: allocate a fresh pending promise `P` and its
    /// resolving `env` `[P, alreadyResolved]` (stashed in `p_local`), build
    /// `resolve`/`reject` FUNCTION values over that `env` (via the settler
    /// funcref slots), call `executor(resolve, reject)` synchronously — a
    /// throwing executor calls `reject` — and yield `P`. Only the first call
    /// of either function runs `__promise_settle` on `P`.
    PromiseCtor {
        /// The executor expression (a function value taking `(resolve, reject)`).
        executor: Box<IrNode>,
        /// A dedicated local (not scratch) holding the resolving `env` across
        /// the executor call.
        p_local: u32,
    },
    /// Spawn an `async function` body: the operand is a
    /// [`IrNode::MakeGenerator`] building the handle for the body compiled as a
    /// generator state machine (`await` == `yield`). Lowers to the guest
    /// engine's `__async_spawn`, which allocates the result promise, drives
    /// the body to its first `await`, and returns the promise; each `await`
    /// resumes from the microtask queue. Emitted as the whole body of the wrapper function the `async`
    /// name binds to (`return AsyncSpawn(MakeGenerator{..})`).
    AsyncSpawn(Box<IrNode>),
    /// `new Date()` / `new Date(value)`. Allocates a fresh `TYPE_DATE`
    /// block whose f64 payload is `TimeClip` of the timestamp in milliseconds
    /// since the Unix epoch, and yields the handle heap jsval. `arg` is `None`
    /// for the no-argument form (the WASI clock, the guest `__now`); otherwise
    /// it is the single constructor argument: a Date's time value is taken
    /// directly, anything else goes through `ToPrimitive`, then a string is
    /// parsed as by `Date.parse` and any other primitive goes through
    /// `ToNumber`.
    DateNew {
        /// The constructor argument, or `None` for the host clock.
        arg: Option<Box<IrNode>>,
    },
    /// `Date.now()`: the host wall-clock time in milliseconds since the
    /// Unix epoch, as a plain number jsval. Lowers to the guest `__now`.
    DateNow,
    /// A static `obj.size` read (DESIGN.md §6.4): a
    /// `TYPE_MAP`/`TYPE_SET` receiver passing its [`ProtoKind::Collection`]
    /// guard reads its `size` header; any other receiver is `obj["size"]`
    /// (the `%Map.prototype%`/`%Set.prototype%` getter, or an own/user
    /// `size`).
    SizeRead {
        /// Whether the program is intrinsics-sealed (no dirty-bit test).
        sealed: bool,
        /// The receiver.
        obj: Box<IrNode>,
    },
    /// The field `op` of the `TYPE_DATE` block in `recv` (already checked),
    /// computed GUEST-side from its stored f64 epoch-ms. An invalid (`NaN`)
    /// time value yields `NaN`, `"Invalid Date"` for `toString`, and throws a
    /// `RangeError` for `toISOString`.
    DateField {
        /// Which field is computed.
        op: DateOp,
        /// The local holding the Date receiver.
        recv: u32,
    },
}

/// A statement in the numeric-program IR.
#[derive(Debug, Clone, PartialEq)]
pub enum IrStmt {
    /// A `let`/`const` declaration: evaluate `init` and store it in `local`.
    Decl {
        /// The wasm local index the declared variable is bound to.
        local: u32,
        /// The initializer expression.
        init: IrNode,
    },
    /// A bare expression statement.
    Expr(IrNode),
    /// A `return` statement: return from the enclosing function with the given
    /// value, or `None` for a bare `return;` (which yields `NaN` in the
    /// `f64`-only domain, standing in for `undefined`).
    Return(Option<IrNode>),
    /// An `if (cond) { .. } else { .. }` statement. A nonzero `cond` value
    /// selects `then_body`; otherwise `else_body` (empty when there is no
    /// `else`) runs. Bodies share the enclosing function's locals.
    If {
        /// The condition expression (truthy when nonzero).
        cond: IrNode,
        /// Statements run when the condition is truthy.
        then_body: Vec<IrStmt>,
        /// Statements run when the condition is falsy (empty if no `else`).
        else_body: Vec<IrStmt>,
    },
    /// A `while (cond) { .. }` loop. The body runs repeatedly while `cond`
    /// evaluates to a nonzero value, sharing the enclosing function's locals.
    ///
    /// `update` runs after `body` on every iteration AND on a `continue` (which
    /// jumps past the rest of `body` to the update), so a desugared C-style `for`
    /// stores its update expression here rather than appending it to `body` — a
    /// `continue` must still advance the loop variable. A plain `while` leaves it
    /// empty.
    While {
        /// The loop condition (truthy when nonzero).
        cond: IrNode,
        /// Statements run on each iteration.
        body: Vec<IrStmt>,
        /// Statements run after `body` and on every `continue` (the C-style `for`
        /// update); empty for a plain `while`.
        update: Vec<IrStmt>,
        /// The loop's label id when it is the target of a labeled `break`/
        /// `continue` (`Some(id)`), or `None` for an unlabeled loop. A labeled
        /// [`IrStmt::Break`]/[`IrStmt::Continue`] carrying this same id targets
        /// THIS loop even from inside a nested loop.
        label: Option<u32>,
    },
    /// A `switch (disc) { case E: .. default: .. }` statement. The discriminant
    /// is evaluated ONCE into `disc_local`, then each case's test is compared to
    /// it with strict equality (`===`); the first match selects the entry clause
    /// (source order), from which control falls through subsequent clause bodies
    /// until a [`IrStmt::Break`]. `default` (the clause with `test: None`) is the
    /// entry when no case matches, entered at its source position. Clauses share
    /// the enclosing function's locals.
    Switch {
        /// The local the discriminant is stored into (evaluated once).
        disc_local: u32,
        /// The discriminant expression.
        disc: IrNode,
        /// The clauses, in source order.
        cases: Vec<IrCase>,
    },
    /// A labeled non-loop statement `LABEL: stmt` (a block, `if`, `try`,
    /// `switch`, expression statement, ...): `body` runs once, and a
    /// `break LABEL` ([`IrStmt::Break`] carrying `label`) anywhere inside it
    /// exits to just after it, running any intervening `finally` clauses. An
    /// unlabeled `break`/`continue` does not target it, and no `continue` may
    /// (a `continue LABEL` to a non-loop label is rejected during lowering).
    Labeled {
        /// The label id a `break LABEL` targeting this statement carries.
        label: u32,
        /// The labeled statement, lowered.
        body: Vec<IrStmt>,
    },
    /// A `break` statement. `None` targets the nearest enclosing `switch` (or
    /// loop), exiting it; `Some(id)` is a labeled `break LABEL` targeting the
    /// loop whose [`IrStmt::While::label`] (or the [`IrStmt::Labeled`] statement
    /// whose `label`) equals `id`, even from inside a nested loop.
    Break(Option<u32>),
    /// A `continue` statement: skip the rest of a loop body and jump to that
    /// loop's update/next-iteration point. `None` targets the nearest enclosing
    /// loop; `Some(id)` is a labeled `continue LABEL` targeting the loop whose
    /// [`IrStmt::While::label`] equals `id`. Only valid inside a loop (not a bare
    /// `switch`). Like `break`, it runs any intervening `finally` clauses on the
    /// way to its target.
    Continue(Option<u32>),
    /// A `try { body } catch (e) { catch_body } finally { finally_body }`
    /// statement. The `body` runs inside an active exception
    /// handler: a `throw` (or a propagated callee exception) reached while it
    /// executes transfers control to `catch_body` (when present) instead of
    /// unwinding out of the function. On a normal (non-throwing) completion of
    /// `body`, `catch_body` is skipped. The catch parameter binding is lowered as
    /// the FIRST statement of `catch_body` — a [`IrStmt::Decl`] whose initializer
    /// reads [`IrNode::ExcValue`] — so this node itself carries no parameter; a
    /// `catch` with no binding simply has no such leading decl.
    ///
    /// `catch_body` is `None` for a `try`/`finally` with no `catch` clause
    /// (distinct from `Some(vec![])`, an empty-but-present `catch`, which still
    /// swallows the exception). `finally_body`, when `Some`, runs on BOTH the
    /// normal fall-through AND every exceptional exit (a `throw` not caught here,
    /// a re-throw from `catch`, or a throw when there is no `catch`); if an
    /// exception is still pending after it, it re-propagates to the next outer
    /// handler / function boundary.
    Try {
        /// The guarded statements, run under the active handler.
        body: Vec<IrStmt>,
        /// The handler statements, run only when `body` threw; the catch
        /// parameter (if any) is bound by a leading [`IrStmt::Decl`]. `None` when
        /// there is no `catch` clause (a `try`/`finally`).
        catch_body: Option<Vec<IrStmt>>,
        /// The `finally` statements, run on every exit path (normal and
        /// exceptional); `None` when there is no `finally` clause.
        finally_body: Option<Vec<IrStmt>>,
    },
}

/// One clause of a [`IrStmt::Switch`].
#[derive(Debug, Clone, PartialEq)]
pub struct IrCase {
    /// The case test expression, compared to the discriminant with `===`; `None`
    /// marks the `default` clause.
    pub test: Option<IrNode>,
    /// The clause body statements, run on entry and via fall-through.
    pub body: Vec<IrStmt>,
}

/// A user-defined function lowered to the numeric IR.
///
/// Under the uniform ABI every function's wasm signature is
/// `(a0..a_{K-1}, env) -> i64`, so the leading `params` locals are the fixed
/// `K` positional argument slots (locals `0..K`, source parameters binding to
/// the first of them) followed by the **env slot** (local `K = params - 1`,
/// the closure environment or `undefined`); the slot count is shared across
/// every function so a single `call_indirect` type serves them all. Any
/// further locals (`params..locals`) are declared inside the body. A source
/// function with fewer than `K` parameters leaves the surplus argument slots
/// unused. The function returns an `f64`, produced via [`IrStmt::Return`].
#[derive(Debug, Clone, PartialEq)]
pub struct IrFunction {
    /// The number of leading wasm parameters (the `K` fixed argument slots plus
    /// the trailing env slot), bound to locals `0..params`.
    pub params: u32,
    /// The number of source parameters: parameter `i` arrives in local `i`,
    /// and one past the argument slots in the spread argument array.
    pub arity: u32,
    /// The total number of `f64` locals (parameters included).
    pub locals: u32,
    /// The function body's statements, in source order. Empty for a generator
    /// state-machine function (its code comes from [`Self::machine`] instead).
    pub body: Vec<IrStmt>,
    /// When `Some`, this function is a generator **state machine**: its
    /// wasm parameters are `(sent, gen, …, env)` under the uniform ABI and its
    /// body is a `switch (gen.state)` dispatch over these `GenSegment`s rather
    /// than [`Self::body`]. `None` for every ordinary function.
    pub machine: Option<Vec<GenSegment>>,
    /// The function object's static facts (its `name`, `length`, and kind).
    pub info: FnInfo,
}

/// The static facts of a function object, laid into the `__fn_info` table
/// and its block's header `flags`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FnInfo {
    /// The `name` property (`""` for an anonymous function).
    pub name: JsStr,
    /// The `length` property: the parameters before the first default or rest.
    pub length: u32,
    /// What the function constructs.
    pub kind: FnKind,
}

/// Whether a function is a constructor (DESIGN.md §5.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FnKind {
    /// Not a constructor: arrows, methods, accessors, async functions, and
    /// internal functions. No `prototype`.
    #[default]
    Plain,
    /// A generator function or method: not a constructor, but materializes a
    /// `prototype` inheriting `%GeneratorPrototype%` (no `constructor`).
    Generator,
    /// An async generator function or method: like [`Self::Generator`], its
    /// `prototype` inheriting `%AsyncGeneratorPrototype%`.
    AsyncGenerator,
    /// A `function` declaration or expression: materializes a `prototype`.
    Constructor,
    /// A class constructor: its `prototype` is defined by the class.
    Class,
    /// A derived class constructor (`class B extends P`): also `SELF_ALLOC`,
    /// so `new` leaves the allocation to `super(..)`.
    DerivedClass,
}

/// One basic block of a generator state machine: a run of
/// straight-line statements ending in a [`GenTerm`]. The block index IS a
/// `gen.state` value; the state machine's `br_table` dispatch enters a block by
/// its index and control flows between blocks by storing the next index into
/// `gen.state` (CFG flattening lets `if`/`while`/`for` cross a `yield`).
#[derive(Debug, Clone, PartialEq)]
pub struct GenSegment {
    /// The statements to run on entry to this block (including any prologue
    /// binding the previous `yield`'s sent value). None contain a `Yield`.
    pub stmts: Vec<IrStmt>,
    /// How the block ends.
    pub term: GenTerm,
    /// The block a throw anywhere in this block (its statements or its
    /// terminator) transfers to — the enclosing `try`'s catch entry, or its
    /// finally-on-throw entry — with the exception still pending. `None` lets the
    /// exception escape the state machine (completing the generator).
    pub handler: Option<u32>,
    /// Whether this block is a handler landing target: it is entered with an
    /// exception pending, which it clears on entry (the thrown value stays
    /// readable through [`IrNode::ExcValue`]).
    pub catches: bool,
}

/// The terminator of a [`GenSegment`].
#[derive(Debug, Clone, PartialEq)]
pub enum GenTerm {
    /// `yield value`: store `resume` into `gen.state`, then return `value` from
    /// the state machine (with `done` left `0`). The next `.next()` re-enters at
    /// block `resume`.
    Yield {
        /// The yielded value.
        value: IrNode,
        /// The block index to resume at on the next `.next()`.
        resume: u32,
        /// The block a `return(v)` resumption enters (the returned value
        /// readable through [`IrNode::ExcValue`]); `None` for an `await`,
        /// which is never resumed by `return()`.
        on_return: Option<u32>,
        /// The block a `throw(e)` resumption enters with the exception
        /// cleared (a `yield*` forwarding it to its delegate); `None` throws
        /// it at the suspend point instead.
        on_throw: Option<u32>,
        /// `value` is a `yield*` delegate's result object, which the resumer
        /// returns as the outer result as-is (the state machine sets
        /// [`crate::abi::GEN_DELEGATED_RESULT`]) instead of wrapping it.
        raw: bool,
    },
    /// A `return value` (or falling off the body end): set `gen.done = 1` and
    /// return `value` (`undefined` when `None`).
    Return(Option<IrNode>),
    /// Unconditional control transfer to block `target`: store `target` into
    /// `gen.state` and re-dispatch.
    Jump(u32),
    /// Conditional transfer: evaluate `cond`; go to block `then_block` when
    /// truthy, else `else_block`.
    Branch {
        /// The condition (truthy → `then_block`).
        cond: IrNode,
        /// The block entered when `cond` is truthy.
        then_block: u32,
        /// The block entered when `cond` is falsy.
        else_block: u32,
    },
}

/// A whole numeric program: a `main` entry function plus any user-defined
/// functions.
///
/// The `locals`/`stmts` fields describe the exported `main` entry function
/// (the top-level program statements). `functions` holds the user-defined
/// functions, whose wasm function indices start at `1` (index `0` is `main`),
/// matching their position in this vector.
#[derive(Debug, Clone, PartialEq)]
pub struct IrProgram {
    /// What `main` runs, which decides how the program ends.
    pub entry: EntryKind,
    /// The number of `f64` locals `main` needs (indices `0..locals`).
    pub locals: u32,
    /// `main`'s statements, in source order.
    pub stmts: Vec<IrStmt>,
    /// The user-defined functions (wasm indices `1..=functions.len()`).
    pub functions: Vec<IrFunction>,
    /// The number of module cells ([`IrNode::ModuleCell`] slots `0..module_cells`).
    pub module_cells: u32,
}

impl IrProgram {
    /// Apply `rewrite` to every expression of `main` and of every function,
    /// each after its sub-expressions.
    pub(crate) fn rewrite_nodes(&mut self, rewrite: &mut dyn FnMut(&mut IrNode)) {
        fn visit(node: &mut IrNode, rewrite: &mut dyn FnMut(&mut IrNode)) {
            for child in node.children_mut() {
                visit(child, rewrite);
            }
            rewrite(node);
        }
        let mut roots = Vec::new();
        for stmt in &mut self.stmts {
            stmt.nodes_mut_deep(&mut roots);
        }
        for function in &mut self.functions {
            for stmt in &mut function.body {
                stmt.nodes_mut_deep(&mut roots);
            }
            for segment in function.machine.iter_mut().flatten() {
                for stmt in &mut segment.stmts {
                    stmt.nodes_mut_deep(&mut roots);
                }
                match &mut segment.term {
                    GenTerm::Yield { value, .. }
                    | GenTerm::Branch { cond: value, .. }
                    | GenTerm::Return(Some(value)) => roots.push(value),
                    GenTerm::Return(None) | GenTerm::Jump(_) => {}
                }
            }
        }
        for root in roots {
            visit(root, rewrite);
        }
    }
}

/// The goal of the program `main` runs last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A script: an exception ends the program at once.
    Script,
    /// A module graph without a top-level `await`: after an exception the
    /// microtasks still run.
    Module,
    /// A module graph with a top-level `await`: `main` returns the promise of
    /// its evaluation.
    AsyncModule,
}

impl IrNode {
    /// An Error instance (DESIGN.md §7.7): a `TYPE_OBJECT` of class
    /// [`crate::abi::CLASS_ERROR`] whose `proto` is `kind`'s static prototype
    /// (`name` is inherited from it), with the non-enumerable own properties
    /// `message` (when one was given) and `stack` — the shape every builtin and
    /// engine-raised error shares.
    pub(crate) fn error_object(kind: ErrorKind, message: Option<IrNode>, stack: IrNode) -> Self {
        Self::error_with_proto(IrNode::ErrorProto(kind), message, stack)
    }

    /// The `SuppressedError` disposal records when a disposer throws after
    /// an earlier error (DESIGN.md §7.10.3): a `CLASS_ERROR` instance of
    /// `%SuppressedError.prototype%` (the intrinsic, never a `prototype`
    /// lookup) with own non-enumerable `error`, `suppressed` and `stack`
    /// (`"SuppressedError"`) and no `message`; no user code runs.
    pub(crate) fn suppressed_error(error: IrNode, suppressed: IrNode) -> Self {
        let name = ErrorKind::SuppressedError.name();
        Self::Object {
            entries: vec![
                (PropKey::Hidden("error".into()), error),
                (PropKey::Hidden("suppressed".into()), suppressed),
                (PropKey::Hidden("stack".into()), IrNode::Str(name.into())),
            ],
            proto: Some(Box::new(IrNode::ErrorProto(ErrorKind::SuppressedError))),
            class: crate::abi::CLASS_ERROR,
            reserve: 0,
        }
    }

    /// An Error instance like [`Self::error_object`] whose `proto` is the
    /// value of `proto` (a subclass prototype for `new.target`).
    fn error_with_proto(proto: IrNode, message: Option<IrNode>, stack: IrNode) -> Self {
        let message = message.map(|message| (PropKey::Hidden("message".into()), message));
        let stack = (PropKey::Hidden("stack".into()), stack);
        Self::Object {
            entries: message.into_iter().chain([stack]).collect(),
            proto: Some(Box::new(proto)),
            class: crate::abi::CLASS_ERROR,
            reserve: 0,
        }
    }

    /// The Error instance `<kind>(argument)` constructs with prototype `proto`
    /// (side-effect free, read in both branches): `argument` is evaluated
    /// once into local `arg`; unless it is `undefined` the instance gets an
    /// own `message` = `ToString(argument)` (kept in local `msg`) and `stack`
    /// = `"<name>: <message>"` (just `<name>` for an empty message).
    pub(crate) fn error_from_argument(
        kind: ErrorKind,
        proto: IrNode,
        argument: IrNode,
        arg: u32,
        msg: u32,
    ) -> Self {
        let name = kind.name();
        let text = IrNode::Assign {
            local: msg,
            value: Box::new(IrNode::ConvertCall {
                op: ConvertOp::ToString,
                arg: Box::new(IrNode::Local(arg)),
                radix: None,
            }),
        };
        let stack = IrNode::Ternary {
            cond: Box::new(IrNode::Binary {
                op: BinOp::Eq,
                lhs: Box::new(IrNode::Local(msg)),
                rhs: Box::new(IrNode::Str("".into())),
            }),
            then_branch: Box::new(IrNode::Str(name.into())),
            else_branch: Box::new(IrNode::Binary {
                op: BinOp::Add,
                lhs: Box::new(IrNode::Str(format!("{name}: ").into())),
                rhs: Box::new(IrNode::Local(msg)),
            }),
        };
        IrNode::Ternary {
            cond: Box::new(IrNode::Binary {
                op: BinOp::Eq,
                lhs: Box::new(IrNode::Assign {
                    local: arg,
                    value: Box::new(argument),
                }),
                rhs: Box::new(IrNode::Undefined),
            }),
            then_branch: Box::new(Self::error_with_proto(
                proto.clone(),
                None,
                IrNode::Str(name.into()),
            )),
            else_branch: Box::new(Self::error_with_proto(proto, Some(text), stack)),
        }
    }

    /// `InstallErrorCause` (DESIGN.md §7.7): the Error instance `error` is
    /// evaluated into local `obj` and, when `options` (side-effect free, read
    /// repeatedly) is an object with a `cause` property (own or inherited),
    /// gets an own non-enumerable `cause` = `options.cause` (defined through
    /// local `scratch`); yields the instance.
    pub(crate) fn install_error_cause(
        error: IrNode,
        options: IrNode,
        obj: u32,
        scratch: u32,
    ) -> Self {
        let cause = || IrNode::Str("cause".into());
        let has_cause = IrNode::Logical {
            op: LogicalOp::And,
            lhs: Box::new(IrNode::IsObject(Box::new(options.clone()))),
            rhs: Box::new(IrNode::ObjectHas {
                key: Box::new(cause()),
                obj: Box::new(options.clone()),
            }),
        };
        let define = IrNode::DefineProps {
            obj: Box::new(IrNode::Local(obj)),
            local: scratch,
            entries: vec![(
                PropKey::Hidden("cause".into()),
                IrNode::Index {
                    obj: Box::new(options),
                    index: Box::new(cause()),
                },
            )],
        };
        IrNode::Seq(vec![
            IrNode::Assign {
                local: obj,
                value: Box::new(error),
            },
            IrNode::Ternary {
                cond: Box::new(has_cause),
                then_branch: Box::new(define),
                else_branch: Box::new(IrNode::Local(obj)),
            },
        ])
    }

    /// Whether `f` holds for any DIRECT child expression. Exhaustive over every
    /// variant (no wildcard), so a new variant must classify its children before
    /// the tree walkers built on this compile.
    #[allow(clippy::too_many_lines)]
    pub fn any_child(&self, mut f: impl FnMut(&IrNode) -> bool) -> bool {
        match self {
            IrNode::Num(_)
            | IrNode::Str(_)
            | IrNode::BigInt { .. }
            | IrNode::Bool(_)
            | IrNode::Null
            | IrNode::Undefined
            | IrNode::ArrayHole
            | IrNode::Local(_)
            | IrNode::EnvLoad(_)
            | IrNode::ModuleCell(_)
            | IrNode::RegExp { .. }
            | IrNode::SentValue
            | IrNode::ExcValue
            | IrNode::ThisGlobal
            | IrNode::NewTargetGlobal
            | IrNode::FunctionRealm(_)
            | IrNode::IsConstructCall(_)
            | IrNode::ArgCount(_)
            | IrNode::Hole
            | IrNode::SpreadArgsGlobal
            | IrNode::ArrayPop { .. }
            | IrNode::IncDec { .. }
            | IrNode::MapNew { .. }
            | IrNode::DeclFunc(_)
            | IrNode::ErrorProto(_)
            | IrNode::Intrinsic(_)
            | IrNode::IteratorSymbol
            | IrNode::ArrayValues
            | IrNode::GlobalGet { .. }
            | IrNode::DateNow
            | IrNode::DateField { .. }
            | IrNode::PrivateName(_)
            | IrNode::PrivateThrow { .. } => false,
            IrNode::Assign { value: inner, .. }
            | IrNode::EnvStore { value: inner, .. }
            | IrNode::GlobalSet { value: inner, .. }
            | IrNode::CellNew(inner)
            | IrNode::CellGet(inner)
            | IrNode::SuperBase(inner)
            | IrNode::IsHole(inner)
            | IrNode::IsObject(inner)
            | IrNode::IsArray(inner)
            | IrNode::Freeze(inner)
            | IrNode::ToObject(inner)
            | IrNode::ToPropertyKey(inner)
            | IrNode::SetFunctionName { func: inner, .. }
            | IrNode::ClassHeritage { value: inner, .. }
            | IrNode::Yield(inner)
            | IrNode::YieldDelegate {
                iterable: inner, ..
            }
            | IrNode::IteratorResultCheck(inner)
            | IrNode::AwaitMark(inner)
            | IrNode::TypeOf(inner)
            | IrNode::StrLen(inner)
            | IrNode::NullishCheck { value: inner, .. }
            | IrNode::ArrayPush { value: inner, .. }
            | IrNode::Not(inner)
            | IrNode::Negate(inner)
            | IrNode::BitNot(inner)
            | IrNode::NumericStep { arg: inner, .. }
            | IrNode::Throw(inner)
            | IrNode::ObjectBuiltin { arg: inner, .. }
            | IrNode::JsonStringify { arg: inner }
            | IrNode::JsonParse { arg: inner }
            | IrNode::PromiseResolve(inner)
            | IrNode::PromiseReject(inner)
            | IrNode::PromiseCtor {
                executor: inner, ..
            }
            | IrNode::AsyncSpawn(inner)
            | IrNode::SizeRead { obj: inner, .. }
            | IrNode::ProtoMethod { recv: inner, .. }
            | IrNode::ConsoleLogSpread { args: inner }
            | IrNode::MathSpread { args: inner, .. }
            | IrNode::PrivEnvLoad { env: inner, .. }
            | IrNode::DisposeMethod { value: inner, .. } => f(inner),
            IrNode::InstanceOf { value, kind } => {
                f(value)
                    || match kind {
                        InstanceOfKind::Proto(rhs) | InstanceOfKind::Ctor(rhs) => f(rhs),
                        InstanceOfKind::Array
                        | InstanceOfKind::Function
                        | InstanceOfKind::Date
                        | InstanceOfKind::Object => false,
                    }
            }
            IrNode::Binary { lhs: a, rhs: b, .. }
            | IrNode::Logical { lhs: a, rhs: b, .. }
            | IrNode::CellSet { cell: a, value: b }
            | IrNode::GenResume { handle: a, sent: b }
            | IrNode::Index { obj: a, index: b }
            | IrNode::MakeAccessor {
                getter: a,
                setter: b,
            }
            | IrNode::ObjectHas { key: a, obj: b }
            | IrNode::ObjectDelete { obj: a, key: b }
            | IrNode::PromiseFinally {
                promise: a,
                on_finally: b,
            } => f(a) || f(b),
            IrNode::IndexOpSet {
                obj, index, rhs, ..
            } => f(obj) || f(index) || f(rhs),
            IrNode::IndexSet { obj, index, value } => f(obj) || f(index) || f(value),
            IrNode::SuperGet { this, key, home } => f(this) || f(key) || f(home),
            IrNode::SuperSet {
                this,
                key,
                home,
                value,
            } => f(this) || f(key) || f(home) || f(value),
            IrNode::CopyDataProperties {
                target,
                source,
                exclude,
            } => f(target) || f(source) || f(exclude),
            IrNode::Ternary {
                cond,
                then_branch,
                else_branch,
            } => f(cond) || f(then_branch) || f(else_branch),
            IrNode::PromiseThen {
                promise,
                on_fulfilled,
                on_rejected,
            } => f(promise) || f(on_fulfilled) || f(on_rejected),
            IrNode::ArrayHof {
                array,
                callback,
                init,
                this_arg,
                ..
            } => {
                f(array)
                    || f(callback)
                    || init.as_deref().is_some_and(&mut f)
                    || this_arg.as_deref().is_some_and(f)
            }
            IrNode::ConvertCall { arg, radix, .. } => f(arg) || radix.as_deref().is_some_and(f),
            IrNode::DateNew { arg } | IrNode::GlobalDeclare { value: arg, .. } => {
                arg.as_deref().is_some_and(f)
            }
            IrNode::Call { args, .. }
            | IrNode::FuncValue { captures: args, .. }
            | IrNode::MakeGenerator { slots: args, .. }
            | IrNode::Array(args)
            | IrNode::Seq(args)
            | IrNode::ConsoleLog { args }
            | IrNode::CollectionOp { args, .. }
            | IrNode::MathCall { args, .. } => args.iter().any(f),
            IrNode::Block { stmts, value } => {
                stmts.iter().any(|stmt| stmt.any_node_deep(&mut f)) || f(value)
            }
            IrNode::CallIndirect {
                callee: recv, args, ..
            }
            | IrNode::MethodCall { recv, args, .. }
            | IrNode::ThisCall {
                callee: recv, args, ..
            } => f(recv) || args.iter().any(f),
            IrNode::MethodCallUser { obj, key, args, .. } => f(obj) || f(key) || args.iter().any(f),
            IrNode::NamespaceGuard {
                obj,
                args,
                fast,
                slow,
                ..
            } => f(obj) || args.iter().any(&mut f) || f(fast) || f(slow),
            IrNode::ProtoGuard {
                recv,
                args,
                fast,
                callee,
                ..
            } => {
                f(recv)
                    || args.iter().any(&mut f)
                    || fast.iter().any(|(_, node)| f(node))
                    || callee.as_deref().is_some_and(f)
            }
            IrNode::Construct {
                callee,
                args,
                spread,
                new_target,
                ..
            } => {
                f(callee)
                    || args.iter().any(&mut f)
                    || spread.as_deref().is_some_and(&mut f)
                    || new_target.as_deref().is_some_and(f)
            }
            IrNode::SetProto { obj, proto } => f(obj) || f(proto),
            IrNode::Namespace { table, keys } => f(table) || f(keys),
            IrNode::PrivEnvStore { env, value, .. } => f(env) || f(value),
            IrNode::PrivateGet { obj, key, .. } => f(obj) || f(key),
            IrNode::PrivateBrand {
                obj, value, brand, ..
            } => f(obj) || value.as_deref().is_some_and(&mut f) || f(brand),
            IrNode::PrivateIn { obj, brand, .. } => f(obj) || f(brand),
            IrNode::PrivateAdd {
                obj, key, value, ..
            }
            | IrNode::PrivateSet {
                obj, key, value, ..
            } => f(obj) || f(key) || f(value),
            IrNode::Object { entries, proto, .. } => {
                proto.as_deref().is_some_and(&mut f) || entries.iter().any(|(key, value)| {
                    matches!(key, PropKey::Computed(key) | PropKey::HiddenComputed(key) if f(key))
                        || f(value)
                })
            }
            IrNode::DefineProps { obj, entries, .. } => {
                f(obj) || entries.iter().any(|(key, value)| {
                    matches!(key, PropKey::Computed(key) | PropKey::HiddenComputed(key) if f(key))
                        || f(value)
                })
            }
            IrNode::GetIterator { value, rec, .. }
            | IrNode::OpenIterator { value, rec, .. }
            | IrNode::AsyncIteratorComplete { rec, result: value } => {
                f(value) || rec.places().into_iter().any(&mut f)
            }
            IrNode::IteratorStep(rec)
            | IrNode::IteratorValue(rec)
            | IrNode::IteratorClose { rec, .. }
            | IrNode::AsyncIteratorNext(rec)
            | IrNode::AsyncIteratorReturn { rec, .. } => rec.places().into_iter().any(&mut f),
            IrNode::ArraySpread(elems) => elems.iter().any(|elem| match elem {
                SpreadElem::Item(value) | SpreadElem::Spread(value) | SpreadElem::List(value) => {
                    f(value)
                }
            }),
            IrNode::CallSpread { target, args } => {
                matches!(target, SpreadCallee::Indirect(callee, _) | SpreadCallee::Method { callee, .. } if f(callee))
                    || f(args)
            }
        }
    }

    /// Mutable references to every DIRECT child expression, in JS evaluation
    /// order (the order [`Self::any_child`] visits them). Exhaustive over every
    /// variant, like [`Self::any_child`].
    #[allow(clippy::too_many_lines)]
    pub fn children_mut(&mut self) -> Vec<&mut IrNode> {
        match self {
            IrNode::Num(_)
            | IrNode::Str(_)
            | IrNode::BigInt { .. }
            | IrNode::Bool(_)
            | IrNode::Null
            | IrNode::Undefined
            | IrNode::ArrayHole
            | IrNode::Local(_)
            | IrNode::EnvLoad(_)
            | IrNode::ModuleCell(_)
            | IrNode::RegExp { .. }
            | IrNode::SentValue
            | IrNode::ExcValue
            | IrNode::ThisGlobal
            | IrNode::NewTargetGlobal
            | IrNode::FunctionRealm(_)
            | IrNode::IsConstructCall(_)
            | IrNode::ArgCount(_)
            | IrNode::Hole
            | IrNode::SpreadArgsGlobal
            | IrNode::ArrayPop { .. }
            | IrNode::IncDec { .. }
            | IrNode::MapNew { .. }
            | IrNode::DeclFunc(_)
            | IrNode::ErrorProto(_)
            | IrNode::Intrinsic(_)
            | IrNode::IteratorSymbol
            | IrNode::ArrayValues
            | IrNode::GlobalGet { .. }
            | IrNode::DateNow
            | IrNode::DateField { .. }
            | IrNode::PrivateName(_)
            | IrNode::PrivateThrow { .. } => Vec::new(),
            IrNode::Assign { value: inner, .. }
            | IrNode::EnvStore { value: inner, .. }
            | IrNode::GlobalSet { value: inner, .. }
            | IrNode::CellNew(inner)
            | IrNode::CellGet(inner)
            | IrNode::SuperBase(inner)
            | IrNode::IsHole(inner)
            | IrNode::IsObject(inner)
            | IrNode::IsArray(inner)
            | IrNode::Freeze(inner)
            | IrNode::ToObject(inner)
            | IrNode::ToPropertyKey(inner)
            | IrNode::SetFunctionName { func: inner, .. }
            | IrNode::ClassHeritage { value: inner, .. }
            | IrNode::Yield(inner)
            | IrNode::YieldDelegate {
                iterable: inner, ..
            }
            | IrNode::IteratorResultCheck(inner)
            | IrNode::AwaitMark(inner)
            | IrNode::TypeOf(inner)
            | IrNode::StrLen(inner)
            | IrNode::NullishCheck { value: inner, .. }
            | IrNode::ArrayPush { value: inner, .. }
            | IrNode::Not(inner)
            | IrNode::Negate(inner)
            | IrNode::BitNot(inner)
            | IrNode::NumericStep { arg: inner, .. }
            | IrNode::Throw(inner)
            | IrNode::ObjectBuiltin { arg: inner, .. }
            | IrNode::JsonStringify { arg: inner }
            | IrNode::JsonParse { arg: inner }
            | IrNode::PromiseResolve(inner)
            | IrNode::PromiseReject(inner)
            | IrNode::PromiseCtor {
                executor: inner, ..
            }
            | IrNode::AsyncSpawn(inner)
            | IrNode::SizeRead { obj: inner, .. }
            | IrNode::ProtoMethod { recv: inner, .. }
            | IrNode::ConsoleLogSpread { args: inner }
            | IrNode::MathSpread { args: inner, .. }
            | IrNode::PrivEnvLoad { env: inner, .. }
            | IrNode::DisposeMethod { value: inner, .. } => vec![&mut **inner],
            IrNode::InstanceOf { value, kind } => match kind {
                InstanceOfKind::Proto(rhs) | InstanceOfKind::Ctor(rhs) => {
                    vec![&mut **value, &mut **rhs]
                }
                InstanceOfKind::Array
                | InstanceOfKind::Function
                | InstanceOfKind::Date
                | InstanceOfKind::Object => vec![&mut **value],
            },
            IrNode::Binary { lhs: a, rhs: b, .. }
            | IrNode::Logical { lhs: a, rhs: b, .. }
            | IrNode::CellSet { cell: a, value: b }
            | IrNode::GenResume { handle: a, sent: b }
            | IrNode::Index { obj: a, index: b }
            | IrNode::MakeAccessor {
                getter: a,
                setter: b,
            }
            | IrNode::ObjectHas { key: a, obj: b }
            | IrNode::ObjectDelete { obj: a, key: b }
            | IrNode::PromiseFinally {
                promise: a,
                on_finally: b,
            } => vec![&mut **a, &mut **b],
            IrNode::IndexOpSet {
                obj, index, rhs, ..
            } => vec![&mut **obj, &mut **index, &mut **rhs],
            IrNode::IndexSet { obj, index, value } => vec![&mut **obj, &mut **index, &mut **value],
            IrNode::SuperGet { this, key, home } => vec![&mut **this, &mut **key, &mut **home],
            IrNode::SuperSet {
                this,
                key,
                home,
                value,
            } => vec![&mut **this, &mut **key, &mut **home, &mut **value],
            IrNode::CopyDataProperties {
                target,
                source,
                exclude,
            } => vec![&mut **target, &mut **source, &mut **exclude],
            IrNode::Ternary {
                cond,
                then_branch,
                else_branch,
            } => vec![&mut **cond, &mut **then_branch, &mut **else_branch],
            IrNode::PromiseThen {
                promise,
                on_fulfilled,
                on_rejected,
            } => vec![&mut **promise, &mut **on_fulfilled, &mut **on_rejected],
            IrNode::ArrayHof {
                array,
                callback,
                init,
                this_arg,
                ..
            } => [&mut **array, &mut **callback]
                .into_iter()
                .chain(init.as_deref_mut())
                .chain(this_arg.as_deref_mut())
                .collect(),
            IrNode::ConvertCall { arg, radix, .. } => {
                let mut out = vec![&mut **arg];
                out.extend(radix.as_deref_mut());
                out
            }
            IrNode::DateNew { arg } | IrNode::GlobalDeclare { value: arg, .. } => {
                arg.as_deref_mut().into_iter().collect()
            }
            IrNode::Call { args, .. }
            | IrNode::FuncValue { captures: args, .. }
            | IrNode::MakeGenerator { slots: args, .. }
            | IrNode::Array(args)
            | IrNode::Seq(args)
            | IrNode::ConsoleLog { args }
            | IrNode::CollectionOp { args, .. }
            | IrNode::MathCall { args, .. } => args.iter_mut().collect(),
            IrNode::Block { stmts, value } => {
                let mut out = Vec::new();
                for stmt in stmts {
                    stmt.nodes_mut_deep(&mut out);
                }
                out.push(&mut **value);
                out
            }
            IrNode::CallIndirect {
                callee: recv, args, ..
            }
            | IrNode::MethodCall { recv, args, .. }
            | IrNode::ThisCall {
                callee: recv, args, ..
            } => std::iter::once(&mut **recv)
                .chain(args.iter_mut())
                .collect(),
            IrNode::MethodCallUser { obj, key, args, .. } => [&mut **obj, &mut **key]
                .into_iter()
                .chain(args.iter_mut())
                .collect(),
            IrNode::NamespaceGuard {
                obj,
                args,
                fast,
                slow,
                ..
            } => std::iter::once(&mut **obj)
                .chain(args.iter_mut())
                .chain([&mut **fast, &mut **slow])
                .collect(),
            IrNode::ProtoGuard {
                recv,
                args,
                fast,
                callee,
                ..
            } => std::iter::once(&mut **recv)
                .chain(args.iter_mut())
                .chain(fast.iter_mut().map(|(_, node)| node))
                .chain(callee.as_deref_mut())
                .collect(),
            IrNode::Construct {
                callee,
                args,
                spread,
                new_target,
                ..
            } => std::iter::once(&mut **callee)
                .chain(args.iter_mut())
                .chain(spread.as_deref_mut())
                .chain(new_target.as_deref_mut())
                .collect(),
            IrNode::SetProto { obj, proto } => vec![&mut **obj, &mut **proto],
            IrNode::Namespace { table, keys } => vec![&mut **table, &mut **keys],
            IrNode::PrivEnvStore { env, value, .. } => vec![&mut **env, &mut **value],
            IrNode::PrivateGet { obj, key, .. } => vec![&mut **obj, &mut **key],
            IrNode::PrivateBrand {
                obj, value, brand, ..
            } => std::iter::once(&mut **obj)
                .chain(value.as_deref_mut())
                .chain(std::iter::once(&mut **brand))
                .collect(),
            IrNode::PrivateIn { obj, brand, .. } => vec![&mut **obj, &mut **brand],
            IrNode::PrivateAdd {
                obj, key, value, ..
            }
            | IrNode::PrivateSet {
                obj, key, value, ..
            } => {
                vec![&mut **obj, &mut **key, &mut **value]
            }
            IrNode::Object { entries, proto, .. } => {
                let mut out: Vec<&mut IrNode> = proto.as_deref_mut().into_iter().collect();
                for (key, value) in entries {
                    if let PropKey::Computed(key) | PropKey::HiddenComputed(key) = key {
                        out.push(key);
                    }
                    out.push(value);
                }
                out
            }
            IrNode::DefineProps { obj, entries, .. } => {
                let mut out: Vec<&mut IrNode> = vec![&mut **obj];
                for (key, value) in entries {
                    if let PropKey::Computed(key) | PropKey::HiddenComputed(key) = key {
                        out.push(key);
                    }
                    out.push(value);
                }
                out
            }
            IrNode::GetIterator { value, rec, .. }
            | IrNode::OpenIterator { value, rec, .. }
            | IrNode::AsyncIteratorComplete { rec, result: value } => {
                let mut out: Vec<&mut IrNode> = vec![&mut **value];
                out.extend(rec.places_mut());
                out
            }
            IrNode::IteratorStep(rec)
            | IrNode::IteratorValue(rec)
            | IrNode::IteratorClose { rec, .. }
            | IrNode::AsyncIteratorNext(rec)
            | IrNode::AsyncIteratorReturn { rec, .. } => rec.places_mut().into_iter().collect(),
            IrNode::ArraySpread(elems) => elems
                .iter_mut()
                .map(|elem| match elem {
                    SpreadElem::Item(value)
                    | SpreadElem::Spread(value)
                    | SpreadElem::List(value) => value,
                })
                .collect(),
            IrNode::CallSpread { target, args } => {
                let mut out = Vec::new();
                if let SpreadCallee::Indirect(callee, _) | SpreadCallee::Method { callee, .. } =
                    target
                {
                    out.push(&mut **callee);
                }
                out.push(&mut **args);
                out
            }
        }
    }
}

impl IrStmt {
    /// Whether `f` holds for any DIRECT child expression (not descending into
    /// nested statements). Exhaustive over every variant, like
    /// [`IrNode::any_child`].
    pub fn any_node(&self, mut f: impl FnMut(&IrNode) -> bool) -> bool {
        match self {
            IrStmt::Decl { init: node, .. }
            | IrStmt::Expr(node)
            | IrStmt::If { cond: node, .. }
            | IrStmt::While { cond: node, .. } => f(node),
            IrStmt::Return(value) => value.as_ref().is_some_and(f),
            IrStmt::Switch { disc, cases, .. } => {
                f(disc)
                    || cases
                        .iter()
                        .any(|case| case.test.as_ref().is_some_and(&mut f))
            }
            IrStmt::Break(_)
            | IrStmt::Continue(_)
            | IrStmt::Try { .. }
            | IrStmt::Labeled { .. } => false,
        }
    }

    /// Whether `f` holds for any expression of this statement or of a nested
    /// statement, at any depth (an [`IrNode::Block`]'s children).
    fn any_node_deep(&self, f: &mut dyn FnMut(&IrNode) -> bool) -> bool {
        self.any_node(&mut *f) || self.any_stmt(|inner| inner.any_node_deep(&mut *f))
    }

    /// Mutable references to every expression of this statement and of its
    /// nested statements, in [`Self::any_node_deep`] order.
    fn nodes_mut_deep<'a>(&'a mut self, out: &mut Vec<&'a mut IrNode>) {
        let nested: Vec<&'a mut Vec<IrStmt>> = match self {
            IrStmt::Decl { init: node, .. } | IrStmt::Expr(node) => {
                out.push(node);
                Vec::new()
            }
            IrStmt::Return(value) => {
                out.extend(value.as_mut());
                Vec::new()
            }
            IrStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                out.push(cond);
                vec![then_body, else_body]
            }
            IrStmt::While {
                cond, body, update, ..
            } => {
                out.push(cond);
                vec![body, update]
            }
            IrStmt::Switch { disc, cases, .. } => {
                out.push(disc);
                let mut bodies = Vec::new();
                for case in cases {
                    out.extend(case.test.as_mut());
                    bodies.push(&mut case.body);
                }
                bodies
            }
            IrStmt::Break(_) | IrStmt::Continue(_) => Vec::new(),
            IrStmt::Labeled { body, .. } => vec![body],
            IrStmt::Try {
                body,
                catch_body,
                finally_body,
            } => std::iter::once(body)
                .chain(catch_body.as_mut())
                .chain(finally_body.as_mut())
                .collect(),
        };
        for stmts in nested {
            for stmt in stmts {
                stmt.nodes_mut_deep(out);
            }
        }
    }

    /// Whether `f` holds for any DIRECT child statement (one nesting level).
    /// Exhaustive over every variant, like [`IrNode::any_child`].
    pub fn any_stmt(&self, f: impl FnMut(&IrStmt) -> bool) -> bool {
        match self {
            IrStmt::Decl { .. }
            | IrStmt::Expr(_)
            | IrStmt::Return(_)
            | IrStmt::Break(_)
            | IrStmt::Continue(_) => false,
            IrStmt::If {
                then_body: a,
                else_body: b,
                ..
            }
            | IrStmt::While {
                body: a, update: b, ..
            } => a.iter().chain(b).any(f),
            IrStmt::Switch { cases, .. } => cases.iter().flat_map(|case| &case.body).any(f),
            IrStmt::Labeled { body, .. } => body.iter().any(f),
            IrStmt::Try {
                body,
                catch_body,
                finally_body,
            } => body
                .iter()
                .chain(catch_body.iter().flatten())
                .chain(finally_body.iter().flatten())
                .any(f),
        }
    }
}

#[cfg(test)]
mod tests;
