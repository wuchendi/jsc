//! Builtin function bodies (DESIGN.md §6.4): one wasm function per
//! [`Builtin`], with the uniform function ABI `(a0..a_{K-1}, env, argc) -> i64`
//! so a builtin is called through the funcref table exactly like a user
//! function. `this` is read from `__this` on entry, the arguments from the
//! positional slots (a slot past the call's argument count holds `undefined`),
//! and a throw leaves the exception pending and returns, like any callee.
//!
//! Only the constructor bodies ([`ctor`]) and the bound-function trampoline
//! ([`Builtin::BoundCall`]) see the construct marker in `argc`.

#[allow(clippy::wildcard_imports)]
use super::*;

/// Emit each listed instruction in order: `wasm!(function; LocalGet(0), ..)`.
macro_rules! wasm {
    ($function:expr; $($op:expr),* $(,)?) => {{
        #[allow(unused_imports)]
        use Instruction::*;
        $( $function.instruction(&$op); )*
    }};
}

mod array;
mod array_buffer;
mod async_iter;
mod base64;
mod bigint;
mod ctor;
mod data_view;
mod date;
mod date_parse;
mod disposal;
mod error;
mod function;
mod generator;
mod global;
mod iter;
mod iterator;
mod iterator_chunks;
mod iterator_zip;
mod json;
mod map_set;
mod namespace;
mod number;
mod object;
mod object_static;
mod promise;
mod proxy;
mod reflect;
mod regexp;
mod regexp_symbols;
mod set_methods;
mod string;
mod symbol;
mod typed_array;
mod typed_array_methods;
mod uri;
mod weak;

use crate::emit::realm::{ArrayCopyOp, DateBodyOp, DateSetOp, TypedArrayOp};
pub(super) use crate::emit::realm::{NameGate, NameGates};
pub(super) use array::{CallArg, call_spilling, emit_array_search};
pub(super) use async_iter::{
    emit_async_iterator_complete, emit_async_iterator_next, emit_async_iterator_return,
    emit_iterator_result_check, emit_open_async_iterator,
};
pub(super) use disposal::{emit_dispose_method, strings as disposal_strings};
pub(super) use iter::{
    CloseMode, ST_ARRAY, ST_GEN, ST_STRING, emit_get_iterator, emit_iter_classify,
    emit_iterator_close, emit_iterator_step, emit_iterator_value, emit_open_iterator,
};
pub(super) use json::{emit_json_indent, emit_json_rep, emit_json_revive};
pub(super) use namespace::fragment;
use number::NumberFormat;
pub(super) use object::TAG_REGEXP;
pub(super) use object_static::emit_with_array_length;
pub(super) use promise::emit_promise_self_error;
pub(super) use regexp::{
    emit_rx_alloc, emit_rx_escape, emit_rx_exec, emit_rx_exec_generic, emit_rx_init,
    emit_rx_literal, strings as regexp_strings,
};
pub(super) use regexp_symbols::RENDER_HEAD as RX_ITER_RENDER_HEAD;
pub(super) use string::{MAX_STRING_LENGTH, emit_is_whitespace, inline_str_cmp};

/// Argument `i` (an i32 local) into i64 `out`: element `i` of the spread
/// argument array captured (as the `__spread_args` jsval) in i64 `spread`
/// when the call passed more than `K` arguments, else slot `i` (`undefined`
/// past the slots); a spread hole reads `undefined`.
fn arg_at(function: &mut FnBuilder<'_>, frame: Frame, i: u32, spread: u32, out: u32) {
    let k = frame.k;
    wasm!(function;
        LocalGet(frame.argc()), F64ReinterpretI64, I32TruncSatF64U,
        I32Const(k.cast_signed()), I32GtU,
        If(BlockType::Result(ValType::I64)),
        LocalGet(spread), I32WrapI64,
    );
    emit_array_elems(function);
    wasm!(function; LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(elem_slot(0)), Else);
    for j in 0..k {
        wasm!(function;
            LocalGet(i), I32Const(j.cast_signed()), I32Eq,
            If(BlockType::Result(ValType::I64)), LocalGet(j), Else,
        );
    }
    wasm!(function; I64Const(UNDEFINED_BITS));
    for _ in 0..k {
        wasm!(function; End);
    }
    wasm!(function; End, LocalSet(out));
    emit_elem_read(function, out);
    wasm!(function; LocalSet(out));
}

/// The IR fragments the hand-written bodies emit with `K = k`, for the
/// static-string scan; the binary-data ones only when `binary` (otherwise
/// their bodies are stubs, [`gated_off`]).
pub(super) fn fragments(k: u32, binary: bool, gates: NameGates) -> Vec<IrNode> {
    let mut nodes = array::fragments(k);
    nodes.extend(function::fragments(k));
    nodes.extend(map_set::fragments(k));
    if gates.open(NameGate::SetMethods) {
        nodes.extend(set_methods::fragments());
    }
    nodes.extend(promise::fragments(k));
    nodes.extend(generator::fragments(k));
    nodes.extend(generator::async_fragments(k));
    nodes.extend(date::fragments(k));
    nodes.extend(json::fragments());
    nodes.extend(iter::fragments(k));
    nodes.extend(async_iter::fragments(k));
    nodes.extend(iterator::fragments());
    nodes.extend(iterator_chunks::fragments(gates));
    if binary {
        nodes.extend(array_buffer::fragments(k));
        nodes.extend(typed_array::fragments(k));
    }
    nodes
}

/// The locals of a builtin body: the `K` argument slots, `env` and `argc`
/// (the parameters), four i64 and four i32 temps, then the scratch layout
/// [`emit_function`] declares, so IR fragments (the thrown errors) can be
/// emitted with [`emit_node`].
#[derive(Clone, Copy)]
struct Frame {
    /// The uniform ABI's positional arity `K`.
    k: u32,
    /// The rooted local holding the [`Self::snapshot`] of `$__spread_args`,
    /// which [`Self::arg`] then reads instead of the global.
    spread: Option<u32>,
}

impl Frame {
    /// The frame of a body under the arity `K = k`, reading arguments past
    /// the slots from `$__spread_args` itself.
    const fn new(k: u32) -> Self {
        Self { k, spread: None }
    }

