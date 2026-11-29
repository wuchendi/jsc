//! `__rx_compile` (design/regexp.md §3.3): flags, the parse of [`parse`],
//! the compile of the node buffer into code and a class pool, and the
//! program block; and `__rx_flags` (design §4.3).
//!
//! The compiler walks the nodes with an explicit stack of 6-word frames
//! (`kind`, five operands), never wasm recursion: a frame says what to emit
//! when it is popped (the rest of a sequence, the next alternative, the end
//! of a group, lookaround or loop). Forward jumps are patched; the pending
//! `JMP`s of an alternation chain through their own operand words.
//!
//! A frame carries the direction it compiles in (design §5.5): a
//! lookbehind body is compiled backward, each of its sequences pushed as one
//! [`F_TERM`] frame per term so they pop right to left, a group's end
//! `SAVE` before its start, and its reading instructions marked with
//! [`OP_BACKWARD`]. A lookahead inside it compiles forward again.
//!
//! A frame also carries the `i` / `m` / `s` bits it compiles under
//! (design §5.10): a modifiers group emits `MOD` with its bits at entry and
//! `MOD` with the enclosing bits at exit, and its body's characters and
//! classes are canonicalized (and `.` compiled) for its own bits.

use wasm_encoder::{BlockType, Function, Instruction};

use super::super::unicode_data::CASE_UPPER;
use super::super::{
    FnBuilder, Helpers, LeafSet, RAW_I32, RAW_I64, ROOT_BASE, ROOT_JS, RX_FOLD_GLOBAL, StrOffsets,
    abi, declare_scratch, emit_str_two_byte, helper_builder, static_key,
};
use super::data::{FOLD_RECORD, fold_runs};
use super::parse::{
    self, B, C, FLAGS, LOOK_BEHIND, LOOK_NEGATIVE, MOD_I, MOD_M, MOD_REMOVE_SHIFT, MOD_S, N_ANY,
    N_BACKREF, N_BOL, N_CHAR, N_CLASS, N_EOL, N_GROUP, N_LOOK, N_NCGROUP, N_NWORDB, N_WORDB, NEXT,
    NODE_DATA, node, node_get, node_kind,
};
use super::validate::VALIDATE_PENDING;
use super::{
    Asm, BIT_IGNORE_CASE_UNICODE, BIT_UNICODE_MODE, COLON, COPY, ErrorLocals, FLAG_D, FLAG_G,
    FLAG_I, FLAG_M, FLAG_S, FLAG_U, FLAG_V, FLAG_Y, FLAGS_PREFIX, FLAGS_SUFFIX,
    NOT_SUPPORTED_PREFIX, OP_ANY, OP_ANY_ALL, OP_BACKREF, OP_BACKWARD, OP_BOL, OP_CHAR, OP_CLASS,
    OP_CLEAR, OP_EOL, OP_JMP, OP_LOOK, OP_LOOK_END, OP_MATCH, OP_MOD, OP_NCLASS, OP_NWORDB,
    OP_POS_SET, OP_PROGRESS, OP_REG_SET, OP_REPEAT, OP_REPEAT_LAZY, OP_SAVE, OP_SPLIT, OP_STAR,
    OP_STAR_LAZY, OP_WORDB, PROG_BITS, PROG_CLASSES, PROG_CODE, PROG_CODE_LEN, PROG_DATA,
    PROG_NAMES, PROG_NCAP, PROG_NREGS, PROG_STRINGS, PROGRAM_FLAGS, RAW_DATA, SLASH, SYNTAX_PREFIX,
    alloc_raw, m8, m32, m64, raise,
};
use crate::ir::ErrorKind;

/// An error of the pattern: `SyntaxError: Invalid regular expression: /…/…: <reason>`.
pub(super) const E_SYNTAX: i32 = 0;
/// A later-stage construct: `TypeError: <reason>`.
pub(super) const E_TYPE: i32 = 1;
/// Invalid flags: `SyntaxError: Invalid flags supplied to RegExp constructor '…'`.
const E_FLAGS: i32 = 2;

/// Frame: start the disjunction whose first alternative is `x1`.
const F_DISJ: i32 = 0;
/// Frame: alternative `x1` is compiled; `x2` its `SPLIT` operand, `x3` the
/// chain of pending `JMP`s.
const F_ALT_NEXT: i32 = 1;
/// Frame: compile the term `x1` and the ones after it.
const F_SEQ: i32 = 2;
/// Frame: emit `SAVE x1`.
const F_SAVE: i32 = 3;
/// Frame: emit `LOOK_END`, patch the `LOOK` operand at `x1`.
const F_LOOK_END: i32 = 4;
/// Frame: emit `PROGRESS x1 x2 x3 x4`, patch the `REPEAT` operand at `x5`.
const F_QUANT_END: i32 = 5;
/// Frame: compile the term `x1` alone (a backward sequence, right to left).
const F_TERM: i32 = 6;
/// Frame: emit `MOD` with the frame's own (the enclosing) bits.
const F_MOD_END: i32 = 7;
/// The shift of a frame's direction (`1` backward) in its kind word.
const FRAME_DIR_SHIFT: i32 = 8;
/// The shift of a frame's `i` / `m` / `s` bits ([`FLAG_I`] ..) in its kind
/// word.
const FRAME_MODE_SHIFT: i32 = 12;
/// The modifier bits ([`MOD_I`] ..) shifted by this are the flag bits.
const MOD_FLAG_SHIFT: i32 = 2;
const _: () = assert!(
    MOD_I << MOD_FLAG_SHIFT == FLAG_I
        && MOD_M << MOD_FLAG_SHIFT == FLAG_M
        && MOD_S << MOD_FLAG_SHIFT == FLAG_S
);
/// The flags a modifiers group may change.
const MODE_FLAGS: i32 = FLAG_I | FLAG_M | FLAG_S;
/// Bytes of a frame.
const FRAME_SIZE: i32 = 24;

/// Code words per node, at most: a general loop is `REG_SET` (3), `REPEAT`
/// (5), `CLEAR` (3), `POS_SET` (2), `PROGRESS` (5).
const WORDS_PER_NODE: i32 = 18;

/// Define [`Locals`]: the parameters, one local of the given class per
/// field in order, then the expression scratch and the error's jsvals.
macro_rules! locals {
    ($($name:ident: $class:ident),* $(,)?) => {
        /// The locals of `__rx_compile`.
        #[derive(Clone, Copy)]
        pub(super) struct Locals {
            pub(super) src: u32,
            pub(super) flags: u32,
            $(pub(super) $name: u32,)*
            msg: u32,
            stack: u32,
            scratch: u32,
        }

        impl Locals {
            fn declare(f: &mut FnBuilder<'_>) -> Self {
                let src = f.param(ROOT_BASE);
                let flags = f.param(ROOT_BASE);
                $(let $name = f.local($class);)*
                declare_scratch(f);
                let msg = f.local(ROOT_JS);
                let stack = f.local(ROOT_JS);
                Self { src, flags, $($name,)* msg, stack, scratch: msg - 24 }
            }
        }
    };
}

