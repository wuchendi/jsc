//! The explicit-resource-management builtins (DESIGN.md §7.10): the internal
//! `__dispose_method` behind [`IrNode::DisposeMethod`] (one body per
//! [`DisposeLookup`], the resource in `this`), the iterator dispose
//! methods `%IteratorPrototype%[@@dispose]` and
//! `%AsyncIteratorPrototype%[@@asyncDispose]`, and `DisposableStack` /
//! `AsyncDisposableStack` with the `disposeAsync()` state machine.
//! `%SuppressedError%`'s body is in [`super::ctor`]. Every body is gated by
//! [`Helpers::disposal`] (DESIGN.md §7.10.5).
//!
//! A stack is a `CLASS_DISPOSABLE_STACK` block (DESIGN.md §7.10.4) whose
//! `[[DisposeCapability]]` is `undefined` or an internal array of dispose
//! records, each a three-slot `TYPE_ENV` block `(value, method, mode)`
//! appended by `__array_push` (one allocation and one push per resource, so
//! running out of memory adds nothing).

use super::array::CallArg;
use super::iter::{call_internal, guarded};
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::emit::realm::{AsyncDisposeStep, DisposalOp, StackOp};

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

/// The `key` of a non-callable `adopt` / `defer` callback.
const KEY_ON_DISPOSE: [&str; 2] = ["onDispose", "onDisposeAsync"];

/// A stack constructor called without `new`, per family.
const NOT_NEW: [CalleeErrorText<'static>; 2] = [
    [
        "Constructor DisposableStack requires 'new'",
        "TypeError: Constructor DisposableStack requires 'new'",
    ],
    [
        "Constructor AsyncDisposableStack requires 'new'",
        "TypeError: Constructor AsyncDisposableStack requires 'new'",
    ],
];

/// The `ReferenceError` of a member that needs a pending stack, per family.
const ALREADY_DISPOSED: [CalleeErrorText<'static>; 2] = [
    [
        "DisposableStack already disposed",
        "ReferenceError: DisposableStack already disposed",
    ],
    [
        "AsyncDisposableStack already disposed",
        "ReferenceError: AsyncDisposableStack already disposed",
    ],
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
            "prototype",
            "error",
            "suppressed",
            "SuppressedError",
        ])
        .chain(KEY_ON_DISPOSE)
        .chain(NOT_NEW.into_iter().flatten())
        .chain(ALREADY_DISPOSED.into_iter().flatten())
        .chain(
            [false, true]
                .into_iter()
                .flat_map(|is_async| StackOp::ALL.map(|op| op.key(is_async))),
        )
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
        DisposalOp::Stack { is_async, op } => {
            let body = Stack {
                frame,
                strings,
                helpers,
                is_async,
                op,
            };
            body.emit(function);
        }
        DisposalOp::AsyncStep(step) => emit_async_step(step, function, frame, strings, helpers),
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

// --- DisposableStack / AsyncDisposableStack -------------------------------------------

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

/// A dispose record's slots: a `TYPE_ENV` block (header, count, three
/// jsvals).
const REC_VALUE: u32 = 8;
const REC_METHOD: u32 = 16;
const REC_MODE: u32 = 24;
const REC_SLOTS: i32 = 3;
const REC_SIZE: i32 = HEADER_SIZE + 4 + 8 * REC_SLOTS;

/// A record's mode (a number jsval): call `method` with `this` = `value`
/// (`use`, and `defer`, whose value is `undefined`).
const MODE_CALL: i64 = 0.0f64.to_bits().cast_signed();
/// Call `method(value)` with `this` `undefined` (`adopt`).
const MODE_ADOPT: i64 = 1.0f64.to_bits().cast_signed();
/// The `@@dispose` fallback of an async `use`: called like [`MODE_CALL`],
/// the result discarded, then one await before a throw is recorded.
const MODE_FALLBACK: i64 = 2.0f64.to_bits().cast_signed();

/// The `disposeAsync()` state block (the `env` of its steps): a `TYPE_ENV`
/// block holding the result promise, the detached record array, the error
/// so far, then one slot packing the i32 count of records still to dispose
/// and the i32 flags (small integers, so the slot reads as a number).
const ST_PROMISE: u32 = 8;
const ST_LIST: u32 = 16;
const ST_ERR: u32 = 24;
const ST_INDEX: u32 = 32;
const ST_FLAGS: u32 = 36;
const ST_SLOTS: i32 = 4;
const ST_SIZE: i32 = HEADER_SIZE + 4 + 8 * ST_SLOTS;