    /// The frame of a body that reads arguments `0..reads`, some of them
    /// after user code may run (a coercion, a getter, a callback): when one
    /// is past the `K` slots, `$__spread_args` is captured now into a fresh
    /// rooted local that [`Self::arg`] (and [`Self::body`]) read, since a
    /// nested spread call in that user code publishes another array.
    fn snapshot(self, function: &mut FnBuilder<'_>, reads: u32) -> Self {
        if reads <= self.k {
            return self;
        }
        let spread = function.local(LocalClass::Jsval);
        wasm!(function; GlobalGet(SPREAD_ARGS_GLOBAL), LocalSet(spread));
        Self {
            spread: Some(spread),
            ..self
        }
    }

    /// The IR argument reader over this frame's arity and spread source.
    fn body(self) -> ctor::Body {
        ctor::Body::with_spread(self.k, self.spread)
    }

    /// Start a builtin body under the program's arity `K`: its function
    /// builder and frame, with the unwind state reset.
    fn begin<'a>(helpers: Helpers<'_>, leaves: &'a LeafSet) -> (FnBuilder<'a>, Self) {
        helpers.unwind.borrow_mut().reset();
        let frame = Self::new(helpers.max_args);
        (Self::builder(frame.k, leaves), frame)
    }

    /// The builder with a frame's locals (DESIGN.md §5.7 spill-set table):
    /// every `i64` is a jsval except the raw Date scratch; an `i32` is rooted
    /// only as a [`Self::base`] (or a scratch base slot), `f64`s never.
    fn builder(k: u32, leaves: &LeafSet) -> FnBuilder<'_> {
        use LocalClass::{Base, Jsval, Raw};
        let int = Raw(ValType::I32);
        let float = Raw(ValType::F64);
        let mut b = FnBuilder::new(leaves);
        for _ in 0..=k {
            b.param(Jsval); // a0..a_{K-1}, env
        }
        b.param(Raw(ValType::I64)); // argc
        b.locals(4, Jsval); // i64(0..4)
        b.locals(4, int); // i32(0..4)
        declare_error_scratch(&mut b);
        b.locals(4, Raw(ValType::I64)); // +26..+29 (Date arithmetic)
        b.locals(1, int); // +30 (KIND_TMP)
        b.locals(2, Raw(ValType::I64)); // +31, +32 (NUM_A, NUM_B)
        b.locals(2, Jsval); // x64(0..2)
        b.locals(2, int); // x32(0..2)
        b.locals(1, float); // f64(0)
        b.locals(1, Jsval); // +38, the `arg` temp
        b.locals(6, Jsval); // y64(0..6)
        b.locals(4, int); // y32(0..4)
        b.locals(2, float); // yf64(0..2)
        b.locals(6, float); // zf64(0..6)
        b.locals(4, Jsval); // z64(0..4)
        b.locals(Self::BASES, Base); // base(0..BASES)
        b.locals(8, int); // w32(0..8)
        b
    }

    /// Push argument `i`: slot `i`, or past the `K` slots the element of the
    /// spread argument array a call with more than `K` arguments published
    /// (`undefined` past the argument count, or for a spread hole), read
    /// from the [`Self::snapshot`] when there is one. The argument count is
    /// decoded from the construct marker `argc = -(n + 1)` of a `new` call
    /// (as `IrNode::ArgCount` does): `n > i` is `argc > i` for a call and
    /// `argc < -(i + 1)` for a construct.
    fn arg(self, function: &mut FnBuilder<'_>, i: u32) {
        if i < self.k {
            wasm!(function; LocalGet(i));
            return;
        }
        let tmp = self.scratch() + 38;
        wasm!(function;
            LocalGet(self.argc()), F64ReinterpretI64, F64Const(Ieee64::from(f64::from(i))), F64Gt,
            LocalGet(self.argc()), F64ReinterpretI64,
            F64Const(Ieee64::from(-f64::from(i) - 1.0)), F64Lt,
            I32Or,
            If(BlockType::Result(ValType::I64)),
        );
        if let Some(spread) = self.spread {
            wasm!(function; LocalGet(spread));
        } else {
            wasm!(function; GlobalGet(SPREAD_ARGS_GLOBAL));
        }
        wasm!(function; I32WrapI64);
        emit_array_elems(function);
        wasm!(function; I64Load(elem_slot(u64::from(i))), LocalSet(tmp));
        emit_elem_read(function, tmp);
        wasm!(function; Else, I64Const(UNDEFINED_BITS), End);
    }

    /// The `argc` parameter (a number jsval).
    fn argc(self) -> u32 {
        self.k + 1
    }

    /// i64 temp `n` (`0..4`).
    fn i64(self, n: u32) -> u32 {
        self.k + 2 + n
    }

    /// i32 temp `n` (`0..4`).
    fn i32(self, n: u32) -> u32 {
        self.k + 6 + n
    }

    /// The first scratch local of the [`emit_function`] layout.
    fn scratch(self) -> u32 {
        self.k + 10
    }

    /// Extra i64 temp `n` (`0..2`), past the scratch layout.
    fn x64(self, n: u32) -> u32 {
        self.scratch() + 33 + n
    }

    /// Extra i32 temp `n` (`0..2`), past the scratch layout.
    fn x32(self, n: u32) -> u32 {
        self.scratch() + 35 + n
    }

    /// The f64 temp `n` (`0`), past the scratch layout.
    fn f64(self, n: u32) -> u32 {
        self.scratch() + 37 + n
    }

    /// Further i64 temp `n` (`0..6`), past the [`Self::arg`] temp.
    fn y64(self, n: u32) -> u32 {
        self.scratch() + 39 + n
    }

    /// Further i32 temp `n` (`0..4`).
    fn y32(self, n: u32) -> u32 {
        self.scratch() + 45 + n
    }

    /// Further f64 temp `n` (`0..2`).
    fn yf64(self, n: u32) -> u32 {
        self.scratch() + 49 + n
    }

    /// Further f64 temp `n` (`0..6`).
    fn zf64(self, n: u32) -> u32 {
        self.scratch() + 51 + n
    }

    /// Further i64 temp `n` (`0..4`): an iterator record's places.
    fn z64(self, n: u32) -> u32 {
        self.scratch() + 57 + n
    }

    /// The rooted `i32` locals: a block base or property key held across a
    /// safepoint lives here (`0` is fine, a non-reference integer is not).
    const BASES: u32 = 12;

    /// Rooted `i32` local `n` (`0..BASES`).
    fn base(self, n: u32) -> u32 {
        self.scratch() + 61 + n
    }

    /// Further raw `i32` temp `n` (`0..8`), past the rooted bases.
    fn w32(self, n: u32) -> u32 {
        self.scratch() + 61 + Self::BASES + n
    }
}

