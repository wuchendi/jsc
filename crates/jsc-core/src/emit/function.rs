#[allow(clippy::wildcard_imports)]
use super::*;

/// A builder with the user-function layout: `params` parameters (the `K`
/// jsval arguments, `env`, and a raw `argc` when present), the IR locals up to
/// `locals` as jsvals, then the 33 scratch locals of [`emit_main`].
pub(super) fn user_builder(params: u32, locals: u32, leaves: &LeafSet) -> FnBuilder<'_> {
    use LocalClass::{Base, Jsval, Raw};
    let mut b = FnBuilder::new(leaves);
    for param in 0..params {
        b.param(if param == abi::ARG_SLOTS + 1 {
            Raw(ValType::I64)
        } else {
            Jsval
        });
    }
    b.locals(locals - params + 3, Jsval); // IR locals, scratch +0..+2
    b.locals(1, Base); // +3
    b.locals(3, Jsval); // +4..+6
    b.locals(1, Base); // +7
    b.locals(1, Base); // +8
    b.locals(2, Raw(ValType::I32)); // +9, +10 (integers)
    b.locals(2, Base); // +11, +12
    b.locals(1, Jsval); // +13
    b.locals(7, Jsval); // +14..+20
    b.locals(1, Base); // +21
    b.locals(2, Jsval); // +22, +23
    b.locals(6, Raw(ValType::I64)); // +24..+29 (Date arithmetic)
    b.locals(1, Raw(ValType::I32)); // +30 (KIND_TMP)
    b.locals(2, Raw(ValType::I64)); // +31, +32 (NUM_A, NUM_B)
    b
}

/// The raw `i32` scratch local of a receiver kind test (`scratch + KIND_TMP`):
/// a base read and dropped with no safepoint in between, so never rooted.
pub(super) const KIND_TMP: u32 = 30;

/// The raw `i64` scratch of the numeric operators (`scratch + NUM_A`, `NUM_B`):
/// operands stashed for their `ToNumber` and tag tests. Never rooted: a heap
/// value in one is only passed by value, or rooted by the cold coerce arm.
pub(super) const NUM_A: u32 = 31;
pub(super) const NUM_B: u32 = 32;

/// A jsval local or parameter, written through to its root slot when live.
pub(super) const ROOT_JS: LocalClass = LocalClass::Jsval;
/// An `i32` block base or property key, rooted as `HEAP | base` when live.
pub(super) const ROOT_BASE: LocalClass = LocalClass::Base;
/// An `i32` integer, interior address, or base kept alive by another root.
pub(super) const RAW_I32: LocalClass = LocalClass::Raw(ValType::I32);
/// Raw `i64` bits that are not a jsval.
pub(super) const RAW_I64: LocalClass = LocalClass::Raw(ValType::I64);
/// A raw `f64`.
pub(super) const RAW_F64: LocalClass = LocalClass::Raw(ValType::F64);

/// A builder for a hand-written helper with the given parameter and local
/// classes, numbered in order from local 0.
pub(super) fn helper_builder<'a>(
    leaves: &'a LeafSet,
    params: &[LocalClass],
    locals: &[LocalClass],
) -> FnBuilder<'a> {
    let mut builder = FnBuilder::new(leaves);
    for class in params {
        builder.param(*class);
    }
    for class in locals {
        builder.local(*class);
    }
    builder
}

/// Declare the 24 expression-scratch locals `+0..+23` of [`user_builder`],
/// for helpers that build a value through `emit_node`.
pub(super) fn declare_scratch(builder: &mut FnBuilder<'_>) {
    builder.locals(3, ROOT_JS); // +0..+2
    builder.locals(1, ROOT_BASE); // +3
    builder.locals(3, ROOT_JS); // +4..+6
    builder.locals(2, ROOT_BASE); // +7, +8
    builder.locals(2, RAW_I32); // +9, +10 (integers)
    builder.locals(2, ROOT_BASE); // +11, +12
    builder.locals(8, ROOT_JS); // +13..+20
    builder.locals(1, ROOT_BASE); // +21
    builder.locals(2, ROOT_JS); // +22, +23
}

/// Finish a user-code builder; a violated invariant is a compiler bug.
pub(super) fn finish_builder(builder: FnBuilder<'_>) -> Function {
    builder
        .finish()
        .unwrap_or_else(|error| unreachable!("function builder: {error}"))
}