/// Flag: the error slot holds a thrown value (`DisposeResources`'
/// completion is a throw).
const F_HAS_ERR: i32 = 1;
/// Flag: a method-less record (`use(null)`) asks for an await.
const F_NEEDS: i32 = 2;
/// Flag: an await has happened.
const F_AWAITED: i32 = 4;

/// The locals a disposal loop uses (`DisposeResources`, DESIGN.md §7.10.4).
#[derive(Clone, Copy)]
struct Walk {
    /// The detached record array (i64).
    list: u32,
    value: u32,
    method: u32,
    mode: u32,
    /// A call result, then the value awaited (i64).
    result: u32,
    /// The value a disposer threw (i64).
    thrown: u32,
    /// The error so far (i64).
    err: u32,
    /// The count of records still to dispose (i32).
    index: u32,
    /// [`F_HAS_ERR`] | [`F_NEEDS`] | [`F_AWAITED`] (i32).
    flags: u32,
    /// The record block (raw i32, no safepoint while live).
    rec: u32,
}

impl Walk {
    fn new(frame: Frame) -> Self {
        Self {
            list: frame.y64(0),
            value: frame.y64(1),
            method: frame.y64(2),
            mode: frame.y64(3),
            result: frame.y64(4),
            thrown: frame.y64(5),
            err: frame.z64(0),
            index: frame.w32(0),
            flags: frame.w32(1),
            rec: frame.w32(2),
        }
    }

    /// Step to the next record from the top: `index -= 1`, then its value,
    /// method and mode.
    fn load_record(self, function: &mut FnBuilder<'_>) {
        wasm!(function;
            LocalGet(self.index), I32Const(1), I32Sub, LocalSet(self.index),
            LocalGet(self.list), I32WrapI64,
        );
        emit_array_elems(function);
        wasm!(function;
            LocalGet(self.index), I32Const(3), I32Shl, I32Add,
            I64Load(elem_slot(0)), I32WrapI64, LocalTee(self.rec),
            I64Load(m64(REC_VALUE)), LocalSet(self.value),
            LocalGet(self.rec), I64Load(m64(REC_METHOD)), LocalSet(self.method),
            LocalGet(self.rec), I64Load(m64(REC_MODE)), LocalSet(self.mode),
        );
    }

    /// Push the call of the loaded record by its mode (a throw left
    /// pending): `method(value)` with `this` `undefined` for
    /// [`MODE_ADOPT`], else `method()` with `this` = `value`.
    fn call(self, function: &mut FnBuilder<'_>, frame: Frame, helpers: Helpers<'_>) {
        let spread = frame.scratch() + 38;
        wasm!(function;
            LocalGet(self.mode), I64Const(MODE_ADOPT), I64Eq,
            If(BlockType::Result(ValType::I64)),
        );
        let args = [CallArg::Val(self.value)];
        call_spilling(function, frame.k, spread, self.method, None, &args, helpers);
        wasm!(function; Else);
        call_spilling(
            function,
            frame.k,
            spread,
            self.method,
            Some(self.value),
            &[],
            helpers,
        );
        wasm!(function; End);
    }

    /// Take the pending exception into `thrown`.
    fn take(self, function: &mut FnBuilder<'_>) {
        wasm!(function;
            GlobalGet(EXC_VALUE_GLOBAL), LocalSet(self.thrown),
            I32Const(0), GlobalSet(EXC_PENDING_GLOBAL), I64Const(0), GlobalSet(EXC_VALUE_GLOBAL),
        );
    }

    /// Record the throw in `thrown` (`RECORD`, DESIGN.md §7.10.2): the
    /// first becomes the error, a later one a `SuppressedError` whose
    /// `error` is it and whose `suppressed` is the error so far (out of
    /// memory building it makes the `RangeError` the error).
    fn record(
        self,
        function: &mut FnBuilder<'_>,
        frame: Frame,
        strings: &StrOffsets,
        helpers: Helpers<'_>,
    ) {
        wasm!(function; LocalGet(self.flags), I32Const(F_HAS_ERR), I32And, If(BlockType::Empty));
        let wrapped = IrNode::suppressed_error(IrNode::Local(self.thrown), IrNode::Local(self.err));
        emit_node(&wrapped, function, frame.scratch(), strings, helpers);
        wasm!(function; LocalSet(self.thrown), GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        self.take(function);
        wasm!(function;
            End,
            End,
            LocalGet(self.thrown), LocalSet(self.err),
            LocalGet(self.flags), I32Const(F_HAS_ERR), I32Or, LocalSet(self.flags),
        );
    }
}

/// A stack constructor or prototype member body.
#[derive(Clone, Copy)]
struct Stack<'a> {
    frame: Frame,
    strings: &'a StrOffsets,
    helpers: Helpers<'a>,
    is_async: bool,
    op: StackOp,
}

