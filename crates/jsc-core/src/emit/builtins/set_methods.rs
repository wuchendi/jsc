//! The `%Set.prototype%` set methods (`union`, `intersection`, `difference`,
//! `symmetricDifference`, `isSubsetOf`, `isSupersetOf`, `isDisjointFrom`).
//!
//! `this` must be a `Set` handle; the argument is read once through
//! `GetSetRecord` (`size` coerced with `ToNumber`, a `NaN` a `TypeError`, a
//! negative integer a `RangeError`; then `has` and `keys`, each callable).
//! A method either walks `this` (or its result copy) calling `other.has`, or
//! steps the iterator `other.keys()` returns (its `next` read once),
//! choosing per the spec on `this.size <= other.size`. A walk reads the live
//! backing by slot index (DESIGN.md §5.2): tombstones are skipped in place
//! and the slot count is re-read each step, so a `has` callback that
//! mutates `this` is observed exactly as the spec's index walk over
//! `[[SetData]]`. Values from `other` are canonicalized (`-0` to `+0`); a
//! result is a fresh `%Set%` instance (no species). `isSupersetOf` and
//! `isDisjointFrom` close the keys iterator when they answer early.

#[allow(clippy::wildcard_imports)]
use super::*;

use super::array::{CallArg, push_call};
use super::iter::{call_internal, call_method};
use super::map_set::{entries_len, load_entry};
use crate::emit::realm::SetMethodOp;
use crate::ir::ConvertOp;

/// The `TypeError` of `<name>` on a receiver that is not a `Set`.
macro_rules! incompatible {
    ($name:literal) => {
        [
            concat!("Method ", $name, " called on incompatible receiver"),
            concat!(
                "TypeError: Method ",
                $name,
                " called on incompatible receiver"
            ),
        ]
    };
}

/// The receiver `TypeError`s, in [`SetMethodOp::ALL`] order.
const RECEIVER_TEXTS: [CalleeErrorText<'static>; 7] = [
    incompatible!("Set.prototype.union"),
    incompatible!("Set.prototype.intersection"),
    incompatible!("Set.prototype.difference"),
    incompatible!("Set.prototype.symmetricDifference"),
    incompatible!("Set.prototype.isSubsetOf"),
    incompatible!("Set.prototype.isSupersetOf"),
    incompatible!("Set.prototype.isDisjointFrom"),
];

/// `GetSetRecord` of a non-object.
const NOT_OBJECT: CalleeErrorText<'static> = [
    "The set-like argument is not an object",
    "TypeError: The set-like argument is not an object",
];

/// `GetSetRecord` of a `size` that coerces to `NaN`.
const SIZE_NAN: CalleeErrorText<'static> = [
    "The 'size' of the set-like argument is NaN",
    "TypeError: The 'size' of the set-like argument is NaN",
];

/// `GetSetRecord` of a non-callable `has`.
const HAS_NOT_CALLABLE: CalleeErrorText<'static> = [
    "The 'has' of the set-like argument is not a function",
    "TypeError: The 'has' of the set-like argument is not a function",
];

/// `GetSetRecord` of a non-callable `keys`.
const KEYS_NOT_CALLABLE: CalleeErrorText<'static> = [
    "The 'keys' of the set-like argument is not a function",
    "TypeError: The 'keys' of the set-like argument is not a function",
];

/// `GetKeysIterator` of a `keys()` result that is not an object.
const KEYS_NOT_OBJECT: CalleeErrorText<'static> = [
    "The result of 'keys' is not an object",
    "TypeError: The result of 'keys' is not an object",
];

/// `GetKeysIterator` of a keys iterator whose `next` is not callable.
const NEXT_NOT_CALLABLE: CalleeErrorText<'static> = [
    "The 'next' of the keys iterator is not a function",
    "TypeError: The 'next' of the keys iterator is not a function",
];

/// `GetSetRecord` of a negative integral `size` (message, stack).
const SIZE_RANGE: [&str; 2] = [
    "The 'size' of the set-like argument is negative",
    "RangeError: The 'size' of the set-like argument is negative",
];

