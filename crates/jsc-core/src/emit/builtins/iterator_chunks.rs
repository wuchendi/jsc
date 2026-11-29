//! The iterator-chunking helpers `Iterator.prototype.chunks` /
//! `Iterator.prototype.windows` and the eager `Iterator.prototype.includes`
//! / `Iterator.prototype.join` (DESIGN.md §7.9).
//!
//! A chunking helper is a lazy helper object ([`super::iterator`]) of kind
//! [`CHUNKS_KIND`] / [`WINDOWS_KIND`]: the size (an integral `f64` in
//! `[1, 2^32 - 1]`) sits in the counter slot `@48`, a `windows` helper's
//! undersized mode in the callback slot `@56` (`true` = `"allow-partial"`),
//! and `@16` (a traced jsval slot) is `true` while no buffer exists,
//! `undefined` once the helper is suspended at the final, partial yield
//! after the underlying iterator finished (its `return()` then closes
//! nothing), or (`windows`) the internal buffer array between steps. The
//! collector traces `@16` / `@32` / `@40` of every helper kind, so it needs
//! no new arm.

use super::iter::guarded;
use super::iterator::{
    Abrupt, CHUNKS_KIND, COMPLETED, EAGER_NOT_OBJECT, HELPER_CALLBACK_OFFSET,
    HELPER_COUNTER_OFFSET, HELPER_NOT_OBJECT, Helper, MAX_SAFE_INTEGER, WRAP_ITERATED_OFFSET,
    call_protocol, close_pending, done_result, finish, m64, raise_type, set_state, step,
    step_value, yield_value,
};
use super::iterator_zip::{array_len, load_elem, push};
#[allow(clippy::wildcard_imports)]
use super::*;

/// A `chunks` / `windows` size that is not an integral Number.
const SIZE_NOT_INTEGRAL: CalleeErrorText<'static> = [
    "Iterator helper size must be an integral Number",
    "TypeError: Iterator helper size must be an integral Number",
];

/// A `chunks` / `windows` size outside `[1, 2^32 - 1]`.
const SIZE_RANGE: CalleeErrorText<'static> = [
    "Iterator helper size must be in [1, 2^32 - 1]",
    "RangeError: Iterator helper size must be in [1, 2^32 - 1]",
];

/// A `windows` undersized mode other than the two strings.
const BAD_UNDERSIZED: CalleeErrorText<'static> = [
    "undersized must be \"only-full\" or \"allow-partial\"",
    "TypeError: undersized must be \"only-full\" or \"allow-partial\"",
];

/// An `includes` `skippedElements` that is not a Number, `NaN` or a
/// non-integral finite Number.
const SKIP_NOT_INTEGRAL: CalleeErrorText<'static> = [
    "skippedElements must be an integral Number or Infinity",
    "TypeError: skippedElements must be an integral Number or Infinity",
];

/// An `includes` `skippedElements` that is `-Infinity`, negative or past
/// `2^53 - 1`.
const SKIP_RANGE: CalleeErrorText<'static> = [
    "skippedElements must be Infinity or an integer in [0, 2^53 - 1]",
    "RangeError: skippedElements must be Infinity or an integer in [0, 2^53 - 1]",
];

/// The two `windows` undersized modes.
const ONLY_FULL: &str = "only-full";
/// See [`ONLY_FULL`].
const ALLOW_PARTIAL: &str = "allow-partial";

/// The static strings of `chunks` / `windows`, interned only behind their
/// name gate (DESIGN.md §6.4).
pub(super) const CHUNK_STRINGS: [&str; 12] = [
    HELPER_NOT_OBJECT[5][0],
    HELPER_NOT_OBJECT[5][1],
    HELPER_NOT_OBJECT[6][0],
    HELPER_NOT_OBJECT[6][1],
    SIZE_NOT_INTEGRAL[0],
    SIZE_NOT_INTEGRAL[1],
    SIZE_RANGE[0],
    SIZE_RANGE[1],
    BAD_UNDERSIZED[0],
    BAD_UNDERSIZED[1],
    ONLY_FULL,
    ALLOW_PARTIAL,
];