/// Declare the scratch layout `+0..+25` of [`emit_node`], which a helper
/// raising a `TypeError` also carries: `+3`, `+7`, `+8`, `+11`, `+12` and
/// `+21` are block bases, `+9` and `+10` integers, `+24` and `+25` raw Date
/// bits (DESIGN.md §5.7 spill-set table).
fn declare_error_scratch(b: &mut FnBuilder<'_>) {
    use LocalClass::{Base, Jsval, Raw};
    b.locals(3, Jsval); // +0..+2
    b.locals(1, Base); // +3
    b.locals(3, Jsval); // +4..+6
    b.locals(2, Base); // +7, +8
    b.locals(2, Raw(ValType::I32)); // +9, +10
    b.locals(2, Base); // +11, +12
    b.locals(8, Jsval); // +13..+20
    b.locals(1, Base); // +21
    b.locals(2, Jsval); // +22, +23
    b.locals(2, Raw(ValType::I64)); // +24, +25
}

/// Every static string the builtin bodies reference. Interned in every
/// program, except that the binary-data families' strings are interned only
/// when `binary` (DESIGN.md §4.2), and the `BigInt` builtins' only when
/// `bigints` (DESIGN.md §6.10.9): their bodies are otherwise stubs
/// ([`gated_off`]) that look up none.
pub(super) fn strings(
    binary: bool,
    bigints: bool,
    gates: NameGates,
) -> impl Iterator<Item = &'static str> {
    // A closed name gate's builtins are stubs ([`gated_off`]) and its helper
    // arms are left out, so its strings are not interned (DESIGN.md §6.4).
    let open = |gate| gates.open(gate);
    let binary_families = binary
        .then(|| {
            array_buffer::strings()
                .chain(typed_array::strings())
                .chain(typed_array_methods::strings())
                .chain(data_view::strings())
        })
        .into_iter()
        .flatten();
    let base64 = binary.then(base64::strings).into_iter().flatten();
    object::STRINGS
        .into_iter()
        .chain(object_static::strings())
        .chain(gated(open(NameGate::GroupBy), || {
            object_static::GROUP_BY_STRINGS
        }))
        .chain(function::STRINGS)
        .chain(error::STRINGS)
        .chain(array::strings())
        .chain(date::STRINGS)
        .chain(string::strings())
        .chain(number::STRINGS)
        .chain(number::SUM_STRINGS)
        .chain(map_set::strings())
        .chain(gated(open(NameGate::SetMethods), || set_methods::STRINGS))
        .chain(set_methods::KEYS)
        .chain(weak::strings())
        .chain(gated(open(NameGate::Upsert), map_set::upsert_strings))
        .chain(gated(open(NameGate::Upsert), weak::upsert_strings))
        .chain(promise::strings())
        .chain(gated(open(NameGate::PromiseKeyed), || {
            promise::KEYED_STRINGS
        }))
        .chain(generator::strings())
        .chain(generator::async_strings())
        .chain(json::strings())
        .chain(symbol::STRINGS)
        .chain(iter::strings())
        .chain(async_iter::strings())
        .chain(iterator::STRINGS)
        .chain(gated(open(NameGate::IteratorZip), || iterator_zip::STRINGS))
        .chain(iterator_zip::KEYS)
        .chain(gated(open(NameGate::IteratorChunks), || {
            iterator_chunks::CHUNK_STRINGS
        }))
        .chain(gated(open(NameGate::IteratorSearch), || {
            iterator_chunks::SEARCH_STRINGS
        }))
        .chain(iterator_chunks::KEYS)
        .chain(binary_families)
        .chain(proxy_strings())
        .chain(bigints.then_some(bigint::STRINGS).into_iter().flatten())
        .chain(base64)
        .chain(gated(open(NameGate::Uri), || uri::STRINGS))
        .chain([TYPE_ERROR_STACK_PREFIX])
}

/// `strings()` when `open`, else nothing.
fn gated<I: IntoIterator<Item = &'static str>>(
    open: bool,
    strings: impl FnOnce() -> I,
) -> impl Iterator<Item = &'static str> {
    open.then(strings).into_iter().flatten()
}

/// The static strings only the `Proxy` builtins (with `proxies` open) and the
/// `Reflect` functions (with `reflect` open) look up: a gated-off body is an
/// `unreachable` stub that looks up none ([`gated_off`]), so a program that
/// cannot reach the family does not carry them.
pub(super) fn gated_strings(proxies: bool, reflect: bool) -> impl Iterator<Item = &'static str> {
    let proxy = proxies.then(proxy::strings).into_iter().flatten();
    let reflect = reflect.then(reflect::strings).into_iter().flatten();
    proxy.chain(reflect)
}

/// Emit the body of `builtin`.
pub(super) fn emit_builtin(
    builtin: Builtin,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    if gated_off(builtin, helpers) {
        let mut stub = Function::new([]);
        stub.instruction(&Instruction::Unreachable);
        stub.instruction(&Instruction::End);
        return stub;
    }
    let (mut f, frame) = Frame::begin(helpers, leaves);
    emit_builtin_body(builtin, &mut f, frame, strings, helpers);
    wasm!(f; End);
    finish_builder(f)
}

