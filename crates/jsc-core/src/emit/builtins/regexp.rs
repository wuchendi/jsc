//! The `RegExp` object layer (design/regexp.md §3.2, §3.5, §3.7, §5.2, §6):
//! `%RegExp%`, the `%RegExp.prototype%` methods and getters, and the object
//! helpers of the regexp group (`__rx_alloc`, `__rx_init`, `__rx_exec`,
//! `__rx_exec_generic`, `__rx_literal`, `__rx_escape`) over the guest engine
//! of `emit/regexp/` (`__rx_compile`, `__rx_flags`, `__rx_match`).
//!
//! A `RegExp` is a `CLASS_REGEXP` object ([`abi::CLASS_REGEXP`]): own
//! `lastIndex` first, `[[OriginalSource]]` @16, `[[OriginalFlags]]` @24, the
//! program block @32 and the eight flag bits @36.

#[allow(clippy::wildcard_imports)]
use super::*;
use crate::emit::realm::RegExpOp;

/// The `d` flag bit (design/regexp.md §4.3).
const FLAG_D: i32 = 1;
/// The `g` flag bit.
const FLAG_G: i32 = 2;
/// The `u` flag bit.
const FLAG_U: i32 = 32;
/// The `v` flag bit.
const FLAG_V: i32 = 64;
/// The `y` flag bit.
const FLAG_Y: i32 = 128;

/// The program block's `ncap` field (design/regexp.md §3.3).
const PROG_NCAP: u32 = 12;
/// The program block's `nregs` field.
const PROG_NREGS: u32 = 16;
/// The program block's `names` field: the name table's offset, `0` without
/// named groups (`count`, then per distinct name `len`, `ngroups`, the
/// groups, the u16 units padded to 4 bytes; `emit/regexp/mod.rs`).
const PROG_NAMES: u32 = 20;
/// The data offset of a `TYPE_RAW` block.
const RAW_DATA: i32 = 8;

/// `source` of the empty pattern and of `%RegExp.prototype%`.
const EMPTY_SOURCE: &str = "(?:)";

/// The `TypeError` of `RegExp.escape` over a non-string.
const ESCAPE_NOT_STRING: CalleeErrorText<'static> = [
    "RegExp.escape argument must be a string",
    "TypeError: RegExp.escape argument must be a string",
];

/// The match result's named properties, in creation order.
const RESULT_KEYS: [&str; 4] = ["index", "input", "groups", "indices"];

/// The one-letter flag strings the `flags` getter concatenates, in
/// `dgimsuvy` order (the order of [`RegExpOp::FLAGS`]).
const FLAG_LETTERS: [&str; 8] = ["d", "g", "i", "m", "s", "u", "v", "y"];

/// Every static string the `RegExp` bodies and object helpers look up, plus
/// the `RegExp` `__prop_throw` fragments (`52..=59`): interned only in a
/// program that can create a `RegExp` (design/regexp.md §3.8).
pub(in crate::emit) fn strings() -> impl Iterator<Item = &'static str> {
    let keyed = PROP_KEYED_MSGS
        .iter()
        .filter(|&&(mode, _, _)| is_regexp_prop_mode(mode))
        .flat_map(|&(_, prefix, suffix)| [prefix, suffix]);
    [
        "",
        "/",
        EMPTY_SOURCE,
        "lastIndex",
        "exec",
        "test",
        "toString",
        "flags",
        "source",
        "constructor",
        "prototype",
        ESCAPE_NOT_STRING[0],
        ESCAPE_NOT_STRING[1],
    ]
    .into_iter()
    .chain(RESULT_KEYS)
    .chain(FLAG_LETTERS)
    .chain(RegExpOp::FLAGS.map(|flag| flag.1))
    .chain(keyed)
    .chain(super::regexp_symbols::strings())
}

fn m8(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 0,
        memory_index: 0,
    }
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

/// The heap jsval of the static string `text`.
fn str_bits(strings: &StrOffsets, text: &str) -> i64 {
    HEAP_BITS | i64::from(static_key(strings, text))
}

/// Box the i32 block base on the stack as a heap jsval.
fn box_heap(function: &mut impl Sink) {
    wasm!(function; I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// Push `1` when the jsval in `local` is a `RegExp` instance (a
/// `CLASS_REGEXP` object, which has `[[RegExpMatcher]]` once observable).
fn is_regexp(function: &mut impl Sink, local: u32) {
    emit_is_wrapper(function, local, abi::CLASS_REGEXP);
}

/// `IsRegExp` (§7.2.8, design/regexp.md §6.2) of the object in i64 `v`:
/// push i32 `1` when `Get(v, @@match)` (left in i64 `m`) is truthy, or,
/// when it is `undefined`, when `v` has `[[RegExpMatcher]]` (a
/// `CLASS_REGEXP` object). A throw returns. The `RegExp` constructor and the
/// `String.prototype` methods (`includes` / `startsWith` / `endsWith`
/// refusal, `matchAll` / `replaceAll` flags check) share it.
pub(super) fn emit_is_regexp(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    v: u32,
    m: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(v), I32Const(realm::symbol_addr(WellKnown::Match, helpers)),
        Call(helpers.symbol_get()), LocalSet(m),
    );
    return_if_pending(function);
    wasm!(function;
        LocalGet(m), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Result(ValType::I32)),
    );
    is_regexp(function, v);
    wasm!(function; Else);
    emit_cond(
        &IrNode::Local(m),
        function,
        frame.scratch(),
        strings,
        helpers,
    );
    wasm!(function; End);
}

/// `__prop_throw(recv, key, mode)` with the static string `key`, then return
/// `undefined`.
pub(super) fn throw_keyed(
    function: &mut impl Sink,
    recv: u32,
    key: &str,
    mode: i32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(recv), I64Const(str_bits(strings, key)), I32Const(mode),
        Call(helpers.prop_throw),
        I64Const(UNDEFINED_BITS), Return,
    );
}

/// Return `undefined` when the last call left an exception pending (any
/// sink: the helpers' builders too).
fn bail_if_pending(function: &mut impl Sink) {
    wasm!(function;
        GlobalGet(EXC_PENDING_GLOBAL),
        If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
    );
}

/// Store the pattern string base in i32 `src`, the flags string base in i32
/// `flags` and the program in i32 `prog` into the `RegExp` whose block base
/// is in i32 `r`, with the flag bits `__rx_flags(flags)`.
fn store_slots(
    function: &mut impl Sink,
    r: u32,
    [src, flags, prog]: [u32; 3],
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(r), LocalGet(src));
    box_heap(function);
    wasm!(function; I64Store(m64(abi::REGEXP_SOURCE_OFFSET)), LocalGet(r), LocalGet(flags));
    box_heap(function);
    wasm!(function;
        I64Store(m64(abi::REGEXP_FLAGS_OFFSET)),
        LocalGet(r), LocalGet(prog), I32Store(m32(abi::REGEXP_PROGRAM_OFFSET)),
        LocalGet(r), LocalGet(flags), Call(helpers.rx_flags()), I32Store(m32(abi::REGEXP_BITS_OFFSET)),
    );
}

