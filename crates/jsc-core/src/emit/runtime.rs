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

/// Emit the generic `__alloc(size: i32) -> i32` for a variable `size > 0`
/// (every caller requests at least a header), or, when `fixed`,
/// `__alloc_fixed(size)`, the entry of callers that write the whole block
/// unconditionally (the constant-size sites above [`abi::GC_SMALL_MAX`],
/// [`gc::emit_alloc_const`]; the render buffers; `__new_array`'s stores up to
/// the reserve): a zeroed block whose base is [`BLOCK_ALIGN`]-aligned
/// (design/runtime-memory.md §5.6).
///
/// A size up to [`abi::GC_SMALL_MAX`] goes to `__alloc_small` with its class
/// ([`abi::gc_size_class`], computed here as `(size + 15) >> 4` or
/// `40 - clz(size - 1)`). A larger one takes a large span of
/// `k = ceil((size + 16) / 64 KiB)` pages: the budget step, then
/// `__gc_take_pages(k)` (failing that, one collection and a retry); the head
/// page is coded [`abi::GC_PAGE_LARGE_HEAD`], its pre-header records `k` and
/// links the span onto `$__gc_large`, and the block starts after the
/// pre-header. When memory cannot supply the span (design/runtime-memory.md §5.8) `__alloc` throws
/// `%OutOfMemoryError%` and returns `0`, which every variable-size caller
/// checks; `__alloc_fixed`, whose callers write the block unconditionally,
/// takes the span from the out-of-memory reserve like a small request
/// ([`gc::emit_oom_reserve`]), and exits when the reserve cannot cover it.
/// Locals:
/// `size`, the page count `k`, the span `page`, the collect-before-OOM flag
/// `tried`.
pub(super) fn emit_alloc(
    helpers: Helpers<'_>,
    leaves: &LeafSet,
    stress: u32,
    fixed: bool,
) -> Function {
    let mut function = helper_builder(leaves, &[RAW_I32], &[RAW_I32, RAW_I32, RAW_I32]);
    let (size, k, page, tried) = (0, 1, 2, 3);
    let max_pages = i32::try_from(abi::MEMORY_MAX_PAGES).unwrap_or(i32::MAX);
    let header = abi::GC_LARGE_HEADER_SIZE.cast_signed();
    wasm!(function;
        LocalGet(size), I32Const(abi::GC_SMALL_MAX.cast_signed()), I32LeU,
        If(BlockType::Empty),
        LocalGet(size), I32Const(15), I32Add, I32Const(4), I32ShrU,
        I32Const(40), LocalGet(size), I32Const(1), I32Sub, I32Clz, I32Sub,
        LocalGet(size), I32Const(256), I32LeU, Select,
        Call(helpers.alloc_small()), Return,
        End,
        LocalGet(size), I64ExtendI32U, I64Const(i64::from(abi::GC_LARGE_HEADER_SIZE) + 0xFFFF),
        I64Add, I64Const(16), I64ShrU, I32WrapI64, LocalTee(k),
    );
    if fixed {
        wasm!(function; Drop);
    } else {
        wasm!(function; I32Const(max_pages), I32GtU, If(BlockType::Empty));
        gc::emit_oom_large(&mut function, helpers);
        wasm!(function; End);
    }
    gc::emit_gc_budget(
        &mut function,
        helpers,
        stress,
        |f| wasm!(f; LocalGet(k), I32Const(16), I32Shl),
    );
    wasm!(function;
        Loop(BlockType::Empty),
        LocalGet(k), Call(helpers.gc_take_pages()), LocalTee(page), I32Eqz,
        If(BlockType::Empty),
    );
    gc::emit_collect_retry(&mut function, helpers, tried, 1);
    if fixed {
        gc::emit_oom_reserve(&mut function, helpers, 1, Some(k));
    } else {
        gc::emit_oom_large(&mut function, helpers);
    }
    wasm!(function;
        End,
        LocalGet(page), I32Const(16), I32ShrU, I32Const(i32::from(abi::GC_PAGE_LARGE_HEAD)),
        I32Store8(mem8(u64::from(abi::GC_PAGE_TABLE))),
        LocalGet(page), LocalGet(k), I32Store(mem32(u64::from(abi::GC_LARGE_PAGES_OFFSET))),
        LocalGet(page), GlobalGet(GC_LARGE_GLOBAL),
        I32Store(mem32(u64::from(abi::GC_LARGE_NEXT_OFFSET))),
        LocalGet(page), GlobalSet(GC_LARGE_GLOBAL),
        LocalGet(page), I32Const(header), I32Add, Return,
        End,
        Unreachable, End,
    );
    finish_builder(function)
}

/// Emit the `new_string(len: i32, two_byte: i32) -> i32` constructor: a
/// [`TYPE_STRING`] block of `len` code units — Latin-1 bytes, or UTF-16LE units
/// with `STR_FLAG_TWO_BYTE` when `two_byte` (`0`/`1`) — whose data the caller
/// fills, or `0` with the `RangeError` pending when a block above
/// [`abi::GC_SMALL_MAX`] cannot be had (design/runtime-memory.md §5.8; only
/// `__json_indent` asks for that much, and checks). Locals 0/1 are the
/// params; local 2 the base.
pub(super) fn emit_new_string(alloc: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[RAW_I32, RAW_I32], &[ROOT_BASE]);
    let (len, two_byte, base) = (0, 1, 2);
    emit_alloc_str(
        &mut function,
        alloc,
        |f| wasm!(f; LocalGet(len)),
        |f| wasm!(f; LocalGet(two_byte)),
        base,
        &[Instruction::I32Const(0), Instruction::Return],
    );
    wasm!(function; LocalGet(base), End);
    finish_builder(function)
}

/// The `STR_FLAG_TWO_BYTE` bit of a string block's flags byte.
const TWO_BYTE: i32 = abi::STR_FLAG_TWO_BYTE as i32;

/// A byte [`MemArg`] at `offset`.
fn mem8(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 0,
        memory_index: 0,
    }
}

/// A 2-byte-aligned `u16` [`MemArg`] at `offset`.
fn mem16(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 1,
        memory_index: 0,
    }
}

/// The string data offset as a [`MemArg`] offset.
const DATA: u64 = abi::STR_DATA_OFFSET as u64;

/// The out-of-memory exit of a helper returning an `i32` string base: the
/// static empty string [`abi::OOM_EMPTY_STR`] (design/runtime-memory.md §5.8).
pub(super) const OOM_RETURN_EMPTY_STR: [Instruction<'static>; 2] = [
    Instruction::I32Const(abi::OOM_EMPTY_STR.cast_signed()),
    Instruction::Return,
];