/// The static strings of `includes` / `join`, interned only behind their
/// name gate (DESIGN.md §6.4).
pub(super) const SEARCH_STRINGS: [&str; 8] = [
    EAGER_NOT_OBJECT[6][0],
    EAGER_NOT_OBJECT[6][1],
    EAGER_NOT_OBJECT[7][0],
    EAGER_NOT_OBJECT[7][1],
    SKIP_NOT_INTEGRAL[0],
    SKIP_NOT_INTEGRAL[1],
    SKIP_RANGE[0],
    SKIP_RANGE[1],
];

/// The keys the bodies look up, interned with or without the gates (other
/// families share them).
pub(super) const KEYS: [&str; 4] = ["", ",", "next", "value"];

/// The IR fragments the bodies emit, for the static-string scan: each only
/// behind its name gate.
pub(super) fn fragments(gates: NameGates) -> Vec<IrNode> {
    [
        (NameGate::IteratorChunks, SIZE_RANGE),
        (NameGate::IteratorSearch, SKIP_RANGE),
    ]
    .into_iter()
    .filter(|&(gate, _)| gates.open(gate))
    .map(|(_, text)| range_error(text))
    .collect()
}

/// The `RangeError` of `text`.
fn range_error(text: CalleeErrorText<'static>) -> IrNode {
    IrNode::error_object(
        ErrorKind::RangeError,
        Some(IrNode::Str(text[0].into())),
        IrNode::Str(text[1].into()),
    )
}

/// Throw the `RangeError` of `text`, leaving it pending (no return).
fn raise_range(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    text: CalleeErrorText<'static>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    guarded(function, helpers, |function| {
        emit_throw_error(
            &range_error(text),
            function,
            frame.scratch(),
            strings,
            helpers,
        );
    });
}

/// The locals of [`validate`].
pub(super) struct Validate {
    /// The receiver (i64), closed on a failure.
    pub(super) o: u32,
    /// The size argument (i64) on entry; on exit the jsval for the
    /// helper's callback slot (`windows`: `true` = `"allow-partial"`).
    pub(super) arg: u32,
    /// The exception set aside while closing (i64).
    pub(super) saved: u32,
    /// An i64 temp.
    pub(super) tmp: u32,
    /// Receives the size (f64).
    pub(super) size: u32,
    /// `windows` (reads `undersized`) rather than `chunks`.
    pub(super) windows: bool,
}