impl Stack<'_> {
    /// The receiver (i64).
    fn this(self) -> u32 {
        self.frame.i64(0)
    }

    fn emit(self, function: &mut FnBuilder<'_>) {
        match self.op {
            StackOp::Ctor => self.ctor(function),
            StackOp::Disposed => {
                self.receiver(function);
                wasm!(function;
                    I64Const(TRUE_BITS), I64Const(FALSE_BITS),
                    LocalGet(self.this()), I32WrapI64, I32Load(m32(abi::DSTACK_STATE_OFFSET)),
                    I32Const(abi::DSTACK_DISPOSED), I32And,
                    Select,
                );
            }
            StackOp::Use => self.use_value(function),
            StackOp::Adopt | StackOp::Defer => self.adopt_or_defer(function),
            StackOp::Move => self.move_stack(function),
            StackOp::Dispose if self.is_async => self.dispose_async(function),
            StackOp::Dispose => self.dispose(function),
        }
    }

    /// `%(Async)DisposableStack.prototype%` of the family.
    fn prototype_bits(self) -> i64 {
        intrinsic_bits(
            Intrinsic::DisposableStackPrototype(self.is_async),
            self.helpers,
        )
    }

    /// The state bits of a fresh stack of the family.
    fn fresh_state(self) -> i32 {
        if self.is_async { abi::DSTACK_ASYNC } else { 0 }
    }

    /// Push the base of a fresh pending stack block over the prototype in
    /// i64 `proto`, its capability `undefined`.
    fn alloc(self, function: &mut FnBuilder<'_>, proto: u32) {
        let b = self.frame.base(1);
        let header = TYPE_OBJECT | (i32::from(abi::CLASS_DISPOSABLE_STACK) << 24);
        emit_alloc_const(function, self.helpers, abi::DSTACK_BLOCK_SIZE.cast_signed());
        wasm!(function;
            LocalTee(b), I32Const(header), I32Store(m32(0)),
            LocalGet(b), LocalGet(proto), I64Store(m64(abi::OBJ_PROTO_OFFSET)),
            LocalGet(b), I64Const(UNDEFINED_BITS), I64Store(m64(abi::DSTACK_CAP_OFFSET)),
            LocalGet(b), I32Const(self.fresh_state()), I32Store(m32(abi::DSTACK_STATE_OFFSET)),
            LocalGet(b),
        );
    }

    /// `DisposableStack()` / `AsyncDisposableStack()`: a call throws the
    /// "requires 'new'" `TypeError`; else
    /// `OrdinaryCreateFromConstructor(newTarget)` (an abrupt `prototype`
    /// read propagates, a non-object falls back to the realm prototype).
    fn ctor(self, function: &mut FnBuilder<'_>) {
        let (frame, helpers) = (self.frame, self.helpers);
        let (nt, proto) = (frame.i64(0), frame.i64(1));
        wasm!(function; GlobalGet(NEW_TARGET_GLOBAL), LocalSet(nt));
        emit_is_construct_call(function, frame.argc());
        wasm!(function; I32Eqz, If(BlockType::Empty));
        let text = NOT_NEW[usize::from(self.is_async)];
        throw_type_error(function, frame, text, self.strings, helpers);
        wasm!(function;
            End,
            LocalGet(nt), I32Const(static_key(self.strings, "prototype")), Call(helpers.get),
            LocalSet(proto),
        );
        return_if_pending(function);
        emit_is_object(function, proto);
        wasm!(function;
            I32Eqz, If(BlockType::Empty), I64Const(self.prototype_bits()), LocalSet(proto), End,
        );
        self.alloc(function, proto);
        wasm!(function; I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
    }

    /// `RequireInternalSlot(this, [[DisposableState]])` of the family: else
    /// `__prop_throw` mode `71` / `72` keyed by the member, then `fail`
    /// (with the exception pending).
    fn receiver_or(self, function: &mut FnBuilder<'_>, fail: impl FnOnce(&mut FnBuilder<'_>)) {
        let this = self.this();
        let family = self.fresh_state();
        let mode = if self.is_async {
            PROP_THROW_ADSTACK_RECEIVER
        } else {
            PROP_THROW_DSTACK_RECEIVER
        };
        let key = HEAP_BITS | i64::from(static_key(self.strings, self.op.key(self.is_async)));
        wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(this));
        emit_is_wrapper(function, this, abi::CLASS_DISPOSABLE_STACK);
        wasm!(function;
            If(BlockType::Result(ValType::I32)),
            LocalGet(this), I32WrapI64, I32Load(m32(abi::DSTACK_STATE_OFFSET)),
            I32Const(abi::DSTACK_ASYNC), I32And, I32Const(family), I32Eq,
            Else, I32Const(0), End,
            I32Eqz, If(BlockType::Empty),
            LocalGet(this), I64Const(key), I32Const(mode), Call(self.helpers.prop_throw),
        );
        fail(function);
        wasm!(function; End);
    }

    /// [`Self::receiver_or`] returning `undefined` on a bad receiver.
    fn receiver(self, function: &mut FnBuilder<'_>) {
        self.receiver_or(function, |function| {
            wasm!(function; I64Const(UNDEFINED_BITS), Return);
        });
    }

    /// The receiver check, then the `ReferenceError` of a disposed stack.
    fn pending_receiver(self, function: &mut FnBuilder<'_>) {
        self.receiver(function);
        wasm!(function;
            LocalGet(self.this()), I32WrapI64, I32Load(m32(abi::DSTACK_STATE_OFFSET)),
            I32Const(abi::DSTACK_DISPOSED), I32And, If(BlockType::Empty),
        );
        let [message, stack] = ALREADY_DISPOSED[usize::from(self.is_async)];
        let error = IrNode::error_object(
            ErrorKind::ReferenceError,
            Some(IrNode::Str(message.into())),
            IrNode::Str(stack.into()),
        );
        emit_throw_error(
            &error,
            function,
            self.frame.scratch(),
            self.strings,
            self.helpers,
        );
        wasm!(function; End);
    }

    /// Append the record `(value, method, mode)` (i64 locals) to the
    /// receiver's capability, creating its array on the first one; out of
    /// memory returns with the `RangeError` pending and nothing appended.
    fn add_record(self, function: &mut FnBuilder<'_>, value: u32, method: u32, mode: u32) {
        let (frame, helpers) = (self.frame, self.helpers);
        let (this, rec, cap) = (self.this(), frame.base(0), frame.x64(1));
        emit_alloc_const(function, helpers, REC_SIZE);
        wasm!(function;
            LocalTee(rec), I32Const(TYPE_ENV), I32Store8(MemArg { offset: 0, align: 0, memory_index: 0 }),
            LocalGet(rec), I32Const(REC_SLOTS), I32Store(m32(abi::HEADER_SIZE)),
            LocalGet(rec), LocalGet(value), I64Store(m64(REC_VALUE)),
            LocalGet(rec), LocalGet(method), I64Store(m64(REC_METHOD)),
            LocalGet(rec), LocalGet(mode), I64Store(m64(REC_MODE)),
        );
        return_if_pending(function);
        wasm!(function;
            LocalGet(this), I32WrapI64, I64Load(m64(abi::DSTACK_CAP_OFFSET)), LocalTee(cap),
            I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty),
            I32Const(0), Call(helpers.new_array()), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
            LocalSet(cap),
        );
        return_if_pending(function);
        wasm!(function;
            LocalGet(this), I32WrapI64, LocalGet(cap), I64Store(m64(abi::DSTACK_CAP_OFFSET)),
            End,
            LocalGet(cap), I32WrapI64,
            LocalGet(rec), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
            Call(helpers.array_push), Drop,
        );
        return_if_pending(function);
    }

    /// `use(value)`: the checks, then nothing for a nullish value of a
    /// `DisposableStack` and a method-less record for one of an
    /// `AsyncDisposableStack`; else `GetDisposeMethod` (`__dispose_method`,
    /// the async family falling back to `@@dispose` in mode
    /// [`MODE_FALLBACK`]); returns `value`.
    fn use_value(self, function: &mut FnBuilder<'_>) {
        let frame = self.frame;
        let (value, method, mode) = (frame.i64(1), frame.i64(2), frame.i64(3));
        frame.arg(function, 0);
        wasm!(function; LocalSet(value));
        self.pending_receiver(function);
        wasm!(function; I64Const(MODE_CALL), LocalSet(mode));
        emit_is_nullish(function, value);
        wasm!(function; If(BlockType::Empty));
        if self.is_async {
            wasm!(function;
                I64Const(UNDEFINED_BITS), LocalSet(method),
                I64Const(UNDEFINED_BITS), LocalSet(frame.x64(0)),
            );
            self.add_record(function, frame.x64(0), method, mode);
        }
        wasm!(function; LocalGet(value), Return, End);
        let lookup = if self.is_async {
            DisposeLookup::Async
        } else {
            DisposeLookup::Sync
        };
        wasm!(function; LocalGet(value));
        emit_dispose_method(lookup, function, self.helpers);
        wasm!(function; LocalSet(method));
        return_if_pending(function);
        if self.is_async {
            wasm!(function;
                LocalGet(method), I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty),
                LocalGet(value),
            );
            emit_dispose_method(DisposeLookup::AsyncFallback, function, self.helpers);
            wasm!(function; LocalSet(method));
            return_if_pending(function);
            wasm!(function; I64Const(MODE_FALLBACK), LocalSet(mode), End);
        }
        self.add_record(function, value, method, mode);
        wasm!(function; LocalGet(value));
    }

    /// `adopt(value, onDispose)` / `defer(onDispose)`: the checks, then a
    /// non-callable callback throws mode `69` keyed `onDispose` /
    /// `onDisposeAsync`; records `(value, onDispose, adopt)` /
    /// `(undefined, onDispose, call)`; returns `value` / `undefined`.
    fn adopt_or_defer(self, function: &mut FnBuilder<'_>) {
        let frame = self.frame;
        let (value, callback, mode) = (frame.i64(1), frame.i64(2), frame.i64(3));
        let adopt = self.op == StackOp::Adopt;
        if adopt {
            frame.arg(function, 0);
            wasm!(function; LocalSet(value));
            frame.arg(function, 1);
            wasm!(function; LocalSet(callback), I64Const(MODE_ADOPT), LocalSet(mode));
        } else {
            frame.arg(function, 0);
            wasm!(function;
                LocalSet(callback),
                I64Const(UNDEFINED_BITS), LocalSet(value),
                I64Const(MODE_CALL), LocalSet(mode),
            );
        }
        self.pending_receiver(function);
        emit_is_function(function, callback, self.helpers);
        let key = static_key(self.strings, KEY_ON_DISPOSE[usize::from(self.is_async)]);
        wasm!(function;
            I32Eqz, If(BlockType::Empty),
            LocalGet(self.this()), I64Const(HEAP_BITS | i64::from(key)),
            I32Const(PROP_THROW_DISPOSE_NOT_CALLABLE), Call(self.helpers.prop_throw),
            I64Const(UNDEFINED_BITS), Return,
            End,
        );
        self.add_record(function, value, callback, mode);
        wasm!(function; LocalGet(value));
    }

    /// `move()`: the checks, then a fresh pending stack over the family's
    /// realm prototype (never `new.target`'s) takes the capability, and the
    /// receiver is left empty and disposed.
    fn move_stack(self, function: &mut FnBuilder<'_>) {
        let (this, proto, b) = (self.this(), self.frame.i64(1), self.frame.base(1));
        self.pending_receiver(function);
        wasm!(function; I64Const(self.prototype_bits()), LocalSet(proto));
        self.alloc(function, proto);
        wasm!(function; Drop);
        return_if_pending(function);
        wasm!(function;
            LocalGet(b),
            LocalGet(this), I32WrapI64, I64Load(m64(abi::DSTACK_CAP_OFFSET)),
            I64Store(m64(abi::DSTACK_CAP_OFFSET)),
            LocalGet(this), I32WrapI64, I64Const(UNDEFINED_BITS),
            I64Store(m64(abi::DSTACK_CAP_OFFSET)),
            LocalGet(this), I32WrapI64,
            LocalGet(this), I32WrapI64, I32Load(m32(abi::DSTACK_STATE_OFFSET)),
            I32Const(abi::DSTACK_DISPOSED), I32Or, I32Store(m32(abi::DSTACK_STATE_OFFSET)),
            LocalGet(b), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
        );
    }

    /// Mark the pending receiver disposed and move its capability into
    /// `walk.list`, leaving it `undefined`.
    fn detach(self, function: &mut FnBuilder<'_>, walk: Walk) {
        let this = self.this();
        wasm!(function;
            LocalGet(this), I32WrapI64,
            LocalGet(this), I32WrapI64, I32Load(m32(abi::DSTACK_STATE_OFFSET)),
            I32Const(abi::DSTACK_DISPOSED), I32Or, I32Store(m32(abi::DSTACK_STATE_OFFSET)),
            LocalGet(this), I32WrapI64, I64Load(m64(abi::DSTACK_CAP_OFFSET)), LocalSet(walk.list),
            LocalGet(this), I32WrapI64, I64Const(UNDEFINED_BITS),
            I64Store(m64(abi::DSTACK_CAP_OFFSET)),
            I32Const(0), LocalSet(walk.index),
            LocalGet(walk.list), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty),
            LocalGet(walk.list), I32WrapI64, I32Load(m32(abi::ARRAY_LEN_OFFSET)),
            LocalSet(walk.index),
            End,
        );
    }

    /// Push `1` when the receiver is disposed.
    fn is_disposed(self, function: &mut FnBuilder<'_>) {
        wasm!(function;
            LocalGet(self.this()), I32WrapI64, I32Load(m32(abi::DSTACK_STATE_OFFSET)),
            I32Const(abi::DSTACK_DISPOSED), I32And,
        );
    }

    /// `DisposableStack.prototype.dispose()`: the receiver check; a disposed
    /// stack returns `undefined`; else it becomes disposed and its records
    /// are called from the top, each throw recorded, then the error is
    /// thrown or `undefined` returned.
    fn dispose(self, function: &mut FnBuilder<'_>) {
        let (frame, strings, helpers) = (self.frame, self.strings, self.helpers);
        let walk = Walk::new(frame);
        self.receiver(function);
        self.is_disposed(function);
        wasm!(function; If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End);
        self.detach(function, walk);
        wasm!(function;
            I32Const(0), LocalSet(walk.flags),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(walk.index), I32Eqz, BrIf(1),
        );
        walk.load_record(function);
        walk.call(function, frame, helpers);
        wasm!(function; Drop, GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        walk.take(function);
        walk.record(function, frame, strings, helpers);
        wasm!(function;
            End,
            Br(0),
            End, End,
            LocalGet(walk.flags), I32Const(F_HAS_ERR), I32And, If(BlockType::Empty),
            LocalGet(walk.err), GlobalSet(EXC_VALUE_GLOBAL),
            I32Const(1), GlobalSet(EXC_PENDING_GLOBAL),
            End,
            I64Const(UNDEFINED_BITS),
        );
    }

    /// `AsyncDisposableStack.prototype.disposeAsync()` (never a synchronous
    /// throw): a fresh `%Promise%` `P`; a bad receiver rejects it with the
    /// `TypeError`, a disposed stack fulfills it; else the stack becomes
    /// disposed, its records move into a fresh state block and the first
    /// [`AsyncDisposeStep::Run`] step runs. Returns `P`.
    fn dispose_async(self, function: &mut FnBuilder<'_>) {
        let (frame, helpers) = (self.frame, self.helpers);
        let walk = Walk::new(frame);
        let (p, st, st64) = (frame.i64(1), frame.base(1), frame.i64(2));
        let promise_proto = intrinsic_bits(Intrinsic::Prototype(BuiltinCtor::Promise), helpers);
        wasm!(function;
            I64Const(promise_proto), Call(helpers.promise_new()),
            I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(p),
        );
        let reject = |function: &mut FnBuilder<'_>| {
            wasm!(function;
                GlobalGet(EXC_VALUE_GLOBAL), LocalSet(walk.thrown),
                I32Const(0), GlobalSet(EXC_PENDING_GLOBAL), I64Const(0), GlobalSet(EXC_VALUE_GLOBAL),
                LocalGet(p), I32Const(abi::PROMISE_REJECTED), LocalGet(walk.thrown),
                Call(helpers.promise_settle()),
                LocalGet(p), Return,
            );
        };
        self.receiver_or(function, reject);
        self.is_disposed(function);
        wasm!(function;
            If(BlockType::Empty),
            LocalGet(p), I32Const(abi::PROMISE_FULFILLED), I64Const(UNDEFINED_BITS),
            Call(helpers.promise_settle()),
            LocalGet(p), Return,
            End,
        );
        self.detach(function, walk);
        emit_alloc_const(function, helpers, ST_SIZE);
        wasm!(function;
            LocalTee(st),
            I32Const(TYPE_ENV), I32Store8(MemArg { offset: 0, align: 0, memory_index: 0 }),
            LocalGet(st), I32Const(ST_SLOTS), I32Store(m32(abi::HEADER_SIZE)),
            LocalGet(st), LocalGet(p), I64Store(m64(ST_PROMISE)),
            LocalGet(st), LocalGet(walk.list), I64Store(m64(ST_LIST)),
            LocalGet(st), I64Const(UNDEFINED_BITS), I64Store(m64(ST_ERR)),
            LocalGet(st), LocalGet(walk.index), I32Store(m32(ST_INDEX)),
            LocalGet(st), I32Const(0), I32Store(m32(ST_FLAGS)),
            GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
        );
        reject(function);
        wasm!(function; End, LocalGet(st), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(st64));
        run_step(function, frame, st64, helpers);
        wasm!(function; LocalGet(p));
    }
}