/// The out-of-memory exit of a builtin (or a helper returning a jsval):
/// `undefined`, with the `RangeError` pending for the caller's check.
pub(super) const OOM_RETURN_UNDEFINED: [Instruction<'static>; 2] =
    [Instruction::I64Const(UNDEFINED_BITS), Instruction::Return];

/// `s = __alloc(STR_DATA_OFFSET + (len << w))` as a [`TYPE_STRING`] block of
/// `len` code units (pushed by `len`), `TWO_BYTE` when `w` (pushes `0`/`1`),
/// leaving the base in i32 local `s`. A failed allocation (out of memory,
/// design/runtime-memory.md §5.8: only a request above
/// [`abi::GC_SMALL_MAX`] returns `0`) runs `oom`, which must leave the
/// function with a valid dummy result; `oom` is empty exactly when `len` is
/// small enough that the allocation cannot fail.
pub(super) fn emit_alloc_str<S: Sink>(
    function: &mut S,
    alloc: u32,
    len: impl Fn(&mut S),
    w: impl Fn(&mut S),
    s: u32,
    oom: &[Instruction<'_>],
) {
    len(function);
    w(function);
    wasm!(function; I32Shl, I32Const(STR_DATA_OFFSET), I32Add, Call(alloc), LocalSet(s));
    emit_oom_check(function, s, oom);
    wasm!(function; LocalGet(s), I32Const((TWO_BYTE << 16) | TYPE_STRING), I32Const(TYPE_STRING));
    w(function);
    wasm!(function; Select, I32Store(mem32(0)), LocalGet(s));
    len(function);
    wasm!(function; I32Store(mem32(STR_LEN_OFFSET)));
}

/// Run `oom` when the block base in i32 local `base` is `0` (a failed
/// variable-size allocation, design/runtime-memory.md §5.8); nothing when
/// `oom` is empty.
pub(super) fn emit_oom_check(function: &mut impl Sink, base: u32, oom: &[Instruction<'_>]) {
    if oom.is_empty() {
        return;
    }
    wasm!(function; LocalGet(base), I32Eqz, If(BlockType::Empty));
    for instruction in oom {
        function.instruction(instruction);
    }
    wasm!(function; End);
}

/// Push `1` when the string block in i32 local `s` is `TWO_BYTE`, else `0`.
pub(super) fn emit_str_two_byte(function: &mut impl Sink, s: u32) {
    wasm!(function;
        LocalGet(s), I32Load8U(mem8(u64::from(abi::HEADER_FLAGS_OFFSET))),
        I32Const(TWO_BYTE), I32And, I32Const(0), I32Ne,
    );
}

/// Push the address the data of the string block in i32 local `s` follows at
/// [`DATA`]: `s` itself, or a point in its append buffer
/// ([`abi::STR_FLAG_BUFFERED`]). Every read of string data goes through it;
/// it is not a block base, and `s` must stay live while it is used.
pub(super) fn emit_str_base(function: &mut impl Sink, s: u32) {
    wasm!(function;
        LocalGet(s), I32Load8U(mem8(u64::from(abi::HEADER_FLAGS_OFFSET))),
        I32Const(i32::from(abi::STR_FLAG_BUFFERED)), I32And,
        If(BlockType::Result(ValType::I32)), LocalGet(s), I32Load(mem32(DATA)),
        Else, LocalGet(s), End,
    );
}

/// Push code unit `i` (i32 local) of the string block in i32 local `s`, read
/// at the width in i32 local `w` (`0` one-byte, `1` two-byte).
pub(super) fn emit_str_unit(function: &mut impl Sink, s: u32, i: u32, w: u32) {
    wasm!(function; LocalGet(w), If(BlockType::Result(ValType::I32)));
    emit_str_base(function, s);
    wasm!(function;
        LocalGet(i), I32Const(1), I32Shl, I32Add, I32Load16U(mem16(DATA)),
        Else,
    );
    emit_str_base(function, s);
    wasm!(function; LocalGet(i), I32Add, I32Load8U(mem8(DATA)), End);
}

/// [`emit_str_unit`] of the string whose [`emit_str_base`] is in i32 local
/// `base`.
fn emit_base_unit(function: &mut impl Sink, base: u32, i: u32, w: u32) {
    wasm!(function;
        LocalGet(w),
        If(BlockType::Result(ValType::I32)),
        LocalGet(base), LocalGet(i), I32Const(1), I32Shl, I32Add, I32Load16U(mem16(DATA)),
        Else,
        LocalGet(base), LocalGet(i), I32Add, I32Load8U(mem8(DATA)),
        End,
    );
}

/// Push `1` when units `i` and `i + 1` (i32 local `i`; `i + 1` checked
/// against the length in i32 local `len`) of the two-byte string block in
/// i32 local `s` are a lead (`D800–DBFF`) and a trail (`DC00–DFFF`)
/// surrogate, else `0`.
pub(super) fn emit_surrogate_pair_at(function: &mut impl Sink, s: u32, i: u32, len: u32) {
    wasm!(function;
        LocalGet(i), I32Const(1), I32Add, LocalGet(len), I32LtU,
        If(BlockType::Result(ValType::I32)),
    );
    emit_str_base(function, s);
    wasm!(function;
        LocalGet(i), I32Const(1), I32Shl, I32Add, I32Load16U(mem16(DATA)),
        I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq,
    );
    emit_str_base(function, s);
    wasm!(function;
        LocalGet(i), I32Const(1), I32Shl, I32Add, I32Load16U(mem16(DATA + 2)),
        I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq, I32And,
        Else, I32Const(0), End,
    );
}

/// `dst` = a fresh two-unit, two-byte string of units `i` and `i + 1` (i32
/// local `i`) of the two-byte string block in i32 local `s`.
pub(super) fn emit_str_pair(function: &mut impl Sink, alloc: u32, s: u32, i: u32, dst: u32) {
    emit_alloc_str(
        function,
        alloc,
        |f| wasm!(f; I32Const(2)),
        |f| wasm!(f; I32Const(1)),
        dst,
        &[],
    );
    wasm!(function; LocalGet(dst));
    emit_str_base(function, s);
    wasm!(function;
        LocalGet(i), I32Const(1), I32Shl, I32Add,
        I32Load(MemArg { offset: DATA, align: 1, memory_index: 0 }),
        I32Store(mem32(DATA)),
    );
}

/// Store the code unit pushed by `unit` as unit `i` (i32 local) of the string
/// block in i32 local `s` of the width in i32 local `w`.
pub(super) fn emit_store_unit<S: Sink>(
    function: &mut S,
    s: u32,
    i: u32,
    w: u32,
    unit: impl Fn(&mut S),
) {
    wasm!(function;
        LocalGet(w),
        If(BlockType::Empty),
        LocalGet(s), LocalGet(i), I32Const(1), I32Shl, I32Add,
    );
    unit(function);
    wasm!(function; I32Store16(mem16(DATA)), Else, LocalGet(s), LocalGet(i), I32Add);
    unit(function);
    wasm!(function; I32Store8(mem8(DATA)), End);
}

/// [`emit_str_narrow`] the string block in i32 local `s` when the i32 local
/// `w` (its width) is set.
pub(super) fn emit_str_canonical(function: &mut impl Sink, w: u32, s: u32, i: u32, n: u32) {
    wasm!(function; LocalGet(w), If(BlockType::Empty));
    emit_str_narrow(function, s, i, n);
    wasm!(function; End);
}

/// Narrow the `TWO_BYTE` string block in i32 local `s` in place to one-byte
/// when every code unit is `<= 0xFF` (the canonical form); `i` and `n` are
/// i32 scratch.
pub(super) fn emit_str_narrow(function: &mut impl Sink, s: u32, i: u32, n: u32) {
    let flags = mem8(u64::from(abi::HEADER_FLAGS_OFFSET));
    wasm!(function;
        LocalGet(s), I32Load(mem32(STR_LEN_OFFSET)), LocalSet(n),
        Block(BlockType::Empty),
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
        LocalGet(s), LocalGet(i), I32Const(1), I32Shl, I32Add, I32Load16U(mem16(DATA)),
        I32Const(0xFF), I32GtU, BrIf(2),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        // Every unit fits a byte: unit `i` moves to byte `i` (`i <= 2i`, so
        // nothing unread is overwritten).
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
        LocalGet(s), LocalGet(i), I32Add,
        LocalGet(s), LocalGet(i), I32Const(1), I32Shl, I32Add, I32Load16U(mem16(DATA)),
        I32Store8(mem8(DATA)),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(s), LocalGet(s), I32Load8U(flags), I32Const(!TWO_BYTE), I32And, I32Store8(flags),
        End,
    );
}

/// A 4-byte-aligned `u32` [`MemArg`] at `offset`.
fn mem32(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 2,
        memory_index: 0,
    }
}

/// Replace the string block base on the stack with its u32 `len`.
pub(super) fn emit_load_str_len(function: &mut impl Sink) {
    function.instruction(&Instruction::I32Load(mem32(STR_LEN_OFFSET)));
}

/// Push the address of the data of the string block in i32 local `s`.
pub(super) fn emit_str_data(function: &mut impl Sink, s: u32) {
    emit_str_base(function, s);
    function.instruction(&Instruction::I32Const(STR_DATA_OFFSET));
    function.instruction(&Instruction::I32Add);
}

/// An 8-byte-aligned `i64` [`MemArg`] at `offset`.
fn mem64(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 3,
        memory_index: 0,
    }
}

/// The largest element store `__new_array` takes from `__alloc_fixed`, which
/// cannot fail (the out-of-memory reserve covers it, design/runtime-memory.md
/// §5.8), so a constant-length array is always whole.
const RESERVE_ELEMS: u32 =
    ((abi::GC_RESERVE_PAGES << 16) - abi::GC_LARGE_HEADER_SIZE - abi::ELEMS_DATA_OFFSET) / 8;

/// Emit `store = alloc(8 + 8 * cap)` as a [`TYPE_ELEMS`] block with its
/// `cap` written, leaving the base in local `store`: `alloc` turns the pushed
/// size into a base. A `0` base (out of memory, design/runtime-memory.md §5.8) runs `oom` instead,
/// which must leave the function.
fn emit_new_elems<S: Sink>(
    function: &mut S,
    alloc: impl FnOnce(&mut S),
    cap: u32,
    store: u32,
    oom: &[Instruction<'_>],
) {
    function.instruction(&Instruction::LocalGet(cap));
    function.instruction(&Instruction::I32Const(3));
    function.instruction(&Instruction::I32Shl);
    function.instruction(&Instruction::I32Const(abi::ELEMS_DATA_OFFSET.cast_signed()));
    function.instruction(&Instruction::I32Add);
    alloc(function);
    function.instruction(&Instruction::LocalSet(store));
    emit_oom_check(function, store, oom);
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::I32Const(TYPE_ELEMS));
    function.instruction(&Instruction::I32Store8(mem8(0)));
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::LocalGet(cap));
    function.instruction(&Instruction::I32Store(mem32(ELEMS_CAP_OFFSET)));
}