/// `__rx_alloc(proto) -> RegExp` (`RegExpAlloc`): a `CLASS_REGEXP` block
/// over `proto`, `[[OriginalSource]]` / `[[OriginalFlags]]` `undefined`,
/// program `0`, and the own `lastIndex` (writable, non-enumerable,
/// non-configurable) already `0`: `RegExpInitialize`'s `Set(obj,
/// "lastIndex", 0, true)` on a fresh object cannot fail or run user code. A
/// failed table allocation leaves the `RangeError` pending.
pub(in crate::emit) fn emit_rx_alloc(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS], &[ROOT_BASE]);
    let (proto, o) = (0, 1);
    let header = i64::from(abi::TYPE_OBJECT) | (i64::from(abi::CLASS_REGEXP) << 24);
    emit_alloc_const(&mut f, helpers, abi::REGEXP_BLOCK_SIZE.cast_signed());
    wasm!(f;
        LocalTee(o), I64Const(header), I64Store(m64(0)),
        LocalGet(o), LocalGet(proto), I64Store(m64(abi::OBJ_PROTO_OFFSET)),
        LocalGet(o), I64Const(UNDEFINED_BITS), I64Store(m64(abi::REGEXP_SOURCE_OFFSET)),
        LocalGet(o), I64Const(UNDEFINED_BITS), I64Store(m64(abi::REGEXP_FLAGS_OFFSET)),
        LocalGet(o), I64Const(0), I64Store(m64(abi::REGEXP_PROGRAM_OFFSET)),
        LocalGet(o), I32Const(static_key(strings, "lastIndex")), I64Const(0),
        I32Const(abi::ATTR_WRITABLE.cast_signed()), Call(helpers.define),
        LocalGet(o),
    );
    box_heap(&mut f);
    wasm!(f; End);
    finish_builder(f)
}

/// `ToString` of the jsval in `v` into the i32 string base `out`, with
/// `undefined` as the empty string; a throw returns `undefined`.
fn to_string_or_empty(
    function: &mut impl Sink,
    v: u32,
    out: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(v), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Result(ValType::I32)),
        I32Const(static_key(strings, "")),
        Else,
        LocalGet(v), Call(helpers.to_str()),
        End,
        LocalSet(out),
    );
    bail_if_pending(function);
}

/// `__rx_init(r, pattern, flags) -> r` (`RegExpInitialize`, §22.2.3.3):
/// `P = ToString(pattern)`, `F = ToString(flags)` (`undefined` is `""`),
/// then `__rx_compile(P, F)` (the flags `SyntaxError`, the pattern
/// `SyntaxError`, or the `TypeError` of a later-stage construct, pending on
/// failure), then the slots.
pub(in crate::emit) fn emit_rx_init(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_JS, ROOT_JS],
        &[ROOT_BASE, ROOT_BASE, ROOT_BASE, RAW_I32],
    );
    let (r, pattern, flags) = (0, 1, 2);
    let (src, flag_str, prog, base) = (3, 4, 5, 6);
    to_string_or_empty(&mut f, pattern, src, strings, helpers);
    to_string_or_empty(&mut f, flags, flag_str, strings, helpers);
    wasm!(f;
        LocalGet(src), LocalGet(flag_str), Call(helpers.rx_compile()), LocalTee(prog), I32Eqz,
        If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        LocalGet(r), I32WrapI64, LocalSet(base),
    );
    store_slots(&mut f, base, [src, flag_str, prog], helpers);
    wasm!(f; LocalGet(r), End);
    finish_builder(f)
}

/// `__rx_literal(cell, src, flags) -> RegExp` (design/regexp.md §3.5): the
/// program the module cell `cell` caches (the TDZ hole until the first
/// evaluation compiles `src` / `flags` into it), then a fresh `RegExp`
/// over `%RegExp.prototype%` with the static strings as its
/// `[[OriginalSource]]` / `[[OriginalFlags]]`. `codegen/early.rs` already
/// accepted the literal, so a failed compile is a parser parity bug; it
/// stays pending like an allocation failure.
pub(in crate::emit) fn emit_rx_literal(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[RAW_I32, RAW_I32, RAW_I32],
        &[ROOT_BASE, ROOT_JS, RAW_I32],
    );
    let (cell, src, flags) = (0, 1, 2);
    let (prog, o, base) = (3, 4, 5);
    let value = MemArg {
        offset: u64::from(abi::HEADER_SIZE),
        align: 0,
        memory_index: 0,
    };
    let proto = intrinsic_bits(Intrinsic::RegExpPrototype, helpers);
    wasm!(f;
        LocalGet(cell), I64Load(value), I64Const(TDZ_HOLE_BITS), I64Eq,
        If(BlockType::Empty),
        LocalGet(src), LocalGet(flags), Call(helpers.rx_compile()), LocalTee(prog), I32Eqz,
        If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        LocalGet(cell), LocalGet(prog),
    );
    box_heap(&mut f);
    wasm!(f;
        I64Store(value),
        Else,
        LocalGet(cell), I64Load(value), I32WrapI64, LocalSet(prog),
        End,
        I64Const(proto), Call(helpers.rx_alloc()), LocalSet(o),
    );
    bail_if_pending(&mut f);
    wasm!(f; LocalGet(o), I32WrapI64, LocalSet(base));
    store_slots(&mut f, base, [src, flags, prog], helpers);
    wasm!(f; LocalGet(o), End);
    finish_builder(f)
}

/// The locals of [`emit_rx_exec`].
#[derive(Clone, Copy)]
struct Exec {
    r: u32,
    s: u32,
    prog: u32,
    caps: u32,
    arr: u32,
    tmp: u32,
    bits: u32,
    sb: u32,
    len: u32,
    w: u32,
    at: u32,
    i: u32,
    n: u32,
    k: u32,
    dst: u32,
    li: u32,
    grp: u32,
    key: u32,
    ind: u32,
    igrp: u32,
}