/// The static strings of the set methods, interned only behind their name
/// gate (DESIGN.md §6.4).
pub(super) const STRINGS: [&str; 28] = [
    RECEIVER_TEXTS[0][0],
    RECEIVER_TEXTS[0][1],
    RECEIVER_TEXTS[1][0],
    RECEIVER_TEXTS[1][1],
    RECEIVER_TEXTS[2][0],
    RECEIVER_TEXTS[2][1],
    RECEIVER_TEXTS[3][0],
    RECEIVER_TEXTS[3][1],
    RECEIVER_TEXTS[4][0],
    RECEIVER_TEXTS[4][1],
    RECEIVER_TEXTS[5][0],
    RECEIVER_TEXTS[5][1],
    RECEIVER_TEXTS[6][0],
    RECEIVER_TEXTS[6][1],
    NOT_OBJECT[0],
    NOT_OBJECT[1],
    SIZE_NAN[0],
    SIZE_NAN[1],
    HAS_NOT_CALLABLE[0],
    HAS_NOT_CALLABLE[1],
    KEYS_NOT_CALLABLE[0],
    KEYS_NOT_CALLABLE[1],
    KEYS_NOT_OBJECT[0],
    KEYS_NOT_OBJECT[1],
    NEXT_NOT_CALLABLE[0],
    NEXT_NOT_CALLABLE[1],
    SIZE_RANGE[0],
    SIZE_RANGE[1],
];

/// The keys the bodies look up, interned with or without the gate (other
/// families share them).
pub(super) const KEYS: [&str; 5] = ["size", "has", "keys", "next", "value"];

/// The IR fragments the bodies emit, for the static-string scan.
pub(super) fn fragments() -> Vec<IrNode> {
    vec![size_range()]
}

/// The `RangeError` of a negative `size`.
fn size_range() -> IrNode {
    IrNode::error_object(
        ErrorKind::RangeError,
        Some(IrNode::Str(SIZE_RANGE[0].into())),
        IrNode::Str(SIZE_RANGE[1].into()),
    )
}

/// The locals of a set method body.
#[derive(Clone, Copy)]
struct Locals {
    /// The receiver `Set` (i64).
    this: u32,
    /// The set-like argument (i64).
    other: u32,
    /// Its `has` (i64).
    has: u32,
    /// Its `keys` (i64).
    keys: u32,
    /// The keys iterator (i64).
    it: u32,
    /// Its `next` (i64).
    next: u32,
    /// The result `Set` (i64).
    result: u32,
    /// The walked element or stepped value (i64).
    v: u32,
    /// A step result, `has` result or the raw `size` (i64).
    r: u32,
    /// The value slot of a walked entry (i64, unused).
    value: u32,
    /// The argument's integral size (f64, possibly `+Infinity`).
    size: u32,
    /// The walk's backing slot index (i32).
    i: u32,
    /// The walk's slot address (i32, interior, never held across a call).
    at: u32,
}

impl Locals {
    /// The locals of `frame`.
    fn new(frame: Frame) -> Self {
        Self {
            this: frame.i64(0),
            other: frame.i64(1),
            has: frame.i64(2),
            keys: frame.i64(3),
            it: frame.y64(0),
            next: frame.y64(1),
            result: frame.y64(2),
            v: frame.y64(3),
            r: frame.y64(4),
            value: frame.y64(5),
            size: frame.f64(0),
            i: frame.i32(0),
            at: frame.i32(1),
        }
    }
}