locals! {
    nb: ROOT_BASE, cb: ROOT_BASE, cs: ROOT_BASE, pl: ROOT_BASE, cl: ROOT_BASE,
    prog: ROOT_BASE, text: ROOT_BASE, nt: ROOT_BASE,
    num: RAW_I64, num2: RAW_I64, num3: RAW_I64, e64: RAW_I64, prev: RAW_I64,
    bits: RAW_I32, umode: RAW_I32, icase: RAW_I32, wext: RAW_I32, len: RAW_I32, w: RAW_I32,
    i: RAW_I32, c: RAW_I32, t: RAW_I32, x: RAW_I32, y: RAW_I32, z: RAW_I32, k: RAW_I32,
    n: RAW_I32, ncap: RAW_I32, gnum: RAW_I32, nmax: RAW_I32, raddr: RAW_I32, nn: RAW_I32,
    nr: RAW_I32, alt: RAW_I32, tail: RAW_I32, open: RAW_I32, qok: RAW_I32, lo: RAW_I32,
    hi: RAW_I32, esc: RAW_I32, cesc: RAW_I32, cneg: RAW_I32, cfirst: RAW_I32, pc: RAW_I32,
    csp: RAW_I32, plcap: RAW_I32, plused: RAW_I32, clcap: RAW_I32, m: RAW_I32, m0: RAW_I32,
    nregs: RAW_I32, fk: RAW_I32, f1: RAW_I32, f2: RAW_I32, f3: RAW_I32, qch: RAW_I32,
    qmin: RAW_I32, qmax: RAW_I32, qlazy: RAW_I32, cls: RAW_I32, j: RAW_I32, jend: RAW_I32,
    r: RAW_I32, rec: RAW_I32, start: RAW_I32, rlen: RAW_I32, stride: RAW_I32, delta: RAW_I32,
    cpv: RAW_I32, tbl: RAW_I32, nrun: RAW_I32, gap: RAW_I32, pb: RAW_I32, out: RAW_I32,
    blo: RAW_I32, bhi: RAW_I32, reason: RAW_I32, ekind: RAW_I32, dir: RAW_I32, opc: RAW_I32,
    nrec: RAW_I32, nfin: RAW_I32, nlen: RAW_I32, md: RAW_I32,
}

/// What every piece of `__rx_compile` needs: the locals, the error and
/// out-of-memory exits, the static strings and the helper indices.
#[derive(Clone, Copy)]
pub(super) struct Ctx<'a> {
    pub(super) l: Locals,
    pub(super) err: u32,
    pub(super) oom: u32,
    pub(super) strings: &'a StrOffsets,
    pub(super) helpers: Helpers<'a>,
}

/// `__rx_compile(src, flags) -> prog | 0`: see [`Helpers::rx_compile`].
pub(super) fn emit_compile(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = FnBuilder::new(leaves);
    let l = Locals::declare(&mut f);
    helpers.unwind.borrow_mut().reset();
    let mut a = Asm::new(f);
    wasm!(a; Block(BlockType::Empty));
    let err = a.label();
    wasm!(a; Block(BlockType::Empty));
    let oom = a.label();
    let cx = Ctx {
        l,
        err,
        oom,
        strings,
        helpers,
    };
    flags_phase(&mut a, &cx);
    parse::emit_parse(&mut a, &cx);
    compile_phase(&mut a, &cx);
    assemble(&mut a, &cx);
    wasm!(a; End, I32Const(0), Return, End);
    error_exit(&mut a, &cx);
    wasm!(a; End);
    a.finish()
}

/// The flags (invalid ones are a `SyntaxError`; `i` with `u` loads the fold
/// table), then the pattern's validation.
fn flags_phase(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a;
        LocalGet(l.flags), Call(cx.helpers.rx_flags()), LocalTee(l.bits), I32Const(-1), I32Eq,
        If(BlockType::Empty), I32Const(E_FLAGS), LocalSet(l.ekind),
    );
    a.br(cx.err);
    wasm!(a; End);
    wasm!(a;
        LocalGet(l.bits), I32Const(FLAG_U), I32And, I32Const(0), I32Ne, LocalSet(l.umode),
        LocalGet(l.bits), I32Const(FLAG_I), I32And, I32Const(0), I32Ne, LocalTee(l.icase),
        LocalGet(l.umode), I32And, LocalTee(l.wext),
        If(BlockType::Empty), Call(cx.helpers.rx_load_fold()), I32Eqz,
    );
    a.br_if(cx.oom);
    wasm!(a;
        End,
        LocalGet(l.src), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(l.len),
    );
    emit_str_two_byte(a, l.src);
    // The compile-time parser's verdict (design §3.6): a `SyntaxError`, or
    // a later stage's construct (the `v` flag first).
    wasm!(a;
        LocalSet(l.w),
        LocalGet(l.src), LocalGet(l.bits), Call(cx.helpers.rx_validate()), LocalTee(l.reason),
        I32Const(VALIDATE_PENDING), I32Eq,
    );
    a.br_if(cx.oom);
    wasm!(a;
        LocalGet(l.reason), If(BlockType::Empty),
        I32Const(E_TYPE), I32Const(E_SYNTAX), LocalGet(l.reason), I32Const(0), I32LtS, Select,
        LocalSet(l.ekind),
        LocalGet(l.reason), I32Const(i32::MAX), I32And, LocalSet(l.reason),
    );
    a.br(cx.err);
    wasm!(a; End);
}

/// Append the code word `value` pushes.
fn word(a: &mut Asm<'_>, l: &Locals, value: impl Fn(&mut Asm<'_>)) {
    wasm!(a; LocalGet(l.cb), LocalGet(l.pc), I32Const(2), I32Shl, I32Add);
    value(a);
    wasm!(a; I32Store(m32(8)), LocalGet(l.pc), I32Const(1), I32Add, LocalSet(l.pc));
}

/// Append the constant code word `value`.
fn word_const(a: &mut Asm<'_>, l: &Locals, value: i32) {
    word(a, l, |a| wasm!(a; I32Const(value)));
}

/// Append the code word in i32 local `local`.
fn word_local(a: &mut Asm<'_>, l: &Locals, local: u32) {
    word(a, l, |a| wasm!(a; LocalGet(local)));
}

/// `local` = the position of the word just appended.
fn last_word(a: &mut Asm<'_>, l: &Locals, local: u32) {
    wasm!(a; LocalGet(l.pc), I32Const(1), I32Sub, LocalSet(local));
}

/// Patch code word `at` (i32 local) to the current position.
fn patch(a: &mut Asm<'_>, l: &Locals, at: u32) {
    wasm!(a;
        LocalGet(l.cb), LocalGet(at), I32Const(2), I32Shl, I32Add, LocalGet(l.pc), I32Store(m32(8)),
    );
}

