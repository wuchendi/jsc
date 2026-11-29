//! The `RegExp.prototype` Symbol methods and the `RegExp` String Iterator
//! (design/regexp.md §6.5; ES2025 §22.2.6, §22.2.9). Every method is generic
//! over an object `this` and runs `RegExpExec` (`__rx_exec_generic`), so
//! each `lastIndex` / `flags` / `exec` read and write is observable in spec
//! order.
//!
//! Part 1: the shared helpers ([`read_flags`], [`last_index_to_length`],
//! [`set_last_index`], [`advance_string_index`], [`species_constructor`],
//! [`this_object`], [`string_arg`]), `[@@match]`, `[@@matchAll]`,
//! `[@@search]` and `%RegExpStringIteratorPrototype%.next`.
//!
//! A `RegExp` String Iterator is a `CLASS_ITERATOR` object of kind
//! [`RX_ITER_KIND`] (DESIGN.md §5.2): `[[IteratingRegExp]]` @16, the kind
//! byte @28 and its state bits @29 ([`ITER_GLOBAL`], [`FLAGS_UNICODE`],
//! [`ITER_DONE`], [`ITER_RUNNING`]), `[[IteratedString]]` @32 and an
//! `undefined` @40, so the collector's rule for the kinds from 16 traces it
//! (DESIGN.md §5.7).

use super::iter::{NEXT_INCOMPATIBLE, iter_result};
use super::regexp::throw_keyed;
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::emit::realm::RegExpOp;

/// The `kind` byte of a `RegExp` String Iterator (DESIGN.md §5.2).
const RX_ITER_KIND: i32 = 22;
/// Offset of `[[IteratingRegExp]]` (the head's `[[IteratedObject]]` slot).
const RX_ITER_REGEXP_OFFSET: u32 = abi::OBJ_PREFIX_SIZE;
/// Offset of the head's unused `[[NextIndex]]` (`0`).
const RX_ITER_INDEX_OFFSET: u32 = abi::OBJ_PREFIX_SIZE + 8;
/// Offset of the `kind` byte; the state bits follow in the next byte.
const RX_ITER_KIND_OFFSET: u32 = abi::OBJ_PREFIX_SIZE + 12;
/// Offset of the state bits byte.
const RX_ITER_BITS_OFFSET: u32 = abi::OBJ_PREFIX_SIZE + 13;
/// Offset of `[[IteratedString]]`.
const RX_ITER_STRING_OFFSET: u32 = 32;
/// Offset of the spare jsval (`undefined`) the kinds-from-16 tracing reads.
const RX_ITER_SPARE_OFFSET: u32 = 40;
/// Byte size of a `RegExp` String Iterator block.
const RX_ITER_BLOCK_SIZE: i32 = 48;

/// `flags` contains `g` ([`read_flags`]); also the iterator's `[[Global]]`.
pub(super) const FLAGS_GLOBAL: i32 = 1;
/// `flags` contains `u` or `v` (`fullUnicode`); also the iterator's
/// `[[Unicode]]`.
pub(super) const FLAGS_UNICODE: i32 = 2;
/// The iterator's `[[Global]]` state bit.
const ITER_GLOBAL: i32 = FLAGS_GLOBAL;
/// The iterator is exhausted (its generator completed).
const ITER_DONE: i32 = 4;
/// A `next` of the iterator is executing (its generator is running).
const ITER_RUNNING: i32 = 8;

/// What a helper emits after a step that may leave an exception pending:
/// usually [`return_if_pending`]; the iterator's `next` also marks itself
/// done.
pub(super) type Bail<'a> = &'a dyn Fn(&mut FnBuilder<'_>);

/// `2^53 - 1`, the largest `ToLength` result.
const MAX_LENGTH: f64 = 9_007_199_254_740_991.0;

/// `SpeciesConstructor` over a non-object `constructor`.
const CTOR_NOT_OBJECT: CalleeErrorText<'static> = [
    "object.constructor is not an object",
    "TypeError: object.constructor is not an object",
];