/// The argument validation of `chunks(chunkSize)` / `windows(windowSize,
/// undersized)`, no coercion anywhere: a size that is not a Number, `NaN`,
/// `±Infinity` or non-integral is a `TypeError`, one outside `[1, 2^32 -
/// 1]` a `RangeError`; then (`windows`) `undersized` must be `undefined`
/// (`"only-full"`) or one of the strings `"only-full"` / `"allow-partial"`,
/// else a `TypeError`. Each failure closes the receiver under the throw.
pub(super) fn validate(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    v: &Validate,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let Validate {
        o,
        arg,
        saved,
        tmp,
        size,
        windows,
    } = *v;
    emit_is_number(function, arg);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    raise_type(function, frame, SIZE_NOT_INTEGRAL, strings, helpers);
    close_pending(function, o, saved, helpers);
    // `x - trunc(x)` is `0` exactly for the finite integers (`NaN` for
    // `NaN` and `±Infinity`).
    wasm!(function;
        End,
        LocalGet(arg), F64ReinterpretI64, LocalTee(size),
        LocalGet(size), F64Trunc, F64Sub, F64Const(Ieee64::from(0.0)), F64Ne,
        If(BlockType::Empty),
    );
    raise_type(function, frame, SIZE_NOT_INTEGRAL, strings, helpers);
    close_pending(function, o, saved, helpers);
    wasm!(function;
        End,
        LocalGet(size), F64Const(Ieee64::from(1.0)), F64Lt,
        LocalGet(size), F64Const(Ieee64::from(4_294_967_295.0)), F64Gt, I32Or,
        If(BlockType::Empty),
    );
    raise_range(function, frame, SIZE_RANGE, strings, helpers);
    close_pending(function, o, saved, helpers);
    wasm!(function; End, I64Const(FALSE_BITS), LocalSet(arg));
    if !windows {
        return;
    }
    frame.arg(function, 1);
    wasm!(function;
        LocalTee(tmp), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
        I64Const(UNDEFINED_BITS), LocalSet(arg),
    );
    for (name, flag) in [(ONLY_FULL, FALSE_BITS), (ALLOW_PARTIAL, TRUE_BITS)] {
        wasm!(function; LocalGet(tmp));
        push_str(function, strings, name);
        wasm!(function;
            Call(helpers.same_value_zero), If(BlockType::Empty),
            I64Const(flag), LocalSet(arg),
            End,
        );
    }
    wasm!(function; LocalGet(arg), I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty));
    raise_type(function, frame, BAD_UNDERSIZED, strings, helpers);
    close_pending(function, o, saved, helpers);
    wasm!(function; End, End);
}

/// Push the helper's size (`f64`).
fn load_size(function: &mut FnBuilder<'_>, n: Helper) {
    wasm!(function; LocalGet(n.h), F64Load(m64(HELPER_COUNTER_OFFSET)));
}

/// Store `undefined` into the helper's `@16`: suspended at the final yield.
fn mark_exhausted(function: &mut FnBuilder<'_>, n: Helper) {
    wasm!(function;
        LocalGet(n.h), I64Const(UNDEFINED_BITS), I64Store(m64(WRAP_ITERATED_OFFSET)),
    );
}

/// Complete the helper when its `@16` is `undefined` (resumed after the
/// final yield).
fn finish_if_exhausted(
    function: &mut FnBuilder<'_>,
    n: Helper,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(n.h), I64Load(m64(WRAP_ITERATED_OFFSET)), LocalTee(n.tmp),
        I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty),
    );
    finish(function, n, frame, strings, helpers);
    wasm!(function; End);
}

/// Box the array whose base is in i32 local `arr` into i64 local `out`.
fn box_array(function: &mut FnBuilder<'_>, arr: u32, out: u32) {
    wasm!(function; LocalGet(arr), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(out));
}

/// `chunks`: a fresh array of the next `size` underlying values; when the
/// underlying iterator finishes first, the values gathered so far (when
/// any) as the final yield, after which the helper completes without
/// stepping or closing anything. A throw from the underlying iterator
/// completes the helper and propagates.
pub(super) fn next_chunks(
    function: &mut FnBuilder<'_>,
    n: Helper,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let buf = frame.base(1);
    finish_if_exhausted(function, n, frame, strings, helpers);
    wasm!(function;
        I32Const(0), Call(helpers.new_array()), LocalSet(buf),
        Loop(BlockType::Empty),
    );
    step(function, n, (n.it, n.next), Abrupt::Propagate, helpers);
    wasm!(function; If(BlockType::Empty));
    array_len(function, buf);
    wasm!(function; If(BlockType::Empty));
    mark_exhausted(function, n);
    box_array(function, buf, n.v);
    yield_value(function, n, n.v, frame, strings, helpers);
    wasm!(function; End);
    finish(function, n, frame, strings, helpers);
    wasm!(function; End);
    step_value(function, n, Abrupt::Propagate, strings, helpers);
    push(function, buf, n.v, helpers);
    array_len(function, buf);
    wasm!(function; F64ConvertI32U);
    load_size(function, n);
    wasm!(function; F64Eq, If(BlockType::Empty));
    box_array(function, buf, n.v);
    yield_value(function, n, n.v, frame, strings, helpers);
    wasm!(function; End, Br(0), End);
}