/// `Set(R, "lastIndex", v, true)` with the number jsval pushed by `value`; a
/// throw returns `undefined`.
fn set_last_index(
    f: &mut FnBuilder<'_>,
    v: Exec,
    value: impl FnOnce(&mut FnBuilder<'_>),
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(f; LocalGet(v.r), I32Const(static_key(strings, "lastIndex")));
    value(f);
    wasm!(f; Call(helpers.set));
    bail_if_pending(f);
}

/// `__rx_exec(r, s) -> array | null` (`RegExpBuiltinExec`, §22.2.7.2, design
/// §5.2) of the `RegExp` `r` on the string jsval `s`: `lastIndex =
/// ToLength(Get(R, "lastIndex"))` (observable), `0` without `g` / `y`;
/// then `__rx_match` at `lastIndex`, advancing one character (a code point
/// in `u` / `v` mode) per failure without `y`, until past the end (`g` /
/// `y` reset `lastIndex` to `0`, the result is `null`). On a match `g` /
/// `y` set `lastIndex` to its end; the result is a fresh array of the
/// captures (`undefined` when unset) with `index`, `input` and `groups`
/// ([`emit_groups`]), then under `d` `indices` ([`emit_indices`]).
#[allow(clippy::too_many_lines)] // one straight-line algorithm
pub(in crate::emit) fn emit_rx_exec(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_JS],
        &[
            ROOT_BASE, ROOT_BASE, ROOT_BASE, ROOT_JS, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32,
            RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_F64, ROOT_BASE, ROOT_BASE, ROOT_BASE,
            ROOT_BASE,
        ],
    );
    let v = Exec {
        r: 0,
        s: 1,
        prog: 2,
        caps: 3,
        arr: 4,
        tmp: 5,
        bits: 6,
        sb: 7,
        len: 8,
        w: 9,
        at: 10,
        i: 11,
        n: 12,
        k: 13,
        dst: 14,
        li: 15,
        grp: 16,
        key: 17,
        ind: 18,
        igrp: 19,
    };
    let global_or_sticky = |f: &mut FnBuilder<'_>| {
        wasm!(f; LocalGet(v.bits), I32Const(FLAG_G | FLAG_Y), I32And);
    };
    wasm!(f;
        LocalGet(v.r), I32WrapI64, LocalTee(v.at),
        I32Load(m32(abi::REGEXP_PROGRAM_OFFSET)), LocalSet(v.prog),
        LocalGet(v.at), I32Load(m32(abi::REGEXP_BITS_OFFSET)), LocalSet(v.bits),
        // lastIndex = ToLength(Get(R, "lastIndex")).
        LocalGet(v.r), I32Const(static_key(strings, "lastIndex")), Call(helpers.get),
        LocalSet(v.tmp),
    );
    bail_if_pending(&mut f);
    wasm!(f; LocalGet(v.tmp), Call(helpers.to_number), LocalSet(v.tmp));
    bail_if_pending(&mut f);
    // `trunc`, with `NaN` and every negative (`-0` too) as `0`.
    wasm!(f;
        LocalGet(v.tmp), F64ReinterpretI64, F64Trunc, LocalTee(v.li),
        LocalGet(v.li), F64Eq, LocalGet(v.li), F64Const(Ieee64::from(0.0)), F64Gt, I32And,
        I32Eqz, If(BlockType::Empty), F64Const(Ieee64::from(0.0)), LocalSet(v.li), End,
    );
    global_or_sticky(&mut f);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), F64Const(Ieee64::from(0.0)), LocalSet(v.li), End,
        LocalGet(v.s), I32WrapI64, LocalTee(v.sb), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(v.len),
    );
    emit_str_two_byte(&mut f, v.sb);
    // The capture block: `2 · ncap + nregs` i32 slots.
    wasm!(f;
        LocalSet(v.w),
        LocalGet(v.prog), I32Load(m32(PROG_NCAP)), I32Const(1), I32Shl,
        LocalGet(v.prog), I32Load(m32(PROG_NREGS)), I32Add, I32Const(2), I32Shl, LocalTee(v.n),
        I32Const(RAW_DATA), I32Add, Call(helpers.alloc), LocalTee(v.caps), I32Eqz,
        If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        LocalGet(v.caps), I32Const(i32::from(abi::TYPE_RAW)), I32Store8(m8(0)),
        LocalGet(v.caps), LocalGet(v.n), I32Store(m32(abi::HEADER_SIZE)),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(v.li), LocalGet(v.len), F64ConvertI32U, F64Gt,
        If(BlockType::Empty),
    );
    global_or_sticky(&mut f);
    wasm!(f; If(BlockType::Empty));
    set_last_index(&mut f, v, |f| wasm!(f; I64Const(0)), strings, helpers);
    wasm!(f;
        End,
        I64Const(NULL_BITS), Return,
        End,
        LocalGet(v.li), I32TruncF64U, LocalSet(v.at),
        LocalGet(v.prog), LocalGet(v.sb), LocalGet(v.at), LocalGet(v.caps), Call(helpers.rx_match()),
        LocalSet(v.k),
    );
    bail_if_pending(&mut f);
    wasm!(f;
        LocalGet(v.k), BrIf(1),
        LocalGet(v.bits), I32Const(FLAG_Y), I32And,
        If(BlockType::Empty),
    );
    set_last_index(&mut f, v, |f| wasm!(f; I64Const(0)), strings, helpers);
    wasm!(f;
        I64Const(NULL_BITS), Return,
        End,
        // AdvanceStringIndex(S, lastIndex, fullUnicode).
        LocalGet(v.at), I32Const(1), I32Add, LocalSet(v.k),
        LocalGet(v.bits), I32Const(FLAG_U | FLAG_V), I32And, I32Const(0), I32Ne,
        LocalGet(v.w), I32And,
        If(BlockType::Empty),
    );
    emit_surrogate_pair_at(&mut f, v.sb, v.at, v.len);
    wasm!(f;
        If(BlockType::Empty), LocalGet(v.at), I32Const(2), I32Add, LocalSet(v.k), End,
        End,
        LocalGet(v.k), F64ConvertI32U, LocalSet(v.li),
        Br(0),
        End, End,
    );
    // Matched: `g` / `y` set lastIndex = e.
    global_or_sticky(&mut f);
    wasm!(f; If(BlockType::Empty));
    set_last_index(
        &mut f,
        v,
        |f| {
            wasm!(f;
                LocalGet(v.caps), I32Load(m32(RAW_DATA.cast_unsigned() + 4)), F64ConvertI32U,
                I64ReinterpretF64,
            );
        },
        strings,
        helpers,
    );
    wasm!(f;
        End,
        LocalGet(v.prog), I32Load(m32(PROG_NCAP)), LocalTee(v.n), Call(helpers.new_array()),
        LocalSet(v.arr),
    );
    bail_if_pending(&mut f);
    // Element `i`: the capture's substring, `undefined` when unset.
    wasm!(f;
        I32Const(0), LocalSet(v.i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(v.i), LocalGet(v.n), I32GeU, BrIf(1),
        LocalGet(v.caps), LocalGet(v.i), I32Const(3), I32Shl, I32Add, LocalTee(v.k),
        I32Load(m32(RAW_DATA.cast_unsigned())), LocalTee(v.at), I32Const(0), I32LtS,
        If(BlockType::Empty),
        I64Const(UNDEFINED_BITS), LocalSet(v.tmp),
        Else,
        LocalGet(v.k), I32Load(m32(RAW_DATA.cast_unsigned() + 4)), LocalGet(v.at), I32Sub,
        LocalSet(v.k),
    );
    emit_alloc_str(
        &mut f,
        helpers.alloc,
        |f| wasm!(f; LocalGet(v.k)),
        |f| wasm!(f; LocalGet(v.w)),
        v.dst,
        &OOM_RETURN_UNDEFINED,
    );
    wasm!(f;
        LocalGet(v.dst), I32Const(abi::STR_DATA_OFFSET.cast_signed()), I32Add,
        LocalGet(v.sb), I32Const(abi::STR_DATA_OFFSET.cast_signed()), I32Add,
        LocalGet(v.at), LocalGet(v.w), I32Shl, I32Add,
        LocalGet(v.k), LocalGet(v.w), I32Shl,
        MemoryCopy { src_mem: 0, dst_mem: 0 },
    );
    emit_str_canonical(&mut f, v.w, v.dst, v.at, v.k);
    wasm!(f; LocalGet(v.dst));
    box_heap(&mut f);
    wasm!(f;
        LocalSet(v.tmp),
        End,
        LocalGet(v.arr), I32Load(m32(abi::ARRAY_ELEMS_OFFSET)),
        LocalGet(v.i), I32Const(3), I32Shl, I32Add, LocalGet(v.tmp),
        I64Store(m64(abi::ELEMS_DATA_OFFSET)),
        LocalGet(v.i), I32Const(1), I32Add, LocalSet(v.i),
        Br(0),
        End, End,
    );
    // `index`, `input`, `groups`, in the spec's creation order.
    let define = |f: &mut FnBuilder<'_>, key: &str, value: &dyn Fn(&mut FnBuilder<'_>)| {
        define_on(f, v.arr, key, value, strings, helpers);
    };
    define(&mut f, RESULT_KEYS[0], &|f| {
        wasm!(f;
            LocalGet(v.caps), I32Load(m32(RAW_DATA.cast_unsigned())), F64ConvertI32U,
            I64ReinterpretF64,
        );
    });
    define(&mut f, RESULT_KEYS[1], &|f| wasm!(f; LocalGet(v.s)));
    groups_property(&mut f, v, v.arr, v.grp, strings, helpers);
    wasm!(f; LocalGet(v.bits), I32Const(FLAG_D), I32And, If(BlockType::Empty));
    emit_indices(&mut f, v, strings, helpers);
    wasm!(f; End, LocalGet(v.arr));
    box_heap(&mut f);
    wasm!(f; End);
    finish_builder(f)
}