/// The `disposeAsync()` step `step` (`env` the state block, DESIGN.md
/// §7.10.4).
fn emit_async_step(
    step: AsyncDisposeStep,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let st64 = frame.k;
    match step {
        AsyncDisposeStep::Run => emit_run(function, frame, strings, helpers),
        AsyncDisposeStep::Resume => {
            run_step(function, frame, st64, helpers);
            wasm!(function; I64Const(UNDEFINED_BITS));
        }
        AsyncDisposeStep::Reject => {
            if frame.k == 0 {
                // A reaction receives its value in slot 0; a program that can
                // reach `disposeAsync` has `K >= 1` (`codegen/mod.rs`).
                wasm!(function; Unreachable);
                return;
            }
            let walk = Walk::new(frame);
            let st = frame.base(1);
            frame.arg(function, 0);
            wasm!(function;
                LocalSet(walk.thrown),
                LocalGet(st64), I32WrapI64, LocalTee(st), I32Load(m32(ST_FLAGS)), LocalSet(walk.flags),
                LocalGet(st), I64Load(m64(ST_ERR)), LocalSet(walk.err),
            );
            walk.record(function, frame, strings, helpers);
            wasm!(function;
                LocalGet(st), LocalGet(walk.flags), I32Store(m32(ST_FLAGS)),
                LocalGet(st), LocalGet(walk.err), I64Store(m64(ST_ERR)),
            );
            run_step(function, frame, st64, helpers);
            wasm!(function; I64Const(UNDEFINED_BITS));
        }
    }
}