/// Whether `builtin` belongs to a family the program cannot reach (DESIGN.md
/// §6.11, §4.2): a `Proxy` builtin while no proxy can exist, a `Reflect`
/// function while `%Reflect%` cannot be held, a binary-data builtin
/// ([`Builtin::is_binary`]) while binary data cannot be reached, a `BigInt`
/// builtin ([`Builtin::is_bigint`]) while the `bigints` gate is closed
/// (DESIGN.md §6.10.9), a `RegExp` builtin or `String.prototype.match` /
/// `matchAll` / `search` (which `RegExpCreate`) while the `RegExp` gate is
/// closed (design/regexp.md §3.8), a disposal builtin
/// ([`Builtin::is_disposal`]) while the disposal gate is closed (DESIGN.md
/// §7.10.5), a builtin of a closed name gate ([`Builtin::name_gate`],
/// DESIGN.md §6.4). Its body is then an `unreachable` stub
/// that records no shake uses, so a name-only registry match (`"get"`,
/// `"set"`, `"apply"`, ...) keeps nothing behind it.
fn gated_off(builtin: Builtin, helpers: Helpers<'_>) -> bool {
    match builtin {
        Builtin::Proxy(_) => !helpers.proxies(),
        Builtin::Reflect(_) => !helpers.reflect(),
        _ if builtin.is_bigint() => !helpers.bigints(),
        _ if builtin.is_regexp() => !helpers.regexp(),
        _ if builtin.is_disposal() => !helpers.disposal(),
        _ if builtin
            .name_gate()
            .is_some_and(|gate| !helpers.name_gate(gate)) =>
        {
            true
        }
        Builtin::StringMethod(StringOp::Match | StringOp::MatchAll | StringOp::Search) => {
            !helpers.regexp()
        }
        _ => builtin.is_binary() && !helpers.has_binary(),
    }
}

/// The `Array` static and `%Array.prototype%` variants, the pattern
/// [`emit_builtin_body`] routes to [`emit_array_family`].
macro_rules! array_family {
    () => {
        Builtin::ArrayPush
            | Builtin::ArrayPop
            | Builtin::ArrayHof(_)
            | Builtin::ArrayIndexOf
            | Builtin::ArrayIncludes
            | Builtin::ArrayJoin
            | Builtin::ArraySlice
            | Builtin::ArrayToString
            | Builtin::ArrayToLocaleString
            | Builtin::ArrayOf
            | Builtin::ArrayFrom
            | Builtin::ArrayAt
            | Builtin::ArrayFind(_)
            | Builtin::ArrayReduceRight
            | Builtin::ArrayLastIndexOf
            | Builtin::ArrayConcat
            | Builtin::ArrayFlat { .. }
            | Builtin::ArraySplice
            | Builtin::ArraySort
            | Builtin::ArrayReverse
            | Builtin::ArrayShift
            | Builtin::ArrayUnshift
            | Builtin::ArrayFill
            | Builtin::ArrayCopyWithin
            | Builtin::ArrayCopy(_)
    };
}

/// Emit the instructions of `builtin` into `f`, its frame's builder.
fn emit_builtin_body(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::FunctionPrototype => wasm!(f; I64Const(UNDEFINED_BITS)),
        Builtin::HasOwnProperty => object::emit_has_own_property(f, frame, strings, helpers),
        Builtin::ObjectToString => object::emit_to_string(f, frame, strings, helpers),
        Builtin::ValueOf => object::emit_value_of(f, frame, strings, helpers),
        Builtin::IsPrototypeOf => object::emit_is_prototype_of(f, frame, strings, helpers),
        Builtin::ToLocaleString => object::emit_to_locale_string(f, frame, strings, helpers),
        Builtin::ProtoGet => object::emit_proto_get(f, frame, strings, helpers),
        Builtin::ProtoSet => object::emit_proto_set(f, frame, strings, helpers),
        Builtin::ObjectReflect(op) => object_static::emit(op, f, frame, strings, helpers),
        Builtin::Call
        | Builtin::Apply
        | Builtin::Bind
        | Builtin::FunctionToString
        | Builtin::FunctionHasInstance
        | Builtin::BoundCall
        | Builtin::ThrowTypeError
        | Builtin::MethodCall => emit_function_family(builtin, f, frame, strings, helpers),
        array_family!() => emit_array_family(builtin, f, frame, strings, helpers),
        Builtin::StringMethod(_)
        | Builtin::StringToString
        | Builtin::StringValueOf
        | Builtin::StringFromCharCode
        | Builtin::StringFromCodePoint
        | Builtin::StringRaw => emit_string_family(builtin, f, frame, strings, helpers),
        Builtin::NumberToString
        | Builtin::NumberValueOf
        | Builtin::NumberToFixed
        | Builtin::NumberToExponential
        | Builtin::NumberToPrecision
        | Builtin::NumberToLocaleString
        | Builtin::NumberIs(_)
        | Builtin::ParseFloat
        | Builtin::ParseInt
        | Builtin::BooleanToString
        | Builtin::BooleanValueOf
        | Builtin::MathSumPrecise => emit_number_family(builtin, f, frame, strings, helpers),
        Builtin::Protocol(op) => iter::emit_protocol(op, f, frame, strings, helpers),
        Builtin::Iter(op) => iter::emit(op, f, frame, strings, helpers),
        Builtin::PropertyIsEnumerable
        | Builtin::DefineAccessor { .. }
        | Builtin::LookupAccessor { .. }
        | Builtin::DateMethod(_)
        | Builtin::CollectionOp { .. }
        | Builtin::CollectionForEach { .. }
        | Builtin::CollectionSize { .. }
        | Builtin::Ctor(BuiltinCtor::Map | BuiltinCtor::Set | BuiltinCtor::Symbol)
        | Builtin::Iterator(_)
        | Builtin::PromiseThen
        | Builtin::PromiseCatch
        | Builtin::PromiseFinally
        | Builtin::PromiseStatic(_)
        | Builtin::GeneratorNext
        | Builtin::GeneratorReturn
        | Builtin::GeneratorThrow
        | Builtin::AsyncGeneratorMethod(_)
        | Builtin::AsyncGeneratorDrain
        | Builtin::AsyncGeneratorStep
        | Builtin::AsyncGeneratorReaction(_)
        | Builtin::Species(_)
        | Builtin::WeakOp { .. }
        | Builtin::WeakCell(_)
        | Builtin::DateBody(_) => emit_object_family(builtin, f, frame, strings, helpers),
        Builtin::JsonStringify => json::emit_stringify(f, frame, strings, helpers),
        Builtin::JsonParse => json::emit_parse(f, frame, strings, helpers),
        Builtin::IsNaN | Builtin::IsFinite => emit_global(builtin, f, frame, helpers),
        Builtin::Symbol(_) | Builtin::BigInt(_) => emit_prim(builtin, f, frame, strings, helpers),
        Builtin::Math(_)
        | Builtin::ConsoleLog
        | Builtin::Ctor(_)
        | Builtin::ObjectStatic(_)
        | Builtin::IsArray
        | Builtin::DateNow => emit_fragment(builtin, f, frame, strings, helpers),
        Builtin::ErrorToString
        | Builtin::ErrorIsError
        | Builtin::ArrayBuffer(_)
        | Builtin::DataView(_)
        | Builtin::TypedArray(_)
        | Builtin::Proxy(_)
        | Builtin::Reflect(_)
        | Builtin::Base64(_)
        | Builtin::RegExp(_)
        | Builtin::Uri(_)
        | Builtin::SetMethod(_)
        | Builtin::Disposal(_)
        | Builtin::JsonRawJson
        | Builtin::JsonIsRawJson
        | Builtin::MapUpsert { .. }
        | Builtin::GroupBy { .. } => emit_handle_family(builtin, f, frame, strings, helpers),
    }
}