/// `CreateDataPropertyOrThrow(target, key, value)` on the array `target`
/// with the jsval `value` pushes; a throw returns `undefined`.
fn define_on(
    f: &mut FnBuilder<'_>,
    target: u32,
    key: &str,
    value: &dyn Fn(&mut FnBuilder<'_>),
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(f; LocalGet(target), I32Const(static_key(strings, key)));
    value(f);
    wasm!(f; I32Const(abi::ATTRS_DEFAULT.cast_signed()), Call(helpers.define));
    bail_if_pending(f);
}

/// The `groups` property of the array `target`: with named groups a fresh
/// null-prototype object (in `obj`) holding, per name, the element of
/// `target` of its participating group ([`emit_groups`]); else `undefined`.
fn groups_property(
    f: &mut FnBuilder<'_>,
    v: Exec,
    target: u32,
    obj: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(f;
        LocalGet(v.prog), I32Load(m32(PROG_NAMES)), LocalTee(v.i), If(BlockType::Empty),
    );
    emit_alloc_const(f, helpers, abi::OBJ_PREFIX_SIZE.cast_signed());
    wasm!(f;
        LocalTee(obj), I64Const(i64::from(TYPE_OBJECT)), I64Store(m64(0)),
        LocalGet(obj), I64Const(NULL_BITS), I64Store(m64(abi::OBJ_PROTO_OFFSET)),
        End,
    );
    define_on(
        f,
        target,
        RESULT_KEYS[2],
        &|f| {
            wasm!(f; LocalGet(obj));
            box_heap(f);
            wasm!(f; I64Const(UNDEFINED_BITS), LocalGet(v.i), Select);
        },
        strings,
        helpers,
    );
    wasm!(f; LocalGet(v.i), If(BlockType::Empty));
    emit_groups(f, v, target, obj, helpers);
    wasm!(f; End);
}

/// `indices` (§22.2.7.8 `MakeMatchIndicesIndexPairArray`, design/regexp.md
/// §5.11) on the result `v.arr`: an array of a `[start, end]` pair per
/// capture (`undefined` when unset) with its own `groups` (the pairs by
/// name, [`groups_property`]). A throw returns `undefined`.
fn emit_indices(f: &mut FnBuilder<'_>, v: Exec, strings: &StrOffsets, helpers: Helpers<'_>) {
    let elem = |f: &mut FnBuilder<'_>, array: u32, index: &dyn Fn(&mut FnBuilder<'_>)| {
        wasm!(f; LocalGet(array), I32Load(m32(abi::ARRAY_ELEMS_OFFSET)));
        index(f);
        wasm!(f; I32Const(3), I32Shl, I32Add);
    };
    let slot = |f: &mut FnBuilder<'_>, offset: u32| {
        wasm!(f;
            LocalGet(v.caps), LocalGet(v.i), I32Const(3), I32Shl, I32Add,
            I32Load(m32(RAW_DATA.cast_unsigned() + offset)),
        );
    };
    wasm!(f;
        LocalGet(v.prog), I32Load(m32(PROG_NCAP)), LocalTee(v.n), Call(helpers.new_array()),
        LocalSet(v.ind),
    );
    bail_if_pending(f);
    wasm!(f;
        I32Const(0), LocalSet(v.i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(v.i), LocalGet(v.n), I32GeU, BrIf(1),
        I64Const(UNDEFINED_BITS), LocalSet(v.tmp),
    );
    slot(f, 0);
    wasm!(f;
        I32Const(0), I32GeS, If(BlockType::Empty),
        I32Const(2), Call(helpers.new_array()), LocalSet(v.k),
    );
    bail_if_pending(f);
    for (index, offset) in [(0, 0), (1, 4)] {
        elem(f, v.k, &|f| wasm!(f; I32Const(index)));
        slot(f, offset);
        wasm!(f; F64ConvertI32U, I64ReinterpretF64, I64Store(m64(abi::ELEMS_DATA_OFFSET)));
    }
    wasm!(f; LocalGet(v.k));
    box_heap(f);
    wasm!(f; LocalSet(v.tmp), End);
    elem(f, v.ind, &|f| wasm!(f; LocalGet(v.i)));
    wasm!(f;
        LocalGet(v.tmp), I64Store(m64(abi::ELEMS_DATA_OFFSET)),
        LocalGet(v.i), I32Const(1), I32Add, LocalSet(v.i),
        Br(0),
        End, End,
    );
    groups_property(f, v, v.ind, v.igrp, strings, helpers);
    define_on(
        f,
        v.arr,
        RESULT_KEYS[3],
        &|f| {
            wasm!(f; LocalGet(v.ind));
            box_heap(f);
        },
        strings,
        helpers,
    );
}

/// The properties of the `groups` object `obj` (§22.2.7.2 step 33, §22.2.7.8,
/// design/regexp.md §5.4) from the name table at offset `v.i` of the
/// program: per distinct name in first-appearance order, the name (its
/// units interned) = the element of the array `source` at the first
/// participating group of the name, `undefined` when none participates. A
/// throw returns `undefined`.
fn emit_groups(f: &mut FnBuilder<'_>, v: Exec, source: u32, obj: u32, helpers: Helpers<'_>) {
    // `i` the entry, `n` the entries left, `len` its units, `w` its groups,
    // `at` / `k` / `dst` scratch.
    wasm!(f;
        LocalGet(v.prog), LocalGet(v.i), I32Add, I32Load(m32(0)), LocalSet(v.n),
        LocalGet(v.i), I32Const(4), I32Add, LocalSet(v.i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(v.n), I32Eqz, BrIf(1),
        LocalGet(v.prog), LocalGet(v.i), I32Add, LocalTee(v.k), I32Load(m32(0)), LocalSet(v.len),
        LocalGet(v.k), I32Load(m32(4)), LocalSet(v.w),
    );
    emit_alloc_str(
        f,
        helpers.alloc,
        |f| wasm!(f; LocalGet(v.len)),
        |f| wasm!(f; I32Const(1)),
        v.key,
        &OOM_RETURN_UNDEFINED,
    );
    wasm!(f;
        LocalGet(v.key), I32Const(abi::STR_DATA_OFFSET.cast_signed()), I32Add,
        LocalGet(v.prog), LocalGet(v.i), I32Add, I32Const(8), I32Add,
        LocalGet(v.w), I32Const(2), I32Shl, I32Add,
        LocalGet(v.len), I32Const(1), I32Shl,
        MemoryCopy { src_mem: 0, dst_mem: 0 },
    );
    emit_str_narrow(f, v.key, v.k, v.at);
    wasm!(f; LocalGet(v.key), Call(helpers.intern), LocalSet(v.k));
    bail_if_pending(f);
    // The value: the element of the first group of the list whose start
    // slot is set.
    wasm!(f;
        I64Const(UNDEFINED_BITS), LocalSet(v.tmp),
        I32Const(0), LocalSet(v.at),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(v.at), LocalGet(v.w), I32GeU, BrIf(1),
        LocalGet(v.prog), LocalGet(v.i), I32Add, LocalGet(v.at), I32Const(2), I32Shl, I32Add,
        I32Load(m32(8)), LocalSet(v.dst),
        LocalGet(v.caps), LocalGet(v.dst), I32Const(3), I32Shl, I32Add,
        I32Load(m32(RAW_DATA.cast_unsigned())), I32Const(0), I32GeS,
        If(BlockType::Empty),
        LocalGet(source), I32Load(m32(abi::ARRAY_ELEMS_OFFSET)),
        LocalGet(v.dst), I32Const(3), I32Shl, I32Add, I64Load(m64(abi::ELEMS_DATA_OFFSET)),
        LocalSet(v.tmp),
        Br(2),
        End,
        LocalGet(v.at), I32Const(1), I32Add, LocalSet(v.at),
        Br(0),
        End, End,
        LocalGet(obj), LocalGet(v.k), LocalGet(v.tmp),
        I32Const(abi::ATTRS_DEFAULT.cast_signed()), Call(helpers.define),
    );
    bail_if_pending(f);
    wasm!(f;
        LocalGet(v.i), I32Const(8), I32Add, LocalGet(v.w), I32Const(2), I32Shl, I32Add,
        LocalGet(v.len), I32Const(1), I32Shl, I32Const(3), I32Add, I32Const(-4), I32And, I32Add,
        LocalSet(v.i),
        LocalGet(v.n), I32Const(1), I32Sub, LocalSet(v.n),
        Br(0),
        End, End,
    );
}

/// `__rx_exec_generic(r, s) -> object | null` (`RegExpExec`, §22.2.7.1,
/// design §6.3) of the object `r` on the string jsval `s`: `exec = Get(R,
/// "exec")` (always performed: it is observable); the intact
/// `%RegExp.prototype.exec%` on a `RegExp` runs `__rx_exec` directly; any
/// other callable is called with `this = R` and its result must be an
/// object or `null`; otherwise `R` must be a `RegExp`.
pub(in crate::emit) fn emit_rx_exec_generic(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_JS], &[ROOT_JS, ROOT_JS, ROOT_JS]);
    let (r, s, exec, result, spread) = (0, 1, 2, 3, 4);
    let builtin = realm::method_bits(Builtin::RegExp(RegExpOp::Exec), helpers);
    wasm!(f;
        LocalGet(r), I32Const(static_key(strings, "exec")), Call(helpers.get), LocalSet(exec),
    );
    bail_if_pending(&mut f);
    wasm!(f; LocalGet(exec), I64Const(builtin), I64Eq);
    is_regexp(&mut f, r);
    wasm!(f;
        I32And,
        If(BlockType::Empty),
        LocalGet(r), LocalGet(s), Call(helpers.rx_exec()), Return,
        End,
    );
    emit_is_function(&mut f, exec, helpers);
    wasm!(f; If(BlockType::Empty));
    call_spilling(
        &mut f,
        helpers.max_args,
        spread,
        exec,
        Some(r),
        &[CallArg::Val(s)],
        helpers,
    );
    wasm!(f; LocalSet(result));
    bail_if_pending(&mut f);
    emit_is_object(&mut f, result);
    wasm!(f;
        LocalGet(result), I64Const(NULL_BITS), I64Eq, I32Or,
        If(BlockType::Empty), LocalGet(result), Return, End,
    );
    throw_keyed(&mut f, r, "", PROP_THROW_RX_EXEC_RESULT, strings, helpers);
    wasm!(f; End);
    is_regexp(&mut f, r);
    wasm!(f; I32Eqz, If(BlockType::Empty));
    throw_keyed(&mut f, r, "exec", PROP_THROW_RX_METHOD, strings, helpers);
    wasm!(f; End, LocalGet(r), LocalGet(s), Call(helpers.rx_exec()), End);
    finish_builder(f)
}