/// `SpeciesConstructor` over a `@@species` that is not a constructor.
const SPECIES_NOT_CTOR: CalleeErrorText<'static> = [
    "object.constructor[Symbol.species] is not a constructor",
    "TypeError: object.constructor[Symbol.species] is not a constructor",
];

/// The source name of the species constructor in `Construct`'s
/// not-a-constructor `TypeError` (the text of [`SPECIES_NOT_CTOR`]).
const SPECIES_CALLEE: &str = "object.constructor[Symbol.species]";

/// The `__prop_throw` keys of the methods' receiver `TypeError`s.
const MATCH_KEY: &str = "@@match";
/// See [`MATCH_KEY`].
const MATCH_ALL_KEY: &str = "@@matchAll";
/// See [`MATCH_KEY`].
const SEARCH_KEY: &str = "@@search";

/// The rendered head of a `RegExp` String Iterator (design/regexp.md §6.6).
pub(in crate::emit) const RENDER_HEAD: &str = "Object [`RegExp` String Iterator] ";

/// The static strings of part 1, interned with the `RegExp` ones (only in a
/// program that can create a `RegExp`).
pub(super) fn strings() -> impl Iterator<Item = &'static str> {
    [
        MATCH_KEY,
        MATCH_ALL_KEY,
        SEARCH_KEY,
        RENDER_HEAD,
        "lastIndex",
        "flags",
        "index",
        "constructor",
        "prototype",
        "RegExp String Iterator",
    ]
    .into_iter()
    .chain(CTOR_NOT_OBJECT)
    .chain(SPECIES_NOT_CTOR)
    .chain(GENERATOR_RUNNING)
}

fn m32(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 2,
        memory_index: 0,
    }
}

fn m64(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 3,
        memory_index: 0,
    }
}

fn m8(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 0,
        memory_index: 0,
    }
}