/// Call [`AsyncDisposeStep::Run`] over the state block jsval in i64 `st64`;
/// a throw it leaves pending (none is expected) rejects the result promise.
fn run_step(function: &mut FnBuilder<'_>, frame: Frame, st64: u32, helpers: Helpers<'_>) {
    let reason = frame.x64(0);
    let run = Builtin::Disposal(DisposalOp::AsyncStep(AsyncDisposeStep::Run));
    call_internal(function, run, st64, Some(st64), helpers);
    wasm!(function;
        Drop,
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
        GlobalGet(EXC_VALUE_GLOBAL), LocalSet(reason),
        I32Const(0), GlobalSet(EXC_PENDING_GLOBAL), I64Const(0), GlobalSet(EXC_VALUE_GLOBAL),
        LocalGet(st64), I32WrapI64, I64Load(m64(ST_PROMISE)),
        I32Const(abi::PROMISE_REJECTED), LocalGet(reason), Call(helpers.promise_settle()),
        End,
    );
}

/// `Await(walk.result)` of a [`AsyncDisposeStep::Run`] step: save the walk
/// into the state block (in rooted i32 `frame.base(1)`), then
/// `PerformPromiseThen(result, Resume, Reject)` over it, then return.
fn await_result(function: &mut FnBuilder<'_>, frame: Frame, walk: Walk, helpers: Helpers<'_>) {
    let (st, st64) = (frame.base(1), frame.k);
    wasm!(function;
        LocalGet(st), LocalGet(walk.index), I32Store(m32(ST_INDEX)),
        LocalGet(st), LocalGet(walk.flags), I32Store(m32(ST_FLAGS)),
        LocalGet(st), LocalGet(walk.err), I64Store(m64(ST_ERR)),
        LocalGet(walk.result),
    );
    let slot = |step| helpers.builtin_slot(Builtin::Disposal(DisposalOp::AsyncStep(step)));
    let scratch = frame.scratch();
    let mark = function.temp_mark();
    function.root_temp(TempClass::Jsval);
    emit_settler_value(
        slot(AsyncDisposeStep::Resume),
        st64,
        function,
        scratch,
        helpers,
    );
    function.root_temp(TempClass::Jsval);
    emit_settler_value(
        slot(AsyncDisposeStep::Reject),
        st64,
        function,
        scratch,
        helpers,
    );
    function.release_temps(mark);
    wasm!(function;
        I64Const(UNDEFINED_BITS), I32Const(0), Call(helpers.promise_react()),
        I64Const(UNDEFINED_BITS), Return,
    );
}