/// `windows`: the internal buffer (`@16`, never exposed) drops its first
/// value once full and takes the next underlying value; each full buffer
/// is yielded as a fresh copy. When the underlying iterator finishes, an
/// `"allow-partial"` helper whose buffer never filled yields it (the final
/// yield, as for `chunks`); otherwise the helper completes. A throw from
/// the underlying iterator completes the helper and propagates.
pub(super) fn next_windows(
    function: &mut FnBuilder<'_>,
    n: Helper,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (b, w) = (frame.base(1), frame.base(2));
    let (len, i) = (frame.w32(0), frame.w32(1));
    wasm!(function; Loop(BlockType::Empty));
    finish_if_exhausted(function, n, frame, strings, helpers);
    step(function, n, (n.it, n.next), Abrupt::Propagate, helpers);
    // Done: `"allow-partial"` with a buffer (`n.tmp` is not `true`) that
    // never filled yields it.
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(n.h), I64Load(m64(HELPER_CALLBACK_OFFSET)), I64Const(TRUE_BITS), I64Eq,
        LocalGet(n.tmp), I64Const(TRUE_BITS), I64Ne, I32And,
        If(BlockType::Empty),
        LocalGet(n.tmp), I32WrapI64, LocalSet(b),
    );
    array_len(function, b);
    wasm!(function; F64ConvertI32U);
    load_size(function, n);
    wasm!(function; F64Lt, If(BlockType::Empty));
    mark_exhausted(function, n);
    yield_value(function, n, n.tmp, frame, strings, helpers);
    wasm!(function; End, End);
    finish(function, n, frame, strings, helpers);
    wasm!(function; End);
    step_value(function, n, Abrupt::Propagate, strings, helpers);
    // The next buffer: the old one past its first value when full, then
    // the new value.
    wasm!(function;
        I32Const(0), Call(helpers.new_array()), LocalSet(w),
        LocalGet(n.tmp), I64Const(TRUE_BITS), I64Ne, If(BlockType::Empty),
        LocalGet(n.tmp), I32WrapI64, LocalSet(b),
    );
    array_len(function, b);
    wasm!(function; LocalTee(len), F64ConvertI32U);
    load_size(function, n);
    wasm!(function; F64Eq, LocalSet(i));
    count_loop(function, i, len, |function| {
        wasm!(function; LocalGet(w));
        load_elem(function, b, i);
        wasm!(function; Call(helpers.array_push), Drop);
    });
    wasm!(function; End);
    push(function, w, n.v, helpers);
    box_array(function, w, n.tmp);
    wasm!(function; LocalGet(n.h), LocalGet(n.tmp), I64Store(m64(WRAP_ITERATED_OFFSET)));
    array_len(function, w);
    wasm!(function; LocalTee(len), F64ConvertI32U);
    load_size(function, n);
    wasm!(function;
        F64Eq, If(BlockType::Empty),
        I32Const(0), Call(helpers.new_array()), LocalSet(b),
        I32Const(0), LocalSet(i),
    );
    count_loop(function, i, len, |function| {
        wasm!(function; LocalGet(b));
        load_elem(function, w, i);
        wasm!(function; Call(helpers.array_push), Drop);
    });
    box_array(function, b, n.v);
    yield_value(function, n, n.v, frame, strings, helpers);
    wasm!(function; End, Br(0), End);
}