/// Box the i32 block base on the stack as a heap jsval.
fn box_heap(function: &mut FnBuilder<'_>) {
    wasm!(function; I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// `this` into i64 `out`; a non-object throws the `RegExp.prototype` method
/// `TypeError` naming `key`.
pub(super) fn this_object(
    function: &mut FnBuilder<'_>,
    out: u32,
    key: &str,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(out));
    emit_is_object(function, out);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_keyed(function, out, key, PROP_THROW_RX_METHOD, strings, helpers);
    wasm!(function; End);
}

/// `ToString(argument 0)` boxed into i64 `out`; a throw returns.
pub(super) fn string_arg(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    out: u32,
    helpers: Helpers<'_>,
) {
    frame.arg(function, 0);
    wasm!(function; Call(helpers.to_str()));
    return_if_pending(function);
    box_heap(function);
    wasm!(function; LocalSet(out));
}

/// Scan the string block in i32 `flags` into i32 `bits`: [`FLAGS_GLOBAL`]
/// when it contains `g`, [`FLAGS_UNICODE`] when it contains `u` or `v`.
fn flag_bits(function: &mut FnBuilder<'_>, flags: u32, bits: u32) {
    let raw = LocalClass::Raw(ValType::I32);
    let (i, len, w, c) = (
        function.local(raw),
        function.local(raw),
        function.local(raw),
        function.local(raw),
    );
    wasm!(function;
        I32Const(0), LocalSet(bits),
        I32Const(0), LocalSet(i),
        LocalGet(flags), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(len),
    );
    emit_str_two_byte(function, flags);
    wasm!(function;
        LocalSet(w),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
    );
    emit_str_unit(function, flags, i, w);
    wasm!(function;
        LocalTee(c), I32Const(i32::from(b'g')), I32Eq,
        If(BlockType::Empty), LocalGet(bits), I32Const(FLAGS_GLOBAL), I32Or, LocalSet(bits), End,
        LocalGet(c), I32Const(i32::from(b'u')), I32Eq,
        LocalGet(c), I32Const(i32::from(b'v')), I32Eq, I32Or,
        If(BlockType::Empty), LocalGet(bits), I32Const(FLAGS_UNICODE), I32Or, LocalSet(bits), End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
    );
}

/// `flags = ToString(Get(rx, "flags"))` of the object in i64 `rx`: the
/// string boxed into i64 `flags`, its [`flag_bits`] into i32 `bits`; a
/// throw returns.
pub(super) fn read_flags(
    function: &mut FnBuilder<'_>,
    rx: u32,
    [flags, bits]: [u32; 2],
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let base = function.local(LocalClass::Base);
    wasm!(function;
        LocalGet(rx), I32Const(static_key(strings, "flags")), Call(helpers.get), LocalSet(flags),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(flags), Call(helpers.to_str()), LocalSet(base));
    return_if_pending(function);
    flag_bits(function, base, bits);
    wasm!(function; LocalGet(base));
    box_heap(function);
    wasm!(function; LocalSet(flags));
}

/// `ToLength(Get(rx, "lastIndex"))` of the object in i64 `rx` into f64
/// `out`; a throw runs `bail`.
pub(super) fn last_index_to_length(
    function: &mut FnBuilder<'_>,
    [rx, out]: [u32; 2],
    bail: Bail<'_>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let v = function.local(LocalClass::Jsval);
    wasm!(function;
        LocalGet(rx), I32Const(static_key(strings, "lastIndex")), Call(helpers.get), LocalSet(v),
    );
    bail(function);
    wasm!(function; LocalGet(v), Call(helpers.to_number), LocalSet(v));
    bail(function);
    // `trunc`, `NaN` and every non-positive value as `0`, then `2^53 - 1`
    // at most.
    wasm!(function;
        LocalGet(v), F64ReinterpretI64, F64Trunc, LocalTee(out),
        F64Const(Ieee64::from(0.0)), F64Gt, I32Eqz,
        If(BlockType::Empty), F64Const(Ieee64::from(0.0)), LocalSet(out), End,
        LocalGet(out), F64Const(Ieee64::from(MAX_LENGTH)), F64Min, LocalSet(out),
    );
}

/// `Set(rx, "lastIndex", v, true)` of the object in i64 `rx` with the jsval
/// pushed by `value`; a throw runs `bail`.
pub(super) fn set_last_index(
    function: &mut FnBuilder<'_>,
    rx: u32,
    value: impl FnOnce(&mut FnBuilder<'_>),
    bail: Bail<'_>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(rx), I32Const(static_key(strings, "lastIndex")));
    value(function);
    wasm!(function; Call(helpers.set));
    bail(function);
}

/// `AdvanceStringIndex(S, index, unicode)` (§22.2.7.3) of the string jsval
/// in i64 `s` and the integral f64 `index` into f64 `out`: `index + 1`, or
/// `index + 2` when `unicode` (the [`FLAGS_UNICODE`] bit of i32 `bits`)
/// and a surrogate pair starts at `index`.
pub(super) fn advance_string_index(function: &mut FnBuilder<'_>, [s, index, bits, out]: [u32; 4]) {
    let raw = LocalClass::Raw(ValType::I32);
    let (sb, len, at) = (
        function.local(raw),
        function.local(raw),
        function.local(raw),
    );
    wasm!(function;
        LocalGet(index), F64Const(Ieee64::from(1.0)), F64Add, LocalSet(out),
        LocalGet(bits), I32Const(FLAGS_UNICODE), I32And,
        If(BlockType::Empty),
        LocalGet(s), I32WrapI64, LocalTee(sb), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(len),
        LocalGet(out), LocalGet(len), F64ConvertI32U, F64Lt,
    );
    emit_str_two_byte(function, sb);
    wasm!(function;
        I32And,
        If(BlockType::Empty),
        LocalGet(index), I32TruncF64U, LocalSet(at),
    );
    emit_surrogate_pair_at(function, sb, at, len);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(index), F64Const(Ieee64::from(2.0)), F64Add, LocalSet(out),
        End,
        End,
        End,
    );
}

/// `SpeciesConstructor(o, %RegExp%)` of the object in i64 `o` into i64 `c`:
/// `C = Get(o, "constructor")`; `undefined` is the default, a non-object
/// throws, else `S = Get(C, @@species)`: `null` / `undefined` is the
/// default, a constructor is the result, anything else throws.
pub(super) fn species_constructor(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    [o, c]: [u32; 2],
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let default = intrinsic_bits(Intrinsic::RegExp, helpers);
    wasm!(function;
        LocalGet(o), I32Const(static_key(strings, "constructor")), Call(helpers.get), LocalSet(c),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(c), I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty));
    wasm!(function; I64Const(default), LocalSet(c), Else);
    emit_is_object(function, c);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, CTOR_NOT_OBJECT, strings, helpers);
    wasm!(function;
        End,
        LocalGet(c), I32Const(realm::symbol_addr(WellKnown::Species, helpers)),
        Call(helpers.symbol_get()), LocalSet(c),
    );
    return_if_pending(function);
    emit_is_nullish(function, c);
    wasm!(function; If(BlockType::Empty), I64Const(default), LocalSet(c), Else);
    emit_is_constructor(function, c, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, SPECIES_NOT_CTOR, strings, helpers);
    wasm!(function; End, End, End);
}

