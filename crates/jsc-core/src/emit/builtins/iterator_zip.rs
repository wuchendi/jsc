//! `Iterator.concat` (iterator sequencing) and `Iterator.zip` /
//! `Iterator.zipKeyed` (joint iteration), DESIGN.md §7.9. Their results are
//! `%IteratorHelperPrototype%` objects ([`super::iterator`]) of their own
//! `kind` bytes, keeping only the head's three traced jsval slots (DESIGN.md
//! §5.4: `@16`, `@32`, `@40`) so the collector needs no new arm:
//!
//! - a concat helper ([`CONCAT_KIND`]) holds the `[item, @@iterator method]`
//!   pairs (an internal array) at `@16`, the open inner iterator record at
//!   `@32` / `@40` (`undefined` while none is open), and the index of the
//!   next pair to open (`i32`) at `@48`;
//! - a zip helper ([`ZIP_KIND`]) holds the iterators at `@16` (an internal
//!   array; a finished or removed iterator reads `undefined`), their `next`
//!   methods at `@32`, the padding values followed (for `zipKeyed`) by the
//!   keys at `@40`, then the mode (`i32`) at `@48` and the keyed flag
//!   (`i32`) at `@52`.
//!
//! Closing several iterators follows `IteratorCloseAll`: reverse order, the
//! first throw wins and every later `return` is still called.

use super::iterator::{
    Abrupt, COMPLETED, CONCAT_KIND, FROM_NOT_CALLABLE, Flattenable, HELPER_STATE_OFFSET, Helper,
    RUNNING, SUSPENDED_START, WRAP_ITERATED_OFFSET, WRAP_KIND_OFFSET, ZIP_KIND, call_protocol,
    done_result, emit_flattenable, finish, if_abrupt, m32, m64, raise_type, set_state, yield_value,
};
#[allow(clippy::wildcard_imports)]
use super::*;

/// Offset of a concat helper's pair list / a zip helper's iterator list.
const LIST_OFFSET: u64 = WRAP_ITERATED_OFFSET;
/// Offset of a concat helper's inner `[[Iterator]]` / a zip helper's
/// `next` list.
const SECOND_OFFSET: u64 = 32;
/// Offset of a concat helper's inner `[[NextMethod]]` / a zip helper's
/// padding-and-keys list.
const THIRD_OFFSET: u64 = 40;
/// Offset of a concat helper's next pair index / a zip helper's mode.
const WORD_OFFSET: u64 = 48;
/// Offset of a zip helper's keyed flag.
const KEYED_OFFSET: u64 = 52;
/// Byte size of a concat or zip helper block.
const BLOCK_SIZE: i32 = 56;

/// Mode `"shortest"`.
const SHORTEST: i32 = 0;
/// Mode `"longest"`.
const LONGEST: i32 = 1;
/// Mode `"strict"`.
const STRICT: i32 = 2;

/// `Iterator.concat` of a non-object item.
const CONCAT_NOT_OBJECT: CalleeErrorText<'static> = [
    "Iterator.concat item is not an object",
    "TypeError: Iterator.concat item is not an object",
];

/// `Iterator.concat` of an item without an `@@iterator` method.
const CONCAT_NOT_ITERABLE: CalleeErrorText<'static> = [
    "Iterator.concat item is not iterable",
    "TypeError: Iterator.concat item is not iterable",
];

/// `Iterator.zip` / `zipKeyed` of a non-object, by keyed.
const ZIP_NOT_OBJECT: [CalleeErrorText<'static>; 2] = [
    [
        "Iterator.zip called on non-object",
        "TypeError: Iterator.zip called on non-object",
    ],
    [
        "Iterator.zipKeyed called on non-object",
        "TypeError: Iterator.zipKeyed called on non-object",
    ],
];

/// An `options` argument that is neither `undefined` nor an object.
const OPTIONS_NOT_OBJECT: CalleeErrorText<'static> = [
    "Iterator.zip options is not an object",
    "TypeError: Iterator.zip options is not an object",
];

/// A `mode` other than `"shortest"`, `"longest"` and `"strict"`.
const BAD_MODE: CalleeErrorText<'static> = [
    "Iterator.zip mode must be shortest, longest or strict",
    "TypeError: Iterator.zip mode must be shortest, longest or strict",
];

/// A `padding` that is neither `undefined` nor an object.
const PADDING_NOT_OBJECT: CalleeErrorText<'static> = [
    "Iterator.zip padding is not an object",
    "TypeError: Iterator.zip padding is not an object",
];

/// An iterable (or `zipKeyed` value) that is not an object (strings
/// included).
const VALUE_NOT_OBJECT: CalleeErrorText<'static> = [
    "Iterator.zip iterable is not an object",
    "TypeError: Iterator.zip iterable is not an object",
];

/// `"strict"` mode over iterators of different lengths.
const STRICT_MISMATCH: CalleeErrorText<'static> = [
    "Iterator.zip strict mode: iterators have different lengths",
    "TypeError: Iterator.zip strict mode: iterators have different lengths",
];

/// The mode names, by mode code.
const MODES: [&str; 3] = ["shortest", "longest", "strict"];