/// Emit the `__new_array(len: i32) -> i32` constructor: a
/// [`TYPE_ARRAY`] handle (`proto` = `%Array.prototype%`, the jsval `proto`)
/// with `len` set and, when `len > 0`, a `cap = len`
/// [`TYPE_ELEMS`] store whose every element is `undefined`. A store of at
/// most [`RESERVE_ELEMS`] slots comes from `__alloc_fixed` and is always
/// there; a larger one may fail (out of memory, design/runtime-memory.md
/// §5.8), leaving an empty array with the `RangeError` pending, so a caller
/// passing a run-time `len` checks `$exc_pending` before writing elements.
/// Local 0 is `len`;
/// locals 1/2/3 the handle base, the store base, and the element cursor.
pub(super) fn emit_new_array(helpers: Helpers<'_>, proto: i64, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[RAW_I32], &[ROOT_BASE, ROOT_BASE, RAW_I32]);
    let (len, base, store, at) = (0, 1, 2, 3);
    emit_alloc_const(&mut function, helpers, ARRAY_BLOCK_SIZE);
    function.instruction(&Instruction::LocalSet(base));
    emit_object_prefix(&mut function, base, TYPE_ARRAY, proto);
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::I32Store(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Const(0));
    function.instruction(&Instruction::I32Store(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::If(BlockType::Empty));
    // Out of memory leaves a valid empty array: `len` back to 0, no store.
    let oom = [
        Instruction::LocalGet(base),
        Instruction::I32Const(0),
        Instruction::I32Store(mem32(ARRAY_LEN_OFFSET)),
        Instruction::LocalGet(base),
        Instruction::Return,
    ];
    let reserve_elems = RESERVE_ELEMS.cast_signed();
    emit_new_elems(
        &mut function,
        |f| {
            wasm!(f;
                LocalSet(at),
                LocalGet(len), I32Const(reserve_elems), I32LeU,
                If(BlockType::Result(ValType::I32)),
                LocalGet(at), Call(helpers.alloc_fixed()),
                Else,
                LocalGet(at), Call(helpers.alloc),
                End,
            );
        },
        len,
        store,
        &oom,
    );
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::I32Store(mem32(ARRAY_ELEMS_OFFSET)));
    // for (at = store; at < store + 8 * len; at += 8) *(at + 8) = undefined.
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::LocalSet(at));
    function.instruction(&Instruction::Block(BlockType::Empty));
    function.instruction(&Instruction::Loop(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(at));
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::I32Const(3));
    function.instruction(&Instruction::I32Shl);
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::I32GeU);
    function.instruction(&Instruction::BrIf(1));
    function.instruction(&Instruction::LocalGet(at));
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::I64Store(mem64(ELEMS_DATA_OFFSET)));
    function.instruction(&Instruction::LocalGet(at));
    function.instruction(&Instruction::I32Const(8));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalSet(at));
    function.instruction(&Instruction::Br(0));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__invoke1(fn: i64, arg: i64) -> i64` callback trampoline.
///
/// The guest promise engine's `__run_job` calls this internal trampoline to
/// run a `.then`/`.catch`/`.finally` reaction's guest callback `fn` with the
/// settled value `arg`; nothing outside the guest calls it. It mirrors
/// [`super::emit_call_indirect`]'s env-last ABI: push the
/// single real argument into slot `a0` (padding the remaining `K-1` positional
/// slots with `undefined`), reset `this`, push the callee's own environment, the
/// argument count (`1`), and the funcref-table index, then `call_indirect`
/// (with `K = 0` the argument rides a one-element spread argument array
/// instead). The
/// callback's result is left on the stack; a throw inside it sets `$exc_pending`
/// (which the caller checks after the call), so no propagation is emitted here.
/// The two `i64` params occupy locals 0/1; one extra `i32` local holds the
/// callee block base.
pub(super) fn emit_invoke1(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_JS, ROOT_JS], &[RAW_I32]);
    let (callee, arg, base) = (0, 1, 2);
    let k = helpers.max_args;
    // With `K = 0` the argument has no positional slot: it goes in a fresh
    // one-element spread argument array (built in `base` before `base` takes
    // the callee), published for the callee like any call passing more than
    // `K` arguments. When that allocation runs out of memory the callee is not
    // called: `undefined` is returned with the `RangeError` pending.
    if k == 0 {
        wasm!(function;
            I32Const(1), Call(helpers.new_array()), LocalSet(base),
            GlobalGet(EXC_PENDING_GLOBAL),
            If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
            LocalGet(base),
        );
        emit_array_elems(&mut function);
        wasm!(function; LocalGet(arg), I64Store(elem_slot(0)));
        emit_publish_spread_args(base, &mut function);
    }
    // base = i32.wrap(callee).
    function.instruction(&Instruction::LocalGet(callee));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::LocalSet(base));
    // K padded positional slots: `arg` fills `a0`, the rest are `undefined`.
    if k >= 1 {
        function.instruction(&Instruction::LocalGet(arg));
    }
    for _ in 1..k {
        function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    }
    // A callback runs as a plain call: bind `this = undefined`.
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::GlobalSet(THIS_GLOBAL));
    // Trailing env argument: the callee's own environment (at FUNC_ENV_OFFSET).
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I64Load(MemArg {
        offset: FUNC_ENV_OFFSET,
        align: 3,
        memory_index: 0,
    }));
    // Argument count (env-last ABI): exactly one, as a number jsval.
    function.instruction(&Instruction::I64Const(1.0_f64.to_bits().cast_signed()));
    // Funcref-table index (at FUNC_INDEX_OFFSET), on top for call_indirect.
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Load(MemArg {
        offset: FUNC_INDEX_OFFSET,
        align: 2,
        memory_index: 0,
    }));
    emit_callback(&mut function, helpers);
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit a resolving function: the `resolve` (`state` = `PROMISE_FULFILLED`)
/// or `reject` (`PROMISE_REJECTED`) half of a `CreateResolvingFunctions`
/// pair (a `new Promise` executor's, a thenable job's).
///
/// It shares the uniform function ABI `(a0..a_{K-1}, env, argc) -> i64` and is
/// called through the funcref table like any function value; its `env` slot
/// (local `K`) holds the pair's shared `TYPE_ENV` block from
/// `__promise_resolving`: `[promise, alreadyResolved]`. Once `alreadyResolved`
/// is set it does nothing; else it sets it and calls
/// `__promise_settle(promise, state, a0)` (`a0` is `undefined` when the ABI has
/// no positional slot), which resolves per the spec. It returns `undefined`.
/// `K = helpers.max_args`; no extra locals are declared.
pub(super) fn emit_settler(state: i32, helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let k = helpers.max_args;
    let mut function = FnBuilder::new(leaves);
    for _ in 0..=k {
        function.param(ROOT_JS); // a0..a_{K-1}, env
    }
    function.param(RAW_I64); // argc
    let done = MemArg {
        offset: u64::from(abi::RESOLVING_DONE_OFFSET),
        align: 3,
        memory_index: 0,
    };
    // `alreadyResolved`: a second call of either function is a no-op.
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::I64Load(done));
    function.instruction(&Instruction::I64Const(TRUE_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::Return);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::I64Const(TRUE_BITS));
    function.instruction(&Instruction::I64Store(done));
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::I64Load(MemArg {
        offset: u64::from(abi::RESOLVING_PROMISE_OFFSET),
        align: 3,
        memory_index: 0,
    }));
    function.instruction(&Instruction::I32Const(state));
    if k >= 1 {
        function.instruction(&Instruction::LocalGet(0)); // a0 = the resolution
    } else {
        function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    }
    function.instruction(&Instruction::Call(helpers.promise_settle()));
    // A resolving function returns `undefined`.
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__concat(a: i32, b: i32) -> i32` string concatenator.
///
/// An empty operand returns the other one (strings are immutable). The result
/// is two-byte iff either operand is (so it is canonical). Its data goes, by
/// the first rule that applies:
///
/// - after `a`'s, in place, when `a` ends its append buffer
///   ([`abi::STR_FLAG_BUFFERED`]), has the result's width and leaves room;
/// - to a new append buffer with as much spare room again (at most
///   [`abi::STR_BUF_MAX_SLACK`]), when the result has [`abi::STR_BUF_MIN`]
///   units and `b` is at most a quarter of `a`, so a loop of `s += x` copies
///   each unit a constant number of times;
/// - to a block of its own.
///
/// `stress` (test only) buffers every result.
#[allow(clippy::too_many_lines)] // one straight-line body over the three placements
pub(super) fn emit_concat(helpers: Helpers<'_>, leaves: &LeafSet, stress: bool) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE, ROOT_BASE],
        &[
            RAW_I32, RAW_I32, RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, RAW_I32, ROOT_BASE,
        ],
    );
    let (a, b, len_a, len_b, w, dst, i) = (0, 1, 2, 3, 4, 5, 6);
    let (from, to, bytes, buffer) = (7, 8, 9, 10);
    let used = mem32(u64::from(abi::STR_BUF_USED_OFFSET));
    let cap = mem32(u64::from(abi::STR_BUF_CAP_OFFSET));
    let bias = abi::STR_BUF_BIAS.cast_signed();
    wasm!(function; LocalGet(a));
    emit_load_str_len(&mut function);
    wasm!(function;
        LocalTee(len_a), I32Eqz, If(BlockType::Empty), LocalGet(b), Return, End,
        LocalGet(b),
    );
    emit_load_str_len(&mut function);
    wasm!(function; LocalTee(len_b), I32Eqz, If(BlockType::Empty), LocalGet(a), Return, End);
    emit_str_two_byte(&mut function, a);
    emit_str_two_byte(&mut function, b);
    wasm!(function;
        I32Or, LocalSet(w),
        LocalGet(len_a), LocalGet(len_b), I32Add, LocalGet(w), I32Shl, LocalSet(bytes),
    );
    function.frame_begin();
    // Copy `len` units of `src` to the address in `to`.
    let copy = |f: &mut FnBuilder<'_>, src: u32, len: u32| {
        emit_str_data(f, src);
        wasm!(f; LocalSet(from), LocalGet(w));
        emit_str_two_byte(f, src);
        wasm!(f;
            I32Eq, If(BlockType::Empty),
            LocalGet(to), LocalGet(from), LocalGet(len), LocalGet(w), I32Shl,
            MemoryCopy { src_mem: 0, dst_mem: 0 },
            Else,
            // A one-byte operand of a two-byte result: widen each unit.
            I32Const(0), LocalSet(i),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
            LocalGet(to), LocalGet(i), I32Const(1), I32Shl, I32Add,
            LocalGet(from), LocalGet(i), I32Add, I32Load8U(mem8(0)),
            I32Store16(mem16(0)),
            LocalGet(i), I32Const(1), I32Add, LocalSet(i),
            Br(0),
            End, End,
            End,
        );
    };
    let advance = |f: &mut FnBuilder<'_>| {
        wasm!(f; LocalGet(to), LocalGet(len_a), LocalGet(w), I32Shl, I32Add, LocalSet(to));
    };
    // The string of `bytes` bytes in `buffer`.
    let finish = |f: &mut FnBuilder<'_>| {
        gc::emit_alloc_const(f, helpers, abi::STR_BUF_BLOCK_SIZE.cast_signed());
        let flags = i32::from(abi::STR_FLAG_BUFFERED);
        wasm!(f;
            LocalTee(dst),
            LocalGet(w), I32Const(TWO_BYTE.trailing_zeros().cast_signed()), I32Shl,
            I32Const(flags), I32Or, I32Const(16), I32Shl, I32Const(TYPE_STRING), I32Or,
            I32Store(mem32(0)),
            LocalGet(dst), LocalGet(len_a), LocalGet(len_b), I32Add,
            I32Store(mem32(STR_LEN_OFFSET)),
            LocalGet(dst), LocalGet(buffer), I32Const(bias), I32Add, I32Store(mem32(DATA)),
            LocalGet(dst), Return,
        );
    };
    wasm!(function;
        LocalGet(a), I32Load8U(mem8(u64::from(abi::HEADER_FLAGS_OFFSET))),
        I32Const(i32::from(abi::STR_FLAG_BUFFERED)), I32And,
        If(BlockType::Empty),
    );
    emit_str_two_byte(&mut function, a);
    wasm!(function;
        LocalGet(w), I32Eq,
        If(BlockType::Empty),
        LocalGet(a), I32Load(mem32(DATA)), I32Const(bias), I32Sub, LocalTee(buffer),
        I32Load(used), LocalGet(len_a), LocalGet(w), I32Shl, I32Eq,
        LocalGet(bytes), LocalGet(buffer), I32Load(cap), I32LeU, I32And,
        If(BlockType::Empty),
        LocalGet(buffer), I32Const(bias + STR_DATA_OFFSET), I32Add, LocalSet(to),
    );
    advance(&mut function);
    copy(&mut function, b, len_b);
    wasm!(function; LocalGet(buffer), LocalGet(bytes), I32Store(used));
    finish(&mut function);
    wasm!(function; End, End, End);
    if stress {
        wasm!(function; I32Const(1));
    } else {
        wasm!(function;
            LocalGet(len_a), LocalGet(len_b), I32Add,
            I32Const(abi::STR_BUF_MIN.cast_signed()), I32GeU,
            LocalGet(len_b), LocalGet(len_a), I32Const(2), I32ShrU, I32LeU, I32And,
        );
    }
    let slack = abi::STR_BUF_MAX_SLACK.cast_signed();
    wasm!(function;
        If(BlockType::Empty),
        // from = the capacity.
        LocalGet(bytes), LocalGet(bytes), I32Const(slack),
        LocalGet(bytes), I32Const(slack), I32LtU, Select, I32Add, LocalTee(from),
        I32Const(bias + STR_DATA_OFFSET), I32Add, Call(helpers.alloc), LocalSet(buffer),
    );
    emit_oom_check(&mut function, buffer, &OOM_RETURN_EMPTY_STR);
    wasm!(function;
        LocalGet(buffer), I32Const(i32::from(abi::TYPE_RAW)), I32Store8(mem8(0)),
        LocalGet(buffer), LocalGet(bytes), I32Store(used),
        LocalGet(buffer), LocalGet(from), I32Store(cap),
        LocalGet(buffer), I32Const(bias + STR_DATA_OFFSET), I32Add, LocalSet(to),
    );
    copy(&mut function, a, len_a);
    advance(&mut function);
    copy(&mut function, b, len_b);
    finish(&mut function);
    wasm!(function; End);
    emit_alloc_str(
        &mut function,
        helpers.alloc,
        |f| wasm!(f; LocalGet(len_a), LocalGet(len_b), I32Add),
        |f| wasm!(f; LocalGet(w)),
        dst,
        &OOM_RETURN_EMPTY_STR,
    );
    wasm!(function; LocalGet(dst), I32Const(STR_DATA_OFFSET), I32Add, LocalSet(to));
    copy(&mut function, a, len_a);
    advance(&mut function);
    copy(&mut function, b, len_b);
    wasm!(function; LocalGet(dst), End);
    finish_builder(function)
}