/// The body of a builtin a family dispatch received although
/// [`emit_builtin_body`] routes it elsewhere: an `unreachable` trap (valid
/// wasm under any result type), never an empty body. [`emit_builtin_body`]
/// matches every [`Builtin`] variant without a wildcard, so a new variant
/// cannot compile without a route; this arm only catches a route that
/// names the wrong family.
fn misrouted(f: &mut FnBuilder<'_>) {
    wasm!(f; Unreachable);
}

/// Emit the body of an `ArrayBuffer` ([`array_buffer::emit`]), `DataView`
/// ([`data_view::emit`]), typed-array ([`typed_array::emit`]) or `Proxy`
/// ([`proxy::emit`]) builtin into `f` (the families with a type byte of
/// their own), a `Reflect` function ([`reflect::emit`]), a base64 / hex
/// method ([`base64::emit`]), a `RegExp` builtin ([`regexp::emit`]), a URI
/// function ([`uri::emit`]), a `Set` set method ([`set_methods::emit`]), an
/// `Error` method ([`error::emit`]), a disposal builtin
/// ([`disposal::emit`]), `JSON.rawJSON` / `isRawJSON` ([`json`]), a
/// `getOrInsert(Computed)` ([`map_set::emit_upsert`], [`weak::emit_upsert`])
/// or a `groupBy` ([`object_static::emit_group_by`]) (the variants
/// [`emit_builtin_body`] routes here).
fn emit_handle_family(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::ErrorToString | Builtin::ErrorIsError => {
            error::emit(builtin, f, frame, strings, helpers);
        }
        Builtin::ArrayBuffer(_) => array_buffer::emit(builtin, f, frame, strings, helpers),
        Builtin::DataView(_) => data_view::emit(builtin, f, frame, strings, helpers),
        Builtin::TypedArray(op) if TypedArrayOp::METHODS.contains(&op) => {
            typed_array_methods::emit(op, f, frame, strings, helpers);
        }
        Builtin::TypedArray(_) => typed_array::emit(builtin, f, frame, strings, helpers),
        Builtin::Proxy(op) => proxy::emit(op, f, frame, strings, helpers),
        Builtin::Reflect(op) => reflect::emit(op, f, frame, strings, helpers),
        Builtin::Base64(op) => base64::emit(op, f, frame, strings, helpers),
        Builtin::RegExp(op) => regexp::emit(op, f, frame, strings, helpers),
        Builtin::Uri(op) => uri::emit(op, f, frame, strings, helpers),
        Builtin::SetMethod(op) => set_methods::emit(op, f, frame, strings, helpers),
        Builtin::Disposal(op) => disposal::emit(op, f, frame, strings, helpers),
        Builtin::JsonRawJson => json::emit_raw_json(f, frame, strings, helpers),
        Builtin::JsonIsRawJson => json::emit_is_raw_json(f, frame),
        Builtin::MapUpsert {
            weak: false,
            computed,
        } => map_set::emit_upsert(computed, f, frame, strings, helpers),
        Builtin::MapUpsert {
            weak: true,
            computed,
        } => weak::emit_upsert(computed, f, frame, strings, helpers),
        Builtin::GroupBy { map } => object_static::emit_group_by(map, f, frame, strings, helpers),
        _ => misrouted(f),
    }
}

/// Emit the body of the global `isNaN` / `isFinite` into `f`.
fn emit_global(builtin: Builtin, f: &mut FnBuilder<'_>, frame: Frame, helpers: Helpers<'_>) {
    if builtin == Builtin::IsNaN {
        global::emit_is_nan(f, frame, helpers);
    } else {
        global::emit_is_finite(f, frame, helpers);
    }
}

/// Emit the IR [`fragment`] body of `builtin` into `f`; the weak
/// constructors (`WeakMap`, `WeakSet`, `WeakRef`, `FinalizationRegistry`)
/// go to [`weak::emit`] instead, `ArrayBuffer` to [`array_buffer::emit`],
/// `DataView` to [`data_view::emit`], the concrete typed-array constructors
/// to [`typed_array::emit`] and `BigInt` to [`bigint::emit_ctor`].
fn emit_fragment(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    if weak::is_ctor(builtin) {
        weak::emit(builtin, f, frame, strings, helpers);
        return;
    }
    if builtin == Builtin::Ctor(BuiltinCtor::ArrayBuffer) {
        array_buffer::emit(builtin, f, frame, strings, helpers);
        return;
    }
    if builtin == Builtin::Ctor(BuiltinCtor::DataView) {
        data_view::emit(builtin, f, frame, strings, helpers);
        return;
    }
    if let Builtin::Ctor(BuiltinCtor::Typed(_)) = builtin {
        typed_array::emit(builtin, f, frame, strings, helpers);
        return;
    }
    if builtin == Builtin::Ctor(BuiltinCtor::BigInt) {
        bigint::emit_ctor(f, frame, strings, helpers);
        return;
    }
    let body = fragment(builtin, frame.k).unwrap_or(IrNode::Undefined);
    emit_node(&body, f, frame.scratch(), strings, helpers);
}