/// The static strings of `Iterator.concat` / `zip` / `zipKeyed`, interned
/// only behind their name gate (DESIGN.md §6.4).
pub(super) const STRINGS: [&str; 23] = [
    CONCAT_NOT_OBJECT[0],
    CONCAT_NOT_OBJECT[1],
    CONCAT_NOT_ITERABLE[0],
    CONCAT_NOT_ITERABLE[1],
    ZIP_NOT_OBJECT[0][0],
    ZIP_NOT_OBJECT[0][1],
    ZIP_NOT_OBJECT[1][0],
    ZIP_NOT_OBJECT[1][1],
    OPTIONS_NOT_OBJECT[0],
    OPTIONS_NOT_OBJECT[1],
    BAD_MODE[0],
    BAD_MODE[1],
    PADDING_NOT_OBJECT[0],
    PADDING_NOT_OBJECT[1],
    VALUE_NOT_OBJECT[0],
    VALUE_NOT_OBJECT[1],
    STRICT_MISMATCH[0],
    STRICT_MISMATCH[1],
    MODES[0],
    MODES[1],
    MODES[2],
    "mode",
    "padding",
];

/// The keys the bodies look up, interned with or without the gate (other
/// families share them).
pub(super) const KEYS: [&str; 1] = ["value"];

/// Push element `i` (i32 local) of the internal array whose base is in i32
/// local `arr` (never a hole: the lists are filled by `__array_push`).
pub(super) fn load_elem(function: &mut FnBuilder<'_>, arr: u32, i: u32) {
    wasm!(function;
        LocalGet(arr), I32Load(m32(u64::from(abi::ARRAY_ELEMS_OFFSET))),
        LocalGet(i), I32Const(3), I32Shl, I32Add,
        I64Load(m64(u64::from(abi::ELEMS_DATA_OFFSET))),
    );
}

/// Store `undefined` into element `i` (i32 local) of the internal array
/// whose base is in i32 local `arr`.
fn clear_elem(function: &mut FnBuilder<'_>, arr: u32, i: u32) {
    wasm!(function;
        LocalGet(arr), I32Load(m32(u64::from(abi::ARRAY_ELEMS_OFFSET))),
        LocalGet(i), I32Const(3), I32Shl, I32Add,
        I64Const(UNDEFINED_BITS), I64Store(m64(u64::from(abi::ELEMS_DATA_OFFSET))),
    );
}

/// Push the length of the internal array whose base is in i32 local `arr`.
pub(super) fn array_len(function: &mut FnBuilder<'_>, arr: u32) {
    wasm!(function; LocalGet(arr), I32Load(m32(u64::from(abi::ARRAY_LEN_OFFSET))));
}

/// Append the jsval in i64 local `value` to the internal array in `arr`.
pub(super) fn push(function: &mut FnBuilder<'_>, arr: u32, value: u32, helpers: Helpers<'_>) {
    wasm!(function; LocalGet(arr), LocalGet(value), Call(helpers.array_push), Drop);
}

/// Allocate a helper block of `kind` over `%IteratorHelperPrototype%` in
/// state suspended-start into i32 `obj`, storing the jsvals in i64 locals
/// `slots` at `@16` / `@32` / `@40` and the i32 locals `words` at `@48` /
/// `@52` (every traced slot is written before anything else allocates).
fn alloc_helper(
    function: &mut FnBuilder<'_>,
    kind: i32,
    obj: u32,
    slots: [u32; 3],
    words: [u32; 2],
    helpers: Helpers<'_>,
) {
    let header = TYPE_OBJECT | (i32::from(abi::CLASS_ITERATOR) << 24);
    let proto = intrinsic_bits(Intrinsic::IteratorHelperPrototype, helpers);
    emit_alloc_const(function, helpers, BLOCK_SIZE);
    wasm!(function;
        LocalTee(obj),
        I32Const(header), I32Store(m32(0)),
        LocalGet(obj), I32Const(0), I32Store(m32(u64::from(abi::OBJ_PROPS_OFFSET))),
        LocalGet(obj), I64Const(proto), I64Store(m64(u64::from(abi::OBJ_PROTO_OFFSET))),
        LocalGet(obj), LocalGet(slots[0]), I64Store(m64(LIST_OFFSET)),
        LocalGet(obj), I32Const(SUSPENDED_START), I32Store(m32(HELPER_STATE_OFFSET)),
        LocalGet(obj), I32Const(kind), I32Store(m32(WRAP_KIND_OFFSET)),
        LocalGet(obj), LocalGet(slots[1]), I64Store(m64(SECOND_OFFSET)),
        LocalGet(obj), LocalGet(slots[2]), I64Store(m64(THIRD_OFFSET)),
        LocalGet(obj), LocalGet(words[0]), I32Store(m32(WORD_OFFSET)),
        LocalGet(obj), LocalGet(words[1]), I32Store(m32(KEYED_OFFSET)),
    );
}