/// Emit the `__str_eq(a: i32, b: i32) -> i32` content string comparator.
///
/// Returns `1` when the two strings hold the same code units, else `0`: the
/// same block is equal; differing `TWO_BYTE` flags (canonical strings of
/// different widths never match) or lengths fail immediately; otherwise the
/// `len << two_byte` data bytes are compared 8 at a time with `i64.load`,
/// then the tail byte by byte. Params occupy locals 0/1; extra `i32` locals
/// hold the data byte count and the byte offset.
pub(super) fn emit_str_eq(leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_BASE, ROOT_BASE], &[RAW_I32; 4]);
    let (a, b, n, p, data_a, data_b) = (0, 1, 2, 3, 4, 5);
    let flags = mem8(u64::from(abi::HEADER_FLAGS_OFFSET));
    wasm!(function;
        LocalGet(a), LocalGet(b), I32Eq, If(BlockType::Empty), I32Const(1), Return, End,
        LocalGet(a), I32Load8U(flags), LocalGet(b), I32Load8U(flags), I32Xor,
        I32Const(TWO_BYTE), I32And,
        If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(a), I32Load(mem32(STR_LEN_OFFSET)), LocalTee(n),
        LocalGet(b), I32Load(mem32(STR_LEN_OFFSET)), I32Ne,
        If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(n),
    );
    emit_str_two_byte(&mut function, a);
    wasm!(function; I32Shl, LocalSet(n));
    emit_str_base(&mut function, a);
    wasm!(function; LocalSet(data_a));
    emit_str_base(&mut function, b);
    wasm!(function;
        LocalSet(data_b),
        // Eight bytes at a time; `p` starts at 0.
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(p), I32Const(8), I32Add, LocalGet(n), I32GtU, BrIf(1),
        LocalGet(data_a), LocalGet(p), I32Add, I64Load(mem64(DATA)),
        LocalGet(data_b), LocalGet(p), I32Add, I64Load(mem64(DATA)),
        I64Ne, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(p), I32Const(8), I32Add, LocalSet(p),
        Br(0),
        End, End,
        // The tail.
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(p), LocalGet(n), I32GeU, BrIf(1),
        LocalGet(data_a), LocalGet(p), I32Add, I32Load8U(mem8(DATA)),
        LocalGet(data_b), LocalGet(p), I32Add, I32Load8U(mem8(DATA)),
        I32Ne, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(p), I32Const(1), I32Add, LocalSet(p),
        Br(0),
        End, End,
        I32Const(1),
        End,
    );
    finish_builder(function)
}

/// Emit the `__str_cmp(a: i32, b: i32) -> i32` code-unit order comparator.
///
/// Returns `-1` / `0` / `1`: the code units are compared over
/// `min(lenA, lenB)`, and the first differing pair decides the sign (unsigned
/// unit order); if the shared prefix is equal, the shorter string is "less"
/// (sign of `lenA - lenB`). Two one-byte strings compare bytes; otherwise each
/// side's units are read at its own width. Params occupy locals 0/1; extra
/// `i32` locals hold `lenA`, `lenB`, `min`, the loop index, the two current
/// units, and the two widths.
pub(super) fn emit_str_cmp(leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_BASE, ROOT_BASE], &[RAW_I32; 10]);
    let (a, b, len_a, len_b, min, i) = (0, 1, 2, 3, 4, 5);
    let (unit_a, unit_b, w_a, w_b, data_a, data_b) = (6, 7, 8, 9, 10, 11);
    wasm!(function;
        LocalGet(a), I32Load(mem32(STR_LEN_OFFSET)), LocalSet(len_a),
        LocalGet(b), I32Load(mem32(STR_LEN_OFFSET)), LocalSet(len_b),
        LocalGet(len_a), LocalGet(len_b), LocalGet(len_a), LocalGet(len_b), I32LtU, Select,
        LocalSet(min),
    );
    emit_str_two_byte(&mut function, a);
    wasm!(function; LocalSet(w_a));
    emit_str_two_byte(&mut function, b);
    wasm!(function; LocalSet(w_b));
    emit_str_base(&mut function, a);
    wasm!(function; LocalSet(data_a));
    emit_str_base(&mut function, b);
    wasm!(function; LocalSet(data_b));
    // Compare the shared prefix, returning on the first differing pair.
    let prefix = |f: &mut FnBuilder<'_>, load: &dyn Fn(&mut FnBuilder<'_>, u32, u32)| {
        wasm!(f;
            I32Const(0), LocalSet(i),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(i), LocalGet(min), I32GeU, BrIf(1),
        );
        load(f, data_a, w_a);
        wasm!(f; LocalSet(unit_a));
        load(f, data_b, w_b);
        wasm!(f;
            LocalTee(unit_b), LocalGet(unit_a), I32Ne,
            If(BlockType::Empty),
            I32Const(-1), I32Const(1), LocalGet(unit_a), LocalGet(unit_b), I32LtU, Select, Return,
            End,
            LocalGet(i), I32Const(1), I32Add, LocalSet(i),
            Br(0),
            End, End,
        );
    };
    wasm!(function; LocalGet(w_a), LocalGet(w_b), I32Or, If(BlockType::Empty));
    prefix(&mut function, &|f, s, w| emit_base_unit(f, s, i, w));
    wasm!(function; Else);
    prefix(&mut function, &|f, s, _| {
        wasm!(f; LocalGet(s), LocalGet(i), I32Add, I32Load8U(mem8(DATA)));
    });
    wasm!(function;
        End,
        // Prefixes equal: sign(lenA - lenB) = (lenA > lenB) - (lenA < lenB).
        LocalGet(len_a), LocalGet(len_b), I32GtU,
        LocalGet(len_a), LocalGet(len_b), I32LtU,
        I32Sub,
        End,
    );
    finish_builder(function)
}

/// Emit the `__str_index(ptr: i32, i: i32) -> i32` one-unit string builder.
///
/// `ptr` is a string block; `i` is a code-unit index assumed in bounds
/// (`0 <= i < len`). It reads unit `i` at the string's width and returns a
/// fresh one-unit string in canonical form: one-byte when the unit is
/// `<= 0xFF`, else two-byte. The two `i32` parameters occupy locals 0/1;
/// extra `i32` locals hold `dst`, the unit, and the width.
pub(super) fn emit_str_index(alloc_index: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE, RAW_I32],
        &[ROOT_BASE, RAW_I32, RAW_I32],
    );
    let (ptr, i, dst, unit, w) = (0, 1, 2, 3, 4);
    emit_str_two_byte(&mut function, ptr);
    wasm!(function; LocalSet(w));
    emit_str_unit(&mut function, ptr, i, w);
    wasm!(function; LocalTee(unit), I32Const(0xFF), I32GtU, LocalSet(w));
    emit_alloc_str(
        &mut function,
        alloc_index,
        |f| wasm!(f; I32Const(1)),
        |f| wasm!(f; LocalGet(w)),
        dst,
        &[],
    );
    wasm!(function; I32Const(0), LocalSet(i));
    emit_store_unit(&mut function, dst, i, w, |f| wasm!(f; LocalGet(unit)));
    wasm!(function; LocalGet(dst), End);
    finish_builder(function)
}

