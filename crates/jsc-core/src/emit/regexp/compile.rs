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
use super::data::{
    BINARY_ANY, BINARY_ASCII, BINARY_ASSIGNED, FOLD_RECORD, STRING_PARTS, fold_runs, gc_unassigned,
};
use super::parse::{
    self, B, C, FLAGS, ITEM_COMPL, ITEM_DROP, ITEM_INTER, ITEM_MARK, ITEM_PROP, ITEM_STR, ITEM_SUB,
    ITEM_TAG, LOOK_BEHIND, LOOK_NEGATIVE, MOD_I, MOD_M, MOD_REMOVE_SHIFT, MOD_S, N_ANY, N_BACKREF,
    N_BOL, N_CHAR, N_CLASS, N_CLASS_STR, N_EOL, N_GROUP, N_LOOK, N_NCGROUP, N_NWORDB, N_WORDB,
    NEXT, NODE_DATA, PROP_GC, PROP_SC, PROP_SCX, PROP_SHIFT, PROP_STRINGS, node, node_get,
    node_kind,
};
use super::validate::VALIDATE_PENDING;
use super::{
    Asm, BIT_IGNORE_CASE_UNICODE, BIT_UNICODE_MODE, COLON, COPY, ErrorLocals, FLAG_D, FLAG_G,
    FLAG_I, FLAG_M, FLAG_S, FLAG_U, FLAG_V, FLAG_Y, FLAGS_PREFIX, FLAGS_SUFFIX, OP_ANY, OP_ANY_ALL,
    OP_BACKREF, OP_BACKWARD, OP_BOL, OP_CHAR, OP_CLASS, OP_CLASS_STR, OP_CLEAR, OP_EOL, OP_JMP,
    OP_LOOK, OP_LOOK_END, OP_MATCH, OP_MOD, OP_NCLASS, OP_NWORDB, OP_POS_SET, OP_PROGRESS,
    OP_REG_SET, OP_REPEAT, OP_REPEAT_LAZY, OP_SAVE, OP_SPLIT, OP_STAR, OP_STAR_LAZY, OP_WORDB,
    PROG_BITS, PROG_CLASSES, PROG_CODE, PROG_CODE_LEN, PROG_DATA, PROG_NAMES, PROG_NCAP,
    PROG_NREGS, PROG_STRINGS, PROGRAM_FLAGS, RAW_DATA, SLASH, SYNTAX_PREFIX, alloc_raw, m8, m32,
    m64, raise, tables_unreachable,
};