/// Mark code word `at` (i32 local), an opcode, with the current direction.
fn mark_dir(a: &mut Asm<'_>, l: &Locals, at: u32) {
    wasm!(a;
        LocalGet(l.cb), LocalGet(at), I32Const(2), I32Shl, I32Add, LocalTee(l.t),
        LocalGet(l.t), I32Load(m32(8)),
        I32Const(OP_BACKWARD), I32Const(0), LocalGet(l.dir), Select, I32Or,
        I32Store(m32(8)),
    );
}

/// Push a frame of `kind` in the current direction and bits with the
/// operands `args` push.
fn push_frame(a: &mut Asm<'_>, l: &Locals, kind: i32, args: &[&dyn Fn(&mut Asm<'_>)]) {
    wasm!(a;
        LocalGet(l.cs), LocalGet(l.csp), I32Const(FRAME_SIZE), I32Mul, I32Add, LocalTee(l.t),
        LocalGet(l.dir), I32Const(FRAME_DIR_SHIFT), I32Shl, I32Const(kind), I32Or,
        LocalGet(l.md), I32Const(FRAME_MODE_SHIFT), I32Shl, I32Or,
        I32Store(m32(8)),
    );
    for (offset, arg) in (12u32..).step_by(4).zip(args) {
        wasm!(a; LocalGet(l.t));
        arg(a);
        wasm!(a; I32Store(m32(offset)));
    }
    wasm!(a; LocalGet(l.csp), I32Const(1), I32Add, LocalSet(l.csp));
}

/// `local` = a fresh `TYPE_RAW` block of the bytes `size` pushes.
fn alloc(a: &mut Asm<'_>, cx: &Ctx<'_>, local: u32, size: impl Fn(&mut Asm<'_>)) {
    alloc_raw(a, cx.helpers, local, size, cx.oom);
}

/// The compile phase's blocks: the code `cb`, the frame stack `cs`, the
/// class pool `pl` and the class scratch `cl`.
fn alloc_buffers(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    alloc(a, cx, l.cb, |a| {
        parse::clamped(a, |a| {
            wasm!(a;
                LocalGet(l.nn), I64ExtendI32U, I64Const(i64::from(WORDS_PER_NODE) * 4), I64Mul,
                I64Const(32), I64Add,
            );
        });
    });
    alloc(a, cx, l.cs, |a| {
        parse::clamped(a, |a| {
            wasm!(a;
                LocalGet(l.nn), I64ExtendI32U, I64Const(4 * i64::from(FRAME_SIZE)), I64Mul,
                I64Const(8 * i64::from(FRAME_SIZE)), I64Add,
            );
        });
    });
    wasm!(a; I32Const(256), LocalSet(l.plcap), I32Const(64), LocalSet(l.clcap));
    alloc(a, cx, l.pl, |a| wasm!(a; LocalGet(l.plcap)));
    alloc(
        a,
        cx,
        l.cl,
        |a| wasm!(a; LocalGet(l.clcap), I32Const(3), I32Shl),
    );
}

/// Compile the node buffer into the code block `cb` (`pc` words) and the
/// class pool `pl` (`plused` bytes).
fn compile_phase(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    alloc_buffers(a, cx);
    wasm!(a;
        I32Const(0), LocalSet(l.pc), I32Const(0), LocalSet(l.csp), I32Const(0), LocalSet(l.plused),
        I32Const(0), LocalSet(l.nregs), I32Const(0), LocalSet(l.dir),
        LocalGet(l.bits), I32Const(MODE_FLAGS), I32And, LocalSet(l.md),
    );
    word_const(a, l, OP_SAVE);
    word_const(a, l, 0);
    push_frame(a, l, F_DISJ, &[&|a| wasm!(a; I32Const(1))]);
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.csp), I32Eqz);
    a.br_if(done);
    wasm!(a;
        LocalGet(l.csp), I32Const(1), I32Sub, LocalTee(l.csp), I32Const(FRAME_SIZE), I32Mul,
        LocalGet(l.cs), I32Add, LocalTee(l.t), I32Load(m32(8)), LocalTee(l.fk),
        I32Const(FRAME_DIR_SHIFT), I32ShrU, I32Const(1), I32And, LocalSet(l.dir),
        LocalGet(l.fk), I32Const(FRAME_MODE_SHIFT), I32ShrU, LocalSet(l.md),
        LocalGet(l.fk), I32Const(0xFF), I32And, LocalSet(l.fk),
        LocalGet(l.t), I32Load(m32(12)), LocalSet(l.f1),
        LocalGet(l.t), I32Load(m32(16)), LocalSet(l.f2),
        LocalGet(l.t), I32Load(m32(20)), LocalSet(l.f3),
        LocalGet(l.t), I32Load(m32(24)), LocalSet(l.x),
        LocalGet(l.t), I32Load(m32(28)), LocalSet(l.y),
    );
    set_mode(a, l);
    let is = |a: &mut Asm<'_>, kind: i32| {
        wasm!(a; LocalGet(l.fk), I32Const(kind), I32Eq, If(BlockType::Empty));
    };
    is(a, F_DISJ);
    disjunction(a, cx);
    a.br(again);
    wasm!(a; End);
    is(a, F_ALT_NEXT);
    alternative_done(a, cx);
    a.br(again);
    wasm!(a; End);
    is(a, F_SEQ);
    wasm!(a; LocalGet(l.f1), I32Eqz);
    a.br_if(again);
    wasm!(a; LocalGet(l.dir), If(BlockType::Empty), Loop(BlockType::Empty));
    let terms = a.label();
    wasm!(a; LocalGet(l.f1), I32Eqz);
    a.br_if(again);
    push_frame(a, l, F_TERM, &[&|a| wasm!(a; LocalGet(l.f1))]);
    node_get(a, cx, l.f1, NEXT);
    wasm!(a; LocalSet(l.f1));
    a.br(terms);
    wasm!(a; End, End);
    push_frame(a, l, F_SEQ, &[&|a| node_get(a, cx, l.f1, NEXT)]);
    term(a, cx);
    a.br(again);
    wasm!(a; End);
    is(a, F_TERM);
    term(a, cx);
    a.br(again);
    wasm!(a; End);
    is(a, F_SAVE);
    word_const(a, l, OP_SAVE);
    word_local(a, l, l.f1);
    a.br(again);
    wasm!(a; End);
    is(a, F_LOOK_END);
    word_const(a, l, OP_LOOK_END);
    patch(a, l, l.f1);
    a.br(again);
    wasm!(a; End);
    is(a, F_MOD_END);
    word_const(a, l, OP_MOD);
    word(a, l, |a| mode_word(a, l));
    a.br(again);
    wasm!(a; End);
    // F_QUANT_END
    word_const(a, l, OP_PROGRESS);
    for local in [l.f1, l.f2, l.f3, l.x] {
        word_local(a, l, local);
    }
    patch(a, l, l.y);
    a.br(again);
    wasm!(a; End, End);
    word_const(a, l, OP_SAVE);
    word_const(a, l, 1);
    word_const(a, l, OP_MATCH);
}