/// `Construct(c, «a, b»)` of the constructor in i64 `c` (the arguments in a
/// spread argument array, whatever `K`).
pub(super) fn construct2(frame: Frame, c: u32, [a, b]: [u32; 2]) -> IrNode {
    IrNode::Construct {
        callee: Box::new(IrNode::Local(c)),
        args: Vec::new(),
        spread: Some(Box::new(IrNode::ArraySpread(vec![
            SpreadElem::Item(IrNode::Local(a)),
            SpreadElem::Item(IrNode::Local(b)),
        ]))),
        callee_local: frame.z64(2),
        this_local: frame.z64(3),
        reserve: 0,
        not_constructor: CalleeError::not_a_constructor(SPECIES_CALLEE),
        new_target: None,
    }
}

/// `ToString(Get(result, "0"))` of the object in i64 `result` into the i32
/// string base `out`; a throw runs `bail`.
fn match_string(
    function: &mut FnBuilder<'_>,
    [result, out]: [u32; 2],
    bail: Bail<'_>,
    helpers: Helpers<'_>,
) {
    let (key, v) = (
        function.local(LocalClass::Raw(ValType::I32)),
        function.local(LocalClass::Jsval),
    );
    wasm!(function;
        I64Const(0), I32Const(1), Call(helpers.to_key), LocalSet(key),
        LocalGet(result), LocalGet(key), Call(helpers.get), LocalSet(v),
    );
    bail(function);
    wasm!(function; LocalGet(v), Call(helpers.to_str()), LocalSet(out));
    bail(function);
}

/// After a global match whose string (the i32 base in `matched`) is empty:
/// `Set(rx, "lastIndex", AdvanceStringIndex(S, ToLength(Get(rx,
/// "lastIndex")), fullUnicode))` with `fullUnicode` the [`FLAGS_UNICODE`]
/// bit of i32 `bits`; a throw runs `bail`.
fn advance_on_empty(
    function: &mut FnBuilder<'_>,
    [rx, s, matched, bits]: [u32; 4],
    bail: Bail<'_>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let float = LocalClass::Raw(ValType::F64);
    let (this_index, next) = (function.local(float), function.local(float));
    wasm!(function;
        LocalGet(matched), I32Load(m32(abi::STR_LEN_OFFSET)), I32Eqz,
        If(BlockType::Empty),
    );
    last_index_to_length(function, [rx, this_index], bail, strings, helpers);
    advance_string_index(function, [s, this_index, bits, next]);
    set_last_index(
        function,
        rx,
        |f| wasm!(f; LocalGet(next), I64ReinterpretF64),
        bail,
        strings,
        helpers,
    );
    wasm!(function; End);
}

/// Emit the body of the `RegExp` Symbol builtin or iterator `next` `op`.
pub(super) fn emit(
    op: RegExpOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match op {
        RegExpOp::Match => emit_match(function, frame, strings, helpers),
        RegExpOp::MatchAll => emit_match_all(function, frame, strings, helpers),
        RegExpOp::Search => emit_search(function, frame, strings, helpers),
        RegExpOp::IteratorNext => emit_iterator_next(function, frame, strings, helpers),
        // Only the variants `regexp::emit` routes here reach this match.
        _ => {}
    }
}