/// The [`AsyncDisposeStep::Run`] body: `DisposeResources` for an async
/// stack from where the last await left it. A method-less record sets
/// `needs`; a call that throws synchronously (modes call / adopt) is
/// recorded; otherwise its result (`undefined` for the fallback mode, or a
/// promise rejected with the fallback's throw) is awaited through
/// `PromiseResolve` and the `Resume` / `Reject` reactions, after the state
/// is saved. After the last record, `needs` without an await awaits
/// `undefined` once; then the result promise rejects with the error or
/// fulfills with `undefined`.
fn emit_run(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let walk = Walk::new(frame);
    let (st, st64) = (frame.base(1), frame.k);
    let wait = |function: &mut FnBuilder<'_>| await_result(function, frame, walk, helpers);
    wasm!(function;
        LocalGet(st64), I32WrapI64, LocalTee(st), I64Load(m64(ST_LIST)), LocalSet(walk.list),
        LocalGet(st), I64Load(m64(ST_ERR)), LocalSet(walk.err),
        LocalGet(st), I32Load(m32(ST_INDEX)), LocalSet(walk.index),
        LocalGet(st), I32Load(m32(ST_FLAGS)), LocalSet(walk.flags),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(walk.index), I32Eqz, BrIf(1),
    );
    walk.load_record(function);
    wasm!(function;
        LocalGet(walk.method), I64Const(UNDEFINED_BITS), I64Eq, If(BlockType::Empty),
        LocalGet(walk.flags), I32Const(F_NEEDS), I32Or, LocalSet(walk.flags),
        Br(1),
        End,
    );
    walk.call(function, frame, helpers);
    wasm!(function;
        LocalSet(walk.result),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    walk.take(function);
    wasm!(function;
        LocalGet(walk.mode), I64Const(MODE_FALLBACK), I64Eq, If(BlockType::Empty),
        LocalGet(walk.thrown), Call(helpers.promise_reject()), LocalSet(walk.result),
        Else,
    );
    walk.record(function, frame, strings, helpers);
    wasm!(function;
        Br(2),
        End,
        Else,
        LocalGet(walk.mode), I64Const(MODE_FALLBACK), I64Eq, If(BlockType::Empty),
        I64Const(UNDEFINED_BITS), LocalSet(walk.result),
        End,
        End,
        LocalGet(walk.flags), I32Const(F_AWAITED), I32Or, LocalSet(walk.flags),
        LocalGet(walk.result), Call(helpers.promise_resolve()), LocalSet(walk.result),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty),
    );
    walk.take(function);
    walk.record(function, frame, strings, helpers);
    wasm!(function; Br(1), End);
    wait(function);
    wasm!(function;
        End, End,
        LocalGet(walk.flags), I32Const(F_NEEDS | F_AWAITED), I32And, I32Const(F_NEEDS), I32Eq,
        If(BlockType::Empty),
        LocalGet(walk.flags), I32Const(F_AWAITED), I32Or, LocalSet(walk.flags),
        I64Const(UNDEFINED_BITS), Call(helpers.promise_resolve()), LocalSet(walk.result),
    );
    wait(function);
    wasm!(function;
        End,
        LocalGet(walk.flags), I32Const(F_HAS_ERR), I32And,
        If(BlockType::Empty),
        LocalGet(st), I64Load(m64(ST_PROMISE)),
        I32Const(abi::PROMISE_REJECTED), LocalGet(walk.err),
        Call(helpers.promise_settle()),
        Else,
        LocalGet(st), I64Load(m64(ST_PROMISE)),
        I32Const(abi::PROMISE_FULFILLED), I64Const(UNDEFINED_BITS),
        Call(helpers.promise_settle()),
        End,
        I64Const(UNDEFINED_BITS),
    );
}