/// `Iterator.concat(...items)`: each item, in order, must be an object
/// whose `@@iterator` (read once, `GetMethod`) is callable — else a
/// `TypeError` before anything is iterated; the `[item, method]` pairs are
/// kept and opened one at a time by the helper's `next`
/// ([`next_concat`]).
pub(super) fn emit_concat(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (spread, item, method) = (frame.x64(0), frame.i64(0), frame.i64(1));
    let (list_v, undef) = (frame.i64(2), frame.i64(3));
    let (n, i, zero) = (frame.i32(0), frame.i32(1), frame.i32(2));
    let (list, obj) = (frame.base(0), frame.base(1));
    wasm!(function; GlobalGet(SPREAD_ARGS_GLOBAL), LocalSet(spread));
    push_argc(function, frame);
    wasm!(function;
        LocalSet(n),
        I32Const(0), Call(helpers.new_array()), LocalSet(list),
        I32Const(0), LocalSet(i),
    );
    count_loop(function, i, n, |function| {
        arg_at(function, frame, i, spread, item);
        emit_is_object(function, item);
        wasm!(function; I32Eqz, If(BlockType::Empty));
        throw_type_error(function, frame, CONCAT_NOT_OBJECT, strings, helpers);
        wasm!(function;
            End,
            LocalGet(item), I32Const(realm::symbol_addr(WellKnown::Iterator, helpers)),
            Call(helpers.symbol_get()), LocalSet(method),
        );
        return_if_pending(function);
        emit_is_nullish(function, method);
        wasm!(function; If(BlockType::Empty));
        throw_type_error(function, frame, CONCAT_NOT_ITERABLE, strings, helpers);
        wasm!(function; End);
        emit_is_function(function, method, helpers);
        wasm!(function; I32Eqz, If(BlockType::Empty));
        throw_type_error(function, frame, FROM_NOT_CALLABLE, strings, helpers);
        wasm!(function; End);
        push(function, list, item, helpers);
        push(function, list, method, helpers);
    });
    wasm!(function;
        LocalGet(list), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(list_v),
        I64Const(UNDEFINED_BITS), LocalSet(undef),
        I32Const(0), LocalSet(zero),
    );
    alloc_helper(
        function,
        CONCAT_KIND,
        obj,
        [list_v, undef, undef],
        [zero, zero],
        helpers,
    );
    wasm!(function; LocalGet(obj), I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// A concat helper's `next` (state already running): the next value of the
/// open inner iterator; when none is open (or it ends, its result's `value`
/// unread), the next pair is opened (`Call(method, item)`, which must yield
/// an object, then its `next` read once); after the last pair the helper
/// completes. A throw from opening or stepping completes the helper and
/// propagates (nothing is closed).
pub(super) fn next_concat(
    function: &mut FnBuilder<'_>,
    n: Helper,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (index, addr) = (frame.w32(0), frame.w32(1));
    wasm!(function;
        Loop(BlockType::Empty),
        LocalGet(n.h), I64Load(m64(SECOND_OFFSET)), LocalTee(n.m),
        I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty),
        LocalGet(n.h), I32Load(m32(WORD_OFFSET)), LocalTee(index),
        LocalGet(n.h), I64Load(m64(LIST_OFFSET)), I32WrapI64,
        I32Load(m32(u64::from(abi::ARRAY_LEN_OFFSET))), I32Const(1), I32ShrU,
        I32GeU, If(BlockType::Empty),
    );
    finish(function, n, frame, strings, helpers);
    wasm!(function;
        End,
        LocalGet(n.h), LocalGet(index), I32Const(1), I32Add, I32Store(m32(WORD_OFFSET)),
        LocalGet(n.h), I64Load(m64(LIST_OFFSET)), I32WrapI64,
        I32Load(m32(u64::from(abi::ARRAY_ELEMS_OFFSET))),
        LocalGet(index), I32Const(4), I32Shl, I32Add, LocalTee(addr),
        I64Load(m64(u64::from(abi::ELEMS_DATA_OFFSET))), LocalSet(n.v),
        LocalGet(addr), I64Load(m64(u64::from(abi::ELEMS_DATA_OFFSET) + 8)), LocalSet(n.cb),
    );
    call_protocol(function, ProtocolOp::Open, n.v, Some(n.cb), helpers);
    wasm!(function; LocalSet(n.m));
    if_abrupt(function, n, Abrupt::Propagate, helpers);
    wasm!(function;
        LocalGet(n.m), I32Const(static_key(strings, "next")), Call(helpers.get), LocalSet(n.cb),
    );
    if_abrupt(function, n, Abrupt::Propagate, helpers);
    wasm!(function;
        LocalGet(n.h), LocalGet(n.m), I64Store(m64(SECOND_OFFSET)),
        LocalGet(n.h), LocalGet(n.cb), I64Store(m64(THIRD_OFFSET)),
        End,
        LocalGet(n.h), I64Load(m64(THIRD_OFFSET)), LocalSet(n.cb),
    );
    call_protocol(function, ProtocolOp::Step, n.m, Some(n.cb), helpers);
    wasm!(function; LocalSet(n.r));
    if_abrupt(function, n, Abrupt::Propagate, helpers);
    wasm!(function;
        LocalGet(n.r), I64Const(HOLE_BITS), I64Eq, If(BlockType::Empty),
        LocalGet(n.h), I64Const(UNDEFINED_BITS), I64Store(m64(SECOND_OFFSET)),
        Br(1),
        End,
        LocalGet(n.r), I32Const(static_key(strings, "value")), Call(helpers.get), LocalSet(n.v),
    );
    if_abrupt(function, n, Abrupt::Propagate, helpers);
    yield_value(function, n, n.v, frame, strings, helpers);
    wasm!(function; End);
}

/// A concat helper's `return`: before the first `next` the helper just
/// completes (no iterator is open yet); after a yield the open inner
/// iterator is closed (`IteratorClose` under the return completion, a throw
/// from it propagating) and the helper completes. Returns
/// `{ value: undefined, done: true }` from the body.
pub(super) fn return_concat(
    function: &mut FnBuilder<'_>,
    n: Helper,
    state: u32,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(state), I32Const(SUSPENDED_START), I32Eq, If(BlockType::Empty));
    set_state(function, n, COMPLETED);
    emit_node(&done_result(), function, frame.scratch(), strings, helpers);
    wasm!(function; Return, End);
    set_state(function, n, RUNNING);
    wasm!(function;
        LocalGet(n.h), I64Load(m64(SECOND_OFFSET)), LocalTee(n.m),
        I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
    );
    call_protocol(function, ProtocolOp::Close, n.m, None, helpers);
    wasm!(function; Drop, End);
    set_state(function, n, COMPLETED);
    return_if_pending(function);
    emit_node(&done_result(), function, frame.scratch(), strings, helpers);
    wasm!(function; Return);
}