/// `RegExp.prototype[@@match](string)` (§22.2.6.8): `rx` must be an object;
/// `S = ToString(string)`, `flags = ToString(Get(rx, "flags"))`; without
/// `g`, `RegExpExec(rx, S)`; with `g`, `lastIndex = 0`, then each
/// `RegExpExec` result's `ToString(Get(result, "0"))` is collected (an
/// empty one advances `lastIndex`) until `null`: the array, or `null` when
/// nothing matched.
fn emit_match(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let jsval = LocalClass::Jsval;
    let (rx, s, flags, result) = (
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
    );
    let (arr, matched) = (
        function.local(LocalClass::Base),
        function.local(LocalClass::Base),
    );
    let (bits, n) = (
        function.local(LocalClass::Raw(ValType::I32)),
        function.local(LocalClass::Raw(ValType::I32)),
    );
    this_object(function, rx, MATCH_KEY, strings, helpers);
    string_arg(function, frame, s, helpers);
    read_flags(function, rx, [flags, bits], strings, helpers);
    wasm!(function;
        LocalGet(bits), I32Const(FLAGS_GLOBAL), I32And, I32Eqz,
        If(BlockType::Empty),
        LocalGet(rx), LocalGet(s), Call(helpers.rx_exec_generic()), Return,
        End,
    );
    let bail: Bail<'_> = &return_if_pending;
    set_last_index(
        function,
        rx,
        |f| wasm!(f; I64Const(0)),
        bail,
        strings,
        helpers,
    );
    wasm!(function; I32Const(0), Call(helpers.new_array()), LocalSet(arr));
    return_if_pending(function);
    wasm!(function;
        I32Const(0), LocalSet(n),
        Loop(BlockType::Empty),
        LocalGet(rx), LocalGet(s), Call(helpers.rx_exec_generic()), LocalSet(result),
    );
    return_if_pending(function);
    wasm!(function;
        LocalGet(result), I64Const(NULL_BITS), I64Eq,
        If(BlockType::Empty),
        LocalGet(n), I32Eqz,
        If(BlockType::Result(ValType::I64)),
        I64Const(NULL_BITS),
        Else,
        LocalGet(arr),
    );
    box_heap(function);
    wasm!(function; End, Return, End);
    match_string(function, [result, matched], bail, helpers);
    wasm!(function; LocalGet(arr), LocalGet(matched));
    box_heap(function);
    wasm!(function; Call(helpers.array_push), LocalSet(arr));
    return_if_pending(function);
    wasm!(function; LocalGet(n), I32Const(1), I32Add, LocalSet(n));
    advance_on_empty(function, [rx, s, matched, bits], bail, strings, helpers);
    wasm!(function; Br(0), End, I64Const(UNDEFINED_BITS));
}