/// Emit the body of the set method `op`.
pub(super) fn emit(
    op: SetMethodOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let l = Locals::new(frame);
    receiver(op, function, frame, l, strings, helpers);
    set_record(function, frame, l, strings, helpers);
    match op {
        SetMethodOp::Union => {
            keys_iterator(function, frame, l, strings, helpers);
            copy_this(function, frame, l, strings, helpers);
            keys_walk(function, l, strings, helpers, |function| {
                add(function, l, helpers);
            });
            wasm!(function; LocalGet(l.result));
        }
        SetMethodOp::Intersection => {
            new_set(function, frame, l, strings, helpers);
            this_size(function, l);
            wasm!(function; LocalGet(l.size), F64Le, If(BlockType::Empty));
            walk(function, l, l.this, |function| {
                call_has(function, frame, l, strings, helpers);
                wasm!(function; If(BlockType::Empty));
                add(function, l, helpers);
                wasm!(function; End);
            });
            wasm!(function; Else);
            keys_iterator(function, frame, l, strings, helpers);
            keys_walk(function, l, strings, helpers, |function| {
                in_this(function, l, helpers);
                wasm!(function; If(BlockType::Empty));
                add(function, l, helpers);
                wasm!(function; End);
            });
            wasm!(function; End, LocalGet(l.result));
        }
        SetMethodOp::Difference => {
            copy_this(function, frame, l, strings, helpers);
            this_size(function, l);
            wasm!(function; LocalGet(l.size), F64Le, If(BlockType::Empty));
            walk(function, l, l.result, |function| {
                call_has(function, frame, l, strings, helpers);
                wasm!(function; If(BlockType::Empty));
                remove(function, l, helpers);
                wasm!(function; End);
            });
            wasm!(function; Else);
            keys_iterator(function, frame, l, strings, helpers);
            keys_walk(function, l, strings, helpers, |function| {
                remove(function, l, helpers);
            });
            wasm!(function; End, LocalGet(l.result));
        }
        SetMethodOp::SymmetricDifference => {
            keys_iterator(function, frame, l, strings, helpers);
            copy_this(function, frame, l, strings, helpers);
            keys_walk(function, l, strings, helpers, |function| {
                in_this(function, l, helpers);
                wasm!(function; If(BlockType::Empty));
                remove(function, l, helpers);
                wasm!(function; Else);
                add(function, l, helpers);
                wasm!(function; End);
            });
            wasm!(function; LocalGet(l.result));
        }
        SetMethodOp::IsSubsetOf | SetMethodOp::IsSupersetOf | SetMethodOp::IsDisjointFrom => {
            emit_predicate(op, function, frame, l, strings, helpers);
        }
    }
}

/// The body of a predicate set method (`isSubsetOf`, `isSupersetOf`,
/// `isDisjointFrom`) past `GetSetRecord`.
fn emit_predicate(
    op: SetMethodOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match op {
        SetMethodOp::IsSubsetOf => {
            this_size(function, l);
            wasm!(function;
                LocalGet(l.size), F64Gt,
                If(BlockType::Empty), I64Const(FALSE_BITS), Return, End,
            );
            walk(function, l, l.this, |function| {
                call_has(function, frame, l, strings, helpers);
                wasm!(function; I32Eqz, If(BlockType::Empty), I64Const(FALSE_BITS), Return, End);
            });
            wasm!(function; I64Const(TRUE_BITS));
        }
        SetMethodOp::IsSupersetOf => {
            this_size(function, l);
            wasm!(function;
                LocalGet(l.size), F64Lt,
                If(BlockType::Empty), I64Const(FALSE_BITS), Return, End,
            );
            keys_iterator(function, frame, l, strings, helpers);
            keys_walk(function, l, strings, helpers, |function| {
                in_this(function, l, helpers);
                wasm!(function; I32Eqz, If(BlockType::Empty));
                close_false(function, l, helpers);
                wasm!(function; End);
            });
            wasm!(function; I64Const(TRUE_BITS));
        }
        SetMethodOp::IsDisjointFrom => {
            this_size(function, l);
            wasm!(function; LocalGet(l.size), F64Le, If(BlockType::Empty));
            walk(function, l, l.this, |function| {
                call_has(function, frame, l, strings, helpers);
                wasm!(function; If(BlockType::Empty), I64Const(FALSE_BITS), Return, End);
            });
            wasm!(function; Else);
            keys_iterator(function, frame, l, strings, helpers);
            keys_walk(function, l, strings, helpers, |function| {
                in_this(function, l, helpers);
                wasm!(function; If(BlockType::Empty));
                close_false(function, l, helpers);
                wasm!(function; End);
            });
            wasm!(function; End, I64Const(TRUE_BITS));
        }
        // Not predicates: [`emit`] handles them.
        SetMethodOp::Union
        | SetMethodOp::Intersection
        | SetMethodOp::Difference
        | SetMethodOp::SymmetricDifference => {}
    }
}