/// The locals of the `IteratorCloseAll` loops of a zip body.
#[derive(Clone, Copy)]
struct CloseAll {
    /// The iterator list (an i32 rooted base).
    iters: u32,
    /// The loop index (i32).
    i: u32,
    /// Whether a throw completion is held (i32).
    held: u32,
    /// The held exception (i64).
    saved: u32,
    /// The iterator being closed (i64).
    it: u32,
}

/// Hold the pending exception, if any and none is held yet, and clear it.
fn hold_pending(function: &mut FnBuilder<'_>, c: CloseAll) {
    wasm!(function;
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
        LocalGet(c.held), I32Eqz, If(BlockType::Empty),
        GlobalGet(EXC_VALUE_GLOBAL), LocalSet(c.saved),
        I32Const(1), LocalSet(c.held),
        End,
        I32Const(0), GlobalSet(EXC_PENDING_GLOBAL),
        End,
    );
}

/// `IteratorCloseAll` of the iterators still in `c.iters` (an `undefined`
/// element is not open), in reverse order, then of `extra` (the input
/// iterator of `Iterator.zip`, opened before them) when given. A pending
/// exception is the throw completion; otherwise the completion is a return
/// and the first throw of a `return` (or of its result check) becomes it.
/// Every later `return` is still called, its throw dropped. The completion's
/// exception, if any, is left pending.
fn close_all(function: &mut FnBuilder<'_>, c: CloseAll, extra: Option<u32>, helpers: Helpers<'_>) {
    wasm!(function; I32Const(0), LocalSet(c.held));
    hold_pending(function, c);
    array_len(function, c.iters);
    wasm!(function;
        LocalSet(c.i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(c.i), I32Eqz, BrIf(1),
        LocalGet(c.i), I32Const(1), I32Sub, LocalSet(c.i),
    );
    load_elem(function, c.iters, c.i);
    wasm!(function; LocalTee(c.it), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty));
    call_protocol(function, ProtocolOp::Close, c.it, None, helpers);
    wasm!(function; Drop);
    hold_pending(function, c);
    wasm!(function; End, Br(0), End, End);
    if let Some(extra) = extra {
        call_protocol(function, ProtocolOp::Close, extra, None, helpers);
        wasm!(function; Drop);
        hold_pending(function, c);
    }
    wasm!(function;
        LocalGet(c.held), If(BlockType::Empty),
        LocalGet(c.saved), GlobalSet(EXC_VALUE_GLOBAL),
        I32Const(1), GlobalSet(EXC_PENDING_GLOBAL),
        End,
    );
}

/// [`close_all`] under the pending exception, then return.
fn close_all_return(
    function: &mut FnBuilder<'_>,
    c: CloseAll,
    extra: Option<u32>,
    helpers: Helpers<'_>,
) {
    close_all(function, c, extra, helpers);
    wasm!(function; I64Const(UNDEFINED_BITS), Return);
}

/// The locals of [`emit_zip`].
#[derive(Clone, Copy)]
struct ZipLocals {
    /// The `iterables` argument (i64).
    iterables: u32,
    /// The `padding` option (i64).
    pad: u32,
    /// The mode code (i32).
    mode: u32,
    /// The `next` list (an i32 rooted base).
    nexts: u32,
    /// The padding-and-keys list (an i32 rooted base).
    aux: u32,
    /// The `zipKeyed` key list (an i32 rooted base).
    keys: u32,
    /// The input / padding iterator (i64).
    input: u32,
    /// Its `next` (i64).
    input_next: u32,
    /// A step result (i64).
    r: u32,
    /// A value (i64).
    v: u32,
    /// An opened iterator (i64).
    it: u32,
    /// Its `next` (i64).
    next: u32,
    /// An `@@iterator` method (i64).
    method: u32,
    /// The iterator count (i32).
    count: u32,
    /// A loop index (i32).
    j: u32,
    /// A flag (i32).
    flag: u32,
}