/// An error of the pattern: `SyntaxError: Invalid regular expression: /…/…: <reason>`.
pub(super) const E_SYNTAX: i32 = 0;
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
    prog: ROOT_BASE, text: ROOT_BASE, nt: ROOT_BASE, sb: ROOT_BASE, mkb: ROOT_BASE,
    ps: ROOT_BASE,
    num: RAW_I64, num2: RAW_I64, num3: RAW_I64, e64: RAW_I64, prev: RAW_I64,
    bits: RAW_I32, umode: RAW_I32, icase: RAW_I32, wext: RAW_I32, len: RAW_I32, w: RAW_I32,
    i: RAW_I32, c: RAW_I32, t: RAW_I32, x: RAW_I32, y: RAW_I32, z: RAW_I32, k: RAW_I32,
    n: RAW_I32, ncap: RAW_I32, gnum: RAW_I32, nmax: RAW_I32, raddr: RAW_I32, nn: RAW_I32,
    nr: RAW_I32, alt: RAW_I32, tail: RAW_I32, open: RAW_I32, qok: RAW_I32, lo: RAW_I32,
    hi: RAW_I32, esc: RAW_I32, cesc: RAW_I32, cneg: RAW_I32, cfirst: RAW_I32, pc: RAW_I32,
    csp: RAW_I32, plcap: RAW_I32, plused: RAW_I32, clcap: RAW_I32, m: RAW_I32, m0: RAW_I32,
    nregs: RAW_I32, fk: RAW_I32, f1: RAW_I32, f2: RAW_I32, f3: RAW_I32, qch: RAW_I32,
    qmin: RAW_I32, qmax: RAW_I32, qlazy: RAW_I32, cls: RAW_I32, j: RAW_I32,
    r: RAW_I32, rec: RAW_I32, start: RAW_I32, rlen: RAW_I32, stride: RAW_I32, delta: RAW_I32,
    cpv: RAW_I32, tbl: RAW_I32, nrun: RAW_I32, gap: RAW_I32, pb: RAW_I32, out: RAW_I32,
    blo: RAW_I32, bhi: RAW_I32, reason: RAW_I32, ekind: RAW_I32, dir: RAW_I32, opc: RAW_I32,
    nrec: RAW_I32, nfin: RAW_I32, nlen: RAW_I32, md: RAW_I32,
    vmode: RAW_I32, hs: RAW_I32, lv: RAW_I32, sel: RAW_I32, pstart: RAW_I32, pend: RAW_I32,
    vstart: RAW_I32, vend: RAW_I32, qh: RAW_I32, qn: RAW_I32,
    ij: RAW_I32, ijend: RAW_I32, ilo: RAW_I32, ihi: RAW_I32, seg: RAW_I32, sn: RAW_I32,
    sbcap: RAW_I32, mk: RAW_I32, sa: RAW_I32, sbb: RAW_I32, na: RAW_I32, nbr: RAW_I32,
    pa: RAW_I32, pq: RAW_I32, wq: RAW_I32, prv: RAW_I32, sbase: RAW_I32, scount: RAW_I32,
    strs: RAW_I32, pscap: RAW_I32, psused: RAW_I32, dp: RAW_I32, dend: RAW_I32, dk: RAW_I32,
    dcp: RAW_I32, dlen: RAW_I32, dval: RAW_I32, dmask: RAW_I32, dflag: RAW_I32, da: RAW_I32,
    db: RAW_I32, did: RAW_I32, vb: RAW_I32, vsh: RAW_I32, sr: RAW_I32, sw: RAW_I32,
    sq: RAW_I32, sk: RAW_I32, sfound: RAW_I32, sn1: RAW_I32, cur: RAW_I32, nxt: RAW_I32,
    sta: RAW_I32, stb: RAW_I32,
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
        LocalGet(l.bits), I32Const(FLAG_U | FLAG_V), I32And, I32Const(0), I32Ne, LocalSet(l.umode),
        LocalGet(l.bits), I32Const(FLAG_V), I32And, I32Const(0), I32Ne, LocalSet(l.vmode),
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
    // The compile-time parser's verdict (design §3.6).
    wasm!(a;
        LocalSet(l.w),
        LocalGet(l.src), LocalGet(l.bits), Call(cx.helpers.rx_validate()), LocalTee(l.reason),
        I32Const(VALIDATE_PENDING), I32Eq,
    );
    a.br_if(cx.oom);
    wasm!(a;
        LocalGet(l.reason), If(BlockType::Empty),
        I32Const(E_SYNTAX), LocalSet(l.ekind),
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
    // The set-evaluation marks (at most one per class item), the string
    // stack and the string-set pool (design §5.9).
    alloc(
        a,
        cx,
        l.mkb,
        |a| wasm!(a; LocalGet(l.nr), I32Const(3), I32Shl, I32Const(8), I32Add),
    );
    wasm!(a;
        I32Const(64), LocalSet(l.sbcap), I32Const(64), LocalSet(l.pscap), I32Const(0), LocalSet(l.psused),
    );
    alloc(
        a,
        cx,
        l.sb,
        |a| wasm!(a; LocalGet(l.sbcap), I32Const(2), I32Shl),
    );
    alloc(a, cx, l.ps, |a| wasm!(a; LocalGet(l.pscap)));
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
    // A class that may hold strings: `CLASS_STR class set` when it does.
    is(a, N_CLASS_STR);
    wasm!(a; LocalGet(l.pc), LocalSet(l.opc));
    build_class(a, cx, l.f1);
    wasm!(a; LocalGet(l.strs), I32Const(0), I32GeS, If(BlockType::Empty));
    word_const(a, l, OP_CLASS_STR);
    word_local(a, l, l.cls);
    word_local(a, l, l.strs);
    wasm!(a; Else);
    word_const(a, l, OP_CLASS);
    word_local(a, l, l.cls);
    wasm!(a; End);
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

/// Append the constant ranges to the class scratch (room reserved).
fn push_ranges(a: &mut Asm<'_>, l: &Locals, ranges: &[(u32, u32)]) {
    for &(lo, hi) in ranges {
        wasm!(a;
            LocalGet(l.cl), LocalGet(l.m), I32Const(3), I32Shl, I32Add,
            I64Const((i64::from(hi) << 32) | i64::from(lo)), I64Store(m64(8)),
            LocalGet(l.m), I32Const(1), I32Add, LocalSet(l.m),
        );
    }
}

/// Make room in the class scratch for the extra ranges `extra` pushes
/// (`extra` must not read `n` or `pb`).
fn reserve_ranges(a: &mut Asm<'_>, cx: &Ctx<'_>, extra: impl Fn(&mut Asm<'_>)) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.m));
    extra(a);
    wasm!(a;
        I32Add, LocalTee(l.n), LocalGet(l.clcap), I32GtU,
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

/// Append the range `lo ..= hi` (pushed by `lo`, `hi`; neither may read
/// `n` or `pb`).
fn push_range(a: &mut Asm<'_>, cx: &Ctx<'_>, lo: impl Fn(&mut Asm<'_>), hi: impl Fn(&mut Asm<'_>)) {
    let l = &cx.l;
    reserve_ranges(a, cx, |a| wasm!(a; I32Const(1)));
    wasm!(a; LocalGet(l.cl), LocalGet(l.m), I32Const(3), I32Shl, I32Add);
    lo(a);
    wasm!(a; I64ExtendI32U);
    hi(a);
    wasm!(a;
        I64ExtendI32U, I64Const(32), I64Shl, I64Or, I64Store(m64(8)),
        LocalGet(l.m), I32Const(1), I32Add, LocalSet(l.m),
    );
}

/// Append the range `dcp .. dcp + dlen` (a decoded run).
fn push_run(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    push_range(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.dcp)),
        |a| wasm!(a; LocalGet(l.dcp), LocalGet(l.dlen), I32Add, I32Const(1), I32Sub),
    );
}

/// Make room on the string stack for the extra words `extra` pushes
/// (`extra` must not read `n` or `pb`).
fn reserve_words(a: &mut Asm<'_>, cx: &Ctx<'_>, extra: impl Fn(&mut Asm<'_>)) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.sn));
    extra(a);
    wasm!(a;
        I32Add, LocalTee(l.n), LocalGet(l.sbcap), I32GtU,
        If(BlockType::Empty),
        LocalGet(l.sbcap), I32Const(1), I32Shl, LocalTee(l.sbcap),
        LocalGet(l.n), LocalGet(l.sbcap), LocalGet(l.n), I32GtU, Select, LocalSet(l.sbcap),
        LocalGet(l.sb), LocalSet(l.pb),
    );
    alloc(
        a,
        cx,
        l.sb,
        |a| wasm!(a; LocalGet(l.sbcap), I32Const(2), I32Shl),
    );
    wasm!(a;
        LocalGet(l.sb), I32Const(RAW_DATA), I32Add,
        LocalGet(l.pb), I32Const(RAW_DATA), I32Add,
        LocalGet(l.sn), I32Const(2), I32Shl,
        COPY,
        End,
    );
}

/// Push the address of string-stack word `index` (i32 local, plus
/// `offset` words) before the data offset.
fn word_at(a: &mut Asm<'_>, l: &Locals, index: u32) {
    wasm!(a; LocalGet(l.sb), LocalGet(index), I32Const(2), I32Shl, I32Add);
}

/// Push the word the value `value` pushes onto the string stack (room
/// reserved).
fn push_word(a: &mut Asm<'_>, l: &Locals, value: impl Fn(&mut Asm<'_>)) {
    word_at(a, l, l.sn);
    value(a);
    wasm!(a; I32Store(m32(8)), LocalGet(l.sn), I32Const(1), I32Add, LocalSet(l.sn));
}

/// `c` = its canonical form under `i` (strings of a `v`-mode class, design
/// §5.9).
fn fold_char(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a;
        LocalGet(l.icase), If(BlockType::Empty),
        LocalGet(l.c), I32Const(1), Call(cx.helpers.rx_canon()), LocalSet(l.c),
        End,
    );
}

/// Build the class of node `index` into the pool (design §5.6, §5.9): run
/// its items (the postfix set program of [`parse`]) over the range scratch
/// `cl` (`m` ranges) and the string stack `sb` (`sn` words, each string
/// `n` then its code points), then sort and merge the ranges into the
/// pool and the strings into the string-set pool. `cls` = the class's
/// program offset, `strs` = its string set's pool offset (`-1`: none).
///
/// Under `i` a set holds each member's canonical form (case images added):
/// outside `v` once for the whole class (a `\P{…}` complements first, as
/// `CharacterComplement` before the matcher's `Canonicalize`); in `v` mode
/// for every operand as it is pushed, before any complement, intersection
/// or subtraction (the operands' `MaybeSimpleCaseFolding`), and strings are
/// folded code point by code point.
fn build_class(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32) {
    let l = &cx.l;
    node_get(a, cx, index, B);
    wasm!(a; LocalTee(l.ij));
    node_get(a, cx, index, C);
    wasm!(a;
        I32Add, LocalSet(l.ijend),
        I32Const(0), LocalSet(l.m), I32Const(0), LocalSet(l.sn), I32Const(0), LocalSet(l.mk),
        I32Const(-1), LocalSet(l.strs),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.ij), LocalGet(l.ijend), I32GeU);
    a.br_if(done);
    wasm!(a;
        LocalGet(l.raddr), LocalGet(l.ij), I32Const(3), I32Shl, I32Add, LocalTee(l.t),
        I32Load(m32(0)), LocalSet(l.ilo),
        LocalGet(l.t), I32Load(m32(4)), LocalSet(l.ihi),
        LocalGet(l.ij), I32Const(1), I32Add, LocalSet(l.ij),
        LocalGet(l.m), LocalSet(l.seg),
    );
    class_item(a, cx);
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(l.icase), LocalGet(l.vmode), I32Eqz, I32And, If(BlockType::Empty),
        I32Const(0), LocalSet(l.seg),
    );
    case_images(a, cx, l.seg);
    wasm!(a; End);
    to_pool(a, cx);
    wasm!(a; LocalGet(l.sn), If(BlockType::Empty));
    string_pool(a, cx);
    wasm!(a; End);
}