/// Emit the body of a `Symbol` or `BigInt` static or prototype builtin into
/// `f` (the variants [`emit_builtin`] routes here).
fn emit_prim(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::Symbol(op) => symbol::emit(op, f, frame, strings, helpers),
        Builtin::BigInt(op) => bigint::emit(op, f, frame, strings, helpers),
        _ => misrouted(f),
    }
}

/// Emit the body of a `String` static or `%String.prototype%` method into `f`
/// (the variants [`emit_builtin`] routes here).
fn emit_string_family(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::StringMethod(op) => string::emit_method(op, f, frame, strings, helpers),
        Builtin::StringToString => string::emit_this_value(false, f, frame, strings, helpers),
        Builtin::StringValueOf => string::emit_this_value(true, f, frame, strings, helpers),
        Builtin::StringFromCharCode | Builtin::StringFromCodePoint => {
            let code_point = builtin == Builtin::StringFromCodePoint;
            string::emit_from_char_code(code_point, f, frame, strings, helpers);
        }
        Builtin::StringRaw => string::emit_raw(f, frame, strings, helpers),
        _ => misrouted(f),
    }
}

/// Emit the body of an `Object.prototype` accessor-or-enumerability method,
/// of a `Date`, `Map` / `Set`, `Promise` or (async) generator prototype
/// builtin, of a `Promise` static, of a `@@species` builtin, or of `Symbol`
/// and the `Iterator` builtins into `f` (the variants [`emit_builtin`]
/// routes here).
fn emit_object_family(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::WeakOp { .. } | Builtin::WeakCell(_) => {
            weak::emit(builtin, f, frame, strings, helpers);
        }
        Builtin::PropertyIsEnumerable => {
            object::emit_property_is_enumerable(f, frame, strings, helpers);
        }
        Builtin::DefineAccessor { set } => {
            object::emit_define_accessor(set, f, frame, strings, helpers);
        }
        Builtin::LookupAccessor { set } => {
            object::emit_lookup_accessor(set, f, frame, strings, helpers);
        }
        Builtin::DateMethod(op) => date::emit_method(op, f, frame, strings, helpers),
        Builtin::DateBody(DateBodyOp::Set { op, .. }) => {
            date::emit_set(op, f, frame, strings, helpers);
        }
        Builtin::DateBody(DateBodyOp::Utc) => date::emit_utc(f, frame, strings, helpers),
        Builtin::DateBody(DateBodyOp::Parse) => date_parse::emit_parse(f, frame, helpers),
        Builtin::DateBody(DateBodyOp::ParseString) => {
            date_parse::emit_parse_string(f, frame, strings, helpers);
        }
        Builtin::DateBody(DateBodyOp::ToJson) => {
            date::emit_to_json(f, frame, strings, helpers);
        }
        Builtin::DateBody(DateBodyOp::ToPrimitive) => {
            date::emit_to_primitive(f, frame, strings, helpers);
        }
        Builtin::CollectionOp { set, op } => map_set::emit_op(set, op, f, frame, strings, helpers),
        Builtin::CollectionForEach { set } => {
            map_set::emit_for_each(set, f, frame, strings, helpers);
        }
        Builtin::CollectionSize { set } => map_set::emit_size(set, f, frame, strings, helpers),
        Builtin::Ctor(BuiltinCtor::Map) => map_set::emit_ctor(false, f, frame, strings, helpers),
        Builtin::Ctor(BuiltinCtor::Set) => map_set::emit_ctor(true, f, frame, strings, helpers),
        Builtin::Ctor(BuiltinCtor::Symbol) => symbol::emit_ctor(f, frame, strings, helpers),
        Builtin::Iterator(op) => iterator::emit(op, f, frame, strings, helpers),
        Builtin::PromiseThen => promise::emit_then(false, f, frame, strings, helpers),
        Builtin::PromiseCatch => promise::emit_then(true, f, frame, strings, helpers),
        Builtin::PromiseFinally => promise::emit_finally(f, frame, strings, helpers),
        Builtin::PromiseStatic(op) => promise::emit_static(op, f, frame, strings, helpers),
        Builtin::GeneratorNext => generator::emit_next(f, frame, strings, helpers),
        Builtin::GeneratorReturn => generator::emit_return(f, frame, strings, helpers),
        Builtin::GeneratorThrow => generator::emit_throw(f, frame, strings, helpers),
        Builtin::AsyncGeneratorMethod(request) => {
            generator::emit_async_method(request, f, frame, strings, helpers);
        }
        Builtin::AsyncGeneratorDrain => generator::emit_async_drain(f, frame, strings, helpers),
        Builtin::AsyncGeneratorStep => generator::emit_async_step(f, frame, strings, helpers),
        Builtin::AsyncGeneratorReaction(reaction) => {
            generator::emit_async_reaction(reaction, f, frame, strings, helpers);
        }
        Builtin::Species(op) => promise::emit_species(op, f, frame, strings, helpers),
        _ => misrouted(f),
    }
}

/// Emit the body of a `%Function.prototype%` method, the bound-function
/// trampoline, `%ThrowTypeError%` or the out-of-line method call into `f`
/// (the variants [`emit_builtin`] routes here).
fn emit_function_family(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::Call => function::emit_call(f, frame, strings, helpers),
        Builtin::Apply => function::emit_apply(f, frame, strings, helpers),
        Builtin::Bind => function::emit_bind(f, frame, strings, helpers),
        Builtin::FunctionToString => function::emit_to_string(f, frame, strings, helpers),
        Builtin::FunctionHasInstance => function::emit_has_instance(f, frame, strings, helpers),
        Builtin::BoundCall => function::emit_bound_call(f, frame, strings, helpers),
        Builtin::ThrowTypeError => function::emit_throw_type_error(f, frame, strings, helpers),
        Builtin::MethodCall => function::emit_method_call(f, frame, strings, helpers),
        _ => misrouted(f),
    }
}