/// `Iterator.zip(iterables[, options])` (`keyed == false`) /
/// `Iterator.zipKeyed(iterables[, options])`: `iterables` must be an
/// object; `options` is `undefined` or an object (`mode`, then `padding`
/// only for `"longest"`, read in that order); then the iterators are opened
/// (`zip`: `GetIterator(iterables)` stepped to the end, each value through
/// `GetIteratorFlattenable(reject-primitives)`; `zipKeyed`: each own key of
/// `iterables` whose property is enumerable and whose value is not
/// `undefined`), closing those already open on a throw; then the padding
/// (`"longest"`: `undefined`s, or `zip`: the first `n` values of the
/// `padding` iterable, closed when longer; `zipKeyed`: `Get(padding, key)`
/// per key); finally a zip helper ([`next_zip`]).
pub(super) fn emit_zip(
    keyed: bool,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let z = ZipLocals {
        iterables: frame.i64(0),
        pad: frame.i64(1),
        mode: frame.i32(0),
        nexts: frame.base(1),
        aux: frame.base(2),
        keys: frame.base(3),
        input: frame.i64(2),
        input_next: frame.i64(3),
        r: frame.y64(0),
        v: frame.y64(1),
        it: frame.y64(2),
        next: frame.y64(3),
        method: frame.y64(4),
        count: frame.i32(1),
        j: frame.i32(2),
        flag: frame.i32(3),
    };
    let c = CloseAll {
        iters: frame.base(0),
        i: frame.w32(0),
        held: frame.w32(1),
        saved: frame.z64(0),
        it: frame.z64(1),
    };
    if keyed {
        shake::note_listed_values(helpers);
    }
    frame.arg(function, 0);
    wasm!(function; LocalSet(z.iterables));
    frame.arg(function, 1);
    wasm!(function; LocalSet(z.v));
    emit_is_object(function, z.iterables);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(
        function,
        frame,
        ZIP_NOT_OBJECT[usize::from(keyed)],
        strings,
        helpers,
    );
    wasm!(function; End);
    zip_options(function, z, frame, strings, helpers);
    wasm!(function;
        I32Const(0), Call(helpers.new_array()), LocalSet(c.iters),
        I32Const(0), Call(helpers.new_array()), LocalSet(z.nexts),
        I32Const(0), Call(helpers.new_array()), LocalSet(z.aux),
        I32Const(0), Call(helpers.new_array()), LocalSet(z.keys),
    );
    if keyed {
        zip_open_keyed(function, z, c, frame, strings, helpers);
    } else {
        zip_open(function, z, c, frame, strings, helpers);
    }
    array_len(function, c.iters);
    wasm!(function; LocalSet(z.count));
    zip_padding(keyed, function, z, c, frame, strings, helpers);
    if keyed {
        wasm!(function; I32Const(0), LocalSet(z.j));
        count_loop(function, z.j, z.count, |function| {
            load_elem(function, z.keys, z.j);
            wasm!(function; LocalSet(z.v));
            push(function, z.aux, z.v, helpers);
        });
    }
    wasm!(function;
        LocalGet(c.iters), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(z.it),
        LocalGet(z.nexts), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(z.next),
        LocalGet(z.aux), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(z.r),
        I32Const(i32::from(keyed)), LocalSet(z.flag),
    );
    let obj = frame.base(4);
    alloc_helper(
        function,
        ZIP_KIND,
        obj,
        [z.it, z.next, z.r],
        [z.mode, z.flag],
        helpers,
    );
    wasm!(function; LocalGet(obj), I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// `GetOptionsObject(options)` (`options` in `z.v`) into `z.mode` /
/// `z.pad`: `undefined` reads as an empty object; `mode` defaults to
/// `"shortest"` and must be one of the three mode strings; `padding` is
/// read only for `"longest"` and must be `undefined` or an object.
fn zip_options(
    function: &mut FnBuilder<'_>,
    z: ZipLocals,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        I32Const(SHORTEST), LocalSet(z.mode),
        I64Const(UNDEFINED_BITS), LocalSet(z.pad),
        LocalGet(z.v), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
    );
    emit_is_object(function, z.v);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, OPTIONS_NOT_OBJECT, strings, helpers);
    wasm!(function;
        End,
        LocalGet(z.v), I32Const(static_key(strings, "mode")), Call(helpers.get), LocalSet(z.r),
    );
    return_if_pending(function);
    wasm!(function;
        LocalGet(z.r), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
        I32Const(-1), LocalSet(z.mode),
    );
    for (code, name) in (0..).zip(MODES) {
        wasm!(function; LocalGet(z.r));
        push_str(function, strings, name);
        wasm!(function;
            Call(helpers.same_value_zero), If(BlockType::Empty),
            I32Const(code), LocalSet(z.mode),
            End,
        );
    }
    wasm!(function; LocalGet(z.mode), I32Const(0), I32LtS, If(BlockType::Empty));
    throw_type_error(function, frame, BAD_MODE, strings, helpers);
    wasm!(function;
        End,
        End,
        LocalGet(z.mode), I32Const(LONGEST), I32Eq, If(BlockType::Empty),
        LocalGet(z.v), I32Const(static_key(strings, "padding")), Call(helpers.get), LocalSet(z.pad),
    );
    return_if_pending(function);
    emit_is_object(function, z.pad);
    wasm!(function;
        I32Eqz,
        LocalGet(z.pad), I64Const(UNDEFINED_BITS), I64Ne,
        I32And, If(BlockType::Empty),
    );
    throw_type_error(function, frame, PADDING_NOT_OBJECT, strings, helpers);
    wasm!(function; End, End, End);
}

/// `GetIterator(o)` of the jsval in i64 `o` into `z.input` / `z.input_next`
/// (`GetMethod(o, @@iterator)`, its call, which must yield an object, then
/// `next` read once); a throw closes the open iterators (`c.iters`) and
/// returns.
fn zip_get_iterator(
    function: &mut FnBuilder<'_>,
    o: u32,
    z: ZipLocals,
    c: CloseAll,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let abrupt = |function: &mut FnBuilder<'_>| {
        wasm!(function; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        close_all_return(function, c, None, helpers);
        wasm!(function; End);
    };
    wasm!(function;
        LocalGet(o), I32Const(realm::symbol_addr(WellKnown::Iterator, helpers)),
        Call(helpers.symbol_get()), LocalSet(z.method),
    );
    abrupt(function);
    call_protocol(function, ProtocolOp::Open, o, Some(z.method), helpers);
    wasm!(function; LocalSet(z.input));
    abrupt(function);
    wasm!(function;
        LocalGet(z.input), I32Const(static_key(strings, "next")), Call(helpers.get),
        LocalSet(z.input_next),
    );
    abrupt(function);
}