/// Push whether the current item's tag is `tag`.
fn tag_is(a: &mut Asm<'_>, l: &Locals, tag: i32) {
    wasm!(a; LocalGet(l.ilo), I32Const(ITEM_TAG), I32And, I32Const(tag), I32Eq);
}

/// The case images of the operand pushed from `seg` on, in `v` mode under
/// `i`.
fn operand_images(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.vmode), LocalGet(l.icase), I32And, If(BlockType::Empty));
    case_images(a, cx, l.seg);
    wasm!(a; End);
}

/// Push the address of mark `index` (i32 local) before the data offset.
fn mark_at(a: &mut Asm<'_>, l: &Locals, index: impl Fn(&mut Asm<'_>)) {
    wasm!(a; LocalGet(l.mkb));
    index(a);
    wasm!(a; I32Const(3), I32Shl, I32Add);
}

/// Run one class item (`ilo`, `ihi`; `seg` = `m` before it).
fn class_item(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; Block(BlockType::Empty));
    let done = a.label();
    wasm!(a; LocalGet(l.ilo), I32Const(0), I32GeS, If(BlockType::Empty));
    push_range(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.ilo)),
        |a| wasm!(a; LocalGet(l.ihi)),
    );
    operand_images(a, cx);
    a.br(done);
    wasm!(a; End);
    tag_is(a, l, 0);
    wasm!(a; If(BlockType::Empty));
    escape_item(a, cx);
    operand_images(a, cx);
    a.br(done);
    wasm!(a; End);
    tag_is(a, l, ITEM_PROP);
    wasm!(a; If(BlockType::Empty));
    decode_property(a, cx);
    wasm!(a; LocalGet(l.ilo), I32Const(1), I32And, If(BlockType::Empty));
    operand_images(a, cx);
    complement(a, cx, l.seg);
    wasm!(a; Else);
    operand_images(a, cx);
    wasm!(a; End);
    a.br(done);
    wasm!(a; End);
    tag_is(a, l, ITEM_STR);
    wasm!(a; If(BlockType::Empty));
    reserve_words(a, cx, |a| wasm!(a; LocalGet(l.ihi), I32Const(1), I32Add));
    push_word(a, l, |a| wasm!(a; LocalGet(l.ihi)));
    wasm!(a; LocalGet(l.ihi), LocalSet(l.sq), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (chars_done, chars) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.sq), I32Eqz,
    );
    a.br_if(chars_done);
    wasm!(a;
        LocalGet(l.raddr), LocalGet(l.ij), I32Const(3), I32Shl, I32Add, I32Load(m32(0)), LocalSet(l.c),
        LocalGet(l.ij), I32Const(1), I32Add, LocalSet(l.ij),
    );
    fold_char(a, cx);
    push_word(a, l, |a| wasm!(a; LocalGet(l.c)));
    wasm!(a; LocalGet(l.sq), I32Const(1), I32Sub, LocalSet(l.sq));
    a.br(chars);
    wasm!(a; End, End);
    a.br(done);
    wasm!(a; End);
    tag_is(a, l, ITEM_MARK);
    wasm!(a; If(BlockType::Empty));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk)));
    wasm!(a; LocalGet(l.m), I32Store(m32(8)));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk)));
    wasm!(a; LocalGet(l.sn), I32Store(m32(12)), LocalGet(l.mk), I32Const(1), I32Add, LocalSet(l.mk));
    a.br(done);
    wasm!(a; End);
    tag_is(a, l, ITEM_INTER);
    tag_is(a, l, ITEM_SUB);
    wasm!(a; I32Or, If(BlockType::Empty));
    set_operation(a, cx);
    a.br(done);
    wasm!(a; End);
    tag_is(a, l, ITEM_COMPL);
    tag_is(a, l, ITEM_DROP);
    wasm!(a;
        I32Or, If(BlockType::Empty),
        LocalGet(l.mk), I32Const(1), I32Sub, LocalSet(l.mk),
    );
    tag_is(a, l, ITEM_COMPL);
    wasm!(a; If(BlockType::Empty));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk)));
    wasm!(a; I32Load(m32(8)), LocalSet(l.seg));
    complement(a, cx, l.seg);
    wasm!(a; End, End, End);
}

/// A class escape item (`ilo` = `ESCAPE | letter`): its ranges.
fn escape_item(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    reserve_ranges(a, cx, |a| wasm!(a; I32Const(16)));
    for letter in *b"dDsSwW" {
        let plain = escape_ranges(letter, false, false);
        let unicode = escape_ranges(letter, true, false);
        let extended = escape_ranges(letter, true, true);
        wasm!(a;
            LocalGet(l.ilo), I32Const(0xFF), I32And, I32Const(i32::from(letter)), I32Eq,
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
}

/// `&&` / `--`: the right operand from the top mark (popped) on, the left
/// one from the mark below it: both become their intersection or
/// difference, ranges and strings (design §5.9).
fn set_operation(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    if tables_unreachable(a, cx.helpers) {
        return;
    }
    let l = &cx.l;
    wasm!(a; LocalGet(l.mk), I32Const(1), I32Sub, LocalSet(l.mk));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk)));
    wasm!(a; I32Load(m32(8)), LocalSet(l.sbb));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk)));
    wasm!(a; I32Load(m32(12)), LocalSet(l.stb));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk), I32Const(1), I32Sub));
    wasm!(a; I32Load(m32(8)), LocalSet(l.sa));
    mark_at(a, l, |a| wasm!(a; LocalGet(l.mk), I32Const(1), I32Sub));
    wasm!(a; I32Load(m32(12)), LocalSet(l.sta));
    tag_is(a, l, ITEM_SUB);
    wasm!(a; If(BlockType::Empty));
    complement(a, cx, l.sbb);
    wasm!(a; End);
    intersect(a, cx, l.sa, l.sbb);
    tag_is(a, l, ITEM_INTER);
    wasm!(a; LocalSet(l.dflag));
    filter_strings(a, cx);
}