/// `F_DISJ`: a `SPLIT` before each alternative but the last.
fn disjunction(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    node_get(a, cx, l.f1, C);
    wasm!(a; If(BlockType::Empty));
    word_const(a, l, OP_SPLIT);
    word_const(a, l, 0);
    last_word(a, l, l.f2);
    push_frame(
        a,
        l,
        F_ALT_NEXT,
        &[
            &|a| wasm!(a; LocalGet(l.f1)),
            &|a| wasm!(a; LocalGet(l.f2)),
            &|a| wasm!(a; I32Const(0)),
        ],
    );
    wasm!(a; End);
    push_frame(a, l, F_SEQ, &[&|a| node_get(a, cx, l.f1, B)]);
}

/// `F_ALT_NEXT`: after alternative `f1`, jump to the end and start the
/// next one, or, after the last, patch every pending jump.
fn alternative_done(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    node_get(a, cx, l.f1, C);
    wasm!(a; I32Eqz, If(BlockType::Empty), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.f3), I32Eqz,
    );
    a.br_if(done);
    wasm!(a;
        LocalGet(l.cb), LocalGet(l.f3), I32Const(2), I32Shl, I32Add, I32Load(m32(8)), LocalSet(l.t),
    );
    patch(a, l, l.f3);
    wasm!(a; LocalGet(l.t), LocalSet(l.f3));
    a.br(again);
    wasm!(a; End, End, Else);
    word_const(a, l, OP_JMP);
    word_local(a, l, l.f3);
    last_word(a, l, l.f3);
    patch(a, l, l.f2);
    node_get(a, cx, l.f1, C);
    wasm!(a; LocalSet(l.f1), I32Const(0), LocalSet(l.f2));
    node_get(a, cx, l.f1, C);
    wasm!(a; If(BlockType::Empty));
    word_const(a, l, OP_SPLIT);
    word_const(a, l, 0);
    last_word(a, l, l.f2);
    wasm!(a; End);
    push_frame(
        a,
        l,
        F_ALT_NEXT,
        &[
            &|a| wasm!(a; LocalGet(l.f1)),
            &|a| wasm!(a; LocalGet(l.f2)),
            &|a| wasm!(a; LocalGet(l.f3)),
        ],
    );
    push_frame(a, l, F_SEQ, &[&|a| node_get(a, cx, l.f1, B)]);
    wasm!(a; End);
}

/// Compile the term `f1` (its successors are already queued).
fn term(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    node_kind(a, cx, l.f1);
    wasm!(a; LocalSet(l.k), Block(BlockType::Empty));
    let done = a.label();
    let is = |a: &mut Asm<'_>, kind: i32| {
        wasm!(a; LocalGet(l.k), I32Const(kind), I32Eq, If(BlockType::Empty));
    };
    wasm!(a;
        LocalGet(l.k), I32Const(N_CHAR), I32Eq, LocalGet(l.k), I32Const(N_ANY), I32Eq, I32Or,
        LocalGet(l.k), I32Const(N_CLASS), I32Eq, I32Or, If(BlockType::Empty),
        LocalGet(l.pc), LocalSet(l.opc),
    );
    atom(a, cx, l.f1);
    mark_dir(a, l, l.opc);
    a.br(done);
    wasm!(a; End);
    for (kind, op) in [
        (N_BOL, OP_BOL),
        (N_EOL, OP_EOL),
        (N_WORDB, OP_WORDB),
        (N_NWORDB, OP_NWORDB),
    ] {
        is(a, kind);
        word_const(a, l, op);
        a.br(done);
        wasm!(a; End);
    }
    // The start slot first, or backward the end slot first.
    is(a, N_GROUP);
    node_get(a, cx, l.f1, C);
    wasm!(a; I32Const(1), I32Shl, LocalSet(l.x));
    word_const(a, l, OP_SAVE);
    word(a, l, |a| wasm!(a; LocalGet(l.x), LocalGet(l.dir), I32Add));
    push_frame(
        a,
        l,
        F_SAVE,
        &[&|a| wasm!(a; LocalGet(l.x), I32Const(1), I32Add, LocalGet(l.dir), I32Sub)],
    );
    push_frame(a, l, F_DISJ, &[&|a| node_get(a, cx, l.f1, B)]);
    a.br(done);
    wasm!(a; End);
    is(a, N_NCGROUP);
    node(a, cx, l.f1);
    wasm!(a; I32Load8U(m8(NODE_DATA + FLAGS)), LocalTee(l.z), If(BlockType::Empty));
    modifiers_group(a, cx);
    wasm!(a; End);
    push_frame(a, l, F_DISJ, &[&|a| node_get(a, cx, l.f1, B)]);
    a.br(done);
    wasm!(a; End);
    // The body in its own direction; the frames after it keep theirs.
    is(a, N_LOOK);
    node(a, cx, l.f1);
    wasm!(a; I32Load8U(m8(NODE_DATA + FLAGS)), LocalSet(l.z));
    word_const(a, l, OP_LOOK);
    word(
        a,
        l,
        |a| wasm!(a; LocalGet(l.z), I32Const(LOOK_NEGATIVE), I32And),
    );
    word_const(a, l, 0);
    last_word(a, l, l.x);
    push_frame(a, l, F_LOOK_END, &[&|a| wasm!(a; LocalGet(l.x))]);
    wasm!(a;
        LocalGet(l.z), I32Const(LOOK_BEHIND), I32And, I32Const(0), I32Ne, LocalSet(l.dir),
    );
    push_frame(a, l, F_DISJ, &[&|a| node_get(a, cx, l.f1, B)]);
    a.br(done);
    wasm!(a; End);
    is(a, N_BACKREF);
    word(a, l, |a| {
        wasm!(a;
            I32Const(OP_BACKREF | OP_BACKWARD), I32Const(OP_BACKREF), LocalGet(l.dir), Select,
        );
    });
    word(a, l, |a| node_get(a, cx, l.f1, B));
    a.br(done);
    wasm!(a; End);
    quantified(a, cx);
    wasm!(a; End);
}

/// `icase` and `wext` for the current bits `md`.
fn set_mode(a: &mut Asm<'_>, l: &Locals) {
    wasm!(a;
        LocalGet(l.md), I32Const(FLAG_I), I32And, I32Const(0), I32Ne, LocalTee(l.icase),
        LocalGet(l.umode), I32And, LocalSet(l.wext),
    );
}

/// Push the `MOD` operand of the current bits `md`: the `i` / `m` / `s`
/// flag bits, plus [`BIT_IGNORE_CASE_UNICODE`] for `i` in `u` mode.
fn mode_word(a: &mut Asm<'_>, l: &Locals) {
    wasm!(a;
        LocalGet(l.md),
        I32Const(BIT_IGNORE_CASE_UNICODE), I32Const(0),
        LocalGet(l.md), I32Const(FLAG_I), I32And, I32Const(0), I32Ne, LocalGet(l.umode), I32And,
        Select, I32Or,
    );
}