/// The locals of [`emit_rx_escape`].
#[derive(Clone, Copy)]
struct Escape {
    s: u32,
    len: u32,
    w: u32,
    i: u32,
    c: u32,
    n: u32,
    class: u32,
    escaped: u32,
    dst: u32,
}

/// One pass of `EscapeRegExpPattern` over `e.s`: `count` adds each output
/// run's length to `e.n`; otherwise each unit is stored at `e.n` (then
/// advanced) into `e.dst`, of the source's width. Outside a class an
/// unescaped `/` becomes `\/`; a line terminator becomes `\n` `\r`
/// `\u2028` `\u2029` (after a `\`, only the letter part).
fn escape_pass(f: &mut FnBuilder<'_>, e: Escape, count: bool) {
    let put = |f: &mut FnBuilder<'_>, units: &[u8]| {
        if count {
            let n = i32::try_from(units.len()).unwrap_or(0);
            wasm!(f; LocalGet(e.n), I32Const(n), I32Add, LocalSet(e.n));
            return;
        }
        for unit in units {
            emit_store_unit(f, e.dst, e.n, e.w, |f| wasm!(f; I32Const(i32::from(*unit))));
            wasm!(f; LocalGet(e.n), I32Const(1), I32Add, LocalSet(e.n));
        }
    };
    let put_c = |f: &mut FnBuilder<'_>| {
        if count {
            wasm!(f; LocalGet(e.n), I32Const(1), I32Add, LocalSet(e.n));
        } else {
            emit_store_unit(f, e.dst, e.n, e.w, |f| wasm!(f; LocalGet(e.c)));
            wasm!(f; LocalGet(e.n), I32Const(1), I32Add, LocalSet(e.n));
        }
    };
    // A line terminator in `c`: its escape letters (after `prefix`), else
    // `other`.
    let terminator = |f: &mut FnBuilder<'_>, prefix: &[u8], other: &dyn Fn(&mut FnBuilder<'_>)| {
        let arms: [(i32, &[u8]); 4] = [
            (0x0A, b"n"),
            (0x0D, b"r"),
            (0x2028, b"u2028"),
            (0x2029, b"u2029"),
        ];
        for (unit, letters) in arms {
            wasm!(f; LocalGet(e.c), I32Const(unit), I32Eq, If(BlockType::Empty));
            let text: Vec<u8> = prefix.iter().chain(letters).copied().collect();
            put(f, &text);
            wasm!(f; Else);
        }
        other(f);
        for _ in arms {
            wasm!(f; End);
        }
    };
    wasm!(f;
        I32Const(0), LocalSet(e.i),
        I32Const(0), LocalSet(e.n),
        I32Const(0), LocalSet(e.class),
        I32Const(0), LocalSet(e.escaped),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(e.i), LocalGet(e.len), I32GeU, BrIf(1),
    );
    emit_str_unit(f, e.s, e.i, e.w);
    wasm!(f;
        LocalSet(e.c),
        LocalGet(e.escaped),
        If(BlockType::Empty),
        I32Const(0), LocalSet(e.escaped),
    );
    terminator(f, b"", &put_c);
    wasm!(f;
        Else,
        LocalGet(e.c), I32Const(i32::from(b'\\')), I32Eq,
        If(BlockType::Empty),
        I32Const(1), LocalSet(e.escaped),
    );
    put_c(f);
    wasm!(f;
        Else,
        LocalGet(e.c), I32Const(i32::from(b'/')), I32Eq, LocalGet(e.class), I32Eqz, I32And,
        If(BlockType::Empty),
    );
    put(f, b"\\/");
    wasm!(f;
        Else,
        LocalGet(e.c), I32Const(i32::from(b'[')), I32Eq,
        If(BlockType::Empty), I32Const(1), LocalSet(e.class), End,
        LocalGet(e.c), I32Const(i32::from(b']')), I32Eq,
        If(BlockType::Empty), I32Const(0), LocalSet(e.class), End,
    );
    terminator(f, b"\\", &put_c);
    wasm!(f;
        End, End, End,
        LocalGet(e.i), I32Const(1), I32Add, LocalSet(e.i),
        Br(0),
        End, End,
    );
}

/// `__rx_escape(src) -> string` (`EscapeRegExpPattern`, §22.2.6.13.1): the
/// empty pattern is `(?:)`; otherwise [`escape_pass`] counts, then writes a
/// fresh string of the source's width (narrowed to the canonical form). Out
/// of memory leaves the `RangeError` pending (the empty string returned).
pub(in crate::emit) fn emit_rx_escape(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE],
        &[
            RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32,
        ],
    );
    let e = Escape {
        s: 0,
        len: 1,
        w: 2,
        i: 3,
        c: 4,
        n: 5,
        class: 6,
        escaped: 7,
        dst: 8,
    };
    let total = 9;
    wasm!(f;
        LocalGet(e.s), I32Load(m32(abi::STR_LEN_OFFSET)), LocalTee(e.len), I32Eqz,
        If(BlockType::Empty), I32Const(static_key(strings, EMPTY_SOURCE)), Return, End,
    );
    emit_str_two_byte(&mut f, e.s);
    wasm!(f; LocalSet(e.w));
    escape_pass(&mut f, e, true);
    wasm!(f; LocalGet(e.n), LocalSet(total));
    emit_alloc_str(
        &mut f,
        helpers.alloc,
        |f| wasm!(f; LocalGet(total)),
        |f| wasm!(f; LocalGet(e.w)),
        e.dst,
        &OOM_RETURN_EMPTY_STR,
    );
    escape_pass(&mut f, e, false);
    emit_str_canonical(&mut f, e.w, e.dst, e.i, e.n);
    wasm!(f; LocalGet(e.dst), End);
    finish_builder(f)
}

/// The locals of [`emit_escape`].
#[derive(Clone, Copy)]
struct Encode {
    /// The rooted base of the input string.
    s: u32,
    len: u32,
    /// The input's width (`1` two-byte).
    w: u32,
    i: u32,
    c: u32,
    /// The output length (counting) or write position.
    n: u32,
    /// The unit's [`encode_kind`].
    k: u32,
    /// The rooted base of the output string.
    dst: u32,
}