/// Keep the strings of `sta .. stb` found (`dflag` = `1`) or not found
/// (`0`) among the strings of `stb .. sn`, and drop the latter.
fn filter_strings(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let get = |a: &mut Asm<'_>, index: &dyn Fn(&mut Asm<'_>)| {
        wasm!(a; LocalGet(l.sb));
        index(a);
        wasm!(a; I32Const(2), I32Shl, I32Add, I32Load(m32(8)));
    };
    wasm!(a;
        LocalGet(l.sta), LocalSet(l.sr), LocalGet(l.sta), LocalSet(l.sw),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.sr), LocalGet(l.stb), I32GeU);
    a.br_if(done);
    get(a, &|a| wasm!(a; LocalGet(l.sr)));
    wasm!(a;
        LocalSet(l.sn1), I32Const(0), LocalSet(l.sfound), LocalGet(l.stb), LocalSet(l.sq),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (scanned, scan) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.sq), LocalGet(l.sn), I32GeU, LocalGet(l.sfound), I32Or);
    a.br_if(scanned);
    get(a, &|a| wasm!(a; LocalGet(l.sq)));
    wasm!(a;
        LocalGet(l.sn1), I32Eq, If(BlockType::Empty),
        I32Const(1), LocalSet(l.sfound), I32Const(1), LocalSet(l.sk),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (compared, compare) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.sk), LocalGet(l.sn1), I32GtU);
    a.br_if(compared);
    get(a, &|a| wasm!(a; LocalGet(l.sr), LocalGet(l.sk), I32Add));
    get(a, &|a| wasm!(a; LocalGet(l.sq), LocalGet(l.sk), I32Add));
    wasm!(a; I32Ne, If(BlockType::Empty), I32Const(0), LocalSet(l.sfound));
    a.br(compared);
    wasm!(a; End, LocalGet(l.sk), I32Const(1), I32Add, LocalSet(l.sk));
    a.br(compare);
    wasm!(a; End, End, End);
    get(a, &|a| wasm!(a; LocalGet(l.sq)));
    wasm!(a; LocalGet(l.sq), I32Add, I32Const(1), I32Add, LocalSet(l.sq));
    a.br(scan);
    wasm!(a; End, End, LocalGet(l.sfound), LocalGet(l.dflag), I32Eq, If(BlockType::Empty));
    word_at(a, l, l.sw);
    wasm!(a; I32Const(RAW_DATA), I32Add);
    word_at(a, l, l.sr);
    wasm!(a;
        I32Const(RAW_DATA), I32Add,
        LocalGet(l.sn1), I32Const(1), I32Add, I32Const(2), I32Shl, COPY,
        LocalGet(l.sw), LocalGet(l.sn1), I32Add, I32Const(1), I32Add, LocalSet(l.sw),
        End,
        LocalGet(l.sr), LocalGet(l.sn1), I32Add, I32Const(1), I32Add, LocalSet(l.sr),
    );
    a.br(again);
    wasm!(a; End, End, LocalGet(l.sw), LocalSet(l.sn));
}

/// Sort and merge the ranges `from .. to` (i32 locals) in place: `out` =
/// how many remain at `from`.
fn normalize(a: &mut Asm<'_>, l: &Locals, from: u32, to: u32) {
    wasm!(a;
        LocalGet(l.cl), LocalGet(from), I32Const(3), I32Shl, I32Add, LocalSet(l.sbase),
        LocalGet(to), LocalGet(from), I32Sub, LocalSet(l.scount),
    );
    sort_ranges(a, l);
    let at = |a: &mut Asm<'_>, index: u32| {
        wasm!(a; LocalGet(l.sbase), LocalGet(index), I32Const(3), I32Shl, I32Add);
    };
    wasm!(a;
        I32Const(0), LocalSet(l.out), I32Const(0), LocalSet(l.j), I32Const(0), LocalSet(l.hi),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.scount), I32GeU);
    a.br_if(done);
    at(a, l.j);
    wasm!(a;
        I64Load(m64(8)), LocalTee(l.e64), I32WrapI64, LocalSet(l.blo),
        LocalGet(l.e64), I64Const(32), I64ShrU, I32WrapI64, LocalSet(l.bhi),
        LocalGet(l.out), I32Const(0), I32Ne, LocalGet(l.blo), LocalGet(l.hi), I32Const(1), I32Add,
        I32LeU, I32And,
        If(BlockType::Empty),
        LocalGet(l.bhi), LocalGet(l.hi), I32GtU, If(BlockType::Empty),
        LocalGet(l.bhi), LocalSet(l.hi),
    );
    at(a, l.out);
    wasm!(a; LocalGet(l.hi), I32Store(m32(4)), End, Else);
    at(a, l.out);
    wasm!(a;
        LocalGet(l.e64), I64Store(m64(8)),
        LocalGet(l.out), I32Const(1), I32Add, LocalSet(l.out),
        LocalGet(l.bhi), LocalSet(l.hi),
        End,
        LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j),
    );
    a.br(again);
    wasm!(a; End, End);
}

/// Store the range `lo ..= hi` (pushed) at scratch index `at` (i32 local)
/// and step `at`.
fn store_range(
    a: &mut Asm<'_>,
    l: &Locals,
    at: u32,
    lo: &dyn Fn(&mut Asm<'_>),
    hi: &dyn Fn(&mut Asm<'_>),
) {
    wasm!(a; LocalGet(l.cl), LocalGet(at), I32Const(3), I32Shl, I32Add);
    lo(a);
    wasm!(a; I64ExtendI32U);
    hi(a);
    wasm!(a;
        I64ExtendI32U, I64Const(32), I64Shl, I64Or, I64Store(m64(8)),
        LocalGet(at), I32Const(1), I32Add, LocalSet(at),
    );
}

/// Replace the ranges from `from` (i32 local) on by their complement in
/// `U+0000 ..= U+10FFFF` (`CharacterComplement`; only `u` / `v` complement).
fn complement(a: &mut Asm<'_>, cx: &Ctx<'_>, from: u32) {
    let l = &cx.l;
    normalize(a, l, from, l.m);
    wasm!(a; LocalGet(from), LocalGet(l.out), I32Add, LocalSet(l.m));
    reserve_ranges(a, cx, |a| wasm!(a; I32Const(1)));
    wasm!(a;
        I32Const(0), LocalSet(l.prv), LocalGet(from), LocalSet(l.wq), LocalGet(from), LocalSet(l.j),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.j), LocalGet(l.m), I32GeU,
    );
    a.br_if(done);
    wasm!(a;
        LocalGet(l.cl), LocalGet(l.j), I32Const(3), I32Shl, I32Add, I64Load(m64(8)), LocalTee(l.e64),
        I32WrapI64, LocalSet(l.blo),
        LocalGet(l.e64), I64Const(32), I64ShrU, I32WrapI64, LocalSet(l.bhi),
        LocalGet(l.blo), LocalGet(l.prv), I32GtU, If(BlockType::Empty),
    );
    store_range(
        a,
        l,
        l.wq,
        &|a| wasm!(a; LocalGet(l.prv)),
        &|a| wasm!(a; LocalGet(l.blo), I32Const(1), I32Sub),
    );
    wasm!(a;
        End,
        LocalGet(l.bhi), I32Const(1), I32Add, LocalSet(l.prv),
        LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j),
    );
    a.br(again);
    wasm!(a; End, End, LocalGet(l.prv), I32Const(0x10_FFFF), I32LeU, If(BlockType::Empty));
    store_range(
        a,
        l,
        l.wq,
        &|a| wasm!(a; LocalGet(l.prv)),
        &|a| wasm!(a; I32Const(0x10_FFFF)),
    );
    wasm!(a; End, LocalGet(l.wq), LocalSet(l.m));
}