/// The entry of a modifiers group (`z` its node's `flags`): `MOD` with its
/// bits; the exit's `MOD` with the enclosing bits is queued after its body,
/// which compiles under the group's bits (`i` in `u` mode loads the fold
/// table, design §3.8).
fn modifiers_group(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    push_frame(a, l, F_MOD_END, &[]);
    wasm!(a;
        LocalGet(l.md),
        LocalGet(l.z), I32Const(MOD_I | MOD_M | MOD_S), I32And, I32Const(MOD_FLAG_SHIFT), I32Shl,
        I32Or,
        LocalGet(l.z), I32Const(MOD_REMOVE_SHIFT), I32ShrU, I32Const(MOD_FLAG_SHIFT), I32Shl,
        I32Const(-1), I32Xor, I32And,
        LocalSet(l.md),
    );
    set_mode(a, l);
    word_const(a, l, OP_MOD);
    word(a, l, |a| mode_word(a, l));
    wasm!(a; LocalGet(l.wext), If(BlockType::Empty), Call(cx.helpers.rx_load_fold()), I32Eqz);
    a.br_if(cx.oom);
    wasm!(a; End);
}

/// Append the two words of the single-character atom node `index` (i32
/// local): `CHAR c`, `ANY 0` / `ANY_ALL 0`, `CLASS k` / `NCLASS k`.
fn atom(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32) {
    let l = &cx.l;
    node_kind(a, cx, index);
    wasm!(a; LocalTee(l.z), I32Const(N_CHAR), I32Eq, If(BlockType::Empty));
    word_const(a, l, OP_CHAR);
    node_get(a, cx, index, B);
    wasm!(a;
        LocalSet(l.c),
        LocalGet(l.icase), If(BlockType::Empty),
        LocalGet(l.c), LocalGet(l.umode), Call(cx.helpers.rx_canon()), LocalSet(l.c),
        End,
    );
    word_local(a, l, l.c);
    wasm!(a; Else, LocalGet(l.z), I32Const(N_ANY), I32Eq, If(BlockType::Empty));
    word(a, l, |a| {
        wasm!(a;
            I32Const(OP_ANY_ALL), I32Const(OP_ANY),
            LocalGet(l.md), I32Const(FLAG_S), I32And, Select,
        );
    });
    word_const(a, l, 0);
    wasm!(a; Else);
    build_class(a, cx, index);
    word(a, l, |a| {
        node(a, cx, index);
        wasm!(a;
            I32Load8U(m8(NODE_DATA + FLAGS)), LocalSet(l.z),
            I32Const(OP_NCLASS), I32Const(OP_CLASS), LocalGet(l.z), Select,
        );
    });
    word_local(a, l, l.cls);
    wasm!(a; End, End);
}

/// A quantified term `f1`: nothing for `{0}`, the term for `{1}`, a `STAR`
/// for a single-character atom, else a counted loop with its registers.
fn quantified(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    node_get(a, cx, l.f1, B);
    wasm!(a; LocalSet(l.qch));
    node_get(a, cx, l.f1, C);
    wasm!(a; LocalSet(l.qmin));
    node_get(a, cx, l.qch, 16 + B);
    wasm!(a; LocalTee(l.qmax), If(BlockType::Empty));
    node(a, cx, l.f1);
    wasm!(a;
        I32Load8U(m8(NODE_DATA + FLAGS)), LocalSet(l.qlazy),
        LocalGet(l.qmin), I32Const(1), I32Eq, LocalGet(l.qmax), I32Const(1), I32Eq, I32And,
        If(BlockType::Empty),
    );
    push_frame(a, l, F_SEQ, &[&|a| wasm!(a; LocalGet(l.qch))]);
    wasm!(a; Else);
    node_kind(a, cx, l.qch);
    wasm!(a;
        LocalTee(l.z), I32Const(N_CHAR), I32Eq, LocalGet(l.z), I32Const(N_ANY), I32Eq, I32Or,
        LocalGet(l.z), I32Const(N_CLASS), I32Eq, I32Or, If(BlockType::Empty),
    );
    word(a, l, |a| {
        wasm!(a;
            I32Const(OP_STAR_LAZY), I32Const(OP_STAR), LocalGet(l.qlazy), Select,
            I32Const(OP_BACKWARD), I32Const(0), LocalGet(l.dir), Select, I32Or,
        );
    });
    word_local(a, l, l.qmin);
    word_local(a, l, l.qmax);
    atom(a, cx, l.qch);
    wasm!(a; Else);
    counted_loop(a, cx);
    wasm!(a; End, End, End);
}

/// `REG_SET c 0; L: REPEAT c min max exit; [CLEAR]; POS_SET p; <term>;
/// PROGRESS c p min L; exit:`.
fn counted_loop(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    // `x` the counter's slot, `y` the loop head, `t` the exit operand.
    wasm!(a;
        LocalGet(l.ncap), I32Const(1), I32Add, I32Const(1), I32Shl, LocalGet(l.nregs), I32Add,
        LocalSet(l.x),
        LocalGet(l.nregs), I32Const(2), I32Add, LocalSet(l.nregs),
    );
    word_const(a, l, OP_REG_SET);
    word_local(a, l, l.x);
    word_const(a, l, 0);
    wasm!(a; LocalGet(l.pc), LocalSet(l.y));
    word(a, l, |a| {
        wasm!(a; I32Const(OP_REPEAT_LAZY), I32Const(OP_REPEAT), LocalGet(l.qlazy), Select);
    });
    word_local(a, l, l.x);
    word_local(a, l, l.qmin);
    word_local(a, l, l.qmax);
    word_const(a, l, 0);
    last_word(a, l, l.n);
    node_get(a, cx, l.qch, 16 + C);
    wasm!(a; LocalTee(l.lo));
    node_get(a, cx, l.qch, 16 + NEXT);
    wasm!(a; LocalTee(l.hi), I32LtU, If(BlockType::Empty));
    word_const(a, l, OP_CLEAR);
    word(a, l, |a| wasm!(a; LocalGet(l.lo), I32Const(1), I32Shl));
    word(a, l, |a| wasm!(a; LocalGet(l.hi), I32Const(1), I32Shl));
    wasm!(a; End);
    word_const(a, l, OP_POS_SET);
    word(a, l, |a| wasm!(a; LocalGet(l.x), I32Const(1), I32Add));
    push_frame(
        a,
        l,
        F_QUANT_END,
        &[
            &|a| wasm!(a; LocalGet(l.x)),
            &|a| wasm!(a; LocalGet(l.x), I32Const(1), I32Add),
            &|a| wasm!(a; LocalGet(l.qmin)),
            &|a| wasm!(a; LocalGet(l.y)),
            &|a| wasm!(a; LocalGet(l.n)),
        ],
    );
    push_frame(a, l, F_SEQ, &[&|a| wasm!(a; LocalGet(l.qch))]);
}

