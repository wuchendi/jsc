//! The explicit-resource-management builtins (DESIGN.md §7.10): the internal
//! `__dispose_method` behind [`IrNode::DisposeMethod`] (one body per
//! [`DisposeLookup`], the resource in `this`), and the iterator dispose
//! methods `%IteratorPrototype%[@@dispose]` and
//! `%AsyncIteratorPrototype%[@@asyncDispose]`. `%SuppressedError%`'s body is
//! in [`super::ctor`]. Every body is gated by [`Helpers::disposal`]
//! (DESIGN.md §7.10.5).

use super::iter::guarded;
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::emit::realm::DisposalOp;

/// The `key` of a missing or non-callable `@@dispose`.
const KEY_DISPOSE: &str = "Symbol.dispose";
/// The `key` of a non-callable `@@asyncDispose`.
const KEY_ASYNC_DISPOSE: &str = "Symbol.asyncDispose";
/// The `key` of an `await using` resource with neither method.
const KEY_EITHER: &str = "Symbol.asyncDispose or Symbol.dispose";

/// An iterator whose `return` is neither nullish nor callable.
const RETURN_NOT_CALLABLE: CalleeErrorText<'static> = [
    "return is not a function",
    "TypeError: return is not a function",
];

/// Every static string the disposal bodies look up, plus the disposal
/// `__prop_throw` fragments (`68..=75`): interned only behind the disposal
/// gate (DESIGN.md §7.10.5).
pub(in crate::emit) fn strings() -> impl Iterator<Item = &'static str> {
    PROP_KEYED_MSGS
        .iter()
        .filter(|&&(mode, _, _)| is_disposal_prop_mode(mode))
        .flat_map(|&(_, prefix, suffix)| [prefix, suffix])
        .chain([
            KEY_DISPOSE,
            KEY_ASYNC_DISPOSE,
            KEY_EITHER,
            "return",
            RETURN_NOT_CALLABLE[0],
            RETURN_NOT_CALLABLE[1],
        ])
}

/// Emit the body of the disposal builtin `op`.
pub(super) fn emit(
    op: DisposalOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match op {
        DisposalOp::Method(lookup) => emit_method(lookup, function, frame, strings, helpers),
        DisposalOp::IteratorDispose => emit_iterator_dispose(function, frame, strings, helpers),
        DisposalOp::AsyncIteratorDispose => {
            emit_async_iterator_dispose(function, frame, strings, helpers);
        }
    }
}

/// Call `__dispose_method` for `lookup` on the resource jsval on the stack
/// (the [`IrNode::DisposeMethod`] call site): the resource becomes `this`,
/// the `K` slots are `undefined`, `env` is `0` and `argc` `0`. Leaves the
/// method (or a pending throw) on the stack.
pub(in crate::emit) fn emit_dispose_method(
    lookup: DisposeLookup,
    function: &mut impl Sink,
    helpers: Helpers<'_>,
) {
    wasm!(function; GlobalSet(THIS_GLOBAL));
    for _ in 0..helpers.max_args {
        wasm!(function; I64Const(UNDEFINED_BITS));
    }
    wasm!(function; I64Const(0));
    emit_argc(0, function);
    wasm!(function; Call(helpers.builtin(Builtin::Disposal(DisposalOp::Method(lookup)))));
}

/// Throw the `__prop_throw` `TypeError` of `mode` on the i64 `recv` with the
/// i64 jsval `key` pushed by `push_key`, then return.
fn throw_mode(
    function: &mut FnBuilder<'_>,
    recv: u32,
    push_key: impl FnOnce(&mut FnBuilder<'_>),
    mode: i32,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(recv));
    push_key(function);
    wasm!(function;
        I32Const(mode), Call(helpers.prop_throw),
        I64Const(UNDEFINED_BITS), Return,
    );
}

/// `__dispose_method` for `lookup` (DESIGN.md §7.10.2): a non-object `this`
/// throws mode `68`; then `GetMethod(this, @@dispose)` (`@@asyncDispose` for
/// [`DisposeLookup::Async`]), the getter run once: a nullish method throws
/// mode `70` (an `Async` lookup returns `undefined` instead), a non-callable
/// one mode `69`; returns the method.
fn emit_method(
    lookup: DisposeLookup,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (v, method) = (frame.i64(0), frame.i64(1));
    let (symbol, key) = match lookup {
        DisposeLookup::Async => (WellKnown::AsyncDispose, KEY_ASYNC_DISPOSE),
        DisposeLookup::Sync | DisposeLookup::AsyncFallback => (WellKnown::Dispose, KEY_DISPOSE),
    };
    let key_bits = |text| HEAP_BITS | i64::from(static_key(strings, text));
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(v));
    emit_is_object(function, v);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_mode(
        function,
        v,
        |function| wasm!(function; LocalGet(v)),
        PROP_THROW_DISPOSE_NOT_OBJECT,
        helpers,
    );
    wasm!(function;
        End,
        LocalGet(v), I32Const(realm::symbol_addr(symbol, helpers)),
        Call(helpers.get), LocalSet(method),
    );
    return_if_pending(function);
    emit_is_nullish(function, method);
    wasm!(function; If(BlockType::Empty));
    match lookup {
        DisposeLookup::Async => wasm!(function; I64Const(UNDEFINED_BITS), Return),
        DisposeLookup::Sync | DisposeLookup::AsyncFallback => {
            let missing = if lookup == DisposeLookup::Sync {
                KEY_DISPOSE
            } else {
                KEY_EITHER
            };
            let bits = key_bits(missing);
            throw_mode(
                function,
                v,
                |function| wasm!(function; I64Const(bits)),
                PROP_THROW_NOT_DISPOSABLE,
                helpers,
            );
        }
    }
    wasm!(function; End);
    emit_is_function(function, method, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    let bits = key_bits(key);
    throw_mode(
        function,
        v,
        |function| wasm!(function; I64Const(bits)),
        PROP_THROW_DISPOSE_NOT_CALLABLE,
        helpers,
    );
    wasm!(function; End, LocalGet(method));
}