/// Replace the ranges `left ..` and `right ..` (i32 locals, `left <=
/// right`) by their intersection, from `left` on.
fn intersect(a: &mut Asm<'_>, cx: &Ctx<'_>, left: u32, right: u32) {
    let l = &cx.l;
    normalize(a, l, right, l.m);
    wasm!(a; LocalGet(l.out), LocalSet(l.nbr), LocalGet(right), LocalGet(l.out), I32Add, LocalSet(l.m));
    normalize(a, l, left, right);
    wasm!(a; LocalGet(l.out), LocalSet(l.na));
    reserve_ranges(a, cx, |a| wasm!(a; LocalGet(l.na), LocalGet(l.nbr), I32Add));
    wasm!(a;
        LocalGet(left), LocalSet(l.pa), LocalGet(right), LocalSet(l.pq), LocalGet(l.m), LocalSet(l.wq),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.pa), LocalGet(left), LocalGet(l.na), I32Add, I32GeU,
        LocalGet(l.pq), LocalGet(l.m), I32GeU, I32Or,
    );
    a.br_if(done);
    wasm!(a;
        LocalGet(l.cl), LocalGet(l.pa), I32Const(3), I32Shl, I32Add, I64Load(m64(8)), LocalSet(l.e64),
        LocalGet(l.cl), LocalGet(l.pq), I32Const(3), I32Shl, I32Add, I64Load(m64(8)), LocalSet(l.prev),
        // `blo` / `bhi` = the overlap, `hi` / `lo` = the two ends.
        LocalGet(l.e64), I32WrapI64, LocalTee(l.blo), LocalGet(l.prev), I32WrapI64, LocalTee(l.lo),
        LocalGet(l.blo), LocalGet(l.lo), I32GtU, Select, LocalSet(l.blo),
        LocalGet(l.e64), I64Const(32), I64ShrU, I32WrapI64, LocalTee(l.hi),
        LocalGet(l.prev), I64Const(32), I64ShrU, I32WrapI64, LocalTee(l.lo),
        LocalGet(l.hi), LocalGet(l.lo), I32LtU, Select, LocalSet(l.bhi),
        LocalGet(l.blo), LocalGet(l.bhi), I32LeU, If(BlockType::Empty),
    );
    store_range(
        a,
        l,
        l.wq,
        &|a| wasm!(a; LocalGet(l.blo)),
        &|a| wasm!(a; LocalGet(l.bhi)),
    );
    wasm!(a;
        End,
        LocalGet(l.hi), LocalGet(l.lo), I32LtU, If(BlockType::Empty),
        LocalGet(l.pa), I32Const(1), I32Add, LocalSet(l.pa),
        Else,
        LocalGet(l.pq), I32Const(1), I32Add, LocalSet(l.pq),
        End,
    );
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(l.cl), I32Const(RAW_DATA), I32Add, LocalGet(left), I32Const(3), I32Shl, I32Add,
        LocalGet(l.cl), I32Const(RAW_DATA), I32Add, LocalGet(l.m), I32Const(3), I32Shl, I32Add,
        LocalGet(l.wq), LocalGet(l.m), I32Sub, I32Const(3), I32Shl,
        COPY,
        LocalGet(left), LocalGet(l.wq), I32Add, LocalGet(l.m), I32Sub, LocalSet(l.m),
    );
}

/// Under `i`: add `Canonicalize(c)` for every mapped `c` of every range of
/// the scratch from index `from` (i32 local) on, so the set holds the
/// canonical form of each member (design §5.6). The
/// mappings are runs `(start: u24, len: u8, delta: i32, stride: u8)`:
/// `FOLD` under `u`, else the single-scalar uppercase runs (`CASE_UPPER`,
/// the first Unicode table) with the non-unicode exceptions.
fn case_images(a: &mut Asm<'_>, cx: &Ctx<'_>, from: u32) {
    let l = &cx.l;
    let upper_runs = i32::try_from(CASE_UPPER.len()).unwrap_or(0) / FOLD_RECORD;
    wasm!(a;
        GlobalGet(RX_FOLD_GLOBAL), I32Const(RAW_DATA), I32Add, I32Const(cx.helpers.unicode),
        LocalGet(l.umode), Select, LocalSet(l.tbl),
        I32Const(fold_runs()), I32Const(upper_runs), LocalGet(l.umode), Select, LocalSet(l.nrun),
        LocalGet(l.m), LocalSet(l.m0), LocalGet(from), LocalSet(l.j),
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
    reserve_ranges(a, cx, |a| wasm!(a; I32Const(1)));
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

/// Shell sort the `scount` ranges at `sbase` (an address before the data
/// offset) by `lo`.
fn sort_ranges(a: &mut Asm<'_>, l: &Locals) {
    let at = |a: &mut Asm<'_>, index: u32| {
        wasm!(a; LocalGet(l.sbase), LocalGet(index), I32Const(3), I32Shl, I32Add);
    };
    wasm!(a;
        LocalGet(l.scount), I32Const(1), I32ShrU, LocalSet(l.gap),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (gaps_done, next_gap) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.gap), I32Eqz,
    );
    a.br_if(gaps_done);
    wasm!(a; LocalGet(l.gap), LocalSet(l.i), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (items_done, next_item) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.i), LocalGet(l.scount), I32GeU);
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

/// `out` = the unsigned LEB128 varint at `dp` (`dp` past it).
fn varint(a: &mut Asm<'_>, l: &Locals, out: u32) {
    wasm!(a;
        I32Const(0), LocalSet(out), I32Const(0), LocalSet(l.vsh),
        Loop(BlockType::Empty),
        LocalGet(l.dp), I32Load8U(m8(0)), LocalSet(l.vb),
        LocalGet(l.dp), I32Const(1), I32Add, LocalSet(l.dp),
        LocalGet(out), LocalGet(l.vb), I32Const(0x7F), I32And, LocalGet(l.vsh), I32Shl, I32Or,
        LocalSet(out),
        LocalGet(l.vsh), I32Const(7), I32Add, LocalSet(l.vsh),
        LocalGet(l.vb), I32Const(0x80), I32And, BrIf(0),
        End,
    );
}