/// Emit the body of an `Array` static or `%Array.prototype%` method into `f`
/// (the variants [`emit_builtin`] routes here).
fn emit_array_family(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::ArrayPush => array::emit_push(f, frame, strings, helpers),
        Builtin::ArrayPop => array::emit_pop(f, frame, strings, helpers),
        Builtin::ArrayHof(op) => array::emit_hof(op, f, frame, strings, helpers),
        Builtin::ArrayIndexOf => array::emit_search(false, f, frame, strings, helpers),
        Builtin::ArrayIncludes => array::emit_search(true, f, frame, strings, helpers),
        Builtin::ArrayJoin => array::emit_join(f, frame, strings, helpers),
        Builtin::ArraySlice => array::emit_slice(f, frame, strings, helpers),
        Builtin::ArrayToString => array::emit_to_string(f, frame, strings, helpers),
        Builtin::ArrayToLocaleString => array::emit_to_locale_string(f, frame, strings, helpers),
        Builtin::ArrayOf => array::emit_of(f, frame, strings, helpers),
        Builtin::ArrayFrom => array::emit_from(f, frame, strings, helpers),
        Builtin::ArrayAt => array::emit_at(f, frame, strings, helpers),
        Builtin::ArrayFind(op) => array::emit_find(op, f, frame, strings, helpers),
        Builtin::ArrayReduceRight => array::emit_reduce_right(f, frame, strings, helpers),
        Builtin::ArrayLastIndexOf => array::emit_last_index_of(f, frame, strings, helpers),
        Builtin::ArrayConcat => array::emit_concat(f, frame, strings, helpers),
        Builtin::ArrayFlat { map } => array::emit_flat(map, f, frame, strings, helpers),
        Builtin::ArraySplice => array::emit_splice(f, frame, strings, helpers),
        Builtin::ArraySort => array::emit_sort(false, f, frame, strings, helpers),
        Builtin::ArrayReverse => array::emit_reverse(f, frame, strings, helpers),
        Builtin::ArrayShift => array::emit_shift(f, frame, strings, helpers),
        Builtin::ArrayUnshift => array::emit_unshift(f, frame, strings, helpers),
        Builtin::ArrayFill => array::emit_fill(f, frame, strings, helpers),
        Builtin::ArrayCopyWithin => array::emit_copy_within(f, frame, strings, helpers),
        Builtin::ArrayCopy(ArrayCopyOp::With) => array::emit_with(f, frame, strings, helpers),
        Builtin::ArrayCopy(ArrayCopyOp::ToReversed) => {
            array::emit_to_reversed(f, frame, strings, helpers);
        }
        Builtin::ArrayCopy(ArrayCopyOp::ToSorted) => {
            array::emit_sort(true, f, frame, strings, helpers);
        }
        Builtin::ArrayCopy(ArrayCopyOp::ToSpliced) => {
            array::emit_to_spliced(f, frame, strings, helpers);
        }
        _ => misrouted(f),
    }
}

/// Emit the body of a `Number` / `Boolean` prototype method, a `Number`
/// static, a global number function or `Math.sumPrecise` into `f` (the
/// variants [`emit_builtin`] routes here).
fn emit_number_family(
    builtin: Builtin,
    f: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match builtin {
        Builtin::NumberToString => number::emit_number_to_string(f, frame, strings, helpers),
        Builtin::NumberValueOf => number::emit_number_value_of(f, frame, strings, helpers),
        Builtin::NumberToFixed => {
            number::emit_number_format(NumberFormat::Fixed, f, frame, strings, helpers);
        }
        Builtin::NumberToExponential => {
            let format = NumberFormat::Exponential;
            number::emit_number_format(format, f, frame, strings, helpers);
        }
        Builtin::NumberToPrecision => {
            let format = NumberFormat::Precision;
            number::emit_number_format(format, f, frame, strings, helpers);
        }
        Builtin::NumberToLocaleString => {
            number::emit_number_to_locale_string(f, frame, strings, helpers);
        }
        Builtin::NumberIs(test) => global::emit_number_is(test, f, frame),
        Builtin::ParseFloat => global::emit_parse(false, f, frame, strings, helpers),
        Builtin::ParseInt => global::emit_parse(true, f, frame, strings, helpers),
        Builtin::BooleanToString => number::emit_boolean(false, f, frame, strings, helpers),
        Builtin::BooleanValueOf => number::emit_boolean(true, f, frame, strings, helpers),
        Builtin::MathSumPrecise => number::emit_sum_precise(f, frame, strings, helpers),
        _ => misrouted(f),
    }
}

/// Throw a `TypeError` with `text` (`[message, stack]`) and return.
fn throw_type_error(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    text: CalleeErrorText<'_>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    emit_throw_not_a_function(function, text, frame.scratch(), strings, helpers);
}

/// Push `1` when the jsval in `local` is a wrapper object of `class`
/// (DESIGN.md §5.2).
pub(super) fn emit_is_wrapper(function: &mut impl Sink, local: u32, class: u8) {
    emit_is_pointer(function, local);
    wasm!(function;
        If(BlockType::Result(ValType::I32)),
        LocalGet(local), I32WrapI64, I32Load(MemArg { offset: 0, align: 2, memory_index: 0 }),
        I32Const(0xff00_00ff_u32.cast_signed()), I32And,
        I32Const(TYPE_OBJECT | (i32::from(class) << 24)), I32Eq,
        Else, I32Const(0), End,
    );
}

/// `this<Type>Value(this)` into i64 `out`: the primitive itself (`is_prim`),
/// the `[[PrimitiveValue]]` of a wrapper object of `class` (`+0` for
/// `%Number.prototype%`, itself a Number object), else throw `text`.
#[allow(clippy::too_many_arguments)]
fn this_primitive(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    out: u32,
    class: u8,
    is_prim: fn(&mut FnBuilder<'_>, u32),
    text: CalleeErrorText<'static>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(out));
    is_prim(function, out);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    let number_proto = class == abi::CLASS_NUMBER;
    if number_proto {
        let proto = intrinsic_bits(realm::prototype_of(BuiltinCtor::Number), helpers);
        wasm!(function;
            LocalGet(out), I64Const(proto), I64Eq,
            If(BlockType::Empty), I64Const(0), LocalSet(out), Else,
        );
    }
    emit_is_wrapper(function, out, class);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(out), I32WrapI64,
        I64Load(MemArg { offset: u64::from(abi::WRAPPER_VALUE_OFFSET), align: 3, memory_index: 0 }),
        LocalSet(out),
        Else,
    );
    throw_type_error(function, frame, text, strings, helpers);
    wasm!(function; End, End);
    if number_proto {
        wasm!(function; End);
    }
}