/// Read `this` into i64 `this` and `GetMethod(this, "return")` into i64
/// `method`, leaving it nullish when there is none; a nullish `this`, a throw
/// of the read, or a `return` that is not callable (each a `TypeError` but
/// the read's) runs `abrupt` with the exception pending.
fn get_return(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    (this, method): (u32, u32),
    abrupt: &dyn Fn(&mut FnBuilder<'_>),
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    // `GetV` of `undefined` / `null` throws (`ToObject`).
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(this));
    emit_is_nullish(function, this);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(this), I64Const(HEAP_BITS | i64::from(static_key(strings, ""))),
        I32Const(PROP_THROW_TO_OBJECT), Call(helpers.prop_throw),
    );
    abrupt(function);
    wasm!(function;
        End,
        LocalGet(this), I32Const(static_key(strings, "return")), Call(helpers.get),
        LocalSet(method),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    abrupt(function);
    wasm!(function; End);
    emit_is_nullish(function, method);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    emit_is_function(function, method, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    guarded(function, helpers, |function| {
        throw_type_error(function, frame, RETURN_NOT_CALLABLE, strings, helpers);
    });
    abrupt(function);
    wasm!(function; End, End);
}

/// Push the call of the function in i64 `method` with `this` = i64 `this`
/// and no arguments (a throw is left pending).
fn call_return(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    method: u32,
    this: u32,
    helpers: Helpers<'_>,
) {
    let spread = frame.scratch() + 38;
    call_spilling(function, frame.k, spread, method, Some(this), &[], helpers);
}

/// `%IteratorPrototype%[@@dispose]()` (DESIGN.md §7.10.4):
/// `GetMethod(this, "return")`; when defined, its call with `this` and no
/// argument, the result discarded; returns `undefined`.
fn emit_iterator_dispose(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (this, method) = (frame.i64(0), frame.i64(1));
    let abrupt = |function: &mut FnBuilder<'_>| wasm!(function; I64Const(UNDEFINED_BITS), Return);
    get_return(function, frame, (this, method), &abrupt, strings, helpers);
    emit_is_nullish(function, method);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    call_return(function, frame, method, this, helpers);
    wasm!(function; Drop, End, I64Const(UNDEFINED_BITS));
}

/// `%AsyncIteratorPrototype%[@@asyncDispose]()` (DESIGN.md §7.10.4): never
/// throws synchronously. `GetMethod(this, "return")`; none gives a promise
/// fulfilled with `undefined`; otherwise its call with no argument, then
/// `PromiseResolve(%Promise%, result)` and the derived promise of its
/// `then(%Function.prototype%)` (which fulfills with `undefined` and passes
/// a rejection through). Any throw on the way gives a promise rejected with
/// it.
fn emit_async_iterator_dispose(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (this, method, result) = (frame.i64(0), frame.i64(1), frame.i64(2));
    let reject = |function: &mut FnBuilder<'_>| {
        wasm!(function;
            I32Const(0), GlobalSet(EXC_PENDING_GLOBAL),
            GlobalGet(EXC_VALUE_GLOBAL), Call(helpers.promise_reject()),
            Return,
        );
    };
    get_return(function, frame, (this, method), &reject, strings, helpers);
    emit_is_nullish(function, method);
    wasm!(function; If(BlockType::Empty),
        I64Const(UNDEFINED_BITS), Call(helpers.promise_resolve()), Return,
        End,
    );
    call_return(function, frame, method, this, helpers);
    wasm!(function; LocalSet(result), GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
    reject(function);
    wasm!(function; End, LocalGet(result), Call(helpers.promise_resolve()), LocalSet(result));
    wasm!(function; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
    reject(function);
    let on_fulfilled = intrinsic_bits(Intrinsic::FunctionPrototype, helpers);
    wasm!(function;
        End,
        LocalGet(result), I64Const(on_fulfilled), I64Const(UNDEFINED_BITS),
        Call(helpers.promise_then()),
    );
}