/// `GetIteratorFlattenable(z.v, reject-primitives)` appended to the lists;
/// a throw closes the open iterators (then `extra`) and returns.
fn zip_flatten(
    function: &mut FnBuilder<'_>,
    z: ZipLocals,
    c: CloseAll,
    extra: Option<u32>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let abrupt = |function: &mut FnBuilder<'_>| close_all_return(function, c, extra, helpers);
    let op = Flattenable {
        o: z.v,
        it: z.it,
        next: z.next,
        method: z.method,
        iterate_strings: false,
        not_object: VALUE_NOT_OBJECT,
        abrupt: &abrupt,
    };
    emit_flattenable(function, frame, &op, strings, helpers);
    push(function, c.iters, z.it, helpers);
    push(function, z.nexts, z.next, helpers);
}

/// `Iterator.zip`'s iterators: `GetIterator(iterables)` stepped to the
/// end. A throw from stepping it (or reading a value) closes the opened
/// iterators; a throw from opening one closes them and then the input
/// iterator.
fn zip_open(
    function: &mut FnBuilder<'_>,
    z: ZipLocals,
    c: CloseAll,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    zip_get_iterator(function, z.iterables, z, c, strings, helpers);
    wasm!(function; Block(BlockType::Empty), Loop(BlockType::Empty));
    call_protocol(
        function,
        ProtocolOp::Step,
        z.input,
        Some(z.input_next),
        helpers,
    );
    wasm!(function; LocalSet(z.r), GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
    close_all_return(function, c, None, helpers);
    wasm!(function;
        End,
        LocalGet(z.r), I64Const(HOLE_BITS), I64Eq, BrIf(1),
        LocalGet(z.r), I32Const(static_key(strings, "value")), Call(helpers.get), LocalSet(z.v),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    close_all_return(function, c, None, helpers);
    wasm!(function; End);
    zip_flatten(function, z, c, Some(z.input), frame, strings, helpers);
    wasm!(function; Br(0), End, End);
}

/// `Iterator.zipKeyed`'s iterators: per own key of `iterables`
/// (`[[OwnPropertyKeys]]` order, strings then symbols), its
/// `[[GetOwnProperty]]`; an enumerable one whose `Get` is not `undefined`
/// is kept (key into `z.keys`) and opened. A throw closes the opened
/// iterators.
fn zip_open_keyed(
    function: &mut FnBuilder<'_>,
    z: ZipLocals,
    c: CloseAll,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (all, key) = (frame.base(4), frame.base(5));
    let abrupt = |function: &mut FnBuilder<'_>| {
        wasm!(function; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        close_all_return(function, c, None, helpers);
        wasm!(function; End);
    };
    wasm!(function;
        LocalGet(z.iterables), I32Const(OWN_ALL_KEYS), Call(helpers.own_keys), LocalSet(z.r),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(z.r), I32WrapI64, LocalSet(all), I32Const(0), LocalSet(z.j));
    array_len(function, all);
    wasm!(function; LocalSet(z.count));
    count_loop(function, z.j, z.count, |function| {
        load_elem(function, all, z.j);
        wasm!(function;
            I32Const(1), Call(helpers.to_key), LocalSet(key),
            LocalGet(z.iterables), LocalGet(key), Call(helpers.own_enum()), LocalSet(z.flag),
        );
        abrupt(function);
        wasm!(function;
            LocalGet(z.flag), If(BlockType::Empty),
            LocalGet(z.iterables), LocalGet(key), Call(helpers.get), LocalSet(z.v),
        );
        abrupt(function);
        wasm!(function;
            LocalGet(z.v), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
            LocalGet(key), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(z.r),
        );
        push(function, z.keys, z.r, helpers);
        zip_flatten(function, z, c, None, frame, strings, helpers);
        wasm!(function; End, End);
    });
}

/// The padding values into `z.aux` (`z.count` of them): `undefined`s unless
/// the mode is `"longest"` with a `padding` object; then (`zip`) the values
/// of `GetIterator(padding)`, stepped at most `z.count` times (`undefined`
/// once it is done) and closed (normal completion) when not done, or
/// (`zipKeyed`) `Get(padding, key)` per key. A throw closes the iterators.
fn zip_padding(
    keyed: bool,
    function: &mut FnBuilder<'_>,
    z: ZipLocals,
    c: CloseAll,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let abrupt = |function: &mut FnBuilder<'_>| {
        wasm!(function; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        close_all_return(function, c, None, helpers);
        wasm!(function; End);
    };
    let undefs = |function: &mut FnBuilder<'_>| {
        wasm!(function; I64Const(UNDEFINED_BITS), LocalSet(z.v), I32Const(0), LocalSet(z.j));
        count_loop(function, z.j, z.count, |function| {
            push(function, z.aux, z.v, helpers);
        });
    };
    wasm!(function;
        LocalGet(z.mode), I32Const(LONGEST), I32Eq,
        LocalGet(z.pad), I64Const(UNDEFINED_BITS), I64Ne,
        I32And, I32Eqz, If(BlockType::Empty),
    );
    undefs(function);
    wasm!(function; Else, I32Const(0), LocalSet(z.j));
    if keyed {
        count_loop(function, z.j, z.count, |function| {
            load_elem(function, z.keys, z.j);
            wasm!(function;
                I32WrapI64, LocalSet(frame.base(5)),
                LocalGet(z.pad), LocalGet(frame.base(5)), Call(helpers.get), LocalSet(z.v),
            );
            abrupt(function);
            push(function, z.aux, z.v, helpers);
        });
    } else {
        zip_get_iterator(function, z.pad, z, c, strings, helpers);
        wasm!(function; I32Const(1), LocalSet(z.flag));
        count_loop(function, z.j, z.count, |function| {
            wasm!(function; I64Const(UNDEFINED_BITS), LocalSet(z.v), LocalGet(z.flag), If(BlockType::Empty));
            call_protocol(
                function,
                ProtocolOp::Step,
                z.input,
                Some(z.input_next),
                helpers,
            );
            wasm!(function; LocalSet(z.r));
            abrupt(function);
            wasm!(function;
                LocalGet(z.r), I64Const(HOLE_BITS), I64Eq, If(BlockType::Empty),
                I32Const(0), LocalSet(z.flag),
                Else,
                LocalGet(z.r), I32Const(static_key(strings, "value")), Call(helpers.get),
                LocalSet(z.v),
            );
            abrupt(function);
            wasm!(function; End, End);
            push(function, z.aux, z.v, helpers);
        });
        wasm!(function; LocalGet(z.flag), If(BlockType::Empty));
        call_protocol(function, ProtocolOp::Close, z.input, None, helpers);
        wasm!(function; Drop);
        abrupt(function);
        wasm!(function; End);
    }
    wasm!(function; End);
}

/// The locals of a zip helper's `next` / `return`, over the helper's lists.
fn zip_close_locals(function: &mut FnBuilder<'_>, n: Helper, frame: Frame) -> CloseAll {
    let c = CloseAll {
        iters: frame.base(1),
        i: frame.w32(0),
        held: frame.w32(1),
        saved: frame.z64(0),
        it: frame.z64(1),
    };
    wasm!(function; LocalGet(n.h), I64Load(m64(LIST_OFFSET)), I32WrapI64, LocalSet(c.iters));
    c
}

/// Complete the helper with the exception pending after closing every
/// open iterator (the throw completion), then return.
fn zip_throw(function: &mut FnBuilder<'_>, n: Helper, c: CloseAll, helpers: Helpers<'_>) {
    close_all(function, c, None, helpers);
    set_state(function, n, COMPLETED);
    wasm!(function; I64Const(UNDEFINED_BITS), Return);
}

/// Complete the helper after closing every open iterator under a return
/// completion: `{ value: undefined, done: true }`, or a throw from a
/// `return`.
fn zip_done(
    function: &mut FnBuilder<'_>,
    n: Helper,
    c: CloseAll,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    close_all(function, c, None, helpers);
    set_state(function, n, COMPLETED);
    return_if_pending(function);
    emit_node(&done_result(), function, frame.scratch(), strings, helpers);
    wasm!(function; Return);
}

/// The locals of a zip helper's `next`.
#[derive(Clone, Copy)]
struct ZipNext {
    /// The `next` list (an i32 rooted base).
    nexts: u32,
    /// The padding-and-keys list (an i32 rooted base).
    aux: u32,
    /// The result list (an i32 rooted base).
    results: u32,
    /// The mode code (i32).
    mode: u32,
    /// The iterator count (i32).
    count: u32,
    /// The iterator index (i32).
    i: u32,
    /// An inner index (i32).
    k: u32,
}

/// A zip helper's `next` (state already running): with no iterators the
/// helper completes; else each iterator in order is stepped
/// (`IteratorStepValue`; a finished one under `"longest"` gives its
/// padding). A throw removes that iterator, closes the others and
/// completes the helper. An iterator that is done: `"shortest"` closes the
/// others and completes; `"strict"` is a `TypeError` (closing the others)
/// unless it is the first and every later one is done too
/// (`IteratorStep`), then completes; `"longest"` completes once every
/// iterator is done, else pads. The results are yielded as a fresh array
/// (`zip`) or a fresh null-prototype object keyed in key order
/// (`zipKeyed`).
pub(super) fn next_zip(
    function: &mut FnBuilder<'_>,
    n: Helper,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let c = zip_close_locals(function, n, frame);
    let x = ZipNext {
        nexts: frame.base(2),
        aux: frame.base(3),
        results: frame.base(4),
        mode: frame.w32(2),
        count: frame.w32(3),
        i: frame.w32(4),
        k: frame.w32(5),
    };
    wasm!(function;
        LocalGet(n.h), I64Load(m64(SECOND_OFFSET)), I32WrapI64, LocalSet(x.nexts),
        LocalGet(n.h), I64Load(m64(THIRD_OFFSET)), I32WrapI64, LocalSet(x.aux),
        LocalGet(n.h), I32Load(m32(WORD_OFFSET)), LocalSet(x.mode),
    );
    array_len(function, c.iters);
    wasm!(function; LocalTee(x.count), I32Eqz, If(BlockType::Empty));
    finish(function, n, frame, strings, helpers);
    wasm!(function;
        End,
        I32Const(0), Call(helpers.new_array()), LocalSet(x.results),
        I32Const(0), LocalSet(x.i),
    );
    count_loop(function, x.i, x.count, |function| {
        load_elem(function, c.iters, x.i);
        wasm!(function; LocalTee(n.m), I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty));
        load_elem(function, x.aux, x.i);
        wasm!(function; LocalSet(n.v), Else);
        zip_step_one(function, n, c, x, frame, strings, helpers);
        wasm!(function; End);
        push(function, x.results, n.v, helpers);
    });
    zip_result(function, n, x, frame, helpers);
    yield_value(function, n, n.v, frame, strings, helpers);
}