/// A little-endian u32 at the address pushed (any alignment).
const fn unaligned(offset: u32) -> wasm_encoder::MemArg {
    wasm_encoder::MemArg {
        offset: offset as u64,
        align: 0,
        memory_index: 0,
    }
}

/// Push the ranges of an inversion list at `dp` (data layout in
/// `emit/regexp/data.rs`): at most `dk` pairs, and none past `dend`.
fn inversion(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; I32Const(0), LocalSet(l.dcp), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dk), I32Eqz, LocalGet(l.dp), LocalGet(l.dend), I32GeU, I32Or);
    a.br_if(done);
    varint(a, l, l.dlen);
    wasm!(a; LocalGet(l.dcp), LocalGet(l.dlen), I32Add, LocalSet(l.dcp));
    varint(a, l, l.dlen);
    push_run(a, cx);
    wasm!(a;
        LocalGet(l.dcp), LocalGet(l.dlen), I32Add, LocalSet(l.dcp),
        LocalGet(l.dk), I32Const(1), I32Sub, LocalSet(l.dk),
    );
    a.br(again);
    wasm!(a; End, End);
}

/// Push the runs `(len: varint, value: u8)` of the `GC` (`gc`, value
/// `id` by its leaf mask) or `SC` table (value = `id`) covering the code
/// space (`tbl` = the property block's data).
fn run_ranges(a: &mut Asm<'_>, cx: &Ctx<'_>, gc: bool, id: &dyn Fn(&mut Asm<'_>)) {
    let l = &cx.l;
    wasm!(a;
        LocalGet(l.tbl), LocalGet(l.tbl), I32Load(unaligned(if gc { 0 } else { 4 })), I32Add,
        LocalSet(l.dp),
    );
    if gc {
        wasm!(a; LocalGet(l.dp));
        id(a);
        wasm!(a;
            I32Const(2), I32Shl, I32Add, I32Load(unaligned(1)), LocalSet(l.dmask),
            LocalGet(l.dp), LocalGet(l.dp), I32Load8U(m8(0)), I32Const(2), I32Shl, I32Add, I32Const(1),
            I32Add, LocalSet(l.dp),
        );
    }
    wasm!(a; I32Const(0), LocalSet(l.dcp), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dcp), I32Const(0x10_FFFF), I32GtU);
    a.br_if(done);
    varint(a, l, l.dlen);
    wasm!(a;
        LocalGet(l.dlen), I32Eqz,
    );
    a.br_if(done);
    wasm!(a;
        LocalGet(l.dp), I32Load8U(m8(0)), LocalSet(l.dval),
        LocalGet(l.dp), I32Const(1), I32Add, LocalSet(l.dp),
    );
    if gc {
        wasm!(a; LocalGet(l.dmask), LocalGet(l.dval), I32ShrU, I32Const(1), I32And);
    } else {
        wasm!(a; LocalGet(l.dval));
        id(a);
        wasm!(a; I32Eq);
    }
    wasm!(a; If(BlockType::Empty));
    push_run(a, cx);
    wasm!(a; End, LocalGet(l.dcp), LocalGet(l.dlen), I32Add, LocalSet(l.dcp));
    a.br(again);
    wasm!(a; End, End);
}

/// One pass over the `SCX` ranges: every range (`dflag` = `0`), or those
/// whose script set holds `did` (`1`).
fn scx_pass(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a;
        LocalGet(l.tbl), LocalGet(l.tbl), I32Load(unaligned(8)), I32Add, LocalSet(l.dp),
        LocalGet(l.tbl), LocalGet(l.tbl), I32Load(unaligned(12)), I32Add, LocalSet(l.dend),
    );
    varint(a, l, l.dk);
    // `pa` = the set pool; skip it.
    wasm!(a; LocalGet(l.dp), LocalSet(l.pa), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (skipped, skip) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dk), I32Eqz);
    a.br_if(skipped);
    wasm!(a;
        LocalGet(l.dp), LocalGet(l.dp), I32Load8U(m8(0)), I32Add, I32Const(1), I32Add, LocalSet(l.dp),
        LocalGet(l.dk), I32Const(1), I32Sub, LocalSet(l.dk),
    );
    a.br(skip);
    wasm!(a; End, End, I32Const(0), LocalSet(l.dcp), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dp), LocalGet(l.dend), I32GeU);
    a.br_if(done);
    varint(a, l, l.dlen);
    wasm!(a; LocalGet(l.dcp), LocalGet(l.dlen), I32Add, LocalSet(l.dcp));
    varint(a, l, l.dlen);
    varint(a, l, l.dval);
    // `sfound` = whether to push: always, or when set `dval` holds `did`.
    wasm!(a; LocalGet(l.dflag), I32Eqz, LocalSet(l.sfound), LocalGet(l.dflag), If(BlockType::Empty));
    wasm!(a; LocalGet(l.pa), LocalSet(l.pq), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (found, walk) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dval), I32Eqz);
    a.br_if(found);
    wasm!(a;
        LocalGet(l.pq), LocalGet(l.pq), I32Load8U(m8(0)), I32Add, I32Const(1), I32Add, LocalSet(l.pq),
        LocalGet(l.dval), I32Const(1), I32Sub, LocalSet(l.dval),
    );
    a.br(walk);
    wasm!(a;
        End, End,
        LocalGet(l.pq), I32Load8U(m8(0)), LocalSet(l.sk),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (scanned, scan) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.sk), I32Eqz);
    a.br_if(scanned);
    wasm!(a;
        LocalGet(l.pq), LocalGet(l.sk), I32Add, I32Load8U(m8(0)), LocalGet(l.did), I32Eq,
        If(BlockType::Empty), I32Const(1), LocalSet(l.sfound), End,
        LocalGet(l.sk), I32Const(1), I32Sub, LocalSet(l.sk),
    );
    a.br(scan);
    wasm!(a; End, End, End, LocalGet(l.sfound), If(BlockType::Empty));
    push_run(a, cx);
    wasm!(a; End, LocalGet(l.dcp), LocalGet(l.dlen), I32Add, LocalSet(l.dcp));
    a.br(again);
    wasm!(a; End, End);
}