/// The ranges of the class escape `letter`; the complements end at `max`.
fn escape_ranges(letter: u8, unicode: bool, wext: bool) -> Vec<(u32, u32)> {
    let max = if unicode { 0x10_FFFF } else { 0xFFFF };
    let digit = vec![(0x30, 0x39)];
    let mut word = vec![(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
    if wext {
        word.extend([(0x17F, 0x17F), (0x212A, 0x212A)]);
    }
    // WhiteSpace and LineTerminator (§22.2.2.9.3, Unicode 17.0.0 `Zs`).
    let space = vec![
        (0x09, 0x0D),
        (0x20, 0x20),
        (0xA0, 0xA0),
        (0x1680, 0x1680),
        (0x2000, 0x200A),
        (0x2028, 0x2029),
        (0x202F, 0x202F),
        (0x205F, 0x205F),
        (0x3000, 0x3000),
        (0xFEFF, 0xFEFF),
    ];
    let complement = |ranges: &[(u32, u32)]| {
        let mut out = Vec::new();
        let mut next = 0;
        for &(lo, hi) in ranges {
            if lo > next {
                out.push((next, lo - 1));
            }
            next = hi + 1;
        }
        if next <= max {
            out.push((next, max));
        }
        out
    };
    match letter {
        b'd' => digit,
        b'D' => complement(&digit),
        b's' => space,
        b'S' => complement(&space),
        b'w' => word,
        _ => complement(&word),
    }
}

/// Append the constant ranges to the class scratch.
fn push_ranges(a: &mut Asm<'_>, l: &Locals, ranges: &[(u32, u32)]) {
    for &(lo, hi) in ranges {
        wasm!(a;
            LocalGet(l.cl), LocalGet(l.m), I32Const(3), I32Shl, I32Add,
            I64Const((i64::from(hi) << 32) | i64::from(lo)), I64Store(m64(8)),
            LocalGet(l.m), I32Const(1), I32Add, LocalSet(l.m),
        );
    }
}

/// Make room in the class scratch for `extra` more ranges.
fn reserve_ranges(a: &mut Asm<'_>, cx: &Ctx<'_>, extra: i32) {
    let l = &cx.l;
    wasm!(a;
        LocalGet(l.m), I32Const(extra), I32Add, LocalTee(l.n), LocalGet(l.clcap), I32GtU,
        If(BlockType::Empty),
        LocalGet(l.clcap), I32Const(1), I32Shl, LocalTee(l.clcap),
        LocalGet(l.n), LocalGet(l.clcap), LocalGet(l.n), I32GtU, Select, LocalSet(l.clcap),
        LocalGet(l.cl), LocalSet(l.pb),
    );
    alloc(
        a,
        cx,
        l.cl,
        |a| wasm!(a; LocalGet(l.clcap), I32Const(3), I32Shl),
    );
    wasm!(a;
        LocalGet(l.cl), I32Const(RAW_DATA), I32Add,
        LocalGet(l.pb), I32Const(RAW_DATA), I32Add,
        LocalGet(l.m), I32Const(3), I32Shl,
        COPY,
        End,
    );
}

/// Build the class of node `index` into the pool: expand its items, add
/// the case images under `i`, sort and merge. `cls` = its program offset.
fn build_class(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32) {
    let l = &cx.l;
    node_get(a, cx, index, B);
    wasm!(a; LocalTee(l.j));
    node_get(a, cx, index, C);
    wasm!(a;
        I32Add, LocalSet(l.jend), I32Const(0), LocalSet(l.m),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.jend), I32GeU);
    a.br_if(done);
    reserve_ranges(a, cx, 16);
    wasm!(a;
        LocalGet(l.raddr), LocalGet(l.j), I32Const(3), I32Shl, I32Add, I64Load(m64(0)),
        LocalTee(l.e64), I32WrapI64, LocalTee(l.blo), I32Const(0), I32LtS, If(BlockType::Empty),
    );
    for letter in *b"dDsSwW" {
        let plain = escape_ranges(letter, false, false);
        let unicode = escape_ranges(letter, true, false);
        let extended = escape_ranges(letter, true, true);
        wasm!(a;
            LocalGet(l.blo), I32Const(0xFF), I32And, I32Const(i32::from(letter)), I32Eq,
            If(BlockType::Empty),
        );
        if plain == unicode && unicode == extended {
            push_ranges(a, l, &plain);
        } else {
            wasm!(a; LocalGet(l.umode), If(BlockType::Empty));
            if unicode == extended {
                push_ranges(a, l, &unicode);
            } else {
                wasm!(a; LocalGet(l.wext), If(BlockType::Empty));
                push_ranges(a, l, &extended);
                wasm!(a; Else);
                push_ranges(a, l, &unicode);
                wasm!(a; End);
            }
            wasm!(a; Else);
            push_ranges(a, l, &plain);
            wasm!(a; End);
        }
        wasm!(a; End);
    }
    wasm!(a;
        Else,
        LocalGet(l.cl), LocalGet(l.m), I32Const(3), I32Shl, I32Add, LocalGet(l.e64),
        I64Store(m64(8)),
        LocalGet(l.m), I32Const(1), I32Add, LocalSet(l.m),
        End,
        LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j),
    );
    a.br(again);
    wasm!(a; End, End, LocalGet(l.icase), If(BlockType::Empty));
    case_images(a, cx);
    wasm!(a; End);
    sort_ranges(a, l);
    merge_ranges(a, cx);
}