/// Read `this` into `l.this`, throwing `op`'s receiver `TypeError` unless it
/// is a `Set` handle (`RequireInternalSlot(O, [[SetData]])`).
fn receiver(
    op: SetMethodOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let index = SetMethodOp::ALL
        .iter()
        .position(|&o| o == op)
        .unwrap_or_default();
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(l.this));
    emit_is_pointer(function, l.this);
    wasm!(function; If(BlockType::Result(ValType::I32)));
    emit_load_type_byte(function, l.this);
    wasm!(function;
        I32Const(TYPE_SET), I32Ne,
        Else, I32Const(1), End,
        If(BlockType::Empty),
    );
    throw_type_error(function, frame, RECEIVER_TEXTS[index], strings, helpers);
    wasm!(function; End);
}

/// Throw the `TypeError` `text` unless the jsval in i64 `local` is callable.
fn require_callable(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    local: u32,
    text: CalleeErrorText<'static>,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    emit_is_function(function, local, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, text, strings, helpers);
    wasm!(function; End);
}

/// Read `Get(obj, key)` of the i64 `obj` into i64 `out`, returning on a
/// throw.
fn get(
    function: &mut FnBuilder<'_>,
    obj: u32,
    key: &str,
    out: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(obj), I32Const(static_key(strings, key)), Call(helpers.get), LocalSet(out),
    );
    return_if_pending(function);
}

/// `GetSetRecord(argument 0)` into `l.other`, `l.size`, `l.has`, `l.keys`:
/// a non-object is a `TypeError`; `size` is read and coerced with
/// `ToNumber` (`NaN` a `TypeError`), truncated (`ToIntegerOrInfinity`; a
/// negative result a `RangeError`); then `has` and `keys` are read, each a
/// `TypeError` unless callable.
fn set_record(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    frame.arg(function, 0);
    wasm!(function; LocalSet(l.other));
    emit_is_object(function, l.other);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, NOT_OBJECT, strings, helpers);
    wasm!(function; End);
    get(function, l.other, "size", l.r, strings, helpers);
    wasm!(function; LocalGet(l.r), Call(helpers.to_number), LocalSet(l.r));
    return_if_pending(function);
    wasm!(function;
        LocalGet(l.r), F64ReinterpretI64, F64Trunc, LocalTee(l.size),
        LocalGet(l.size), F64Ne,
        If(BlockType::Empty),
    );
    throw_type_error(function, frame, SIZE_NAN, strings, helpers);
    wasm!(function;
        End,
        LocalGet(l.size), F64Const(Ieee64::from(0.0)), F64Lt,
        If(BlockType::Empty),
    );
    emit_throw_error(&size_range(), function, frame.scratch(), strings, helpers);
    wasm!(function; End);
    get(function, l.other, "has", l.has, strings, helpers);
    require_callable(function, frame, l.has, HAS_NOT_CALLABLE, strings, helpers);
    get(function, l.other, "keys", l.keys, strings, helpers);
    require_callable(function, frame, l.keys, KEYS_NOT_CALLABLE, strings, helpers);
}

/// `GetKeysIterator`: call `keys` on the argument into `l.it` (a
/// `TypeError` unless an object), then read its `next` once into `l.next`
/// (a `TypeError` unless callable).
fn keys_iterator(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    call_method(function, frame, l.keys, l.other, l.it, helpers);
    emit_is_object(function, l.it);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, KEYS_NOT_OBJECT, strings, helpers);
    wasm!(function; End);
    get(function, l.it, "next", l.next, strings, helpers);
    require_callable(function, frame, l.next, NEXT_NOT_CALLABLE, strings, helpers);
}

/// Push `this.[[SetData]]`'s size as an f64.
fn this_size(function: &mut FnBuilder<'_>, l: Locals) {
    wasm!(function;
        LocalGet(l.this), I32WrapI64,
        I32Load(MemArg { offset: MAP_SIZE_OFFSET, align: 2, memory_index: 0 }),
        F64ConvertI32U,
    );
}

/// Allocate the result: a fresh `Set` with `%Set.prototype%`, into
/// `l.result`.
fn new_set(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let alloc = IrNode::MapNew { set: true };
    emit_node(&alloc, function, frame.scratch(), strings, helpers);
    wasm!(function; LocalSet(l.result));
    return_if_pending(function);
}