/// A property item (`ihi` = kind and id, design §5.8): push its ranges
/// (and, for a property of strings, its strings), decoded from the tables
/// of `emit/regexp/data.rs`.
fn decode_property(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    if tables_unreachable(a, cx.helpers) {
        return;
    }
    let l = &cx.l;
    let kind_is = |a: &mut Asm<'_>, kind: i32| {
        wasm!(a;
            LocalGet(l.ihi), I32Const(PROP_SHIFT), I32ShrU, I32Const(kind), I32Eq, If(BlockType::Empty),
        );
    };
    wasm!(a; LocalGet(l.ihi), I32Const(0xFF), I32And, LocalSet(l.did), Block(BlockType::Empty));
    let done = a.label();
    kind_is(a, PROP_STRINGS);
    property_strings(a, cx);
    a.br(done);
    wasm!(a; End, Call(cx.helpers.rx_load_props()), LocalTee(l.tbl), I32Eqz);
    a.br_if(cx.oom);
    wasm!(a; LocalGet(l.tbl), I32Const(RAW_DATA), I32Add, LocalSet(l.tbl));
    let did = |a: &mut Asm<'_>| wasm!(a; LocalGet(l.did));
    kind_is(a, PROP_GC);
    run_ranges(a, cx, true, &did);
    a.br(done);
    wasm!(a; End);
    kind_is(a, PROP_SC);
    run_ranges(a, cx, false, &did);
    a.br(done);
    wasm!(a; End);
    // `scx = X`: the `SC` runs of `X`, minus every `SCX` range, plus the
    // `SCX` ranges whose set holds `X`.
    kind_is(a, PROP_SCX);
    wasm!(a; LocalGet(l.m), LocalSet(l.da));
    run_ranges(a, cx, false, &did);
    wasm!(a;
        LocalGet(l.m), LocalSet(l.db), I32Const(0), LocalSet(l.dflag),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (passes_done, pass) = (a.label() - 1, a.label());
    scx_pass(a, cx);
    wasm!(a; LocalGet(l.dflag));
    a.br_if(passes_done);
    complement(a, cx, l.db);
    intersect(a, cx, l.da, l.db);
    wasm!(a; I32Const(1), LocalSet(l.dflag));
    a.br(pass);
    wasm!(a; End, End);
    a.br(done);
    wasm!(a; End);
    for (id, lo, hi) in [(BINARY_ANY, 0, 0x10_FFFF), (BINARY_ASCII, 0, 0x7F)] {
        wasm!(a; LocalGet(l.did), I32Const(id), I32Eq, If(BlockType::Empty));
        push_range(
            a,
            cx,
            |a| wasm!(a; I32Const(lo)),
            |a| wasm!(a; I32Const(hi)),
        );
        a.br(done);
        wasm!(a; End);
    }
    wasm!(a;
        LocalGet(l.did), I32Const(BINARY_ASSIGNED), I32Eq, If(BlockType::Empty),
        LocalGet(l.m), LocalSet(l.da),
    );
    run_ranges(a, cx, true, &|a| wasm!(a; I32Const(gc_unassigned())));
    complement(a, cx, l.da);
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.tbl), LocalGet(l.tbl), I32Load(unaligned(12)), I32Add, LocalTee(l.dend),
        LocalGet(l.did), I32Const(2), I32Shl, I32Add, I32Load(unaligned(0)),
        LocalGet(l.dend), I32Add, LocalSet(l.dp),
        LocalGet(l.dend), LocalGet(l.did), I32Const(2), I32Shl, I32Add, I32Load(unaligned(4)),
        LocalGet(l.dend), I32Add, LocalSet(l.dend),
        I32Const(i32::MAX), LocalSet(l.dk),
    );
    inversion(a, cx);
    wasm!(a; End);
}

/// A property of strings (`did`; [`STRING_PARTS`] = the union of the
/// parts): push each part's single code points and strings.
fn property_strings(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; Call(cx.helpers.rx_load_strings()), LocalTee(l.tbl), I32Eqz);
    a.br_if(cx.oom);
    wasm!(a;
        LocalGet(l.tbl), I32Const(RAW_DATA), I32Add, LocalSet(l.tbl),
        I32Const(0), LocalGet(l.did), LocalGet(l.did), I32Const(STRING_PARTS), I32Eq, Select,
        LocalSet(l.da),
        I32Const(STRING_PARTS), LocalGet(l.did), I32Const(1), I32Add,
        LocalGet(l.did), I32Const(STRING_PARTS), I32Eq, Select, LocalSet(l.db),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (parts_done, part) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.da), LocalGet(l.db), I32GeU,
    );
    a.br_if(parts_done);
    wasm!(a;
        LocalGet(l.tbl), LocalGet(l.da), I32Const(2), I32Shl, I32Add, I32Load(unaligned(0)),
        LocalGet(l.tbl), I32Add, LocalSet(l.dp),
        LocalGet(l.tbl), LocalGet(l.da), I32Const(2), I32Shl, I32Add, I32Load(unaligned(4)),
        LocalGet(l.tbl), I32Add, LocalSet(l.dend),
    );
    varint(a, l, l.dk);
    inversion(a, cx);
    varint(a, l, l.dk);
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (strings_done, string) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dk), I32Eqz);
    a.br_if(strings_done);
    wasm!(a;
        LocalGet(l.dp), I32Load8U(m8(0)), LocalSet(l.dlen),
        LocalGet(l.dp), I32Const(1), I32Add, LocalSet(l.dp),
    );
    reserve_words(a, cx, |a| wasm!(a; LocalGet(l.dlen), I32Const(1), I32Add));
    push_word(a, l, |a| wasm!(a; LocalGet(l.dlen)));
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (chars_done, chars) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.dlen), I32Eqz);
    a.br_if(chars_done);
    varint(a, l, l.c);
    fold_char(a, cx);
    push_word(a, l, |a| wasm!(a; LocalGet(l.c)));
    wasm!(a; LocalGet(l.dlen), I32Const(1), I32Sub, LocalSet(l.dlen));
    a.br(chars);
    wasm!(a; End, End, LocalGet(l.dk), I32Const(1), I32Sub, LocalSet(l.dk));
    a.br(string);
    wasm!(a; End, End, LocalGet(l.da), I32Const(1), I32Add, LocalSet(l.da));
    a.br(part);
    wasm!(a; End, End);
}

/// Sort and merge the scratch into the pool as one class: `count`, then
/// the pairs. `cls` = its program offset.
fn to_pool(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; I32Const(0), LocalSet(l.seg));
    normalize(a, l, l.seg, l.m);
    // Make room for the class: `4 + 8 * m` bytes.
    wasm!(a;
        LocalGet(l.out), LocalSet(l.m),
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
        LocalGet(l.pl), I32Const(RAW_DATA), I32Add, LocalGet(l.plused), I32Add, LocalTee(l.pb),
        LocalGet(l.m), I32Store(m32(0)),
        LocalGet(l.pb), I32Const(4), I32Add,
        LocalGet(l.cl), I32Const(RAW_DATA), I32Add,
        LocalGet(l.m), I32Const(3), I32Shl, COPY,
        LocalGet(l.plused), I32Const(i32::try_from(PROG_DATA).unwrap_or(0)), I32Add,
        LocalGet(l.nlen), I32Add, LocalSet(l.cls),
        LocalGet(l.plused), LocalGet(l.m), I32Const(3), I32Shl, I32Add, I32Const(4), I32Add,
        LocalSet(l.plused),
    );
}