/// Under `i`: add `Canonicalize(c)` for every mapped `c` of every range, so
/// the class holds the canonical form of each member (design §5.6). The
/// mappings are runs `(start: u24, len: u8, delta: i32, stride: u8)`:
/// `FOLD` under `u`, else the single-scalar uppercase runs (`CASE_UPPER`,
/// the first Unicode table) with the non-unicode exceptions.
fn case_images(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let upper_runs = i32::try_from(CASE_UPPER.len()).unwrap_or(0) / FOLD_RECORD;
    wasm!(a;
        GlobalGet(RX_FOLD_GLOBAL), I32Const(RAW_DATA), I32Add, I32Const(cx.helpers.unicode),
        LocalGet(l.umode), Select, LocalSet(l.tbl),
        I32Const(fold_runs()), I32Const(upper_runs), LocalGet(l.umode), Select, LocalSet(l.nrun),
        LocalGet(l.m), LocalSet(l.m0), I32Const(0), LocalSet(l.j),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (ranges_done, next_range) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.m0), I32GeU);
    a.br_if(ranges_done);
    wasm!(a;
        LocalGet(l.cl), LocalGet(l.j), I32Const(3), I32Shl, I32Add, I64Load(m64(8)), LocalTee(l.e64),
        I32WrapI64, LocalSet(l.blo),
        LocalGet(l.e64), I64Const(32), I64ShrU, I32WrapI64, LocalSet(l.bhi),
        I32Const(0), LocalSet(l.r),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (runs_done, next_run) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.r), LocalGet(l.nrun), I32GeU,
        LocalGet(l.tbl), LocalGet(l.r), I32Const(FOLD_RECORD), I32Mul, I32Add, LocalTee(l.rec),
        I32Load(m8(0)), I32Const(0x00FF_FFFF), I32And, LocalTee(l.start), LocalGet(l.bhi), I32GtU,
        I32Or,
    );
    a.br_if(runs_done);
    wasm!(a;
        LocalGet(l.rec), I32Load8U(m8(3)), LocalSet(l.rlen),
        LocalGet(l.rec), I32Load(m8(4)), LocalSet(l.delta),
        LocalGet(l.rec), I32Load8U(m8(8)), LocalSet(l.stride),
        // The first step at or after `blo`.
        I32Const(0), LocalSet(l.k),
        LocalGet(l.blo), LocalGet(l.start), I32GtU, If(BlockType::Empty),
        LocalGet(l.blo), LocalGet(l.start), I32Sub, LocalGet(l.stride), I32Add, I32Const(1), I32Sub,
        LocalGet(l.stride), I32DivU, LocalSet(l.k),
        End,
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (steps_done, next_step) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.k), LocalGet(l.rlen), I32GeU,
        LocalGet(l.start), LocalGet(l.k), LocalGet(l.stride), I32Mul, I32Add, LocalTee(l.cpv),
        LocalGet(l.bhi), I32GtU, I32Or,
    );
    a.br_if(steps_done);
    wasm!(a;
        LocalGet(l.cpv), LocalGet(l.delta), I32Add, LocalTee(l.c),
        I32Const(0xFFFF), I32GtU,
        LocalGet(l.cpv), I32Const(0x80), I32GeU, LocalGet(l.c), I32Const(0x80), I32LtU, I32And,
        I32Or, LocalGet(l.umode), I32Eqz, I32And, I32Eqz,
        If(BlockType::Empty),
    );
    reserve_ranges(a, cx, 1);
    wasm!(a;
        LocalGet(l.cl), LocalGet(l.m), I32Const(3), I32Shl, I32Add,
        LocalGet(l.c), I64ExtendI32U, LocalGet(l.c), I64ExtendI32U, I64Const(32), I64Shl, I64Or,
        I64Store(m64(8)),
        LocalGet(l.m), I32Const(1), I32Add, LocalSet(l.m),
        End,
        LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k),
    );
    a.br(next_step);
    wasm!(a; End, End, LocalGet(l.r), I32Const(1), I32Add, LocalSet(l.r));
    a.br(next_run);
    wasm!(a; End, End, LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j));
    a.br(next_range);
    wasm!(a; End, End);
}

/// Shell sort the class scratch by `lo`.
fn sort_ranges(a: &mut Asm<'_>, l: &Locals) {
    let at = |a: &mut Asm<'_>, index: u32| {
        wasm!(a; LocalGet(l.cl), LocalGet(index), I32Const(3), I32Shl, I32Add);
    };
    wasm!(a;
        LocalGet(l.m), I32Const(1), I32ShrU, LocalSet(l.gap),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (gaps_done, next_gap) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.gap), I32Eqz,
    );
    a.br_if(gaps_done);
    wasm!(a; LocalGet(l.gap), LocalSet(l.i), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (items_done, next_item) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.i), LocalGet(l.m), I32GeU);
    a.br_if(items_done);
    at(a, l.i);
    wasm!(a;
        I64Load(m64(8)), LocalSet(l.e64), LocalGet(l.i), LocalSet(l.k),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (shift_done, next_shift) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.k), LocalGet(l.gap), I32LtU,
    );
    a.br_if(shift_done);
    wasm!(a; LocalGet(l.k), LocalGet(l.gap), I32Sub, LocalSet(l.n));
    at(a, l.n);
    wasm!(a;
        I64Load(m64(8)), LocalTee(l.prev), I32WrapI64, LocalGet(l.e64), I32WrapI64, I32LeU,
    );
    a.br_if(shift_done);
    at(a, l.k);
    wasm!(a; LocalGet(l.prev), I64Store(m64(8)), LocalGet(l.n), LocalSet(l.k));
    a.br(next_shift);
    wasm!(a; End, End);
    at(a, l.k);
    wasm!(a;
        LocalGet(l.e64), I64Store(m64(8)),
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
    );
    a.br(next_item);
    wasm!(a; End, End, LocalGet(l.gap), I32Const(1), I32ShrU, LocalSet(l.gap));
    a.br(next_gap);
    wasm!(a; End, End);
}

/// Append the sorted scratch to the pool as one class, merging ranges that
/// overlap or touch: `count`, then the pairs. `cls` = its program offset.
fn merge_ranges(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    // Make room for the class: `4 + 8 * m` bytes.
    wasm!(a;
        LocalGet(l.plused), LocalGet(l.m), I32Const(3), I32Shl, I32Add, I32Const(4), I32Add,
        LocalTee(l.n), LocalGet(l.plcap), I32GtU, If(BlockType::Empty),
        LocalGet(l.plcap), I32Const(1), I32Shl, LocalTee(l.plcap),
        LocalGet(l.n), LocalGet(l.plcap), LocalGet(l.n), I32GtU, Select, LocalSet(l.plcap),
        LocalGet(l.pl), LocalSet(l.pb),
    );
    alloc(a, cx, l.pl, |a| wasm!(a; LocalGet(l.plcap)));
    wasm!(a;
        LocalGet(l.pl), I32Const(RAW_DATA), I32Add,
        LocalGet(l.pb), I32Const(RAW_DATA), I32Add,
        LocalGet(l.plused), COPY,
        End,
        LocalGet(l.pl), I32Const(RAW_DATA), I32Add, LocalGet(l.plused), I32Add, LocalSet(l.pb),
        I32Const(0), LocalSet(l.out), I32Const(0), LocalSet(l.j), I32Const(0), LocalSet(l.hi),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.m), I32GeU);
    a.br_if(done);
    wasm!(a;
        LocalGet(l.cl), LocalGet(l.j), I32Const(3), I32Shl, I32Add, I64Load(m64(8)), LocalTee(l.e64),
        I32WrapI64, LocalSet(l.blo),
        LocalGet(l.e64), I64Const(32), I64ShrU, I32WrapI64, LocalSet(l.bhi),
        LocalGet(l.out), I32Const(0), I32Ne, LocalGet(l.blo), LocalGet(l.hi), I32Const(1), I32Add,
        I32LeU, I32And,
        If(BlockType::Empty),
        LocalGet(l.bhi), LocalGet(l.hi), I32GtU, If(BlockType::Empty),
        LocalGet(l.bhi), LocalSet(l.hi),
        LocalGet(l.pb), LocalGet(l.out), I32Const(3), I32Shl, I32Add, LocalGet(l.hi), I32Store(m32(0)),
        End,
        Else,
        LocalGet(l.pb), LocalGet(l.out), I32Const(3), I32Shl, I32Add, LocalGet(l.e64),
        I64Store(m64(4)),
        LocalGet(l.out), I32Const(1), I32Add, LocalSet(l.out),
        LocalGet(l.bhi), LocalSet(l.hi),
        End,
        LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j),
    );
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(l.pb), LocalGet(l.out), I32Store(m32(0)),
        LocalGet(l.plused), I32Const(i32::try_from(PROG_DATA).unwrap_or(0)), I32Add,
        LocalGet(l.nlen), I32Add, LocalSet(l.cls),
        LocalGet(l.plused), LocalGet(l.out), I32Const(3), I32Shl, I32Add, I32Const(4), I32Add,
        LocalSet(l.plused),
    );
}