/// Emit the `__array_reserve(base: i32, need: i32)` store grower.
///
/// When the array handle's capacity (the `cap` of its [`TYPE_ELEMS`] store, `0`
/// with no store) is below `need`, it allocates a fresh store of
/// `cap' = max(need, 4, 2 * cap)` slots, `memory.copy`s the `min(len, cap)`
/// live slots into it (a `SPARSE` array's `len` may exceed its store), and
/// repoints the handle's `elems`; the handle never moves. Locals
/// 0/1 are the params; extra `i32` locals hold the old store, `cap`, and the
/// new store.
pub(super) fn emit_array_reserve(alloc_index: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE, RAW_I32],
        &[RAW_I32, RAW_I32, ROOT_BASE],
    );
    let (base, need, old, cap, store) = (0, 1, 2, 3, 4);

    // old = base.elems; cap = old ? old.cap : 0.
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::LocalTee(old));
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(old));
    function.instruction(&Instruction::I32Load(mem32(ELEMS_CAP_OFFSET)));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::I32Const(0));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::LocalTee(cap));
    // if cap >= need: nothing to do.
    function.instruction(&Instruction::LocalGet(need));
    function.instruction(&Instruction::I32GeU);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::Return);
    function.instruction(&Instruction::End);
    function.frame_begin();

    // cap = max(4, 2 * cap); cap = max(cap, need).
    function.instruction(&Instruction::LocalGet(cap));
    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::I32Shl);
    function.instruction(&Instruction::LocalTee(cap));
    function.instruction(&Instruction::I32Const(4));
    function.instruction(&Instruction::LocalGet(cap));
    function.instruction(&Instruction::I32Const(4));
    function.instruction(&Instruction::I32GtU);
    function.instruction(&Instruction::Select);
    function.instruction(&Instruction::LocalTee(cap));
    function.instruction(&Instruction::LocalGet(need));
    function.instruction(&Instruction::LocalGet(cap));
    function.instruction(&Instruction::LocalGet(need));
    function.instruction(&Instruction::I32GtU);
    function.instruction(&Instruction::Select);
    function.instruction(&Instruction::LocalSet(cap));
    // Out of memory: no growth (the caller checks `$exc_pending`).
    emit_new_elems(
        &mut function,
        |f| wasm!(f; Call(alloc_index)),
        cap,
        store,
        &[Instruction::Return],
    );

    // if old: memory.copy(store + 8, old + 8, 8 * min(len, old.cap)).
    function.instruction(&Instruction::LocalGet(old));
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::I32Const(abi::ELEMS_DATA_OFFSET.cast_signed()));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalGet(old));
    function.instruction(&Instruction::I32Const(abi::ELEMS_DATA_OFFSET.cast_signed()));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::LocalTee(cap));
    function.instruction(&Instruction::LocalGet(old));
    function.instruction(&Instruction::I32Load(mem32(ELEMS_CAP_OFFSET)));
    function.instruction(&Instruction::LocalGet(cap));
    function.instruction(&Instruction::LocalGet(old));
    function.instruction(&Instruction::I32Load(mem32(ELEMS_CAP_OFFSET)));
    function.instruction(&Instruction::I32LtU);
    function.instruction(&Instruction::Select);
    function.instruction(&Instruction::I32Const(3));
    function.instruction(&Instruction::I32Shl);
    function.instruction(&Instruction::MemoryCopy {
        src_mem: 0,
        dst_mem: 0,
    });
    function.instruction(&Instruction::End);

    // base.elems = store.
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::LocalGet(store));
    function.instruction(&Instruction::I32Store(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__array_push(base: i32, value: i64) -> i32` in-place appender:
/// `__array_reserve(base, len + 1)`, store `value` at slot `len` of the
/// element store, bump `len`, and return the (unchanged) handle base; a
/// `SPARSE` array appends through `__sparse_set` (function `sparse_set`). The
/// two params occupy locals 0/1; extra `i32` locals hold `len` and the store.
/// The frame is pushed only on the `SPARSE` or growth path.
pub(super) fn emit_array_push(reserve_index: u32, sparse_set: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_BASE, ROOT_JS], &[RAW_I32, RAW_I32]);
    let (base, value, len, elems) = (0, 1, 2, 3);

    // len = base.len; elems = base.elems.
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::LocalSet(len));
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::LocalSet(elems));

    // Only a SPARSE array or a store without room needs a frame.
    emit_is_sparse(&mut function, base);
    function.instruction(&Instruction::I32Eqz);
    function.instruction(&Instruction::LocalGet(elems));
    function.instruction(&Instruction::I32Const(0));
    function.instruction(&Instruction::I32Ne);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::LocalGet(elems));
    function.instruction(&Instruction::I32Load(mem32(ELEMS_CAP_OFFSET)));
    function.instruction(&Instruction::I32LtU);
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::I32Const(0));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::I32Eqz);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.frame_begin();
    // SPARSE: __sparse_set(base, len, value); return base.
    emit_is_sparse(&mut function, base);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::LocalGet(value));
    function.instruction(&Instruction::Call(sparse_set));
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::Return);
    function.instruction(&Instruction::End);
    // __array_reserve(base, len + 1).
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::Call(reserve_index));
    // Out of memory: the array stays as it was (design/runtime-memory.md §5.8).
    function.instruction(&Instruction::GlobalGet(EXC_PENDING_GLOBAL));
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::Return);
    function.instruction(&Instruction::End);
    function.frame_end();
    function.instruction(&Instruction::End);

    // base.elems[len] = value.
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::I32Const(3));
    function.instruction(&Instruction::I32Shl);
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalGet(value));
    function.instruction(&Instruction::I64Store(mem64(ELEMS_DATA_OFFSET)));

    // base.len = len + 1; return base.
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::LocalGet(len));
    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::I32Store(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::LocalGet(base));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__array_concat(dst: i32, src: i32) -> i32` in-place joiner:
/// append `src`'s `slen` elements after `dst`'s (a spread reads each with
/// `Get`, so a hole is appended as the element inherited through the
/// prototype chain, `undefined` when there is none), write the combined
/// length, and return `dst`. A dense `src` is copied slot by slot into
/// `__array_reserve(dst, dlen + slen)` until its first hole; from there (and
/// for a `SPARSE` `src` from the start) each element is read by index —
/// `__sparse_get` (function `sparse_get`), a hole through `__proto_elem`
/// (function `proto_elem`), so a getter that changes `src` is seen — and
/// appended by `__array_push`. A throwing getter returns `dst` with the
/// exception pending. The two params occupy locals 0/1; extra `i32` locals
/// hold `dlen`, `slen`, the two element cursors and the index `k`, an `i64`
/// local the element.
pub(super) fn emit_array_concat(
    reserve_index: u32,
    sparse_get: u32,
    proto_elem: u32,
    leaves: &LeafSet,
) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE, ROOT_BASE],
        &[RAW_I32, RAW_I32, RAW_I32, RAW_I32, ROOT_JS, RAW_I32],
    );
    let (dst, src, dlen, slen, to, from, elem, k) = (0, 1, 2, 3, 4, 5, 6, 7);
    let ret_dst = |function: &mut FnBuilder<'_>| {
        function.instruction(&Instruction::LocalGet(dst));
        function.instruction(&Instruction::Return);
    };

    // dlen = dst.len; slen = src.len; an empty `src` leaves `dst` as is.
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::LocalSet(dlen));
    function.instruction(&Instruction::LocalGet(src));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::LocalTee(slen));
    function.instruction(&Instruction::I32Eqz);
    function.instruction(&Instruction::If(BlockType::Empty));
    ret_dst(&mut function);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::Block(BlockType::Empty));
    // A SPARSE `src` is read by index from k = 0.
    emit_is_sparse(&mut function, src);
    function.instruction(&Instruction::BrIf(0));
    // __array_reserve(dst, dlen + slen).
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::LocalGet(dlen));
    function.instruction(&Instruction::LocalGet(slen));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::Call(reserve_index));
    // Out of memory: `dst` stays as it was (design/runtime-memory.md §5.8).
    function.instruction(&Instruction::GlobalGet(EXC_PENDING_GLOBAL));
    function.instruction(&Instruction::If(BlockType::Empty));
    ret_dst(&mut function);
    function.instruction(&Instruction::End);
    // to = dst.elems + 8 * dlen; from = src.elems; then the slot copies (the
    // slot MemArg adds ELEMS_DATA_OFFSET).
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::LocalGet(dlen));
    function.instruction(&Instruction::I32Const(3));
    function.instruction(&Instruction::I32Shl);
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalSet(to));
    function.instruction(&Instruction::LocalGet(src));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_ELEMS_OFFSET)));
    function.instruction(&Instruction::LocalSet(from));
    // dst.len = dlen + slen.
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::LocalGet(dlen));
    function.instruction(&Instruction::LocalGet(slen));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::I32Store(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::Loop(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(from));
    function.instruction(&Instruction::I64Load(mem64(ELEMS_DATA_OFFSET)));
    function.instruction(&Instruction::LocalTee(elem));
    // The first hole: dst.len = dlen + k, then the by-index loop from k.
    function.instruction(&Instruction::I64Const(HOLE_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::LocalGet(dlen));
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::I32Store(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::Br(2));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::LocalGet(to));
    function.instruction(&Instruction::LocalGet(elem));
    function.instruction(&Instruction::I64Store(mem64(ELEMS_DATA_OFFSET)));
    function.instruction(&Instruction::LocalGet(to));
    function.instruction(&Instruction::I32Const(8));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalSet(to));
    function.instruction(&Instruction::LocalGet(from));
    function.instruction(&Instruction::I32Const(8));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalSet(from));
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalTee(k));
    function.instruction(&Instruction::LocalGet(slen));
    function.instruction(&Instruction::I32LtU);
    function.instruction(&Instruction::BrIf(0));
    function.instruction(&Instruction::End);
    ret_dst(&mut function);
    function.instruction(&Instruction::End);
    emit_concat_by_index(
        &mut function,
        (dst, src, slen, elem, k),
        reserve_index + 1,
        sparse_get,
        proto_elem,
    );
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// The by-index half of [`emit_array_concat`] over its locals `(dst, src,
/// slen, elem, k)`: for `k < slen`, `__array_push(dst, Get(src, k))` — the
/// element via `__sparse_get`, a hole (or an index past a length a getter
/// shrank) through `__proto_elem`; a throwing getter returns `dst`.
fn emit_concat_by_index(
    function: &mut impl Sink,
    (dst, src, slen, elem, k): (u32, u32, u32, u32, u32),
    array_push: u32,
    sparse_get: u32,
    proto_elem: u32,
) {
    // By index: for (; k < slen; k++) __array_push(dst, Get(src, k)).
    function.instruction(&Instruction::Block(BlockType::Empty));
    function.instruction(&Instruction::Loop(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::LocalGet(slen));
    function.instruction(&Instruction::I32GeU);
    function.instruction(&Instruction::BrIf(1));
    // An index past a length a getter shrank is absent from `src` itself.
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::LocalGet(src));
    function.instruction(&Instruction::I32Load(mem32(ARRAY_LEN_OFFSET)));
    function.instruction(&Instruction::I32LtU);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
    function.instruction(&Instruction::LocalGet(src));
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::Call(sparse_get));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::I64Const(HOLE_BITS));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::LocalTee(elem));
    function.instruction(&Instruction::I64Const(HOLE_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(src));
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::Call(proto_elem));
    function.instruction(&Instruction::LocalSet(elem));
    function.instruction(&Instruction::GlobalGet(EXC_PENDING_GLOBAL));
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(dst));
    function.instruction(&Instruction::Return);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::LocalGet(dst));
    emit_elem_read(function, elem);
    function.instruction(&Instruction::Call(array_push));
    function.instruction(&Instruction::Drop);
    function.instruction(&Instruction::LocalGet(k));
    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::I32Add);
    function.instruction(&Instruction::LocalSet(k));
    function.instruction(&Instruction::Br(0));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
}