/// Emit the `main` entry function body from the program's top-level statements.
///
/// The result is the last expression statement's value, left on the stack;
/// every other expression statement's value is dropped so the stack stays
/// balanced. A program with no expression statement pushes the `undefined`
/// jsval (matching JS: the completion value of a declaration-only program).
pub(super) fn emit_main(
    program: &IrProgram,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    // One i64 local per top-level variable, plus three trailing i64 scratch
    // locals (indices `program.locals`/`+1`/`+2`) used to inspect operand bits:
    // `typeof` and truthiness use the first, strict `===`/`!==` uses both, and
    // `obj[i] = v` uses the third to stash the assigned value across the tag
    // dispatch. One further i32 scratch local (index `+3`) holds the fresh
    // allocation pointer while an array/object/function/cell/env block is written;
    // three more i64 scratch locals (`+4`/`+5`/`+6`) hold a short-circuit
    // operator's left operand, a `CellSet` value across its store, and a
    // closure environment pointer across a function-value build; and a
    // final i32 scratch local (`+7`) holds an indirect call's callee block base.
    // Five further i32 scratch locals (`+8`..`+12`) and one i64 (`+13`) drive an
    // array higher-order loop: receiver base, length, index, callback base,
    // result base, and the accumulator / truthiness temp.
    // Five more i64 scratch locals (`+14`..`+18`) are DEDICATED HIGH slots for the
    // member/index WRITE (`+14` receiver, `+15` key/index, `+16` value) and the
    // computed-index READ (`+17` receiver, `+18` key/index) stash. They sit
    // ABOVE the `+0..+13` slots that child sub-expressions reuse, so a computed RHS
    // or index (e.g. `o.v = 3+4`, `a[i+1]`) can no longer clobber the stashed
    // receiver/key/value before the store/load reads them back. Get and set use
    // DISJOINT slots so a set whose value child is itself an index read (e.g.
    // `o.v = a[0]`) is safe too. LIMITATION: same-kind nesting (`a[b[i]]`, chained
    // `a[i] = (b[j] = k)`) still shares these fixed slots and is out of scope — a
    // full fix needs a depth-indexed scratch allocator.
    // Two more i64 slots (`+19` current prototype, `+20` target prototype) walk the
    // `proto` chain for a multi-hop `instanceof` (`extends`).
    // One i32 (`+21`) holds a generator frame/env base and two i64 (`+22`/`+23`)
    // hold the generator handle and its state-machine result across a `gen.next()`
    // driver / `MakeGenerator` construction.
    // Six more i64 slots (`+24`..`+29`) are the `Date` field-method scratch: the
    // guest-side civil-from-days / time-of-day arithmetic runs entirely over these
    // (a `Date` method takes no arguments, so no child sub-expression is live).
    // One raw i32 (`+30`, `KIND_TMP`) holds a receiver's kind for one test, and two
    // raw i64 (`+31`/`+32`, `NUM_A`/`NUM_B`) stash the numeric operators' operands.
    let mut function = user_builder(0, program.locals, leaves);
    let scratch = program.locals;
    // Fresh unwinding state for this function body: no active `try`
    // handler, control-nesting depth 0.
    helpers.unwind.borrow_mut().reset();
    // Allocate every module cell holding the TDZ hole before any user code, so a
    // hoisted top-level function called before the binding's declaration runs
    // reaches a valid cell and its access guard throws.
    for slot in 0..program.module_cells {
        let global = MODULE_CELL_GLOBAL_BASE + slot;
        emit_cell_new(&IrNode::Undefined, &mut function, scratch, strings, helpers);
        function.instruction(&Instruction::GlobalSet(global));
        function.instruction(&Instruction::GlobalGet(global));
        function.instruction(&Instruction::I32WrapI64);
        function.instruction(&Instruction::I64Const(TDZ_HOLE_BITS));
        function.instruction(&Instruction::I64Store(MemArg {
            offset: HEADER_SIZE as u64,
            align: 3,
            memory_index: 0,
        }));
    }

    let last_expr = program
        .stmts
        .iter()
        .rposition(|stmt| matches!(stmt, IrStmt::Expr(_)));
    for (index, stmt) in program.stmts.iter().enumerate() {
        match stmt {
            IrStmt::Expr(node) if Some(index) == last_expr => {
                emit_node(node, &mut function, scratch, strings, helpers);
            }
            _ => emit_stmt(stmt, &mut function, scratch, strings, helpers, None, None),
        }
    }
    if last_expr.is_none() {
        function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    }
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// What `_start` writes on fd 2 when nothing can settle the promise of the
/// entry module any more.
pub(super) const UNSETTLED_AWAIT: &str = "Warning: unsettled top-level await\n";

/// The exit code of a program whose entry module never settles.
const UNSETTLED_EXIT_CODE: i32 = 13;

/// Emit `_start` (§2.4): run `main`, drain unless a script threw, report an
/// uncaught exception or the first unhandled rejection on fd 2 with
/// `proc_exit(1)`, and otherwise print the completion value when asked. For
/// an [`EntryKind::AsyncModule`] a rejection of the promise `main` returned is
/// the uncaught exception.
#[allow(clippy::too_many_lines)]
pub(super) fn emit_start(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    options: CompileOptions,
    entry: EntryKind,
    leaves: &LeafSet,
) -> Function {
    use Instruction as I;
    let mut f = FnBuilder::new(leaves);
    let (value, error) = (f.local(LocalClass::Jsval), f.local(LocalClass::Jsval));
    let at = |text| I::I32Const(static_key(strings, text));
    let mem = |offset: u32, align| MemArg {
        offset: u64::from(offset),
        align,
        memory_index: 0,
    };
    let state = I::I32Load(mem(abi::PROMISE_STATE_OFFSET, 2));
    let settled = I::I64Load(mem(abi::PROMISE_VALUE_OFFSET, 3));
    let mut ops = vec![
        I::Call(IMPORT_FUNC_COUNT),
        I::LocalSet(value),
        I::GlobalGet(EXC_PENDING_GLOBAL),
    ];
    if entry == EntryKind::Script {
        ops.extend([I::I32Eqz, I::If(BlockType::Empty), I::Call(helpers.drain())]);
    } else {
        ops.extend([
            I::If(BlockType::Empty),
            I::GlobalGet(EXC_VALUE_GLOBAL),
            I::LocalSet(error),
            I::I32Const(0),
            I::GlobalSet(EXC_PENDING_GLOBAL),
            I::Call(helpers.drain()),
            I::LocalGet(error),
            I::GlobalSet(EXC_VALUE_GLOBAL),
            I::I32Const(1),
            I::GlobalSet(EXC_PENDING_GLOBAL),
            I::Else,
            I::Call(helpers.drain()),
        ]);
    }
    if entry == EntryKind::AsyncModule {
        ops.extend([
            I::LocalGet(value),
            I::I32WrapI64,
            state.clone(),
            I::I32Const(abi::PROMISE_REJECTED),
            I::I32Eq,
            I::If(BlockType::Empty),
            I::LocalGet(value),
            I::I32WrapI64,
            settled.clone(),
            I::GlobalSet(EXC_VALUE_GLOBAL),
            I::I32Const(1),
            I::GlobalSet(EXC_PENDING_GLOBAL),
            I::End,
        ]);
    }
    ops.extend([
        I::End,
        I::GlobalGet(EXC_PENDING_GLOBAL),
        I::If(BlockType::Empty),
        I::I32Const(2),
        at("Uncaught "),
        I::GlobalGet(EXC_VALUE_GLOBAL),
        I::Call(helpers.report()),
        I::I32Const(1),
        I::Call(PROC_EXIT_IMPORT),
        I::Unreachable,
        I::End,
        I::Call(helpers.first_unhandled()),
        I::LocalTee(error),
        I::I64Eqz,
        I::I32Eqz,
        I::If(BlockType::Empty),
        I::I32Const(2),
        at("Uncaught (in promise) "),
        I::LocalGet(error),
        I::I32WrapI64,
        settled.clone(),
        I::Call(helpers.report()),
        I::I32Const(1),
        I::Call(PROC_EXIT_IMPORT),
        I::Unreachable,
        I::End,
    ]);
    if entry == EntryKind::AsyncModule {
        ops.extend([
            I::LocalGet(value),
            I::I32WrapI64,
            state,
            I::I32Const(abi::PROMISE_PENDING),
            I::I32Eq,
            I::If(BlockType::Empty),
            I::I32Const(1),
            I::Call(helpers.out_flush()),
            at(UNSETTLED_AWAIT),
            I::Call(helpers.out_str()),
            I::I32Const(2),
            I::Call(helpers.out_flush()),
            I::I32Const(UNSETTLED_EXIT_CODE),
            I::Call(PROC_EXIT_IMPORT),
            I::Unreachable,
            I::End,
        ]);
    }
    if options.print_completion {
        ops.extend([I::I32Const(1), at(""), I::LocalGet(value)]);
        if entry == EntryKind::AsyncModule {
            ops.extend([I::I32WrapI64, settled]);
        }
        ops.push(I::Call(helpers.report()));
    }
    // A line left unfinished by a throwing `console.log` argument.
    ops.extend([I::I32Const(1), I::Call(helpers.out_flush()), I::End]);
    for op in &ops {
        f.instruction(op);
    }
    finish_builder(f)
}

/// Emit a user-defined function body.
///
/// Parameters occupy locals `0..params`; only the remaining `params..locals`
/// are declared here (wasm parameters are not re-declared as locals). Every
/// statement runs for its side effects — the function's value flows out through
/// `return`. A trailing `undefined` jsval is pushed as the fall-through result
/// for a function that reaches the end without returning; when the body always
/// returns, this constant is unreachable (and thus valid).
pub(super) fn emit_function(
    func: &IrFunction,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    // Body-declared locals plus the same scratch-local layout as [`emit_main`]:
    // three i64 (`func.locals`/`+1`/`+2`) to inspect operand bits and stash the
    // value of `obj[i] = v`, one i32 (`+3`) for block allocation, three i64
    // (`+4`/`+5`/`+6`) for a short-circuit operand / `CellSet` value / closure
    // environment pointer, one i32 (`+7`) for an indirect call's callee base, the
    // five i32 (`+8`..`+12`) plus one i64 (`+13`) array higher-order loop slots,
    // five i64 (`+14`..`+18`) dedicated high slots for the member/index
    // WRITE (`+14`/`+15`/`+16`) and computed-index READ (`+17`/`+18`) stash,
    // which sit above the child-reused `+0..+13` slots so a computed RHS/index
    // cannot clobber the stashed receiver/key/value, and two i64 (`+19`/`+20`) for
    // the multi-hop `instanceof` prototype-chain walk, one i32
    // (`+21`) plus two i64 (`+22`/`+23`) for the generator frame base / handle /
    // state-machine result, and six i64 (`+24`..`+29`) for the `Date`
    // field-method arithmetic. See [`emit_main`] for the full rationale
    // and the same-kind-nesting limitation.
    let mut function = user_builder(func.params, func.locals, leaves);
    let scratch = func.locals;
    // Fresh unwinding state for this function body.
    helpers.unwind.borrow_mut().reset();
    let frame = call_frame(func);
    emit_stack_guard(&mut function, scratch, frame, helpers);
    let body = |function: &mut FnBuilder<'_>| {
        emit_stmts(&func.body, function, scratch, strings, helpers, None, None);
    };
    match constructed_this(func) {
        Some(this) => object::with_object_local(this, || body(&mut function)),
        None => body(&mut function),
    }
    charge_stack(&mut function, -frame, helpers);
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// The `this` local of a base class constructor: the prologue snapshot
/// `this = __this`, the only write to it, taken under `new` (the call guard
/// throws otherwise), where `__this` is the allocated instance — so it
/// always holds an object. `None` for every other function (a derived
/// constructor's `this` starts in the TDZ; any other `this` may be a
/// primitive).
fn constructed_this(func: &IrFunction) -> Option<u32> {
    if func.info.kind != FnKind::Class {
        return None;
    }
    func.body.iter().find_map(|stmt| match stmt {
        IrStmt::Expr(IrNode::Assign { local, value }) if matches!(**value, IrNode::ThisGlobal) => {
            Some(*local)
        }
        _ => None,
    })
}

/// The estimated host stack bytes of one call of `func`.
pub(super) fn call_frame(func: &IrFunction) -> i32 {
    let params = func.params.saturating_mul(abi::CALL_FRAME_PARAM);
    let locals = (func.locals - func.params).saturating_mul(abi::CALL_FRAME_LOCAL);
    abi::CALL_FRAME_BASE
        .saturating_add(params)
        .saturating_add(locals)
        .min(abi::RUNNER_STACK_BUDGET)
        .cast_signed()
}

/// Add `bytes` to the call-stack guard's `$__stack_used`: a frame the guard
/// itself does not see ([`emit_stack_guard`]), or, negative, an exit that is
/// not a `Return` instruction.
pub(super) fn charge_stack(function: &mut impl Sink, bytes: i32, helpers: Helpers<'_>) {
    if helpers.stack_guard.is_some() {
        for op in [
            Instruction::GlobalGet(STACK_USED_GLOBAL),
            Instruction::I32Const(bytes),
            Instruction::I32Add,
            Instruction::GlobalSet(STACK_USED_GLOBAL),
        ] {
            function.instruction(&op);
        }
    }
}

/// `call_indirect` a user function from a runtime helper, charging the
/// helper's own frames while it runs.
pub(super) fn emit_callback(function: &mut impl Sink, helpers: Helpers<'_>) {
    let frames = abi::HELPER_CALL_FRAMES.cast_signed();
    charge_stack(function, frames, helpers);
    function.instruction(&Instruction::CallIndirect {
        type_index: helpers.fn_type,
        table_index: 0,
    });
    charge_stack(function, -frames, helpers);
}

/// The call-stack guard at a user function's entry: add its estimated host
/// `frame` to `$__stack_used` (every later `Return` takes it off), and throw a
/// `RangeError` when the active calls exceed the stack budget
/// ([`StackGuard`]) or the shadow stack cannot hold this function's largest
/// frame plus [`abi::SHADOW_STACK_MARGIN`].
pub(super) fn emit_stack_guard(
    function: &mut FnBuilder<'_>,
    scratch: u32,
    frame: i32,
    helpers: Helpers<'_>,
) {
    let Some(limit) = helpers.stack_guard else {
        return;
    };
    function.count_exits(STACK_USED_GLOBAL, frame);
    charge_stack(function, frame, helpers);
    let floor = abi::SHADOW_STACK_MARGIN.saturating_add(scratch.saturating_mul(8));
    for op in [
        Instruction::GlobalGet(STACK_USED_GLOBAL),
        Instruction::I32Const(limit.cast_signed()),
        Instruction::I32GtU,
        Instruction::GlobalGet(SP_GLOBAL),
        Instruction::I32Const(floor.cast_signed()),
        Instruction::I32LtS,
        Instruction::I32Or,
        Instruction::If(BlockType::Empty),
    ] {
        function.instruction(&op);
    }
    enter_frame(helpers);
    function.call_then_exit(helpers.stack_overflow());
    emit_throw_return(function, helpers);
    function.instruction(&Instruction::End);
    leave_frame(helpers);
}

/// `__stack_overflow()`: leave the call-stack guard's `RangeError` in flight.
pub(super) fn emit_stack_overflow(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut function = FnBuilder::new(leaves);
    declare_scratch(&mut function);
    let error = IrNode::error_object(
        ErrorKind::RangeError,
        Some(IrNode::Str(STACK_OVERFLOW_MSG.into())),
        IrNode::Str(STACK_OVERFLOW_STACK.into()),
    );
    emit_node(&error, &mut function, 0, strings, helpers);
    emit_set_exc_value(&mut function, helpers);
    for op in [
        Instruction::I32Const(1),
        Instruction::GlobalSet(EXC_PENDING_GLOBAL),
        Instruction::I32Const(0),
        Instruction::GlobalSet(CF_KIND_GLOBAL),
        Instruction::End,
    ] {
        function.instruction(&op);
    }
    finish_builder(function)
}

/// Emit the unwinding transfer for an in-flight exception.
///
/// This is the single primitive both `throw` and every call-site propagation
/// check funnel through, so the unwinding policy lives in one place.
///
/// # Handler-label stack
///
/// The emit context threads a stack of active handler landing-pad labels (the
/// `Unwind` handler entries). When that stack is non-empty this
/// helper `br`s to the top handler (the nearest enclosing `try`) so control lands
/// in its catch-dispatch block. With an empty stack the exception unwinds to the
/// enclosing function boundary: it emits the function's dummy result (every jsval
/// function returns `i64`, so the `undefined` bit-pattern) and a `return`,
/// popping the current frame. A callee thus returns to its caller, whose own
/// post-call check (see [`emit_propagate_if_pending`]) re-fires and unwinds one
/// frame further, until `main` returns and the run stage surfaces the exception.
/// No call site needs to know which unwinding target is active.
pub(super) fn emit_throw_return(function: &mut impl Sink, helpers: Helpers<'_>) {
    // The nearest enclosing `try`'s catch-dispatch block, as a `br`
    // immediate relative to the current control-nesting depth, or `None` when no
    // `try` is active in this function.
    let target = {
        let unwind = helpers.unwind.borrow();
        unwind.handlers.last().map(|&entry| unwind.depth - entry)
    };
    if let Some(rel) = target {
        // A handler is active: branch into its catch-dispatch block. The block's
        // catch arm then observes `$exc_pending` set and runs the `catch` body.
        function.instruction(&Instruction::Br(rel));
    } else {
        // No handler: unwind to the function boundary — emit the dummy
        // `i64` result and `return`, popping this frame so the caller's own
        // post-call check re-fires one frame further out.
        function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
        function.instruction(&Instruction::Return);
    }
}

/// Enter a wasm control frame (`block`/`loop`/`if`) that may wrap a throw or a
/// throwing-call site: bump the tracked nesting depth so a `throw`
/// reached inside computes the correct handler-relative `br`. Every
/// [`enter_frame`] must be balanced by a [`leave_frame`].
pub(super) fn enter_frame(helpers: Helpers<'_>) {
    helpers.unwind.borrow_mut().depth += 1;
}

/// Leave a frame entered with [`enter_frame`], restoring the nesting depth.
pub(super) fn leave_frame(helpers: Helpers<'_>) {
    helpers.unwind.borrow_mut().depth -= 1;
}

/// Emit a post-call check that unwinds if a callee left an exception in flight.
/// Inserted after every user-function / callback invocation (but not
/// after pure builtins, which cannot throw): the callee's `i64` result is
/// already on top of the stack, so this reads `$exc_pending` and, when set,
/// runs [`emit_throw_return`] to unwind one more frame. On the no-exception path
/// the `if` falls through leaving the callee's result untouched, so the check is
/// transparent to the surrounding expression.
pub(super) fn emit_propagate_if_pending(function: &mut impl Sink, helpers: Helpers<'_>) {
    function.instruction(&Instruction::GlobalGet(EXC_PENDING_GLOBAL));
    function.instruction(&Instruction::If(BlockType::Empty));
    // The `if` opens a control frame around the throw transfer; count it so a
    // `br` to an enclosing `try` handler uses the right relative depth.
    enter_frame(helpers);
    emit_throw_return(function, helpers);
    leave_frame(helpers);
    function.instruction(&Instruction::End);
}

/// The nearest enclosing `try` FINALLY landing pad as a relative `br`
/// immediate at the current control-nesting depth, or `None` when no `finally` is
/// active in this function. A `return`/`break`/`continue` that must run a finally
/// `br`s here (mirrors [`emit_throw_return`]'s handler lookup, but over the
/// finalizer-only stack).
fn nearest_finalizer_rel(helpers: Helpers<'_>) -> Option<u32> {
    let unwind = helpers.unwind.borrow();
    unwind.finalizers.last().map(|&entry| unwind.depth - entry)
}

/// Emit a `return` transfer that runs every enclosing `finally` first.
///
/// The return value is already on top of the stack. When a `finally` is active
/// the value is stashed in `$cf_value`, the completion kind recorded in
/// `$cf_kind`, and control `br`s to the nearest finalizer (whose post-body
/// dispatch later resumes the return); with no active `finally` the value is
/// returned directly. Either path first clears the OTHER in-flight completion
/// channel (`$exc_pending`) so at most one abrupt completion stays pending — this
/// is how a `return` inside a `finally` overrides a still-pending throw.
pub(super) fn emit_return_transfer(function: &mut impl Sink, helpers: Helpers<'_>) {
    if let Some(rel) = nearest_finalizer_rel(helpers) {
        function.instruction(&Instruction::GlobalSet(CF_VALUE_GLOBAL));
        function.instruction(&Instruction::I32Const(0));
        function.instruction(&Instruction::GlobalSet(EXC_PENDING_GLOBAL));
        function.instruction(&Instruction::I32Const(CF_RETURN));
        function.instruction(&Instruction::GlobalSet(CF_KIND_GLOBAL));
        function.instruction(&Instruction::Br(rel));
    } else {
        // Direct return: clear any pending completion this return overrides (a
        // `finally`'s own return supersedes the pending throw/return that
        // triggered the finally), then return the value left on the stack.
        function.instruction(&Instruction::I32Const(0));
        function.instruction(&Instruction::GlobalSet(CF_KIND_GLOBAL));
        function.instruction(&Instruction::I32Const(0));
        function.instruction(&Instruction::GlobalSet(EXC_PENDING_GLOBAL));
        function.instruction(&Instruction::Return);
    }
}

/// Emit a `break`/`continue` transfer that runs any enclosing `finally` between
/// here and the loop target first. `label` is the relative `br` immediate
/// of the ultimate target (the loop's break or continue block); `kind` is
/// [`CF_BREAK`] or [`CF_CONTINUE`]. `target` is the labeled-loop id when this is a
/// labeled `break`/`continue` (`Some(id)`) or `None` for the nearest loop; it is
/// stashed in [`CF_VALUE_GLOBAL`] so a resume after an intervening `finally`
/// re-issues toward the SAME loop. A finalizer strictly INSIDE the loop
/// (relative depth below `label`, so encountered before the target when
/// unwinding) is run first via the pending-completion channel; a finalizer
/// outside the loop — or none — means the target is branched to directly. The
/// direct path clears the pending channels so a `break`/`continue` inside a
/// `finally` overrides whatever completion triggered it.
pub(super) fn emit_loop_transfer(
    function: &mut impl Sink,
    helpers: Helpers<'_>,
    kind: i32,
    label: u32,
    target: Option<u32>,
) {
    match nearest_finalizer_rel(helpers) {
        Some(rel) if rel < label => {
            function.instruction(&Instruction::I32Const(0));
            function.instruction(&Instruction::GlobalSet(EXC_PENDING_GLOBAL));
            function.instruction(&Instruction::I32Const(kind));
            function.instruction(&Instruction::GlobalSet(CF_KIND_GLOBAL));
            // Stash the target loop (0 = nearest, id + 1 = labeled) so the resume
            // past the finally aims at the same loop.
            function.instruction(&Instruction::I64Const(encode_loop_target(target)));
            function.instruction(&Instruction::GlobalSet(CF_VALUE_GLOBAL));
            function.instruction(&Instruction::Br(rel));
        }
        _ => {
            function.instruction(&Instruction::I32Const(0));
            function.instruction(&Instruction::GlobalSet(CF_KIND_GLOBAL));
            function.instruction(&Instruction::I32Const(0));
            function.instruction(&Instruction::GlobalSet(EXC_PENDING_GLOBAL));
            function.instruction(&Instruction::Br(label));
        }
    }
}

/// Encode a labeled-`break`/`continue` target for [`CF_VALUE_GLOBAL`]: `0` for the
/// nearest loop (an unlabeled `break`/`continue`), or the loop id `+ 1` for a
/// labeled one, so `0` stays reserved for "nearest".
fn encode_loop_target(target: Option<u32>) -> i64 {
    match target {
        Some(id) => i64::from(id) + 1,
        None => 0,
    }
}

/// The relative `br` immediate from the current depth to the labeled loop `id`'s
/// `break` (`want_continue == false`) or `continue` (`true`) landing block, using
/// the absolute-depth entries recorded when its `while` was emitted. The target is
/// always present — a labeled `break`/`continue` is only lowered inside its loop.
pub(super) fn labeled_target_rel(helpers: Helpers<'_>, id: u32, want_continue: bool) -> u32 {
    let unwind = helpers.unwind.borrow();
    let Some(target) = unwind.labels.iter().rev().find(|t| t.id == id) else {
        // A labeled break/continue is only ever lowered inside its target loop, so
        // the entry is always on the stack here.
        unreachable!("labeled break/continue target loop must be active");
    };
    let entry = if want_continue {
        target.continue_entry
    } else {
        target.break_entry
    };
    unwind.depth - entry
}

/// Resume a `return`/`break`/`continue` that was routed through the `finally`
/// just emitted. Placed right after [`emit_propagate_if_pending`] (which
/// handles a pending throw): reads `$cf_kind` and, for the pending kind, re-issues
/// the transfer FROM THIS lexical point — routing to the next outer finalizer
/// when one still intervenes, or reaching the ultimate target (function boundary
/// / loop label) otherwise. The three checks are independent `if`s; each transfer
/// diverges, so at most one runs. If the `finally` itself completed abruptly its
/// own transfer already overwrote `$cf_kind`, so a superseded completion never
/// fires here. `break_label`/`continue_label` are the loop targets in scope at
/// the enclosing `try`'s own depth (the same values threaded to the finally body).
pub(super) fn emit_resume_pending_completion(
    function: &mut impl Sink,
    helpers: Helpers<'_>,
    break_label: Option<u32>,
    continue_label: Option<u32>,
) {
    // Pending return: the routed value is already in `$cf_value`.
    function.instruction(&Instruction::GlobalGet(CF_KIND_GLOBAL));
    function.instruction(&Instruction::I32Const(CF_RETURN));
    function.instruction(&Instruction::I32Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    enter_frame(helpers);
    function.instruction(&Instruction::GlobalGet(CF_VALUE_GLOBAL));
    emit_return_transfer(function, helpers);
    leave_frame(helpers);
    function.instruction(&Instruction::End);

    // Pending break/continue: re-issue toward the loop target in scope here — the
    // nearest loop (unlabeled) or, disambiguated by the stashed `$cf_value`, an
    // enclosing labeled loop.
    emit_loop_resume(function, helpers, CF_BREAK, break_label, false);
    emit_loop_resume(function, helpers, CF_CONTINUE, continue_label, true);
}

/// Emit the resume dispatch for one abrupt-loop kind (`break` or `continue`) after
/// a `finally`. When no labeled loop is active this is the original
/// single re-issue toward `nearest_label` (the nearest loop's target in scope
/// here). Inside a labeled loop it becomes a guarded dispatch: one `if` re-issuing
/// toward the nearest loop (`$cf_value == 0`), plus one per active labeled loop
/// (`$cf_value == id + 1`), so a routed labeled `break`/`continue` reaches the
/// SAME loop it originally targeted. `want_continue` picks the loop's continue vs
/// break landing block for the labeled targets.
fn emit_loop_resume(
    function: &mut impl Sink,
    helpers: Helpers<'_>,
    kind: i32,
    nearest_label: Option<u32>,
    want_continue: bool,
) {
    // Snapshot the active labeled loop ids before emitting (each guard opens a
    // frame that shifts the depth `labeled_target_rel` reads).
    let label_ids: Vec<u32> = helpers
        .unwind
        .borrow()
        .labels
        .iter()
        .map(|t| t.id)
        .collect();

    if label_ids.is_empty() {
        // No labeled loop can be pending: keep the plain nearest-target re-issue.
        if let Some(label) = nearest_label {
            emit_kind_guard(function, helpers, kind, None, |f, h| {
                emit_loop_transfer(f, h, kind, label + 1, None);
            });
        }
        return;
    }

    // Nearest loop (unlabeled `break`/`continue`, `$cf_value == 0`).
    if let Some(label) = nearest_label {
        emit_kind_guard(
            function,
            helpers,
            kind,
            Some(encode_loop_target(None)),
            |f, h| {
                emit_loop_transfer(f, h, kind, label + 1, None);
            },
        );
    }
    // One guarded re-issue per active labeled loop (`$cf_value == id + 1`).
    for id in label_ids {
        emit_kind_guard(
            function,
            helpers,
            kind,
            Some(encode_loop_target(Some(id))),
            |f, h| {
                let rel = labeled_target_rel(h, id, want_continue);
                emit_loop_transfer(f, h, kind, rel, Some(id));
            },
        );
    }
}

/// Emit `if ($cf_kind == kind [&& $cf_value == v]) { body }`, opening one control
/// frame around `body` (which is expected to diverge via a loop transfer). The
/// optional `$cf_value` guard `v` disambiguates the labeled-loop target;
/// omitting it reproduces the original unguarded kind check.
fn emit_kind_guard<S: Sink>(
    function: &mut S,
    helpers: Helpers<'_>,
    kind: i32,
    value_check: Option<i64>,
    body: impl FnOnce(&mut S, Helpers<'_>),
) {
    function.instruction(&Instruction::GlobalGet(CF_KIND_GLOBAL));
    function.instruction(&Instruction::I32Const(kind));
    function.instruction(&Instruction::I32Eq);
    if let Some(v) = value_check {
        function.instruction(&Instruction::GlobalGet(CF_VALUE_GLOBAL));
        function.instruction(&Instruction::I64Const(v));
        function.instruction(&Instruction::I64Eq);
        function.instruction(&Instruction::I32And);
    }
    function.instruction(&Instruction::If(BlockType::Empty));
    enter_frame(helpers);
    body(function, helpers);
    leave_frame(helpers);
    function.instruction(&Instruction::End);
}