/// `RegExp.prototype[@@search](string)` (§22.2.6.12): `rx` must be an
/// object; `S = ToString(string)`; `previousLastIndex = Get(rx,
/// "lastIndex")`, set to `0` unless already `SameValue` `+0`; `RegExpExec`;
/// `lastIndex` restored unless `SameValue` to the saved one; the result's
/// `index`, or `-1` for `null`.
fn emit_search(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let jsval = LocalClass::Jsval;
    let (rx, s, previous, current, result) = (
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
    );
    let last_index = static_key(strings, "lastIndex");
    let bail: Bail<'_> = &return_if_pending;
    this_object(function, rx, SEARCH_KEY, strings, helpers);
    string_arg(function, frame, s, helpers);
    wasm!(function; LocalGet(rx), I32Const(last_index), Call(helpers.get), LocalSet(previous));
    return_if_pending(function);
    // `SameValue(previousLastIndex, +0)`: the number `+0` is the all-zero
    // jsval.
    wasm!(function; LocalGet(previous), I64Const(0), I64Ne, If(BlockType::Empty));
    set_last_index(
        function,
        rx,
        |f| wasm!(f; I64Const(0)),
        bail,
        strings,
        helpers,
    );
    wasm!(function;
        End,
        LocalGet(rx), LocalGet(s), Call(helpers.rx_exec_generic()), LocalSet(result),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(rx), I32Const(last_index), Call(helpers.get), LocalSet(current));
    return_if_pending(function);
    emit_same_value(function, current, previous, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    set_last_index(
        function,
        rx,
        |f| wasm!(f; LocalGet(previous)),
        bail,
        strings,
        helpers,
    );
    wasm!(function;
        End,
        LocalGet(result), I64Const(NULL_BITS), I64Eq,
        If(BlockType::Empty),
        I64Const((-1.0_f64).to_bits().cast_signed()), Return,
        End,
        LocalGet(result), I32Const(static_key(strings, "index")), Call(helpers.get),
    );
}

/// `RegExp.prototype[@@matchAll](string)` (§22.2.6.9): `R` must be an
/// object; `S = ToString(string)`; `C = SpeciesConstructor(R, %RegExp%)`;
/// `flags = ToString(Get(R, "flags"))`; `matcher = Construct(C, «R,
/// flags»)`; `Set(matcher, "lastIndex", ToLength(Get(R, "lastIndex")))`;
/// then `CreateRegExpStringIterator(matcher, S, global, fullUnicode)` with
/// both read from `flags`.
fn emit_match_all(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let jsval = LocalClass::Jsval;
    let (r, s, c, flags, matcher) = (
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
    );
    let obj = function.local(LocalClass::Base);
    let bits = function.local(LocalClass::Raw(ValType::I32));
    let last_index = function.local(LocalClass::Raw(ValType::F64));
    this_object(function, r, MATCH_ALL_KEY, strings, helpers);
    string_arg(function, frame, s, helpers);
    species_constructor(function, frame, [r, c], strings, helpers);
    read_flags(function, r, [flags, bits], strings, helpers);
    emit_node(
        &construct2(frame, c, [r, flags]),
        function,
        frame.scratch(),
        strings,
        helpers,
    );
    wasm!(function; LocalSet(matcher));
    return_if_pending(function);
    let bail: Bail<'_> = &return_if_pending;
    last_index_to_length(function, [r, last_index], bail, strings, helpers);
    set_last_index(
        function,
        matcher,
        |f| wasm!(f; LocalGet(last_index), I64ReinterpretF64),
        bail,
        strings,
        helpers,
    );
    let header = TYPE_OBJECT | (i32::from(abi::CLASS_ITERATOR) << 24);
    let proto = intrinsic_bits(Intrinsic::RegExpStringIteratorPrototype, helpers);
    emit_alloc_const(function, helpers, RX_ITER_BLOCK_SIZE);
    wasm!(function;
        LocalTee(obj), I32Const(header), I32Store(m32(0)),
        LocalGet(obj), I32Const(0), I32Store(m32(abi::OBJ_PROPS_OFFSET)),
        LocalGet(obj), I64Const(proto), I64Store(m64(abi::OBJ_PROTO_OFFSET)),
        LocalGet(obj), LocalGet(matcher), I64Store(m64(RX_ITER_REGEXP_OFFSET)),
        LocalGet(obj), I32Const(0), I32Store(m32(RX_ITER_INDEX_OFFSET)),
        // The kind byte, the state bits (`[[Global]]`, `[[Unicode]]`) and
        // two pad bytes.
        LocalGet(obj), LocalGet(bits), I32Const(8), I32Shl, I32Const(RX_ITER_KIND), I32Or,
        I32Store(m32(RX_ITER_KIND_OFFSET)),
        LocalGet(obj), LocalGet(s), I64Store(m64(RX_ITER_STRING_OFFSET)),
        LocalGet(obj), I64Const(UNDEFINED_BITS), I64Store(m64(RX_ITER_SPARE_OFFSET)),
        LocalGet(obj),
    );
    box_heap(function);
}

/// `%RegExpStringIteratorPrototype%.next()` (§22.2.9.2.1, the generator of
/// `CreateRegExpStringIterator`): `this` must be a `RegExp` String Iterator
/// (else `TypeError`), not running (`GeneratorValidate`); once done it
/// yields `{ value: undefined, done: true }`. Otherwise `match =
/// RegExpExec(R, S)`: `null` completes; without `[[Global]]` the match is
/// yielded once, then the iterator completes; with it, an empty match
/// advances `lastIndex` before the match is yielded. A throw completes the
/// iterator.
fn emit_iterator_next(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let jsval = LocalClass::Jsval;
    let (this, r, s, m) = (
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
        function.local(jsval),
    );
    let matched = function.local(LocalClass::Base);
    let bits = function.local(LocalClass::Raw(ValType::I32));
    // The state byte of the iterator (rooted by `this`) := the i32 pushed
    // by `value`.
    let store_bits = move |f: &mut FnBuilder<'_>, value: i32| {
        wasm!(f;
            LocalGet(this), I32WrapI64, LocalGet(bits), I32Const(value), I32Or,
            I32Store8(m8(RX_ITER_BITS_OFFSET)),
        );
    };
    // A throw while running completes the iterator.
    let bail = move |f: &mut FnBuilder<'_>| {
        wasm!(f; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        store_bits(f, ITER_DONE);
        wasm!(f; I64Const(UNDEFINED_BITS), Return, End);
    };
    let done = |f: &mut FnBuilder<'_>| {
        emit_node(
            &iter_result(IrNode::Undefined, true),
            f,
            frame.scratch(),
            strings,
            helpers,
        );
    };
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(this));
    emit_is_wrapper(function, this, abi::CLASS_ITERATOR);
    wasm!(function;
        If(BlockType::Result(ValType::I32)),
        LocalGet(this), I32WrapI64, I32Load8U(m8(RX_ITER_KIND_OFFSET)),
        I32Const(RX_ITER_KIND), I32Eq,
        Else, I32Const(0), End,
        I32Eqz, If(BlockType::Empty),
    );
    throw_type_error(function, frame, NEXT_INCOMPATIBLE, strings, helpers);
    wasm!(function;
        End,
        LocalGet(this), I32WrapI64, I32Load8U(m8(RX_ITER_BITS_OFFSET)), LocalTee(bits),
        I32Const(ITER_RUNNING), I32And,
        If(BlockType::Empty),
    );
    throw_type_error(function, frame, GENERATOR_RUNNING, strings, helpers);
    wasm!(function;
        End,
        LocalGet(bits), I32Const(ITER_DONE), I32And,
        If(BlockType::Empty),
    );
    done(function);
    wasm!(function;
        Return,
        End,
        LocalGet(this), I32WrapI64, I64Load(m64(RX_ITER_REGEXP_OFFSET)), LocalSet(r),
        LocalGet(this), I32WrapI64, I64Load(m64(RX_ITER_STRING_OFFSET)), LocalSet(s),
    );
    store_bits(function, ITER_RUNNING);
    wasm!(function;
        LocalGet(r), LocalGet(s), Call(helpers.rx_exec_generic()), LocalSet(m),
    );
    bail(function);
    wasm!(function; LocalGet(m), I64Const(NULL_BITS), I64Eq, If(BlockType::Empty));
    store_bits(function, ITER_DONE);
    done(function);
    wasm!(function;
        Return,
        End,
        LocalGet(bits), I32Const(ITER_GLOBAL), I32And,
        If(BlockType::Empty),
    );
    match_string(function, [m, matched], &bail, helpers);
    advance_on_empty(function, [r, s, matched, bits], &bail, strings, helpers);
    store_bits(function, 0);
    wasm!(function; Else);
    store_bits(function, ITER_DONE);
    wasm!(function; End);
    emit_node(
        &iter_result(IrNode::Local(m), false),
        function,
        frame.scratch(),
        strings,
        helpers,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iterator_state_bits_are_disjoint_and_fit_the_bits_byte() {
        let all = [ITER_GLOBAL, FLAGS_UNICODE, ITER_DONE, ITER_RUNNING];
        assert_eq!(all.iter().fold(0, |acc, bit| acc | bit), 15);
        assert_eq!(all.iter().map(|bit| bit.count_ones()).sum::<u32>(), 4);
        assert_eq!(RX_ITER_BITS_OFFSET, RX_ITER_KIND_OFFSET + 1);
        assert_eq!(RX_ITER_SPARE_OFFSET + 8, RX_ITER_BLOCK_SIZE.cast_unsigned());
    }
}