/// [`encode_kind`]: copied unchanged.
const ENC_COPY: i32 = 0;
/// [`encode_kind`]: a backslash, then the unit.
const ENC_BACKSLASH: i32 = 1;
/// [`encode_kind`]: a `ControlEscape` (`\t \n \v \f \r`).
const ENC_CONTROL: i32 = 2;
/// [`encode_kind`]: `\xHH` (unit `<= 0xFF`) or `\uHHHH`.
const ENC_HEX: i32 = 3;
/// [`encode_kind`]: a surrogate pair, both units copied.
const ENC_PAIR: i32 = 4;

/// `SyntaxCharacter` and `/`: escaped with a backslash.
const ENC_SYNTAX: &[u8] = b"^$\\.*+?()[]{}|/";
/// The other punctuators and U+0020 SPACE: escaped as `\xHH`.
const ENC_PUNCT: &[u8] = b",-=<>#&!%:;@~'`\" ";
/// The `WhiteSpace` / `LineTerminator` code points above `0x7F` (`Zs`,
/// U+FEFF, U+2028, U+2029) as inclusive ranges: escaped as `\xHH` /
/// `\uHHHH`.
const ENC_SPACES: [(i32, i32); 8] = [
    (0xA0, 0xA0),
    (0x1680, 0x1680),
    (0x2000, 0x200A),
    (0x2028, 0x2029),
    (0x202F, 0x202F),
    (0x205F, 0x205F),
    (0x3000, 0x3000),
    (0xFEFF, 0xFEFF),
];

/// The `(low, high)` 64-bit halves of the ASCII bit set of `chars`.
fn ascii_set(chars: &[u8]) -> (i64, i64) {
    let (mut lo, mut hi) = (0_u64, 0_u64);
    for &c in chars {
        if c < 64 {
            lo |= 1 << c;
        } else {
            hi |= 1 << (c & 63);
        }
    }
    (lo.cast_signed(), hi.cast_signed())
}

/// Push `1` when the unit in i32 `c` is an ASCII member of `chars`.
fn in_ascii_set(f: &mut FnBuilder<'_>, c: u32, chars: &[u8]) {
    let (lo, hi) = ascii_set(chars);
    wasm!(f;
        I64Const(lo), I64Const(hi), LocalGet(c), I32Const(64), I32LtU, Select,
        LocalGet(c), I64ExtendI32U, I64ShrU, I32WrapI64, I32Const(1), I32And,
        LocalGet(c), I32Const(0x80), I32LtU, I32And,
    );
}

/// Set i32 `e.k` to the `EncodeForRegExpEscape` kind (§22.2.5.1.1) of unit
/// `e.c` at `e.i`: a surrogate pair is copied and a lone surrogate is
/// `\uHHHH`; a leading ASCII letter or decimal digit is `\xHH`; then
/// [`ENC_SYNTAX`], the `ControlEscape` units `9..=13`, [`ENC_PUNCT`] and
/// [`ENC_SPACES`]; anything else is copied.
fn encode_kind(f: &mut FnBuilder<'_>, e: Encode) {
    wasm!(f;
        LocalGet(e.c), I32Const(0xF800), I32And, I32Const(0xD800), I32Eq,
        If(BlockType::Empty),
        I32Const(ENC_HEX), LocalSet(e.k),
        LocalGet(e.c), I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq,
        If(BlockType::Empty),
    );
    emit_surrogate_pair_at(f, e.s, e.i, e.len);
    wasm!(f;
        If(BlockType::Empty), I32Const(ENC_PAIR), LocalSet(e.k), End,
        End,
        Else,
        LocalGet(e.i), I32Eqz,
        LocalGet(e.c), I32Const(0x20), I32Or, I32Const(i32::from(b'a')), I32Sub,
        I32Const(26), I32LtU,
        LocalGet(e.c), I32Const(i32::from(b'0')), I32Sub, I32Const(10), I32LtU, I32Or,
        I32And,
        If(BlockType::Empty),
        I32Const(ENC_HEX), LocalSet(e.k),
        Else,
    );
    in_ascii_set(f, e.c, ENC_SYNTAX);
    wasm!(f;
        If(BlockType::Empty),
        I32Const(ENC_BACKSLASH), LocalSet(e.k),
        Else,
        LocalGet(e.c), I32Const(9), I32Sub, I32Const(5), I32LtU,
        If(BlockType::Empty),
        I32Const(ENC_CONTROL), LocalSet(e.k),
        Else,
        I32Const(ENC_HEX), I32Const(ENC_COPY),
    );
    in_ascii_set(f, e.c, ENC_PUNCT);
    for (lo, hi) in ENC_SPACES {
        wasm!(f; LocalGet(e.c), I32Const(lo), I32Sub, I32Const(hi - lo + 1), I32LtU, I32Or);
    }
    wasm!(f;
        Select, LocalSet(e.k),
        End, End, End, End,
    );
}

/// One pass of `RegExp.escape` over `e.s`: `count` adds each output run's
/// length to `e.n`; otherwise each unit is stored at `e.n` (then advanced)
/// into `e.dst`, of the input's width. Hex digits are lowercase.
fn encode_pass(f: &mut FnBuilder<'_>, e: Encode, count: bool) {
    let put = |f: &mut FnBuilder<'_>, unit: &dyn Fn(&mut FnBuilder<'_>)| {
        if !count {
            emit_store_unit(f, e.dst, e.n, e.w, unit);
        }
        wasm!(f; LocalGet(e.n), I32Const(1), I32Add, LocalSet(e.n));
    };
    let lit = |f: &mut FnBuilder<'_>, byte: u8| put(f, &|f| wasm!(f; I32Const(i32::from(byte))));
    let nibble = |f: &mut FnBuilder<'_>, shift: i32| {
        put(f, &|f| {
            wasm!(f;
                LocalGet(e.c), I32Const(shift), I32ShrU, I32Const(15), I32And,
                I32Const(i32::from(b'0')), I32Const(i32::from(b'a') - 10),
                LocalGet(e.c), I32Const(shift), I32ShrU, I32Const(15), I32And,
                I32Const(10), I32LtU, Select, I32Add,
            );
        });
    };
    wasm!(f;
        I32Const(0), LocalSet(e.i),
        I32Const(0), LocalSet(e.n),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(e.i), LocalGet(e.len), I32GeU, BrIf(1),
    );
    emit_str_unit(f, e.s, e.i, e.w);
    wasm!(f; LocalSet(e.c));
    encode_kind(f, e);
    wasm!(f;
        LocalGet(e.k), I32Const(ENC_COPY), I32Eq,
        LocalGet(e.k), I32Const(ENC_PAIR), I32Eq, I32Or,
        If(BlockType::Empty),
    );
    put(f, &|f| wasm!(f; LocalGet(e.c)));
    wasm!(f;
        LocalGet(e.k), I32Const(ENC_PAIR), I32Eq,
        If(BlockType::Empty),
        LocalGet(e.i), I32Const(1), I32Add, LocalSet(e.i),
    );
    emit_str_unit(f, e.s, e.i, e.w);
    wasm!(f; LocalSet(e.c));
    put(f, &|f| wasm!(f; LocalGet(e.c)));
    wasm!(f; End, Else);
    lit(f, b'\\');
    wasm!(f; LocalGet(e.k), I32Const(ENC_BACKSLASH), I32Eq, If(BlockType::Empty));
    put(f, &|f| wasm!(f; LocalGet(e.c)));
    wasm!(f; Else, LocalGet(e.k), I32Const(ENC_CONTROL), I32Eq, If(BlockType::Empty));
    let controls = [(9, b't'), (10, b'n'), (11, b'v'), (12, b'f')];
    for (unit, letter) in controls {
        wasm!(f; LocalGet(e.c), I32Const(unit), I32Eq, If(BlockType::Empty));
        lit(f, letter);
        wasm!(f; Else);
    }
    lit(f, b'r');
    for _ in controls {
        wasm!(f; End);
    }
    wasm!(f; Else, LocalGet(e.c), I32Const(0xFF), I32LeU, If(BlockType::Empty));
    lit(f, b'x');
    wasm!(f; Else);
    lit(f, b'u');
    nibble(f, 12);
    nibble(f, 8);
    wasm!(f; End);
    nibble(f, 4);
    nibble(f, 0);
    wasm!(f;
        End, End, End,
        LocalGet(e.i), I32Const(1), I32Add, LocalSet(e.i),
        Br(0),
        End, End,
    );
}