/// The string stack as one string set of the pool (`super` module docs):
/// the strings longest first (one pass per distinct length), the `n = 1`
/// entry for the single code points between them and the empty string.
/// `strs` = its pool offset.
fn string_pool(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    if tables_unreachable(a, cx.helpers) {
        return;
    }
    let l = &cx.l;
    // The `n = 1` marker (one ignored code point word).
    reserve_words(a, cx, |a| wasm!(a; I32Const(2)));
    push_word(a, l, |a| wasm!(a; I32Const(1)));
    push_word(a, l, |a| wasm!(a; I32Const(0)));
    wasm!(a;
        LocalGet(l.psused), LocalGet(l.sn), I32Const(2), I32Shl, I32Add, I32Const(4), I32Add,
        LocalTee(l.n), LocalGet(l.pscap), I32GtU, If(BlockType::Empty),
        LocalGet(l.pscap), I32Const(1), I32Shl, LocalTee(l.pscap),
        LocalGet(l.n), LocalGet(l.pscap), LocalGet(l.n), I32GtU, Select, LocalSet(l.pscap),
        LocalGet(l.ps), LocalSet(l.pb),
    );
    alloc(a, cx, l.ps, |a| wasm!(a; LocalGet(l.pscap)));
    wasm!(a;
        LocalGet(l.ps), I32Const(RAW_DATA), I32Add,
        LocalGet(l.pb), I32Const(RAW_DATA), I32Add,
        LocalGet(l.psused), COPY,
        End,
        LocalGet(l.psused), LocalSet(l.strs),
        LocalGet(l.psused), I32Const(4), I32Add, LocalSet(l.wq),
        I32Const(i32::MAX), LocalSet(l.cur),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (lengths_done, length) = (a.label() - 1, a.label());
    let get = |a: &mut Asm<'_>| {
        word_at(a, l, l.sr);
        wasm!(a; I32Load(m32(8)));
    };
    // `nxt` = the longest length below `cur`.
    wasm!(a;
        I32Const(-1), LocalSet(l.nxt), I32Const(0), LocalSet(l.sr),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (found, scan) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.sr), LocalGet(l.sn), I32GeU);
    a.br_if(found);
    get(a);
    wasm!(a;
        LocalTee(l.sn1), LocalGet(l.cur), I32LtS, LocalGet(l.sn1), LocalGet(l.nxt), I32GtS, I32And,
        If(BlockType::Empty), LocalGet(l.sn1), LocalSet(l.nxt), End,
        LocalGet(l.sr), LocalGet(l.sn1), I32Add, I32Const(1), I32Add, LocalSet(l.sr),
    );
    a.br(scan);
    wasm!(a; End, End, LocalGet(l.nxt), I32Const(0), I32LtS);
    a.br_if(lengths_done);
    wasm!(a; I32Const(0), LocalSet(l.sr), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (emitted, emit) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.sr), LocalGet(l.sn), I32GeU);
    a.br_if(emitted);
    get(a);
    wasm!(a;
        LocalTee(l.sn1), LocalGet(l.nxt), I32Eq, If(BlockType::Empty),
        LocalGet(l.ps), I32Const(RAW_DATA), I32Add, LocalGet(l.wq), I32Add,
    );
    word_at(a, l, l.sr);
    wasm!(a;
        I32Const(RAW_DATA), I32Add,
        // The marker keeps only its `n`.
        I32Const(1), LocalGet(l.sn1), I32Const(1), I32Add, LocalGet(l.sn1), I32Const(1), I32Eq, Select,
        I32Const(2), I32Shl, LocalTee(l.t), COPY,
        LocalGet(l.wq), LocalGet(l.t), I32Add, LocalSet(l.wq),
        End,
        LocalGet(l.sr), LocalGet(l.sn1), I32Add, I32Const(1), I32Add, LocalSet(l.sr),
    );
    a.br(emit);
    wasm!(a; End, End, LocalGet(l.nxt), LocalSet(l.cur));
    a.br(length);
    wasm!(a;
        End, End,
        LocalGet(l.ps), I32Const(RAW_DATA), I32Add, LocalGet(l.strs), I32Add, LocalGet(l.wq),
        I32Store(m32(0)),
        LocalGet(l.wq), LocalSet(l.psused),
    );
}

/// The program block (design §3.3): header, name table, class pool,
/// string-set pool, code.
fn assemble(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let data = i32::try_from(PROG_DATA).unwrap_or(0);
    alloc(a, cx, l.prog, |a| {
        wasm!(a;
            LocalGet(l.plused), LocalGet(l.pc), I32Const(2), I32Shl, I32Add, I32Const(data - RAW_DATA),
            I32Add, LocalGet(l.nlen), I32Add, LocalGet(l.psused), I32Add,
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
        wasm!(a;
            LocalGet(l.plused), I32Const(data), I32Add, LocalGet(l.nlen), I32Add,
            LocalGet(l.psused), I32Add,
        );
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
    field(a, PROG_STRINGS, &|a| {
        wasm!(a;
            LocalGet(l.plused), I32Const(data), I32Add, LocalGet(l.nlen), I32Add,
            I32Const(0), LocalGet(l.psused), Select,
        );
    });
    wasm!(a;
        LocalGet(l.prog), I32Const(data), I32Add,
        LocalGet(l.nt), I32Const(RAW_DATA), I32Add, LocalGet(l.nfin), I32Add,
        LocalGet(l.nlen), COPY,
        LocalGet(l.prog), I32Const(data), I32Add, LocalGet(l.nlen), I32Add,
        LocalGet(l.pl), I32Const(RAW_DATA), I32Add,
        LocalGet(l.plused), COPY,
        LocalGet(l.prog), I32Const(data), I32Add, LocalGet(l.nlen), I32Add, LocalGet(l.plused), I32Add,
        LocalGet(l.ps), I32Const(RAW_DATA), I32Add,
        LocalGet(l.psused), COPY,
        LocalGet(l.prog), I32Const(data), I32Add, LocalGet(l.nlen), I32Add, LocalGet(l.plused), I32Add,
        LocalGet(l.psused), I32Add,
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
    wasm!(a;
        LocalGet(l.ekind), I32Const(E_FLAGS), I32Eq, If(BlockType::Empty),
        I32Const(key(FLAGS_PREFIX)), LocalGet(l.flags), Call(concat),
        I32Const(key(FLAGS_SUFFIX)), Call(concat), LocalSet(l.text),
        Else,
    );
    source(a, SYNTAX_PREFIX);
    wasm!(a; End);
    raise(a, locals, cx.strings, cx.helpers);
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