/// Allocate the result as a copy of `this.[[SetData]]` (its live entries
/// in order).
fn copy_this(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    new_set(function, frame, l, strings, helpers);
    walk(function, l, l.this, |function| add(function, l, helpers));
}

/// Run `body` with each live element of the `Set` in i64 `handle` in
/// `l.v`, in slot order: the slot count is re-read each step (elements
/// appended meanwhile are visited) and tombstones are skipped in place.
fn walk(
    function: &mut FnBuilder<'_>,
    l: Locals,
    handle: u32,
    body: impl FnOnce(&mut FnBuilder<'_>),
) {
    wasm!(function;
        I32Const(0), LocalSet(l.i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(l.i),
    );
    entries_len(function, handle);
    wasm!(function; I32GeU, BrIf(1));
    load_entry(function, handle, l.i, l.at, l.v, l.value);
    wasm!(function;
        LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i),
        LocalGet(l.v), I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty),
    );
    body(function);
    wasm!(function; End, Br(0), End, End);
}

/// Run `body` with each value of the keys iterator in `l.v`
/// (`IteratorStepValue`, `-0` canonicalized to `+0`) until it is done; a
/// throw from the iterator propagates without closing it.
fn keys_walk(
    function: &mut FnBuilder<'_>,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    body: impl FnOnce(&mut FnBuilder<'_>),
) {
    wasm!(function; Block(BlockType::Empty), Loop(BlockType::Empty));
    call_internal(
        function,
        Builtin::Protocol(ProtocolOp::Step),
        l.it,
        Some(l.next),
        helpers,
    );
    wasm!(function; LocalSet(l.r));
    return_if_pending(function);
    wasm!(function; LocalGet(l.r), I64Const(HOLE_BITS), I64Eq, BrIf(1));
    get(function, l.r, "value", l.v, strings, helpers);
    wasm!(function;
        I64Const(0), LocalGet(l.v),
        LocalGet(l.v), I64Const(i64::MIN), I64Eq,
        Select, LocalSet(l.v),
    );
    body(function);
    wasm!(function; Br(0), End, End);
}

/// Push `ToBoolean(Call(has, other, « l.v »))` as an i32, returning on a
/// throw.
fn call_has(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    l: Locals,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    push_call(
        function,
        frame,
        l.has,
        l.other,
        &[CallArg::Val(l.v)],
        helpers,
    );
    wasm!(function; LocalSet(l.r));
    return_if_pending(function);
    let truthy = IrNode::ConvertCall {
        op: ConvertOp::ToBoolean,
        arg: Box::new(IrNode::Local(l.r)),
        radix: None,
    };
    emit_node(&truthy, function, frame.scratch(), strings, helpers);
    wasm!(function; I64Const(TRUE_BITS), I64Eq);
}

/// Push `SetDataHas(this.[[SetData]], l.v)` as an i32.
fn in_this(function: &mut FnBuilder<'_>, l: Locals, helpers: Helpers<'_>) {
    wasm!(function; LocalGet(l.this), I32WrapI64, LocalGet(l.v), Call(helpers.map_has));
}

/// Append `l.v` to the result unless present, returning on a throw (out of
/// memory).
fn add(function: &mut FnBuilder<'_>, l: Locals, helpers: Helpers<'_>) {
    wasm!(function;
        LocalGet(l.result), I32WrapI64, LocalGet(l.v), I64Const(UNDEFINED_BITS),
        Call(helpers.map_set),
    );
    return_if_pending(function);
}

/// Remove `l.v` from the result if present (its slot becomes a tombstone).
fn remove(function: &mut FnBuilder<'_>, l: Locals, helpers: Helpers<'_>) {
    wasm!(function;
        LocalGet(l.result), I32WrapI64, LocalGet(l.v), Call(helpers.map_delete), Drop,
    );
}

/// `IteratorClose(keysIter, NormalCompletion)` (a throw from it
/// propagates), then return `false`.
fn close_false(function: &mut FnBuilder<'_>, l: Locals, helpers: Helpers<'_>) {
    call_internal(
        function,
        Builtin::Protocol(ProtocolOp::Close),
        l.it,
        None,
        helpers,
    );
    wasm!(function; Drop);
    return_if_pending(function);
    wasm!(function; I64Const(FALSE_BITS), Return);
}