/// `RegExp.escape(S)` (§22.2.5.1): a non-string throws a `TypeError`;
/// otherwise [`encode_pass`] counts, then writes a fresh string of the
/// input's width (narrowed to the canonical form). Out of memory returns
/// `undefined` with the `RangeError` pending.
fn emit_escape(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let arg = frame.i64(0);
    let e = Encode {
        s: frame.base(0),
        len: frame.w32(0),
        w: frame.w32(1),
        i: frame.w32(2),
        c: frame.w32(3),
        n: frame.w32(4),
        k: frame.w32(5),
        dst: frame.base(1),
    };
    let total = frame.w32(6);
    frame.arg(function, 0);
    wasm!(function; LocalSet(arg));
    emit_is_string(function, arg);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_type_error(function, frame, ESCAPE_NOT_STRING, strings, helpers);
    wasm!(function;
        End,
        LocalGet(arg), I32WrapI64, LocalTee(e.s),
        I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(e.len),
    );
    emit_str_two_byte(function, e.s);
    wasm!(function; LocalSet(e.w));
    encode_pass(function, e, true);
    wasm!(function; LocalGet(e.n), LocalSet(total));
    emit_alloc_str(
        function,
        helpers.alloc,
        |f| wasm!(f; LocalGet(total)),
        |f| wasm!(f; LocalGet(e.w)),
        e.dst,
        &OOM_RETURN_UNDEFINED,
    );
    encode_pass(function, e, false);
    emit_str_canonical(function, e.w, e.dst, e.i, e.n);
    wasm!(function; LocalGet(e.dst));
    box_heap(function);
}

/// Emit the body of the `RegExp` builtin `op`.
pub(super) fn emit(
    op: RegExpOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    match op {
        RegExpOp::Ctor => emit_ctor(function, frame, strings, helpers),
        RegExpOp::Species => wasm!(function; GlobalGet(THIS_GLOBAL)),
        RegExpOp::Exec => emit_exec(function, frame, strings, helpers),
        RegExpOp::Test => emit_test(function, frame, strings, helpers),
        RegExpOp::ToString => emit_to_string(function, frame, strings, helpers),
        RegExpOp::Flags => emit_flags(function, frame, strings, helpers),
        RegExpOp::Source | RegExpOp::Flag(_) => emit_getter(op, function, frame, strings, helpers),
        RegExpOp::Escape => emit_escape(function, frame, strings, helpers),
        RegExpOp::Match
        | RegExpOp::MatchAll
        | RegExpOp::Search
        | RegExpOp::IteratorNext
        | RegExpOp::Replace
        | RegExpOp::Split => {
            super::regexp_symbols::emit(op, function, frame, strings, helpers);
        }
    }
}

/// `%RegExp%` (`RegExp(pattern, flags)`, §22.2.4.1, design §6.2):
/// `IsRegExp(pattern)` (`@@match`, else `[[RegExpMatcher]]`); a call whose
/// pattern is a regexp with `flags` `undefined` returns the pattern when its
/// `constructor` is `%RegExp%`. A `RegExp` pattern gives its
/// `[[OriginalSource]]` (and `[[OriginalFlags]]` for `undefined` flags), a
/// regexp-like one its `source` (and `flags`). Then `RegExpAlloc(newTarget)`
/// (`GetPrototypeFromConstructor`) and `RegExpInitialize`.
#[allow(clippy::too_many_lines)] // one straight-line algorithm
fn emit_ctor(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (pattern, flags, nt, m) = (frame.y64(0), frame.y64(1), frame.y64(2), frame.y64(3));
    let (p, fl) = (frame.y64(4), frame.y64(5));
    let (proto, o) = (frame.i64(0), frame.i64(1));
    let (is_rx, constructing) = (frame.w32(0), frame.w32(1));
    let ctor = intrinsic_bits(Intrinsic::RegExp, helpers);
    let realm_proto = intrinsic_bits(Intrinsic::RegExpPrototype, helpers);
    // `new.target` and the arguments are read before any user code runs.
    wasm!(function; GlobalGet(NEW_TARGET_GLOBAL), LocalSet(nt));
    emit_is_construct_call(function, frame.argc());
    wasm!(function; LocalSet(constructing));
    frame.arg(function, 0);
    wasm!(function; LocalSet(pattern));
    frame.arg(function, 1);
    wasm!(function; LocalSet(flags), I32Const(0), LocalSet(is_rx));
    // patternIsRegExp = IsRegExp(pattern).
    emit_is_object(function, pattern);
    wasm!(function; If(BlockType::Empty));
    emit_is_regexp(function, frame, pattern, m, strings, helpers);
    wasm!(function;
        LocalSet(is_rx),
        End,
        // A call: newTarget is %RegExp%; `RegExp(re)` may return `re` itself.
        LocalGet(constructing), I32Eqz,
        If(BlockType::Empty),
        I64Const(ctor), LocalSet(nt),
        LocalGet(is_rx), LocalGet(flags), I64Const(UNDEFINED_BITS), I64Eq, I32And,
        If(BlockType::Empty),
        LocalGet(pattern), I32Const(static_key(strings, "constructor")), Call(helpers.get),
        LocalSet(m),
    );
    return_if_pending(function);
    wasm!(function;
        LocalGet(m), I64Const(ctor), I64Eq,
        If(BlockType::Empty), LocalGet(pattern), Return, End,
        End,
        End,
    );
    // P and F.
    is_regexp(function, pattern);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(pattern), I32WrapI64, I64Load(m64(abi::REGEXP_SOURCE_OFFSET)), LocalSet(p),
        LocalGet(flags), LocalSet(fl),
        LocalGet(flags), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Empty),
        LocalGet(pattern), I32WrapI64, I64Load(m64(abi::REGEXP_FLAGS_OFFSET)), LocalSet(fl),
        End,
        Else,
        LocalGet(is_rx),
        If(BlockType::Empty),
        LocalGet(pattern), I32Const(static_key(strings, "source")), Call(helpers.get), LocalSet(p),
    );
    return_if_pending(function);
    wasm!(function;
        LocalGet(flags), LocalSet(fl),
        LocalGet(flags), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Empty),
        LocalGet(pattern), I32Const(static_key(strings, "flags")), Call(helpers.get), LocalSet(fl),
    );
    return_if_pending(function);
    wasm!(function;
        End,
        Else,
        LocalGet(pattern), LocalSet(p),
        LocalGet(flags), LocalSet(fl),
        End,
        End,
        // RegExpAlloc(newTarget): GetPrototypeFromConstructor.
        LocalGet(nt), I32Const(static_key(strings, "prototype")), Call(helpers.get),
        LocalSet(proto),
    );
    return_if_pending(function);
    emit_is_object(function, proto);
    wasm!(function;
        I32Eqz, If(BlockType::Empty), I64Const(realm_proto), LocalSet(proto), End,
        LocalGet(proto), Call(helpers.rx_alloc()), LocalSet(o),
    );
    return_if_pending(function);
    emit_clone(function, frame, [pattern, p, fl, o], helpers);
    wasm!(function; LocalGet(o), LocalGet(p), LocalGet(fl), Call(helpers.rx_init()));
}