/// Emit the `__json_escape(str_ptr: i32) -> str_base: i32` helper: build a
/// FRESH heap string that is the JSON-quoted + escaped form
/// (`QuoteJSONString`) of the string at `str_ptr` — a leading `"`, each source
/// code unit emitted verbatim except `"`/`\` and the whitespace controls
/// (`\b \t \n \f \r`) which become their two-char backslash escapes, and
/// any other unit `< 0x20` and any lone surrogate which become `\uXXXX`
/// (lowercase hex; a well-formed surrogate pair is copied verbatim), then a
/// trailing `"`.
///
/// The output has the source's width and is bump-allocated at the worst case
/// (`6*len + 2` units, the `\uXXXX` expansion) in a SINGLE pass; the `len`
/// header is written back as the actual escaped length `o`, so any surplus
/// tail is harmless unused heap. A two-byte result is then narrowed when
/// every unit fits a byte (escaped lone surrogates leave only ASCII). Param
/// occupies local 0; `i32` locals hold `len`, `dst`, the read index `i`, the
/// write cursor `o`, the current unit `b`, the two-char escape char `esc`
/// (`0` when the unit has none), and the width `w`.
#[allow(clippy::too_many_lines)]
pub(super) fn emit_json_escape(alloc_index: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE],
        &[
            RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32,
        ],
    );
    let (str_ptr, len, dst, i, o, b, esc, w) = (0, 1, 2, 3, 4, 5, 6, 7);
    // Append the unit pushed by `unit` at `o`; o += 1.
    let put = |f: &mut _, unit: &dyn Fn(&mut FnBuilder<'_>)| {
        emit_store_unit(f, dst, o, w, unit);
        wasm!(f; LocalGet(o), I32Const(1), I32Add, LocalSet(o));
    };
    let put_const = |f: &mut _, c: u8| put(f, &|f| wasm!(f; I32Const(i32::from(c))));

    wasm!(function; LocalGet(str_ptr));
    emit_load_str_len(&mut function);
    wasm!(function; LocalSet(len));
    emit_str_two_byte(&mut function, str_ptr);
    wasm!(function; LocalSet(w));
    emit_alloc_str(
        &mut function,
        alloc_index,
        |f| wasm!(f; LocalGet(len), I32Const(6), I32Mul, I32Const(2), I32Add),
        |f| wasm!(f; LocalGet(w)),
        dst,
        &OOM_RETURN_EMPTY_STR,
    );
    // Opening quote; `i`/`o` start at 0.
    put_const(&mut function, b'"');

    // Scan the source units `0..len`.
    wasm!(function;
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
    );
    emit_str_unit(&mut function, str_ptr, i, w);
    // esc = 0, then set it for each two-char escape unit (each unit matches at
    // most one, so independent `if`s do not conflict).
    wasm!(function; LocalSet(b), I32Const(0), LocalSet(esc));
    for (unit, escchar) in [
        (b'"', b'"'),
        (b'\\', b'\\'),
        (0x08, b'b'),
        (0x09, b't'),
        (0x0a, b'n'),
        (0x0c, b'f'),
        (0x0d, b'r'),
    ] {
        wasm!(function;
            LocalGet(b), I32Const(i32::from(unit)), I32Eq,
            If(BlockType::Empty), I32Const(i32::from(escchar)), LocalSet(esc), End,
        );
    }
    // if esc != 0 { '\' esc } else if b is a surrogate { pair verbatim, or
    // \uXXXX } else if b < 0x20 { \uXXXX } else { b }.
    wasm!(function; LocalGet(esc), If(BlockType::Empty));
    put_const(&mut function, b'\\');
    put(&mut function, &|f| wasm!(f; LocalGet(esc)));
    wasm!(function;
        Else,
        // esc = 1 when `b` is copied verbatim.
        LocalGet(b), I32Const(0x20), I32GeU, LocalSet(esc),
        LocalGet(b), I32Const(0xF800), I32And, I32Const(0xD800), I32Eq,
        If(BlockType::Empty),
        I32Const(0), LocalSet(esc),
        // A lead followed by a trail is a well-formed pair.
        LocalGet(b), I32Const(0xDC00), I32LtU,
        LocalGet(i), I32Const(1), I32Add, LocalGet(len), I32LtU, I32And,
        If(BlockType::Empty),
        LocalGet(i), I32Const(1), I32Add, LocalSet(esc),
    );
    emit_str_unit(&mut function, str_ptr, esc, w);
    wasm!(function;
        I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq,
        If(BlockType::Empty),
    );
    // The lead goes out now; the trail is the verbatim unit of this step.
    put(&mut function, &|f| wasm!(f; LocalGet(b)));
    wasm!(function; LocalGet(esc), LocalSet(i));
    emit_str_unit(&mut function, str_ptr, i, w);
    wasm!(function;
        LocalSet(b), I32Const(1), LocalSet(esc),
        Else, I32Const(0), LocalSet(esc),
        End,
        End,
        End,
        LocalGet(esc),
        If(BlockType::Empty),
    );
    put(&mut function, &|f| wasm!(f; LocalGet(b)));
    wasm!(function; Else);
    // `\u` then four lowercase hex digits.
    put_const(&mut function, b'\\');
    put_const(&mut function, b'u');
    for shift in [12, 8, 4, 0] {
        put(&mut function, &|f| {
            wasm!(f;
                LocalGet(b), I32Const(shift), I32ShrU, I32Const(0xf), I32And,
                I32Const(i32::from(b'0')), I32Const(i32::from(b'a') - 10),
                LocalGet(b), I32Const(shift), I32ShrU, I32Const(0xf), I32And, I32Const(10), I32LtU,
                Select, I32Add,
            );
        });
    }
    wasm!(function;
        End, // verbatim
        End, // esc != 0
        // i += 1; continue.
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
    );

    // Closing quote, then write the actual escaped length `o` as the u32 header.
    put_const(&mut function, b'"');
    wasm!(function; LocalGet(dst), LocalGet(o), I32Store(mem32(STR_LEN_OFFSET)));
    emit_str_canonical(&mut function, w, dst, i, b);
    wasm!(function; LocalGet(dst), End);
    finish_builder(function)
}

/// Emit the `__json_str(v: i64) -> str_base: i32` primitive serializer of
/// `JSON.stringify` (`__json_rep` serializes arrays and objects). Returns the
/// base offset of a heap string holding `v`'s JSON form:
///
/// - number: `__num_to_str(v)` when finite (`num_to_str_index`), else the token
///   `"null"` (JSON renders NaN/Infinity as null);
/// - `true`/`false`/`null`: the matching keyword token; `undefined`: `"null"`;
/// - string: `__json_escape` (`escape_index`);
/// - any other heap kind: `"null"`.
///
/// Param `v` occupies local 0; one `i32` local holds the string accumulator.
pub(super) fn emit_json_str(
    num_to_str_index: u32,
    escape_index: u32,
    tokens: JsonTokens,
    leaves: &LeafSet,
) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_JS], &[ROOT_BASE]);
    let v = 0;
    let acc = 1;

    // if is_pointer(v) { string ? escape : "null" } else { primitives }.
    emit_is_pointer(&mut function, v);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I32Const(tokens.null));
    function.instruction(&Instruction::LocalSet(acc));
    emit_load_type_byte(&mut function, v);
    function.instruction(&Instruction::I32Const(TYPE_STRING));
    function.instruction(&Instruction::I32Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::Call(escape_index));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::Else);
    // --- non-heap: null / true / false / undefined / number ---
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::I64Const(NULL_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I32Const(tokens.null));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::I64Const(TRUE_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I32Const(tokens.true_ptr));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::I64Const(FALSE_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I32Const(tokens.false_ptr));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I32Const(tokens.null));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::Else);
    // number: finite (x - x == 0) ? __num_to_str(v) : "null".
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::F64Sub);
    function.instruction(&Instruction::F64Const(Ieee64::from(0.0)));
    function.instruction(&Instruction::F64Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::LocalGet(v));
    function.instruction(&Instruction::Call(num_to_str_index));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::I32Const(tokens.null));
    function.instruction(&Instruction::LocalSet(acc));
    function.instruction(&Instruction::End); // finite
    function.instruction(&Instruction::End); // undefined
    function.instruction(&Instruction::End); // false
    function.instruction(&Instruction::End); // true
    function.instruction(&Instruction::End); // null
    function.instruction(&Instruction::End); // is_pointer

    function.instruction(&Instruction::LocalGet(acc));
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__same_value_zero(a: i64, b: i64) -> i32` Map/Set key-equality
/// helper.
///
/// `SameValueZero`, the key comparison of the `__map_*` linear scans: two heap
/// STRINGS compare by byte content (via `__str_eq`), a `BigInt` by value (via
/// `__bigint_eq`, `0` unless both are `BigInts`), and everything else matches on `f64` equality OR identical raw bits. Two numbers
/// hence match when `f64`-equal (`+0` and `-0`) or both NaN — the number NaN is
/// always the canonical bits (see [`emit_box_f64`]); a non-number's `f64` view
/// is a NaN that never compares equal, so it falls to identity (different types
/// differ in tag, distinct heap objects/arrays are reference-unequal). The string
/// path is guarded by an `if` so `__str_eq` never runs on a non-pointer. The two
/// `i64` params occupy locals 0/1; no extra locals.
pub(super) fn emit_same_value_zero(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_JS, ROOT_JS], &[]);
    let (a, b) = (0, 1);
    // both strings ? __str_eq : either BigInt ? __bigint_eq
    //   : (f64_eq | identity bits).
    emit_is_string(&mut function, a);
    emit_is_string(&mut function, b);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::Call(helpers.str_eq));
    function.instruction(&Instruction::Else);
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut function, a);
        function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
        function.instruction(&Instruction::LocalGet(a));
        function.instruction(&Instruction::LocalGet(b));
        function.instruction(&Instruction::Call(helpers.bigint(registry::Big::Eq)));
        function.instruction(&Instruction::Else);
    }
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::F64Eq);
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::I64Eq);
    function.instruction(&Instruction::I32Or);
    if helpers.bigints() {
        function.instruction(&Instruction::End);
    }
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__loose_eq(a: i64, b: i64) -> i32` loose-equality (`==`) helper.
///
/// Implements JS Abstract Equality for jsc's value types, falling back to
/// identity for objects. Booleans are first normalized to numbers (`true`→`1`,
/// `false`→`0`). Then: if either operand is `null`/`undefined`, the result is
/// `1` iff BOTH are (nullish values equal each other and nothing else); two
/// numbers compare as `f64`; two strings by byte content (via `__str_eq`); a
/// number and a string coerce the string with `__to_number_prim`
/// and compare as `f64`; an object against a (non-nullish) primitive is
/// replaced by its `ToPrimitive` (hint default, `__to_primitive`) and compared
/// again (a user `valueOf`/`toString` throw leaves it pending and yields `0`;
/// a symbol is a primitive here, so `Object(sym) == sym` holds);
/// anything else compares by raw identity bits (two distinct objects differ;
/// the same object is equal; a symbol equals only itself, never a number or
/// string, without coercion). The two `i64` params occupy locals 0/1; they are
/// mutated in place, so no extra locals are needed.
pub(super) fn emit_loose_eq(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let str_eq_index = helpers.str_eq;
    let mut function = helper_builder(leaves, &[ROOT_JS, ROOT_JS], &[]);
    let (a, b) = (0, 1);
    let one_bits = 1.0f64.to_bits().cast_signed();
    let zero_bits = 0.0f64.to_bits().cast_signed();

    // Normalize each boolean operand to a number (true->1.0, false->0.0) so the
    // number/string coercion paths below subsume boolean comparisons.
    for operand in [a, b] {
        function.instruction(&Instruction::LocalGet(operand));
        function.instruction(&Instruction::I64Const(TRUE_BITS));
        function.instruction(&Instruction::I64Eq);
        function.instruction(&Instruction::If(BlockType::Empty));
        function.instruction(&Instruction::I64Const(one_bits));
        function.instruction(&Instruction::LocalSet(operand));
        function.instruction(&Instruction::Else);
        function.instruction(&Instruction::LocalGet(operand));
        function.instruction(&Instruction::I64Const(FALSE_BITS));
        function.instruction(&Instruction::I64Eq);
        function.instruction(&Instruction::If(BlockType::Empty));
        function.instruction(&Instruction::I64Const(zero_bits));
        function.instruction(&Instruction::LocalSet(operand));
        function.instruction(&Instruction::End);
        function.instruction(&Instruction::End);
    }

    // If either operand is nullish, equality holds iff BOTH are.
    emit_is_nullish(&mut function, a);
    emit_is_nullish(&mut function, b);
    function.instruction(&Instruction::I32Or);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    emit_is_nullish(&mut function, a);
    emit_is_nullish(&mut function, b);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::Else);

    // Both numbers -> f64 equality.
    emit_is_number(&mut function, a);
    emit_is_number(&mut function, b);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::F64Eq);
    function.instruction(&Instruction::Else);

    // Both strings -> byte-content equality.
    emit_is_string(&mut function, a);
    emit_is_string(&mut function, b);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::I32WrapI64);
    function.instruction(&Instruction::Call(str_eq_index));
    function.instruction(&Instruction::Else);

    // number == string: coerce the string to a number, compare as f64.
    emit_is_number(&mut function, a);
    emit_is_string(&mut function, b);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::Call(helpers.to_number_prim()));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::F64Eq);
    function.instruction(&Instruction::Else);

    // string == number: coerce the string to a number, compare as f64.
    emit_is_string(&mut function, a);
    emit_is_number(&mut function, b);
    function.instruction(&Instruction::I32And);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::Call(helpers.to_number_prim()));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::F64ReinterpretI64);
    function.instruction(&Instruction::F64Eq);
    function.instruction(&Instruction::Else);

    // Fallback: an object against a non-nullish primitive compares its
    // `ToPrimitive` again; otherwise raw identity bits.
    emit_loose_eq_to_primitive(&mut function, helpers);
    // A BigInt against a primitive (DESIGN.md §6.10.6), else identity.
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut function, a);
        bigint::emit_is_bigint(&mut function, b);
        function.instruction(&Instruction::I32Or);
        function.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
        function.instruction(&Instruction::LocalGet(a));
        function.instruction(&Instruction::LocalGet(b));
        function.instruction(&Instruction::Call(helpers.bigint(registry::Big::LooseEq)));
        function.instruction(&Instruction::Else);
    }
    function.instruction(&Instruction::LocalGet(a));
    function.instruction(&Instruction::LocalGet(b));
    function.instruction(&Instruction::I64Eq);
    if helpers.bigints() {
        function.instruction(&Instruction::End);
    }
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    // Close the function body.
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// The object-vs-primitive arm of [`emit_loose_eq`]: an object against a
/// non-nullish primitive is replaced by its `ToPrimitive` (hint default) and
/// `__loose_eq` returns the comparison of the result (`0` when a user
/// `valueOf`/`toString` threw).
fn emit_loose_eq_to_primitive(function: &mut impl Sink, helpers: Helpers<'_>) {
    let (a, b) = (0, 1);
    for (obj, prim) in [(a, b), (b, a)] {
        emit_is_object(function, obj);
        emit_is_object(function, prim);
        function.instruction(&Instruction::I32Eqz);
        function.instruction(&Instruction::I32And);
        function.instruction(&Instruction::If(BlockType::Empty));
        function.instruction(&Instruction::LocalGet(obj));
        function.instruction(&Instruction::I32Const(HINT_DEFAULT));
        function.instruction(&Instruction::Call(helpers.to_primitive()));
        function.instruction(&Instruction::LocalSet(obj));
        function.instruction(&Instruction::GlobalGet(EXC_PENDING_GLOBAL));
        function.instruction(&Instruction::If(BlockType::Empty));
        function.instruction(&Instruction::I32Const(0));
        function.instruction(&Instruction::Return);
        function.instruction(&Instruction::End);
        function.instruction(&Instruction::LocalGet(a));
        function.instruction(&Instruction::LocalGet(b));
        function.instruction(&Instruction::Call(helpers.loose_eq));
        function.instruction(&Instruction::Return);
        function.instruction(&Instruction::End);
    }
}