/// Step iterator `x.i` (in `n.m`) into `n.v` per [`next_zip`].
fn zip_step_one(
    function: &mut FnBuilder<'_>,
    n: Helper,
    c: CloseAll,
    x: ZipNext,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    load_elem(function, x.nexts, x.i);
    wasm!(function; LocalSet(n.cb));
    call_protocol(function, ProtocolOp::Step, n.m, Some(n.cb), helpers);
    wasm!(function; LocalSet(n.r), GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
    clear_elem(function, c.iters, x.i);
    zip_throw(function, n, c, helpers);
    wasm!(function; End, LocalGet(n.r), I64Const(HOLE_BITS), I64Eq, If(BlockType::Empty));
    clear_elem(function, c.iters, x.i);
    wasm!(function; LocalGet(x.mode), I32Const(SHORTEST), I32Eq, If(BlockType::Empty));
    zip_done(function, n, c, frame, strings, helpers);
    wasm!(function; End, LocalGet(x.mode), I32Const(STRICT), I32Eq, If(BlockType::Empty));
    zip_strict_done(function, n, c, x, frame, strings, helpers);
    wasm!(function; End);
    // `"longest"`: done once no iterator is left open, else the padding.
    wasm!(function; I32Const(0), LocalSet(x.k), Block(BlockType::Empty), Loop(BlockType::Empty));
    wasm!(function; LocalGet(x.k), LocalGet(x.count), I32GeU, If(BlockType::Empty));
    zip_done(function, n, c, frame, strings, helpers);
    wasm!(function; End);
    load_elem(function, c.iters, x.k);
    wasm!(function;
        I64Const(UNDEFINED_BITS), I64Ne, BrIf(1),
        LocalGet(x.k), I32Const(1), I32Add, LocalSet(x.k),
        Br(0),
        End, End,
    );
    load_elem(function, x.aux, x.i);
    wasm!(function;
        LocalSet(n.v),
        Else,
        LocalGet(n.r), I32Const(static_key(strings, "value")), Call(helpers.get), LocalSet(n.v),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    clear_elem(function, c.iters, x.i);
    zip_throw(function, n, c, helpers);
    wasm!(function; End, End);
}

/// `"strict"` with iterator `x.i` done: a `TypeError` unless it is the
/// first; then each later iterator is stepped (`IteratorStep`, no value
/// read): a throw removes it, done removes it, a value is a `TypeError`;
/// each error closes the iterators still open. All done completes the
/// helper.
fn zip_strict_done(
    function: &mut FnBuilder<'_>,
    n: Helper,
    c: CloseAll,
    x: ZipNext,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(x.i), If(BlockType::Empty));
    raise_type(function, frame, STRICT_MISMATCH, strings, helpers);
    zip_throw(function, n, c, helpers);
    wasm!(function; End, I32Const(1), LocalSet(x.k));
    count_loop(function, x.k, x.count, |function| {
        load_elem(function, c.iters, x.k);
        wasm!(function; LocalSet(n.m));
        load_elem(function, x.nexts, x.k);
        wasm!(function; LocalSet(n.cb));
        call_protocol(function, ProtocolOp::Step, n.m, Some(n.cb), helpers);
        wasm!(function; LocalSet(n.r), GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        clear_elem(function, c.iters, x.k);
        zip_throw(function, n, c, helpers);
        wasm!(function; End, LocalGet(n.r), I64Const(HOLE_BITS), I64Eq, If(BlockType::Empty));
        clear_elem(function, c.iters, x.k);
        wasm!(function; Else);
        raise_type(function, frame, STRICT_MISMATCH, strings, helpers);
        zip_throw(function, n, c, helpers);
        wasm!(function; End);
    });
    set_state(function, n, COMPLETED);
    emit_node(&done_result(), function, frame.scratch(), strings, helpers);
    wasm!(function; Return);
}

/// The yielded value into `n.v`: the result list itself (`zip`), or
/// (`zipKeyed`, the keyed flag set) a fresh null-prototype object with one
/// data property per key (keys at `x.aux[count + i]`).
fn zip_result(
    function: &mut FnBuilder<'_>,
    n: Helper,
    x: ZipNext,
    frame: Frame,
    helpers: Helpers<'_>,
) {
    let obj = frame.base(5);
    wasm!(function;
        LocalGet(x.results), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(n.v),
        LocalGet(n.h), I32Load(m32(KEYED_OFFSET)), If(BlockType::Empty),
    );
    emit_alloc_const(function, helpers, abi::OBJ_PREFIX_SIZE.cast_signed());
    wasm!(function;
        LocalTee(obj), I64Const(i64::from(TYPE_OBJECT)), I64Store(m64(0)),
        LocalGet(obj), I64Const(NULL_BITS), I64Store(m64(u64::from(abi::OBJ_PROTO_OFFSET))),
        I32Const(0), LocalSet(x.i),
    );
    count_loop(function, x.i, x.count, |function| {
        wasm!(function; LocalGet(x.i), LocalGet(x.count), I32Add, LocalSet(x.k), LocalGet(obj));
        load_elem(function, x.aux, x.k);
        wasm!(function; I32WrapI64);
        load_elem(function, x.results, x.i);
        wasm!(function;
            I32Const(abi::ATTRS_DEFAULT.cast_signed()), Call(helpers.define),
        );
    });
    wasm!(function;
        LocalGet(obj), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(n.v),
        End,
    );
}

/// A zip helper's `return`: the helper completes (before the first `next`
/// at once, else after the closing, which runs with the helper still
/// running) and every open iterator is closed under a return completion
/// (`IteratorCloseAll`); `{ value: undefined, done: true }`, or the first
/// throw of a `return`. Returns from the body.
pub(super) fn return_zip(
    function: &mut FnBuilder<'_>,
    n: Helper,
    state: u32,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let c = zip_close_locals(function, n, frame);
    wasm!(function; LocalGet(state), I32Const(SUSPENDED_START), I32Eq, If(BlockType::Empty));
    set_state(function, n, COMPLETED);
    wasm!(function; Else);
    set_state(function, n, RUNNING);
    wasm!(function; End);
    zip_done(function, n, c, frame, strings, helpers);
}