/// `__to_object(v: i64) -> i64`: `ToObject` of a non-nullish jsval: a
/// string, symbol, number or boolean becomes a fresh wrapper object (DESIGN.md
/// §5.2) over its realm prototype; any other value (an object, or `null`/`undefined`,
/// which callers reject first) is returned as is. A String wrapper's
/// `length` is defined as its own read-only, non-configurable property; its
/// indices are virtual (`__str_exotic_index`).
pub(super) fn emit_to_object(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = FnBuilder::new(leaves);
    let v = f.param(LocalClass::Jsval);
    let obj = f.local(LocalClass::Base);
    let class = f.local(LocalClass::Raw(ValType::I32));
    let proto = f.local(LocalClass::Jsval);
    let wrap = |f: &mut FnBuilder<'_>, c: u8, proto_bits: i64| {
        wasm!(f;
            I32Const(i32::from(c)), LocalSet(class),
            I64Const(proto_bits), LocalSet(proto),
        );
    };
    let ctor_proto = |ctor| intrinsic_bits(realm::prototype_of(ctor), helpers);
    emit_is_string(&mut f, v);
    wasm!(f; If(BlockType::Empty));
    wrap(&mut f, abi::CLASS_STRING, ctor_proto(BuiltinCtor::String));
    wasm!(f; Else);
    emit_is_symbol(&mut f, v);
    wasm!(f; If(BlockType::Empty));
    wrap(
        &mut f,
        abi::CLASS_SYMBOL,
        intrinsic_bits(SYMBOL_PROTOTYPE, helpers),
    );
    wasm!(f; Else);
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut f, v);
        wasm!(f; If(BlockType::Empty));
        wrap(
            &mut f,
            abi::CLASS_BIGINT,
            intrinsic_bits(Intrinsic::BigIntPrototype, helpers),
        );
        wasm!(f; Else);
    }
    emit_is_number(&mut f, v);
    wasm!(f; If(BlockType::Empty));
    wrap(&mut f, abi::CLASS_NUMBER, ctor_proto(BuiltinCtor::Number));
    wasm!(f;
        Else,
        LocalGet(v), I64Const(TRUE_BITS), I64Eq, LocalGet(v), I64Const(FALSE_BITS), I64Eq, I32Or,
        I32Eqz, If(BlockType::Empty), LocalGet(v), Return, End,
    );
    wrap(&mut f, abi::CLASS_BOOLEAN, ctor_proto(BuiltinCtor::Boolean));
    if helpers.bigints() {
        wasm!(f; End);
    }
    wasm!(f;
        End, End, End,
    );
    emit_alloc_const(&mut f, helpers, abi::WRAPPER_BLOCK_SIZE.cast_signed());
    wasm!(f;
        LocalTee(obj),
        LocalGet(class), I32Const(24), I32Shl, I32Const(TYPE_OBJECT), I32Or,
        I32Store(MemArg { offset: 0, align: 2, memory_index: 0 }),
        LocalGet(obj), I32Const(0),
        I32Store(MemArg { offset: u64::from(abi::OBJ_PROPS_OFFSET), align: 2, memory_index: 0 }),
        LocalGet(obj), LocalGet(proto),
        I64Store(MemArg { offset: u64::from(abi::OBJ_PROTO_OFFSET), align: 3, memory_index: 0 }),
        LocalGet(obj), LocalGet(v),
        I64Store(MemArg { offset: u64::from(abi::WRAPPER_VALUE_OFFSET), align: 3, memory_index: 0 }),
        LocalGet(class), I32Const(i32::from(abi::CLASS_STRING)), I32Eq,
        If(BlockType::Empty),
        LocalGet(obj), I32Const(static_key(strings, INDEX_LENGTH_KEY)),
        LocalGet(v), I32WrapI64,
        I32Load(MemArg { offset: u64::from(abi::STR_LEN_OFFSET), align: 2, memory_index: 0 }),
        F64ConvertI32U, I64ReinterpretF64, I32Const(0), Call(helpers.define),
        End,
        LocalGet(obj), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
        End,
    );
    finish_builder(f)
}

/// Push the target's environment, then (after `argc`, pushed by `argc`) its
/// funcref slot, and `call_indirect` it: the tail every dispatch shares.
fn invoke(
    function: &mut FnBuilder<'_>,
    target: u32,
    argc: impl FnOnce(&mut FnBuilder<'_>),
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(target), I32WrapI64,
        I64Load(MemArg { offset: FUNC_ENV_OFFSET, align: 3, memory_index: 0 }),
    );
    argc(function);
    let frames = abi::BUILTIN_CALL_FRAMES.cast_signed();
    charge_stack(function, frames, helpers);
    wasm!(function;
        LocalGet(target), I32WrapI64,
        I32Load(MemArg { offset: FUNC_INDEX_OFFSET, align: 2, memory_index: 0 }),
        CallIndirect { type_index: helpers.fn_type, table_index: 0 },
    );
    charge_stack(function, -frames, helpers);
}

/// Emit `node` in the body's scratch layout, dropping its value.
fn emit_drop(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    node: &IrNode,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    emit_node(node, function, frame.scratch(), strings, helpers);
    wasm!(function; Drop);
}

/// Return `undefined` when the last call left an exception pending.
fn return_if_pending(function: &mut FnBuilder<'_>) {
    wasm!(function;
        GlobalGet(EXC_PENDING_GLOBAL),
        If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
    );
}

/// Push the argument count (`argc`, a number jsval) as an i32.
fn push_argc(function: &mut FnBuilder<'_>, frame: Frame) {
    wasm!(function; LocalGet(frame.argc()), F64ReinterpretI64, I32TruncSatF64U);
}

/// `while i < n { body; i += 1 }` over i32 locals.
fn count_loop(function: &mut FnBuilder<'_>, i: u32, n: u32, body: impl FnOnce(&mut FnBuilder<'_>)) {
    wasm!(function;
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
    );
    body(function);
    wasm!(function;
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
    );
}

/// Push the heap jsval of the static string `text`.
fn push_str(function: &mut FnBuilder<'_>, strings: &StrOffsets, text: &str) {
    wasm!(function; I64Const(HEAP_BITS | i64::from(static_key(strings, text))));
}