/// The `return()` of a `chunks` / `windows` helper (i32 local `kind`)
/// suspended at its final yield (`@16` `undefined`): the underlying
/// iterator already finished, so the helper completes without closing it
/// and returns `{ value: undefined, done: true }`. Any other helper falls
/// through.
pub(super) fn return_exhausted(
    function: &mut FnBuilder<'_>,
    n: Helper,
    kind: u32,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(kind), I32Const(CHUNKS_KIND), I32Sub, I32Const(2), I32LtU,
        If(BlockType::Result(ValType::I32)),
        LocalGet(n.h), I64Load(m64(WRAP_ITERATED_OFFSET)), I64Const(UNDEFINED_BITS), I64Eq,
        Else, I32Const(0), End,
        If(BlockType::Empty),
    );
    set_state(function, n, COMPLETED);
    emit_node(&done_result(), function, frame.scratch(), strings, helpers);
    wasm!(function; Return, End);
}

/// Throw `EAGER_NOT_OBJECT[index]` unless `this` (read into i64 `o`) is an
/// object.
fn this_object(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    o: u32,
    index: usize,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(o));
    emit_is_object(function, o);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, EAGER_NOT_OBJECT[index], strings, helpers);
    wasm!(function; End);
}

/// `IteratorStepValue` of the record i64 `o` / `next` into i64 `v` (the
/// step result in i64 `r`), branching to label depth `done` once done; a
/// throw propagates (no close).
fn step_direct(
    function: &mut FnBuilder<'_>,
    (o, next, r, v): (u32, u32, u32, u32),
    done: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    call_protocol(function, ProtocolOp::Step, o, Some(next), helpers);
    wasm!(function; LocalSet(r));
    return_if_pending(function);
    wasm!(function;
        LocalGet(r), I64Const(HOLE_BITS), I64Eq, BrIf(done),
        LocalGet(r), I32Const(static_key(strings, "value")), Call(helpers.get), LocalSet(v),
    );
    return_if_pending(function);
}