/// The program block (design §3.3): header, name table, class pool, code.
fn assemble(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let data = i32::try_from(PROG_DATA).unwrap_or(0);
    alloc(a, cx, l.prog, |a| {
        wasm!(a;
            LocalGet(l.plused), LocalGet(l.pc), I32Const(2), I32Shl, I32Add, I32Const(data - RAW_DATA),
            I32Add, LocalGet(l.nlen), I32Add,
        );
    });
    let field = |a: &mut Asm<'_>, offset: u32, value: &dyn Fn(&mut Asm<'_>)| {
        wasm!(a; LocalGet(l.prog));
        value(a);
        wasm!(a; I32Store(m32(offset)));
    };
    field(a, PROG_BITS, &|a| {
        wasm!(a;
            LocalGet(l.bits), I32Const(PROGRAM_FLAGS), I32And,
            I32Const(BIT_UNICODE_MODE), I32Const(0), LocalGet(l.umode), Select, I32Or,
            I32Const(BIT_IGNORE_CASE_UNICODE), I32Const(0),
            LocalGet(l.bits), I32Const(FLAG_I), I32And, I32Const(0), I32Ne, LocalGet(l.umode), I32And,
            Select, I32Or,
        );
    });
    field(
        a,
        PROG_NCAP,
        &|a| wasm!(a; LocalGet(l.ncap), I32Const(1), I32Add),
    );
    field(a, PROG_NREGS, &|a| wasm!(a; LocalGet(l.nregs)));
    field(a, PROG_CODE, &|a| {
        wasm!(a; LocalGet(l.plused), I32Const(data), I32Add, LocalGet(l.nlen), I32Add);
    });
    field(a, PROG_CODE_LEN, &|a| wasm!(a; LocalGet(l.pc)));
    field(a, PROG_NAMES, &|a| {
        wasm!(a; I32Const(data), I32Const(0), LocalGet(l.nlen), Select);
    });
    field(
        a,
        PROG_CLASSES,
        &|a| wasm!(a; I32Const(data), LocalGet(l.nlen), I32Add),
    );
    field(a, PROG_STRINGS, &|a| wasm!(a; I32Const(0)));
    wasm!(a;
        LocalGet(l.prog), I32Const(data), I32Add,
        LocalGet(l.nt), I32Const(RAW_DATA), I32Add, LocalGet(l.nfin), I32Add,
        LocalGet(l.nlen), COPY,
        LocalGet(l.prog), I32Const(data), I32Add, LocalGet(l.nlen), I32Add,
        LocalGet(l.pl), I32Const(RAW_DATA), I32Add,
        LocalGet(l.plused), COPY,
        LocalGet(l.prog), I32Const(data), I32Add, LocalGet(l.nlen), I32Add, LocalGet(l.plused), I32Add,
        LocalGet(l.cb), I32Const(RAW_DATA), I32Add,
        LocalGet(l.pc), I32Const(2), I32Shl, COPY,
        LocalGet(l.prog), Return,
    );
}

/// The error exit: build the message and leave the error pending.
fn error_exit(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let locals = ErrorLocals {
        text: l.text,
        msg: l.msg,
        stack: l.stack,
        scratch: l.scratch,
    };
    let key = |text: &str| static_key(cx.strings, text);
    let concat = cx.helpers.concat;
    let source = |a: &mut Asm<'_>, prefix: &str| {
        wasm!(a;
            I32Const(key(prefix)), LocalGet(l.src), Call(concat),
            I32Const(key(SLASH)), Call(concat),
            LocalGet(l.flags), Call(concat),
            I32Const(key(COLON)), Call(concat),
            LocalGet(l.reason), Call(concat), LocalSet(l.text),
        );
    };
    wasm!(a; LocalGet(l.ekind), I32Const(E_TYPE), I32Eq, If(BlockType::Empty));
    source(a, NOT_SUPPORTED_PREFIX);
    raise(a, ErrorKind::TypeError, locals, cx.strings, cx.helpers);
    wasm!(a;
        I32Const(0), Return,
        End,
        LocalGet(l.ekind), I32Const(E_FLAGS), I32Eq, If(BlockType::Empty),
        I32Const(key(FLAGS_PREFIX)), LocalGet(l.flags), Call(concat),
        I32Const(key(FLAGS_SUFFIX)), Call(concat), LocalSet(l.text),
        Else,
    );
    source(a, SYNTAX_PREFIX);
    wasm!(a; End);
    raise(a, ErrorKind::SyntaxError, locals, cx.strings, cx.helpers);
    wasm!(a; I32Const(0));
}

/// `__rx_flags(flags) -> bits | -1`: each of `d g i m s u v y` at most once,
/// not both `u` and `v`, nothing else.
pub(super) fn emit_flags(leaves: &LeafSet) -> Function {
    let mut a = Asm::new(helper_builder(leaves, &[ROOT_BASE], &[RAW_I32; 5]));
    let (s, len, w, i, bit, bits) = (0, 1, 2, 3, 4, 5);
    wasm!(a; LocalGet(s), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(len));
    emit_str_two_byte(&mut a, s);
    wasm!(a; LocalSet(w), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(i), LocalGet(len), I32GeU);
    a.br_if(done);
    super::unit(&mut a, s, i, w);
    wasm!(a; LocalSet(bit), I32Const(0));
    for (flag, ch) in [
        (FLAG_D, b'd'),
        (FLAG_G, b'g'),
        (FLAG_I, b'i'),
        (FLAG_M, b'm'),
        (FLAG_S, b's'),
        (FLAG_U, b'u'),
        (FLAG_V, b'v'),
        (FLAG_Y, b'y'),
    ] {
        wasm!(a;
            I32Const(flag), I32Const(0), LocalGet(bit), I32Const(i32::from(ch)), I32Eq,
            Select, I32Or,
        );
    }
    wasm!(a;
        LocalTee(bit), I32Eqz, LocalGet(bits), LocalGet(bit), I32And, I32Or,
        If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(bits), LocalGet(bit), I32Or, LocalSet(bits),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
    );
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(bits), I32Const(FLAG_U | FLAG_V), I32And, I32Const(FLAG_U | FLAG_V), I32Eq,
        If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(bits),
        End,
    );
    a.finish()
}