/// Emit the `__str_to_array(s: i64) -> i64` string-spread helper: build a fresh
/// `TYPE_ARRAY` whose elements are the source string's code points as strings
/// (`[..."a😀"]` → `["a", "😀"]`), the walk for-of / spread / `Array.from`
/// share: a lead `D800–DBFF` followed by a trail `DC00–DFFF` yields a
/// two-unit string, any other unit a one-unit string (`__str_index`; a
/// one-byte string has no surrogates). `s` is a heap-string jsval; the
/// returned jsval is a boxed heap array of at most `len` elements.
pub(super) fn emit_str_to_array(
    new_array_index: u32,
    str_index_index: u32,
    alloc_index: u32,
    leaves: &LeafSet,
) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_JS],
        &[
            ROOT_BASE, RAW_I32, ROOT_BASE, RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, ROOT_BASE,
        ],
    );
    let (s, ptr, len, arr, i, store, k, w, dst) = (0, 1, 2, 3, 4, 5, 6, 7, 8);
    // ptr = wrap(s); len = its code-unit length; arr = __new_array(len);
    // store = arr.elems.
    wasm!(function; LocalGet(s), I32WrapI64, LocalTee(ptr));
    emit_load_str_len(&mut function);
    wasm!(function;
        LocalTee(len), Call(new_array_index), LocalSet(arr),
        // Out of memory: the empty array, with the `RangeError` pending.
        GlobalGet(EXC_PENDING_GLOBAL),
        If(BlockType::Empty),
        LocalGet(arr), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, Return,
        End,
        LocalGet(arr), I32Load(mem32(ARRAY_ELEMS_OFFSET)), LocalSet(store),
    );
    emit_str_two_byte(&mut function, ptr);
    wasm!(function;
        LocalSet(w),
        // Element k = the code point at unit i; `i` and `k` start at 0.
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
        LocalGet(w),
        If(BlockType::Result(ValType::I32)),
    );
    emit_surrogate_pair_at(&mut function, ptr, i, len);
    wasm!(function; Else, I32Const(0), End, If(BlockType::Empty));
    emit_str_pair(&mut function, alloc_index, ptr, i, dst);
    wasm!(function;
        LocalGet(i), I32Const(2), I32Add, LocalSet(i),
        Else,
        LocalGet(ptr), LocalGet(i), Call(str_index_index), LocalSet(dst),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        End,
        // store[k] = box(dst); k += 1.
        LocalGet(store), LocalGet(k), I32Const(3), I32Shl, I32Add,
        LocalGet(dst), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
        I64Store(mem64(ELEMS_DATA_OFFSET)),
        LocalGet(k), I32Const(1), I32Add, LocalSet(k),
        Br(0),
        End, End,
        // The array holds `k` code points (a pair is one element).
        LocalGet(arr), LocalGet(k), I32Store(mem32(ARRAY_LEN_OFFSET)),
        // Rebox the array handle base as a heap jsval.
        LocalGet(arr), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
        End,
    );
    finish_builder(function)
}

/// The hash index block's `used` and `cap` words and its first slot.
const MAP_INDEX_USED: u64 = 8;
/// See [`MAP_INDEX_USED`].
const MAP_INDEX_CAP: u64 = 12;
/// See [`MAP_INDEX_USED`].
const MAP_INDEX_SLOTS: i32 = 16;

/// `__map_hash(key: i64) -> i32`: a hash equal for `SameValueZero`-equal
/// keys. A string hashes its content (`__str_hash`); anything else its bits,
/// `-0` as `+0`.
pub(super) fn emit_map_hash(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS], &[RAW_I32]);
    let (key, h) = (0, 1);
    emit_is_string(&mut f, key);
    wasm!(f;
        If(BlockType::Result(ValType::I32)),
        LocalGet(key), I32WrapI64, Call(helpers.str_hash),
        Else,
    );
    // Equal BigInts (static or heap blocks) share a bucket; without the
    // `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut f, key);
        wasm!(f;
            If(BlockType::Result(ValType::I32)),
            LocalGet(key), I32WrapI64, Call(helpers.bigint(registry::Big::Hash)),
            Else,
        );
    }
    wasm!(f;
        LocalGet(key), F64ReinterpretI64, F64Const(0.0.into()), F64Eq,
        If(BlockType::Result(ValType::I64)), I64Const(0), Else, LocalGet(key), End,
        LocalTee(key), LocalGet(key), I64Const(32), I64ShrU, I64Xor, I32WrapI64,
    );
    if helpers.bigints() {
        wasm!(f; End);
    }
    wasm!(f;
        End,
        I32Const(0x9E37_79B1_u32.cast_signed()), I32Mul, LocalTee(h),
        LocalGet(h), I32Const(15), I32ShrU, I32Xor,
        End,
    );
    finish_builder(f)
}

/// Emit the `__map_find(handle: i32, key: i64) -> i32` Map/Set lookup.
///
/// Returns the byte ADDRESS of the backing key slot `__same_value_zero` to
/// `key`, or `-1` on a miss; the value slot sits 8 bytes past it. With a hash
/// index (DESIGN.md §5.2) it probes linearly from `__map_hash(key)` until an
/// empty slot; without one it scans the even backing slots. A tombstone (a
/// `HOLE` key) never matches.
pub(super) fn emit_map_find(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE, ROOT_JS],
        &[RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32],
    );
    let (handle, key, store, len, i, slot, index, mask) = (0, 1, 2, 3, 4, 5, 6, 7);
    let elem = MemArg {
        offset: 0,
        align: 0,
        memory_index: 0,
    };
    let data = abi::ELEMS_DATA_OFFSET.cast_signed();
    wasm!(function;
        // store = the backing element store; len = its slot count.
        LocalGet(handle), I64Load(mem64(MAP_ENTRIES_OFFSET)), I32WrapI64, LocalTee(store),
        I32Load(mem32(ARRAY_LEN_OFFSET)), LocalSet(len),
        LocalGet(store), I32Load(mem32(ARRAY_ELEMS_OFFSET)), LocalSet(store),
        LocalGet(handle), I32Load(mem32(u64::from(abi::MAP_INDEX_OFFSET))), LocalTee(index),
        If(BlockType::Empty),
        LocalGet(index), I32Load(mem32(MAP_INDEX_CAP)), I32Const(1), I32Sub, LocalSet(mask),
        LocalGet(key), Call(helpers.map_hash()), LocalGet(mask), I32And, LocalSet(i),
        Loop(BlockType::Empty),
        // len = the probed entry: a key slot index plus one, 0 = empty.
        LocalGet(index), LocalGet(i), I32Const(2), I32Shl, I32Add,
        I32Load(mem32(MAP_INDEX_SLOTS.cast_unsigned().into())), LocalTee(len),
        I32Eqz, If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(store), LocalGet(len), I32Const(1), I32Sub, I32Const(3), I32Shl, I32Add,
        I32Const(data), I32Add, LocalTee(slot),
        I64Load(elem), I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty),
        LocalGet(slot), I64Load(elem), LocalGet(key), Call(helpers.same_value_zero),
        If(BlockType::Empty), LocalGet(slot), Return, End,
        End,
        LocalGet(i), I32Const(1), I32Add, LocalGet(mask), I32And, LocalSet(i),
        Br(0),
        End,
        Unreachable,
        End,
        // No index: scan the even key slots.
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
        LocalGet(store), LocalGet(i), I32Const(3), I32Shl, I32Add, I32Const(data), I32Add,
        LocalTee(slot),
        I64Load(elem), I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty),
        LocalGet(slot), I64Load(elem), LocalGet(key), Call(helpers.same_value_zero),
        If(BlockType::Empty), LocalGet(slot), Return, End,
        End,
        LocalGet(i), I32Const(2), I32Add, LocalSet(i),
        Br(0),
        End, End,
        I32Const(-1),
        End,
    );
    finish_builder(function)
}