/// The clone path of [`emit_ctor`] (design/regexp.md §5.1, §6.5): a
/// `RegExp` pattern (its `[[OriginalSource]]` in i64 `p`) with a flags
/// string in i64 `fl` whose `d i m s u v` bits equal the pattern's reuses
/// its program: only `g` / `y` differ, which `RegExpBuiltinExec` reads, and
/// `ToString` of the two strings is the identity, so `RegExpInitialize`
/// skips the recompile, which is unobservable. The new `RegExp` in i64 `o`
/// is returned.
fn emit_clone(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    [pattern, p, fl, o]: [u32; 4],
    helpers: Helpers<'_>,
) {
    let (prog, src, flags, base) = (frame.w32(2), frame.w32(3), frame.w32(4), frame.w32(5));
    let mask = 0xFF & !(FLAG_G | FLAG_Y);
    is_regexp(function, pattern);
    emit_is_string(function, fl);
    wasm!(function;
        I32And,
        If(BlockType::Empty),
        LocalGet(pattern), I32WrapI64, LocalTee(base),
        I32Load(m32(abi::REGEXP_PROGRAM_OFFSET)), LocalSet(prog),
        LocalGet(fl), I32WrapI64, LocalTee(flags), Call(helpers.rx_flags()), LocalTee(src),
        I32Const(-1), I32Ne,
        LocalGet(src), LocalGet(base), I32Load(m32(abi::REGEXP_BITS_OFFSET)), I32Xor,
        I32Const(mask), I32And, I32Eqz, I32And,
        LocalGet(prog), I32Const(0), I32Ne, I32And,
        If(BlockType::Empty),
        LocalGet(p), I32WrapI64, LocalSet(src),
        LocalGet(o), I32WrapI64, LocalSet(base),
    );
    store_slots(function, base, [src, flags, prog], helpers);
    wasm!(function; LocalGet(o), Return, End, End);
}

/// `RegExp.prototype.exec(string)` (§22.2.6.2): `RequireInternalSlot(R,
/// [[RegExpMatcher]])`, `S = ToString(string)`, `RegExpBuiltinExec`.
fn emit_exec(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (this, arg) = (frame.i64(0), frame.i64(1));
    let s = frame.base(0);
    frame.arg(function, 0);
    wasm!(function; LocalSet(arg), GlobalGet(THIS_GLOBAL), LocalSet(this));
    is_regexp(function, this);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_keyed(
        function,
        this,
        "exec",
        PROP_THROW_RX_METHOD,
        strings,
        helpers,
    );
    wasm!(function; End, LocalGet(arg), Call(helpers.to_str()), LocalSet(s));
    return_if_pending(function);
    wasm!(function; LocalGet(this), LocalGet(s));
    box_heap(function);
    wasm!(function; Call(helpers.rx_exec()));
}

/// `RegExp.prototype.test(S)` (§22.2.6.16): `R` must be an object; `string =
/// ToString(S)`; `RegExpExec(R, string) !== null`.
fn emit_test(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (this, arg) = (frame.i64(0), frame.i64(1));
    let s = frame.base(0);
    frame.arg(function, 0);
    wasm!(function; LocalSet(arg), GlobalGet(THIS_GLOBAL), LocalSet(this));
    emit_is_object(function, this);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_keyed(
        function,
        this,
        "test",
        PROP_THROW_RX_METHOD,
        strings,
        helpers,
    );
    wasm!(function; End, LocalGet(arg), Call(helpers.to_str()), LocalSet(s));
    return_if_pending(function);
    wasm!(function; LocalGet(this), LocalGet(s));
    box_heap(function);
    wasm!(function; Call(helpers.rx_exec_generic()), LocalSet(arg));
    return_if_pending(function);
    wasm!(function;
        I64Const(FALSE_BITS), I64Const(TRUE_BITS),
        LocalGet(arg), I64Const(NULL_BITS), I64Eq, Select,
    );
}

/// `RegExp.prototype.toString()` (§22.2.6.17): generic over any object,
/// `"/" + ToString(Get(R, "source")) + "/" + ToString(Get(R, "flags"))`.
fn emit_to_string(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (this, v) = (frame.i64(0), frame.i64(1));
    let (src, flags) = (frame.base(0), frame.base(1));
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(this));
    emit_is_object(function, this);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_keyed(
        function,
        this,
        "toString",
        PROP_THROW_RX_METHOD,
        strings,
        helpers,
    );
    wasm!(function; End);
    for (key, out) in [("source", src), ("flags", flags)] {
        wasm!(function;
            LocalGet(this), I32Const(static_key(strings, key)), Call(helpers.get), LocalSet(v),
        );
        return_if_pending(function);
        wasm!(function; LocalGet(v), Call(helpers.to_str()), LocalSet(out));
        return_if_pending(function);
    }
    let slash = static_key(strings, "/");
    wasm!(function;
        I32Const(slash), LocalGet(src), Call(helpers.concat),
        I32Const(slash), Call(helpers.concat),
        LocalGet(flags), Call(helpers.concat),
    );
    box_heap(function);
}

/// `get RegExp.prototype.flags` (§22.2.6.4): generic over any object; reads
/// `hasIndices`, `global`, `ignoreCase`, `multiline`, `dotAll`, `unicode`,
/// `unicodeSets`, `sticky` in that order and appends each truthy one's
/// letter (`dgimsuvy`).
fn emit_flags(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (this, v) = (frame.i64(0), frame.i64(1));
    let acc = frame.base(0);
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(this));
    emit_is_object(function, this);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    throw_keyed(
        function,
        this,
        "flags",
        PROP_THROW_RX_GETTER,
        strings,
        helpers,
    );
    wasm!(function; End, I32Const(static_key(strings, "")), LocalSet(acc));
    for ((_, key, _), letter) in RegExpOp::FLAGS.into_iter().zip(FLAG_LETTERS) {
        wasm!(function;
            LocalGet(this), I32Const(static_key(strings, key)), Call(helpers.get), LocalSet(v),
        );
        return_if_pending(function);
        emit_cond(
            &IrNode::Local(v),
            function,
            frame.scratch(),
            strings,
            helpers,
        );
        wasm!(function;
            If(BlockType::Empty),
            LocalGet(acc), I32Const(static_key(strings, letter)), Call(helpers.concat), LocalSet(acc),
            End,
        );
    }
    wasm!(function; LocalGet(acc));
    box_heap(function);
}

/// `get RegExp.prototype.source` (§22.2.6.13) and the flag getters
/// (`RegExpHasFlag`, §22.2.6.4.1): a `RegExp` gives
/// `EscapeRegExpPattern([[OriginalSource]])` / its flag bit;
/// `%RegExp.prototype%` itself `"(?:)"` / `undefined`; anything else throws.
fn emit_getter(
    op: RegExpOp,
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let this = frame.i64(0);
    let proto = intrinsic_bits(Intrinsic::RegExpPrototype, helpers);
    wasm!(function; GlobalGet(THIS_GLOBAL), LocalSet(this));
    is_regexp(function, this);
    wasm!(function; If(BlockType::Empty), LocalGet(this), I32WrapI64);
    if let RegExpOp::Flag(bit) = op {
        wasm!(function;
            I32Load(m32(abi::REGEXP_BITS_OFFSET)), I32Const(bit), I32And,
            If(BlockType::Result(ValType::I64)), I64Const(TRUE_BITS), Else, I64Const(FALSE_BITS), End,
        );
    } else {
        wasm!(function;
            I64Load(m64(abi::REGEXP_SOURCE_OFFSET)), I32WrapI64, Call(helpers.rx_escape()),
        );
        box_heap(function);
    }
    wasm!(function; Return, End, LocalGet(this), I64Const(proto), I64Eq, If(BlockType::Empty));
    if op == RegExpOp::Source {
        wasm!(function; I64Const(str_bits(strings, EMPTY_SOURCE)));
    } else {
        wasm!(function; I64Const(UNDEFINED_BITS));
    }
    wasm!(function; Return, End);
    throw_keyed(
        function,
        this,
        op.key(),
        PROP_THROW_RX_GETTER,
        strings,
        helpers,
    );
}