/// `Iterator.prototype.includes(searchElement, skippedElements)`: `this`
/// must be an object; `skippedElements` is `undefined` (`0`) or a Number,
/// never coerced: `+Infinity` skips everything, `-Infinity` is a
/// `RangeError`, `NaN` or a non-integral value a `TypeError`, a negative
/// integer or one past `2^53 - 1` a `RangeError`, each closing `this`; then
/// `GetIteratorDirect(this)` (`next` read once) and the values past the
/// skipped ones are compared with `SameValueZero`: a match closes the
/// iterator (normal completion) and returns `true`, exhaustion returns
/// `false`. A throw from stepping or reading a value propagates.
pub(super) fn emit_includes(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (o, search, next, saved) = (frame.i64(0), frame.i64(1), frame.i64(2), frame.i64(3));
    let (skip, r, v) = (frame.y64(0), frame.y64(1), frame.y64(2));
    let (to_skip, skipped) = (frame.yf64(0), frame.yf64(1));
    this_object(function, frame, o, 6, strings, helpers);
    frame.arg(function, 0);
    wasm!(function; LocalSet(search));
    frame.arg(function, 1);
    wasm!(function;
        LocalSet(skip),
        F64Const(Ieee64::from(0.0)), LocalSet(to_skip),
        LocalGet(skip), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
    );
    emit_is_number(function, skip);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    raise_type(function, frame, SKIP_NOT_INTEGRAL, strings, helpers);
    close_pending(function, o, saved, helpers);
    wasm!(function;
        End,
        LocalGet(skip), F64ReinterpretI64, LocalTee(to_skip),
        F64Const(Ieee64::from(f64::NEG_INFINITY)), F64Eq, If(BlockType::Empty),
    );
    raise_range(function, frame, SKIP_RANGE, strings, helpers);
    close_pending(function, o, saved, helpers);
    // `+Infinity` passes; otherwise `x - trunc(x)` is `0` exactly for the
    // finite integers.
    wasm!(function;
        End,
        LocalGet(to_skip), F64Const(Ieee64::from(f64::INFINITY)), F64Ne,
        LocalGet(to_skip), LocalGet(to_skip), F64Trunc, F64Sub, F64Const(Ieee64::from(0.0)), F64Ne,
        I32And, If(BlockType::Empty),
    );
    raise_type(function, frame, SKIP_NOT_INTEGRAL, strings, helpers);
    close_pending(function, o, saved, helpers);
    wasm!(function;
        End,
        LocalGet(to_skip), F64Const(Ieee64::from(0.0)), F64Lt,
        LocalGet(to_skip), F64Const(Ieee64::from(MAX_SAFE_INTEGER)), F64Gt,
        LocalGet(to_skip), F64Const(Ieee64::from(f64::INFINITY)), F64Ne, I32And,
        I32Or, If(BlockType::Empty),
    );
    raise_range(function, frame, SKIP_RANGE, strings, helpers);
    close_pending(function, o, saved, helpers);
    wasm!(function;
        End,
        End,
        LocalGet(o), I32Const(static_key(strings, "next")), Call(helpers.get), LocalSet(next),
    );
    return_if_pending(function);
    wasm!(function;
        F64Const(Ieee64::from(0.0)), LocalSet(skipped),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    step_direct(function, (o, next, r, v), 1, strings, helpers);
    wasm!(function;
        LocalGet(skipped), LocalGet(to_skip), F64Lt, If(BlockType::Empty),
        LocalGet(skipped), F64Const(Ieee64::from(1.0)), F64Add, LocalSet(skipped),
        Br(1),
        End,
        LocalGet(v), LocalGet(search), Call(helpers.same_value_zero), If(BlockType::Empty),
    );
    call_protocol(function, ProtocolOp::Close, o, None, helpers);
    wasm!(function; Drop);
    return_if_pending(function);
    wasm!(function;
        I64Const(TRUE_BITS), Return,
        End,
        Br(0),
        End, End,
        I64Const(FALSE_BITS),
    );
}

/// `Iterator.prototype.join(separator)`: `this` must be an object; the
/// separator is `","` when `undefined`, else `ToString(separator)` (a throw
/// closes `this`); then `GetIteratorDirect(this)` (`next` read once) and
/// the values are joined, `undefined` / `null` as `""`, any other through
/// `ToString` (a throw closes the iterator). A throw from stepping or
/// reading a value propagates.
pub(super) fn emit_join(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (o, sep_v, next, saved) = (frame.i64(0), frame.i64(1), frame.i64(2), frame.i64(3));
    let (r, v) = (frame.y64(0), frame.y64(1));
    let (acc, sep, s) = (frame.base(0), frame.base(1), frame.base(2));
    let first = frame.w32(0);
    this_object(function, frame, o, 7, strings, helpers);
    frame.arg(function, 0);
    wasm!(function;
        LocalTee(sep_v), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Result(ValType::I32)),
        I32Const(static_key(strings, ",")),
        Else,
        LocalGet(sep_v), Call(helpers.to_str()),
        End,
        LocalSet(sep),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    close_pending(function, o, saved, helpers);
    wasm!(function;
        End,
        LocalGet(o), I32Const(static_key(strings, "next")), Call(helpers.get), LocalSet(next),
    );
    return_if_pending(function);
    wasm!(function;
        I32Const(static_key(strings, "")), LocalSet(acc),
        I32Const(1), LocalSet(first),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    step_direct(function, (o, next, r, v), 1, strings, helpers);
    wasm!(function;
        LocalGet(first), I32Eqz,
        If(BlockType::Empty), LocalGet(acc), LocalGet(sep), Call(helpers.concat), LocalSet(acc), End,
        I32Const(0), LocalSet(first),
    );
    emit_is_nullish(function, v);
    wasm!(function;
        I32Eqz, If(BlockType::Empty),
        LocalGet(v), Call(helpers.to_str()), LocalSet(s),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    close_pending(function, o, saved, helpers);
    wasm!(function;
        End,
        LocalGet(acc), LocalGet(s), Call(helpers.concat), LocalSet(acc),
        End,
        Br(0),
        End, End,
        LocalGet(acc), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
    );
}