/// `__map_reindex(handle: i32)`: replace the hash index with a fresh one of
/// at least four slots per live entry holding every live backing entry. Out
/// of memory leaves the handle without an index.
pub(super) fn emit_map_reindex(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE],
        &[
            RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32,
        ],
    );
    let (handle, cap, index, store, len, i, j, used) = (0, 1, 2, 3, 4, 5, 6, 7);
    let index_slot = mem32(u64::from(abi::MAP_INDEX_OFFSET));
    let elem = MemArg {
        offset: u64::from(abi::ELEMS_DATA_OFFSET),
        align: 0,
        memory_index: 0,
    };
    let slots = mem32(MAP_INDEX_SLOTS.cast_unsigned().into());
    wasm!(f;
        LocalGet(handle), I32Const(0), I32Store(index_slot),
        // cap = the least power of two >= max(16, 4 * (size + 1)).
        I32Const(16), LocalSet(cap),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(cap),
        LocalGet(handle), I32Load(mem32(MAP_SIZE_OFFSET)), I32Const(1), I32Add, I32Const(2), I32Shl,
        I32GeU, BrIf(1),
        LocalGet(cap), I32Const(1), I32Shl, LocalSet(cap),
        Br(0),
        End, End,
        LocalGet(cap), I32Const(2), I32Shl, I32Const(MAP_INDEX_SLOTS), I32Add,
        Call(helpers.alloc), LocalTee(index),
        I32Eqz, If(BlockType::Empty), Return, End,
        LocalGet(index), I32Const(0),
        LocalGet(cap), I32Const(2), I32Shl, I32Const(MAP_INDEX_SLOTS), I32Add,
        MemoryFill(0),
        LocalGet(index), I32Const(i32::from(abi::TYPE_RAW)), I32Store8(mem8(0)),
        LocalGet(index), LocalGet(cap), I32Const(2), I32Shl, I32Const(8), I32Add,
        I32Store(mem32(u64::from(abi::HEADER_SIZE))),
        LocalGet(index), LocalGet(cap), I32Store(mem32(MAP_INDEX_CAP)),
        LocalGet(handle), LocalGet(index), I32Store(index_slot),
        LocalGet(handle), I64Load(mem64(MAP_ENTRIES_OFFSET)), I32WrapI64, LocalTee(store),
        I32Load(mem32(ARRAY_LEN_OFFSET)), LocalSet(len),
        LocalGet(store), I32Load(mem32(ARRAY_ELEMS_OFFSET)), LocalSet(store),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
        LocalGet(store), LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(elem),
        I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty),
        LocalGet(store), LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(elem),
        Call(helpers.map_hash()), LocalSet(j),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(j), LocalGet(cap), I32Const(1), I32Sub, I32And, LocalSet(j),
        LocalGet(index), LocalGet(j), I32Const(2), I32Shl, I32Add, I32Load(slots),
        I32Eqz, BrIf(1),
        LocalGet(j), I32Const(1), I32Add, LocalSet(j),
        Br(0),
        End, End,
        LocalGet(index), LocalGet(j), I32Const(2), I32Shl, I32Add,
        LocalGet(i), I32Const(1), I32Add, I32Store(slots),
        LocalGet(used), I32Const(1), I32Add, LocalSet(used),
        End,
        LocalGet(i), I32Const(2), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(index), LocalGet(used), I32Store(mem32(MAP_INDEX_USED)),
        End,
    );
    finish_builder(f)
}

/// Emit the `__map_set(handle: i32, key: i64, val: i64)` Map/Set insert-or-update.
/// A `__map_find` hit overwrites the value slot. A miss appends `key` (a
/// `-0` canonicalized to `+0`, `CanonicalizeKeyedCollectionKey`) then
/// `val` to the backing array through `__array_push` and bumps `size` (a key
/// deleted before is not found, so re-adding it appends), then enters the
/// new key slot into the hash index: in place while the index stays at most
/// half full, else through `__map_reindex`, which also builds the first index
/// once the backing has [`abi::MAP_INDEX_MIN_SLOTS`] slots. `set.add` reuses
/// this with `val = undefined`.
pub(super) fn emit_map_set(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(
        leaves,
        &[ROOT_BASE, ROOT_JS, ROOT_JS],
        &[RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32],
    );
    let (handle, key, val, addr, arr, index, len, i) = (0, 1, 2, 3, 4, 5, 6, 7);
    let val_at = MemArg {
        offset: 8,
        align: 0,
        memory_index: 0,
    };
    let slots = mem32(MAP_INDEX_SLOTS.cast_unsigned().into());
    wasm!(function;
        LocalGet(handle), LocalGet(key), Call(helpers.map_find), LocalTee(addr),
        I32Const(-1), I32Ne,
        If(BlockType::Empty),
        LocalGet(addr), LocalGet(val), I64Store(val_at),
        Return,
        End,
        LocalGet(key), I64Const(NEG_ZERO_BITS), I64Eq,
        If(BlockType::Empty), I64Const(0), LocalSet(key), End,
        LocalGet(handle), I64Load(mem64(MAP_ENTRIES_OFFSET)), I32WrapI64, LocalTee(arr),
        LocalGet(key), Call(helpers.array_push),
        LocalGet(val), Call(helpers.array_push),
        Drop,
        LocalGet(handle),
        LocalGet(handle), I32Load(mem32(MAP_SIZE_OFFSET)), I32Const(1), I32Add,
        I32Store(mem32(MAP_SIZE_OFFSET)),
        LocalGet(arr), I32Load(mem32(ARRAY_LEN_OFFSET)), LocalSet(len),
        LocalGet(handle), I32Load(mem32(u64::from(abi::MAP_INDEX_OFFSET))), LocalTee(index),
        If(BlockType::Empty),
        // Room while (used + 1) * 2 <= cap.
        LocalGet(index), I32Load(mem32(MAP_INDEX_USED)), I32Const(1), I32Add, I32Const(1), I32Shl,
        LocalGet(index), I32Load(mem32(MAP_INDEX_CAP)), I32LeU,
        If(BlockType::Empty),
        LocalGet(key), Call(helpers.map_hash()), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(index), I32Load(mem32(MAP_INDEX_CAP)), I32Const(1), I32Sub, I32And,
        LocalSet(i),
        LocalGet(index), LocalGet(i), I32Const(2), I32Shl, I32Add, I32Load(slots),
        I32Eqz, BrIf(1),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        // The new key slot is `len - 2`; the entry is that plus one.
        LocalGet(index), LocalGet(i), I32Const(2), I32Shl, I32Add,
        LocalGet(len), I32Const(1), I32Sub, I32Store(slots),
        LocalGet(index),
        LocalGet(index), I32Load(mem32(MAP_INDEX_USED)), I32Const(1), I32Add,
        I32Store(mem32(MAP_INDEX_USED)),
        Return,
        End,
        LocalGet(handle), Call(helpers.map_reindex()),
        Return,
        End,
        LocalGet(len), I32Const(abi::MAP_INDEX_MIN_SLOTS.cast_signed()), I32GeU,
        If(BlockType::Empty),
        LocalGet(handle), Call(helpers.map_reindex()),
        End,
        End,
    );
    finish_builder(function)
}

/// Emit the `__map_get(handle: i32, key: i64) -> i64` Map value reader: the
/// value stored 8 bytes past the key slot `__map_find` (at `map_find_index`)
/// resolves, or the `undefined` bits on a miss. Params occupy locals 0/1; one extra
/// `i32` local holds the found address.
pub(super) fn emit_map_get(map_find_index: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_BASE, ROOT_JS], &[RAW_I32]);
    let (handle, key, addr) = (0, 1, 2);
    let val_at = MemArg {
        offset: 8,
        align: 0,
        memory_index: 0,
    };
    function.instruction(&Instruction::LocalGet(handle));
    function.instruction(&Instruction::LocalGet(key));
    function.instruction(&Instruction::Call(map_find_index));
    function.instruction(&Instruction::LocalTee(addr));
    function.instruction(&Instruction::I32Const(-1));
    function.instruction(&Instruction::I32Eq);
    function.instruction(&Instruction::If(BlockType::Result(ValType::I64)));
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::Else);
    function.instruction(&Instruction::LocalGet(addr));
    function.instruction(&Instruction::I64Load(val_at));
    function.instruction(&Instruction::End);
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__map_has(handle: i32, key: i64) -> i32` Map/Set membership probe:
/// `1` iff `__map_find` (at `map_find_index`) hits, else `0`. Params occupy
/// locals 0/1; no extra locals.
pub(super) fn emit_map_has(map_find_index: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_BASE, ROOT_JS], &[]);
    function.instruction(&Instruction::LocalGet(0));
    function.instruction(&Instruction::LocalGet(1));
    function.instruction(&Instruction::Call(map_find_index));
    function.instruction(&Instruction::I32Const(-1));
    function.instruction(&Instruction::I32Ne);
    function.instruction(&Instruction::End);
    finish_builder(function)
}

/// Emit the `__map_delete(handle: i32, key: i64) -> i32` Map/Set remover.
///
/// Looks the key up with `__map_find` (at `map_find_index`); on a miss returns `0`.
/// On a hit it TOMBSTONES the entry in place (DESIGN.md §5.2):
/// the key slot becomes `HOLE` and the value slot `undefined`, so the backing
/// keeps every other entry at its index and a live iterator or `forEach`
/// continues at the next one. The handle's u32 `size` header (the live count)
/// drops by 1; returns `1`. Params occupy locals 0/1; one extra `i32` local
/// holds the found address.
pub(super) fn emit_map_delete(map_find_index: u32, leaves: &LeafSet) -> Function {
    let mut function = helper_builder(leaves, &[ROOT_BASE, ROOT_JS], &[RAW_I32]);
    let (handle, key, addr) = (0, 1, 2);
    let size_slot = MemArg {
        offset: MAP_SIZE_OFFSET,
        align: 2,
        memory_index: 0,
    };
    let slot = |offset| MemArg {
        offset,
        align: 0,
        memory_index: 0,
    };

    // addr = __map_find(handle, key); if addr == -1 { return 0 }.
    function.instruction(&Instruction::LocalGet(handle));
    function.instruction(&Instruction::LocalGet(key));
    function.instruction(&Instruction::Call(map_find_index));
    function.instruction(&Instruction::LocalTee(addr));
    function.instruction(&Instruction::I32Const(-1));
    function.instruction(&Instruction::I32Eq);
    function.instruction(&Instruction::If(BlockType::Empty));
    function.instruction(&Instruction::I32Const(0));
    function.instruction(&Instruction::Return);
    function.instruction(&Instruction::End);

    // key slot = HOLE; value slot = undefined.
    function.instruction(&Instruction::LocalGet(addr));
    function.instruction(&Instruction::I64Const(HOLE_BITS));
    function.instruction(&Instruction::I64Store(slot(0)));
    function.instruction(&Instruction::LocalGet(addr));
    function.instruction(&Instruction::I64Const(UNDEFINED_BITS));
    function.instruction(&Instruction::I64Store(slot(8)));
    // size -= 1.
    function.instruction(&Instruction::LocalGet(handle));
    function.instruction(&Instruction::LocalGet(handle));
    function.instruction(&Instruction::I32Load(size_slot));
    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::I32Sub);
    function.instruction(&Instruction::I32Store(size_slot));

    function.instruction(&Instruction::I32Const(1));
    function.instruction(&Instruction::End);
    finish_builder(function)
}
