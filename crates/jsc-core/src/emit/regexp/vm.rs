//! `__rx_match`, the backtracking VM (design/regexp.md §3.4), and its leaf
//! helpers `__rx_canon` (design §5.6) and `__rx_class_has`.
//!
//! The VM is a loop over `pc`. Its backtrack stack is a `TYPE_RAW` block in
//! `$__rx_stack` (a collector root, kept between matches up to
//! [`REGEXP_STACK_INITIAL`] entries) of 12-byte entries `(kind << 28 | pc,
//! pos, aux)`. Capture and register writes push [`UNDO`] entries, so the
//! undo trail is the same stack: backtracking pops entries, applies each
//! undo, and resumes at the first choice. A positive lookahead that
//! succeeds compacts the entries above its mark down to their undo
//! entries (atomic, yet still undoable). Before each instruction the stack
//! has room for the most entries one instruction pushes (every capture
//! slot and register, plus a few); growing it is the only allocation and
//! the only place the frame is pushed (the `__array_push` cold-path
//! pattern). Past [`REGEXP_STACK_LIMIT`] entries the match throws
//! `RangeError: Maximum call stack size exceeded`. No step budget.
//!
//! An opcode's [`OP_BACKWARD`] bit (a lookbehind body) lands in `dir`: the
//! reading instructions then take the character ending at `pos` and move
//! left; a star entry rereads it from its instruction.
//!
//! The `i` / `m` / `s`-dependent state (`icase`, `multi`, `wext`) starts
//! from the program's bits; [`OP_MOD`] replaces it and pushes a [`MODE`]
//! entry with the previous bits, undone like an [`UNDO`] entry.
//!
//! [`OP_CLASS_STR`] (design §5.9) tries the entries of its string set in
//! order from `resume` (`0`: the first): a string compares code point by
//! code point (canonicalized under `i`; backward ending at `pos` inside a
//! lookbehind), the `n = 1` entry is its class. The first that matches
//! wins, with a [`CLASS_STR`] entry to resume at the next one on
//! backtracking, which sets `resume` and reruns the instruction.

use wasm_encoder::{BlockType, Function, Instruction, ValType};

use super::super::{FnBuilder, Helpers, LeafSet, RAW_I32, ROOT_BASE, RX_STACK_GLOBAL, abi};
use super::super::{emit_str_two_byte, helper_builder};
use super::data::{FOLD_RECORD, fold_runs};
use super::{
    Asm, BACKREF_LIST, BIT_IGNORE_CASE_UNICODE, BIT_UNICODE_MODE, COPY, ENTRY_SIZE, FLAG_I, FLAG_M,
    Input, OP_ANY, OP_ANY_ALL, OP_BACKREF, OP_BACKWARD, OP_BOL, OP_CHAR, OP_CLASS, OP_CLASS_STR,
    OP_CLEAR, OP_COUNT, OP_EOL, OP_JMP, OP_LOOK, OP_LOOK_END, OP_MASK, OP_MATCH, OP_MOD, OP_NCLASS,
    OP_NWORDB, OP_POS_SET, OP_PROGRESS, OP_REG_SET, OP_REPEAT, OP_REPEAT_LAZY, OP_SAVE, OP_SPLIT,
    OP_SPLIT_LAZY, OP_STAR, OP_STAR_LAZY, OP_WORDB, PROG_BITS, PROG_CODE, PROG_NCAP, PROG_NREGS,
    PROG_STRINGS, RAW_DATA, REGEXP_STACK_INITIAL, REGEXP_STACK_LIMIT, case_simple,
    is_line_terminator, m8, m32, m64, read_char, read_char_back, unicode_find, unit,
};

/// Entry kind: resume at `pc` with position `pos`.
const CHOICE: i32 = 0;
/// Entry kind: restore slot `pc` to `pos`.
const UNDO: i32 = 1;
/// Entry kind: a greedy [`OP_STAR`] at `pc`, now at `pos`, down to `aux`.
const STAR: i32 = 2;
/// Entry kind: a lazy [`OP_STAR_LAZY`] at `pc`, at `pos` after `aux` steps.
const STAR_LAZY: i32 = 3;
/// Entry kind: a positive lookaround's mark (position `pos`).
const LOOK_POS: i32 = 4;
/// Entry kind: a negative lookaround's mark: resume at `pc` (after it) with
/// position `pos` when its body fails.
const LOOK_NEG: i32 = 5;
/// Entry kind: restore the [`OP_MOD`] bits to `pos`.
const MODE: i32 = 6;
/// Entry kind: rerun the [`OP_CLASS_STR`] at `pc` from position `pos`
/// with its string-set entry at pool offset `aux`.
const CLASS_STR: i32 = 7;

/// The `pc` / slot bits of an entry's first word.
const PC_MASK: i32 = 0x0FFF_FFFF;
/// The kind's shift in an entry's first word.
const KIND_SHIFT: i32 = 28;

/// The locals of `__rx_match`.
#[derive(Clone, Copy)]
struct Vm {
    prog: u32,
    s: u32,
    at: u32,
    caps: u32,
    len: u32,
    w: u32,
    umode: u32,
    icase: u32,
    multi: u32,
    wext: u32,
    code: u32,
    sp: u32,
    stk: u32,
    cap: u32,
    reserve: u32,
    pc: u32,
    pos: u32,
    op: u32,
    dir: u32,
    x: u32,
    y: u32,
    z: u32,
    k: u32,
    n: u32,
    t: u32,
    e: u32,
    ch: u32,
    c2: u32,
    nxt: u32,
    md: u32,
    resume: u32,
    so: u32,
    se: u32,
    sl: u32,
    sq: u32,
}

impl Vm {
    fn input(self) -> Input {
        Input {
            s: self.s,
            w: self.w,
            umode: self.umode,
        }
    }
}

/// One dispatch target of the main loop and the opcodes that reach it.
#[derive(Clone, Copy)]
enum Handler {
    Match,
    Step,
    Bol,
    Eol,
    WordB,
    Split,
    Jmp,
    Save,
    Clear,
    Backref,
    Look,
    LookEnd,
    RegSet,
    Repeat,
    Progress,
    Star,
    Mod,
    ClassStr,
}

impl Handler {
    const ALL: [Handler; 18] = [
        Self::Match,
        Self::Step,
        Self::Bol,
        Self::Eol,
        Self::WordB,
        Self::Split,
        Self::Jmp,
        Self::Save,
        Self::Clear,
        Self::Backref,
        Self::Look,
        Self::LookEnd,
        Self::RegSet,
        Self::Repeat,
        Self::Progress,
        Self::Star,
        Self::Mod,
        Self::ClassStr,
    ];

    /// The handler of opcode `op`.
    fn of(op: i32) -> Option<Self> {
        Some(match op {
            OP_MATCH => Self::Match,
            OP_CHAR | OP_ANY | OP_ANY_ALL | OP_CLASS | OP_NCLASS => Self::Step,
            OP_BOL => Self::Bol,
            OP_EOL => Self::Eol,
            OP_WORDB | OP_NWORDB => Self::WordB,
            OP_SPLIT | OP_SPLIT_LAZY => Self::Split,
            OP_JMP => Self::Jmp,
            OP_SAVE | OP_POS_SET => Self::Save,
            OP_CLEAR => Self::Clear,
            OP_BACKREF => Self::Backref,
            OP_LOOK => Self::Look,
            OP_LOOK_END => Self::LookEnd,
            OP_REG_SET => Self::RegSet,
            OP_REPEAT | OP_REPEAT_LAZY => Self::Repeat,
            OP_PROGRESS => Self::Progress,
            OP_STAR | OP_STAR_LAZY => Self::Star,
            OP_MOD => Self::Mod,
            OP_CLASS_STR => Self::ClassStr,
            _ => return None,
        })
    }
}

/// Branch labels of the main loop.
#[derive(Clone, Copy)]
struct Labels {
    run: u32,
    fail: u32,
}

/// `__rx_match(prog, s, at, caps) -> 1 | 0`: see [`Helpers::rx_match`].
pub(super) fn emit_match(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = FnBuilder::new(leaves);
    let prog = f.param(ROOT_BASE);
    let s = f.param(ROOT_BASE);
    let at = f.param(RAW_I32);
    let caps = f.param(ROOT_BASE);
    let mut raw = || f.local(RAW_I32);
    let v = Vm {
        prog,
        s,
        at,
        caps,
        len: raw(),
        w: raw(),
        umode: raw(),
        icase: raw(),
        multi: raw(),
        wext: raw(),
        code: raw(),
        sp: raw(),
        stk: raw(),
        cap: raw(),
        reserve: raw(),
        pc: raw(),
        pos: raw(),
        op: raw(),
        dir: raw(),
        x: raw(),
        y: raw(),
        z: raw(),
        k: raw(),
        n: raw(),
        t: raw(),
        e: raw(),
        ch: raw(),
        c2: raw(),
        nxt: raw(),
        md: raw(),
        resume: raw(),
        so: raw(),
        se: raw(),
        sl: raw(),
        sq: raw(),
    };
    let mut a = Asm::new(f);
    init(&mut a, v);
    wasm!(a; Loop(BlockType::Empty));
    let run = a.label();
    grow(&mut a, v, helpers);
    wasm!(a;
        LocalGet(v.code), LocalGet(v.pc), I32Const(2), I32Shl, I32Add, I32Load(m32(0)),
        LocalTee(v.op), I32Const(OP_BACKWARD), I32And, LocalSet(v.dir),
        LocalGet(v.op), I32Const(OP_MASK), I32And, LocalSet(v.op),
        Block(BlockType::Empty),
    );
    let fail = a.label();
    let labels = Labels { run, fail };
    let mut targets = vec![0; Handler::ALL.len()];
    for slot in (0..Handler::ALL.len()).rev() {
        wasm!(a; Block(BlockType::Empty));
        targets[slot] = a.label();
    }
    let table: Vec<u32> = (0..OP_COUNT)
        .map(|op| {
            let op = i32::try_from(op).unwrap_or(0);
            Handler::of(op).map_or(fail, |handler| targets[handler as usize])
        })
        .collect();
    wasm!(a; LocalGet(v.op));
    a.br_table(&table, fail);
    for handler in Handler::ALL {
        wasm!(a; End);
        emit_handler(&mut a, v, handler, labels, helpers);
    }
    wasm!(a; End);
    backtrack(&mut a, v, run, helpers);
    wasm!(a; Unreachable, End, I32Const(0), End);
    a.finish()
}

/// Read the program header and the string, clear the capture slots.
fn init(a: &mut Asm<'_>, v: Vm) {
    wasm!(a; LocalGet(v.s), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(v.len));
    emit_str_two_byte(a, v.s);
    let flag = |a: &mut Asm<'_>, bit: i32, local: u32| {
        wasm!(a;
            LocalGet(v.prog), I32Load(m32(PROG_BITS)), I32Const(bit), I32And, I32Const(0), I32Ne,
            LocalSet(local),
        );
    };
    wasm!(a; LocalSet(v.w));
    flag(a, BIT_UNICODE_MODE, v.umode);
    flag(a, FLAG_I, v.icase);
    flag(a, FLAG_M, v.multi);
    flag(a, BIT_IGNORE_CASE_UNICODE, v.wext);
    wasm!(a;
        LocalGet(v.prog), LocalGet(v.prog), I32Load(m32(PROG_CODE)), I32Add, LocalSet(v.code),
        LocalGet(v.prog), I32Load(m32(PROG_NCAP)), I32Const(1), I32Shl, LocalTee(v.x),
        LocalGet(v.prog), I32Load(m32(PROG_NREGS)), I32Add, I32Const(4), I32Add, LocalSet(v.reserve),
        LocalGet(v.caps), I32Const(RAW_DATA), I32Add, I32Const(0xFF), LocalGet(v.x), I32Const(2), I32Shl,
        MemoryFill(0),
        LocalGet(v.at), LocalGet(v.len), I32GtU, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(v.at), LocalSet(v.pos),
        GlobalGet(RX_STACK_GLOBAL), LocalTee(v.stk),
        I32Load(m32(abi::HEADER_SIZE)), I32Const(ENTRY_SIZE), I32DivU, LocalSet(v.cap),
    );
}

/// Make room for the entries the next instruction may push. The only
/// allocation, and the only frame region.
fn grow(a: &mut Asm<'_>, v: Vm, helpers: Helpers<'_>) {
    wasm!(a;
        LocalGet(v.sp), LocalGet(v.reserve), I32Add, LocalTee(v.n), LocalGet(v.cap), I32GtU,
        If(BlockType::Empty),
        LocalGet(v.n), LocalGet(v.cap), I32Const(1), I32Shl, LocalTee(v.t),
        LocalGet(v.n), LocalGet(v.t), I32GtU, Select, LocalTee(v.n),
        I32Const(REGEXP_STACK_INITIAL), LocalGet(v.n), I32Const(REGEXP_STACK_INITIAL), I32GtU, Select,
        LocalTee(v.n), I32Const(REGEXP_STACK_LIMIT), I32GtU,
        If(BlockType::Empty),
    );
    a.f.call_then_exit(helpers.stack_overflow());
    wasm!(a; I32Const(0), Return, End);
    a.f.frame_begin();
    wasm!(a;
        LocalGet(v.n), I32Const(ENTRY_SIZE), I32Mul, I32Const(RAW_DATA), I32Add, Call(helpers.alloc),
        LocalTee(v.x), I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(v.x), I32Const(i32::from(abi::TYPE_RAW)), I32Store8(m8(0)),
        LocalGet(v.x), LocalGet(v.n), I32Const(ENTRY_SIZE), I32Mul, I32Store(m32(abi::HEADER_SIZE)),
        LocalGet(v.x), I32Const(RAW_DATA), I32Add,
        LocalGet(v.stk), I32Const(RAW_DATA), I32Add,
        LocalGet(v.sp), I32Const(ENTRY_SIZE), I32Mul,
        COPY,
        LocalGet(v.x), GlobalSet(RX_STACK_GLOBAL),
    );
    a.f.frame_end();
    wasm!(a;
        LocalGet(v.x), LocalSet(v.stk),
        LocalGet(v.n), LocalSet(v.cap),
        End,
    );
}

/// Drop a grown backtrack stack, so a big match does not pin its memory.
fn release(a: &mut Asm<'_>, v: Vm) {
    wasm!(a;
        LocalGet(v.cap), I32Const(REGEXP_STACK_INITIAL), I32GtU,
        If(BlockType::Empty), I32Const(0), GlobalSet(RX_STACK_GLOBAL), End,
    );
}

/// Push code word `pc + offset`.
fn word(a: &mut Asm<'_>, v: Vm, offset: u32) {
    wasm!(a; LocalGet(v.code), LocalGet(v.pc), I32Const(2), I32Shl, I32Add, I32Load(m32(4 * offset)));
}

/// Push the address of slot `slot` (i32 local) before the data offset.
fn slot_addr(a: &mut Asm<'_>, v: Vm, slot: u32) {
    wasm!(a; LocalGet(v.caps), LocalGet(slot), I32Const(2), I32Shl, I32Add);
}

/// Push the value of slot `slot` (i32 local).
fn slot_get(a: &mut Asm<'_>, v: Vm, slot: u32) {
    slot_addr(a, v, slot);
    wasm!(a; I32Load(m32(8)));
}

/// `e` = the address of entry `index` (i32 local) before the data offset.
fn entry_at(a: &mut Asm<'_>, v: Vm, index: u32) {
    wasm!(a;
        LocalGet(v.stk), LocalGet(index), I32Const(ENTRY_SIZE), I32Mul, I32Add, LocalSet(v.e),
    );
}

/// Push an entry: its first word (kind and `pc`), `pos` and `aux`.
fn push(
    a: &mut Asm<'_>,
    v: Vm,
    first: impl Fn(&mut Asm<'_>),
    pos: impl Fn(&mut Asm<'_>),
    aux: impl Fn(&mut Asm<'_>),
) {
    entry_at(a, v, v.sp);
    wasm!(a; LocalGet(v.e));
    first(a);
    wasm!(a; I32Store(m32(8)), LocalGet(v.e));
    pos(a);
    wasm!(a; I32Store(m32(12)), LocalGet(v.e));
    aux(a);
    wasm!(a; I32Store(m32(16)), LocalGet(v.sp), I32Const(1), I32Add, LocalSet(v.sp));
}

/// Push the first word of an entry of `kind` whose `pc` is pushed by `pc`.
fn first_word(kind: i32, pc: impl Fn(&mut Asm<'_>)) -> impl Fn(&mut Asm<'_>) {
    move |a| {
        pc(a);
        if kind != 0 {
            wasm!(a; I32Const(kind << KIND_SHIFT), I32Or);
        }
    }
}

/// Push a choice entry: resume at `pc` with the current position.
fn push_choice(a: &mut Asm<'_>, v: Vm, pc: impl Fn(&mut Asm<'_>)) {
    push(
        a,
        v,
        first_word(CHOICE, pc),
        |a| wasm!(a; LocalGet(v.pos)),
        |a| wasm!(a; I32Const(0)),
    );
}

/// Trail slot `slot` (i32 local) before a write: push its undo entry.
fn trail(a: &mut Asm<'_>, v: Vm, slot: u32) {
    push(
        a,
        v,
        first_word(UNDO, |a| wasm!(a; LocalGet(slot))),
        |a| slot_get(a, v, slot),
        |a| wasm!(a; I32Const(0)),
    );
}

/// `pc += n`, then continue.
fn advance(a: &mut Asm<'_>, v: Vm, n: i32, labels: Labels) {
    wasm!(a; LocalGet(v.pc), I32Const(n), I32Add, LocalSet(v.pc));
    a.br(labels.run);
}

/// Push `1` when the character at `pos` (with `dir`, the one ending at
/// `pos`) matches the single-character atom `op` / `arg` (i32 locals),
/// setting `nxt` to the position past it.
fn step(a: &mut Asm<'_>, v: Vm, op: u32, arg: u32, helpers: Helpers<'_>) {
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let done = a.label();
    wasm!(a;
        LocalGet(v.dir), If(BlockType::Empty),
        LocalGet(v.pos), I32Eqz, If(BlockType::Empty), I32Const(0),
    );
    a.br(done);
    wasm!(a; End);
    read_char_back(a, v.input(), v.pos, |a| wasm!(a; I32Const(0)), v.ch, v.nxt);
    wasm!(a;
        Else,
        LocalGet(v.pos), LocalGet(v.len), I32GeU, If(BlockType::Empty), I32Const(0),
    );
    a.br(done);
    wasm!(a; End);
    read_char(a, v.input(), v.pos, v.len, v.ch, v.nxt);
    wasm!(a; End);
    wasm!(a; LocalGet(op), I32Const(OP_ANY), I32Eq, If(BlockType::Empty));
    is_line_terminator(a, v.ch);
    wasm!(a; I32Eqz);
    a.br(done);
    wasm!(a; End, LocalGet(op), I32Const(OP_ANY_ALL), I32Eq, If(BlockType::Empty), I32Const(1));
    a.br(done);
    wasm!(a;
        End,
        LocalGet(v.icase), If(BlockType::Empty),
        LocalGet(v.ch), LocalGet(v.umode), Call(helpers.rx_canon()), LocalSet(v.ch),
        End,
        LocalGet(op), I32Const(OP_CHAR), I32Eq, If(BlockType::Empty),
        LocalGet(v.ch), LocalGet(arg), I32Eq,
    );
    a.br(done);
    wasm!(a;
        End,
        LocalGet(v.prog), LocalGet(arg), LocalGet(v.ch), Call(helpers.rx_class_has()),
        LocalGet(op), I32Const(OP_NCLASS), I32Eq, I32Xor,
        End,
    );
}

/// Push `1` when the unit in i32 local `ch` is a word character
/// (`IsWordChar`; with `i` and `u` also U+017F and U+212A).
fn is_word(a: &mut Asm<'_>, v: Vm) {
    let ch = v.ch;
    wasm!(a;
        LocalGet(ch), I32Const(0x30), I32Sub, I32Const(10), I32LtU,
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61), I32Sub, I32Const(26), I32LtU, I32Or,
        LocalGet(ch), I32Const(0x5F), I32Eq, I32Or,
        LocalGet(ch), I32Const(0x17F), I32Eq, LocalGet(ch), I32Const(0x212A), I32Eq, I32Or,
        LocalGet(v.wext), I32And, I32Or,
    );
}

fn emit_handler(a: &mut Asm<'_>, v: Vm, handler: Handler, labels: Labels, helpers: Helpers<'_>) {
    match handler {
        Handler::Match => {
            release(a, v);
            wasm!(a; I32Const(1), Return);
        }
        Handler::Step => {
            word(a, v, 1);
            wasm!(a; LocalSet(v.x));
            step(a, v, v.op, v.x, helpers);
            wasm!(a; I32Eqz);
            a.br_if(labels.fail);
            wasm!(a; LocalGet(v.nxt), LocalSet(v.pos));
            advance(a, v, 2, labels);
        }
        Handler::Bol | Handler::Eol => emit_line_anchor(a, v, handler, labels),
        Handler::WordB => emit_word_boundary(a, v, labels),
        Handler::Split => {
            word(a, v, 1);
            wasm!(a; LocalSet(v.x), LocalGet(v.op), I32Const(OP_SPLIT), I32Eq, If(BlockType::Empty));
            push_choice(a, v, |a| wasm!(a; LocalGet(v.x)));
            wasm!(a; LocalGet(v.pc), I32Const(2), I32Add, LocalSet(v.pc), Else);
            push_choice(a, v, |a| wasm!(a; LocalGet(v.pc), I32Const(2), I32Add));
            wasm!(a; LocalGet(v.x), LocalSet(v.pc), End);
            a.br(labels.run);
        }
        Handler::Jmp => {
            word(a, v, 1);
            wasm!(a; LocalSet(v.pc));
            a.br(labels.run);
        }
        Handler::Save => {
            word(a, v, 1);
            wasm!(a; LocalSet(v.x));
            trail(a, v, v.x);
            slot_addr(a, v, v.x);
            wasm!(a; LocalGet(v.pos), I32Store(m32(8)));
            advance(a, v, 2, labels);
        }
        Handler::Clear => emit_clear(a, v, labels),
        Handler::Backref => emit_backref(a, v, labels, helpers),
        Handler::Look => {
            word(a, v, 1);
            wasm!(a; LocalSet(v.x));
            word(a, v, 2);
            wasm!(a; LocalSet(v.y));
            push(
                a,
                v,
                |a| {
                    wasm!(a;
                        LocalGet(v.y),
                        I32Const(LOOK_NEG << KIND_SHIFT), I32Const(LOOK_POS << KIND_SHIFT),
                        LocalGet(v.x), Select, I32Or,
                    );
                },
                |a| wasm!(a; LocalGet(v.pos)),
                |a| wasm!(a; I32Const(0)),
            );
            advance(a, v, 3, labels);
        }
        Handler::LookEnd => emit_look_end(a, v, labels),
        Handler::RegSet => {
            word(a, v, 1);
            wasm!(a; LocalSet(v.x));
            trail(a, v, v.x);
            slot_addr(a, v, v.x);
            word(a, v, 2);
            wasm!(a; I32Store(m32(8)));
            advance(a, v, 3, labels);
        }
        Handler::Repeat => emit_repeat(a, v, labels),
        Handler::Progress => emit_progress(a, v, labels),
        Handler::Star => emit_star(a, v, labels, helpers),
        Handler::ClassStr => emit_class_str(a, v, labels, helpers),
        Handler::Mod => {
            push(
                a,
                v,
                first_word(MODE, |a| wasm!(a; I32Const(0))),
                |a| {
                    wasm!(a;
                        I32Const(FLAG_I), I32Const(0), LocalGet(v.icase), Select,
                        I32Const(FLAG_M), I32Const(0), LocalGet(v.multi), Select, I32Or,
                        I32Const(BIT_IGNORE_CASE_UNICODE), I32Const(0), LocalGet(v.wext), Select,
                        I32Or,
                    );
                },
                |a| wasm!(a; I32Const(0)),
            );
            word(a, v, 1);
            set_mode(a, v);
            advance(a, v, 2, labels);
        }
    }
}

/// `icase`, `multi`, `wext` from the [`OP_MOD`] bits on the stack.
fn set_mode(a: &mut Asm<'_>, v: Vm) {
    wasm!(a;
        LocalTee(v.md), I32Const(FLAG_I), I32And, I32Const(0), I32Ne, LocalSet(v.icase),
        LocalGet(v.md), I32Const(FLAG_M), I32And, I32Const(0), I32Ne, LocalSet(v.multi),
        LocalGet(v.md), I32Const(BIT_IGNORE_CASE_UNICODE), I32And, I32Const(0), I32Ne,
        LocalSet(v.wext),
    );
}

/// `^` / `$`.
fn emit_line_anchor(a: &mut Asm<'_>, v: Vm, handler: Handler, labels: Labels) {
    if matches!(handler, Handler::Bol) {
        wasm!(a; LocalGet(v.pos), If(BlockType::Empty), LocalGet(v.pos), I32Const(1), I32Sub, LocalSet(v.n));
    } else {
        wasm!(a;
            LocalGet(v.pos), LocalGet(v.len), I32LtU, If(BlockType::Empty),
            LocalGet(v.pos), LocalSet(v.n),
        );
    }
    wasm!(a; LocalGet(v.multi), I32Eqz);
    a.br_if(labels.fail);
    unit(a, v.s, v.n, v.w);
    wasm!(a; LocalSet(v.ch));
    is_line_terminator(a, v.ch);
    wasm!(a; I32Eqz);
    a.br_if(labels.fail);
    wasm!(a; End);
    advance(a, v, 1, labels);
}

/// `\b` / `\B`.
fn emit_word_boundary(a: &mut Asm<'_>, v: Vm, labels: Labels) {
    wasm!(a;
        I32Const(0), LocalSet(v.x), I32Const(0), LocalSet(v.y),
        LocalGet(v.pos), If(BlockType::Empty),
        LocalGet(v.pos), I32Const(1), I32Sub, LocalSet(v.n),
    );
    unit(a, v.s, v.n, v.w);
    wasm!(a; LocalSet(v.ch));
    is_word(a, v);
    wasm!(a; LocalSet(v.x), End, LocalGet(v.pos), LocalGet(v.len), I32LtU, If(BlockType::Empty));
    unit(a, v.s, v.pos, v.w);
    wasm!(a; LocalSet(v.ch));
    is_word(a, v);
    wasm!(a;
        LocalSet(v.y), End,
        LocalGet(v.x), LocalGet(v.y), I32Xor, LocalGet(v.op), I32Const(OP_WORDB), I32Eq, I32Xor,
    );
    a.br_if(labels.fail);
    advance(a, v, 1, labels);
}

/// `CLEAR lo hi`.
fn emit_clear(a: &mut Asm<'_>, v: Vm, labels: Labels) {
    word(a, v, 1);
    wasm!(a; LocalSet(v.x));
    word(a, v, 2);
    wasm!(a; LocalSet(v.y), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.x), LocalGet(v.y), I32GeU);
    a.br_if(done);
    slot_get(a, v, v.x);
    wasm!(a; I32Const(-1), I32Ne, If(BlockType::Empty));
    trail(a, v, v.x);
    slot_addr(a, v, v.x);
    wasm!(a;
        I32Const(-1), I32Store(m32(8)),
        End,
        LocalGet(v.x), I32Const(1), I32Add, LocalSet(v.x),
    );
    a.br(again);
    wasm!(a; End, End);
    advance(a, v, 3, labels);
}

/// `BACKREF group`: compare the captured text character by character with
/// the input (each side read as characters of the mode; canonicalized under
/// `i`); with `dir` from the capture's end leftward, ending at `pos`. A
/// duplicate name's operand ([`BACKREF_LIST`]) names its group list: the
/// first participating group is compared (at most one participates), none
/// matches empty.
fn emit_backref(a: &mut Asm<'_>, v: Vm, labels: Labels, helpers: Helpers<'_>) {
    word(a, v, 1);
    wasm!(a; LocalTee(v.x), I32Const(0), I32LtS, If(BlockType::Empty));
    // `y` walks the list `(count, groups…)`, `k` counts down.
    wasm!(a;
        LocalGet(v.prog), LocalGet(v.x), I32Const(!BACKREF_LIST), I32And, I32Add, LocalTee(v.y),
        I32Load(m32(0)), LocalSet(v.k),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(v.k), I32Eqz, BrIf(1),
        LocalGet(v.y), I32Const(4), I32Add, LocalTee(v.y), I32Load(m32(0)), LocalTee(v.x),
        I32Const(1), I32Shl, LocalSet(v.z),
    );
    slot_get(a, v, v.z);
    wasm!(a; LocalGet(v.z), I32Const(1), I32Add, LocalSet(v.z));
    slot_get(a, v, v.z);
    wasm!(a;
        I32Or, I32Const(0), I32GeS, BrIf(1),
        LocalGet(v.k), I32Const(1), I32Sub, LocalSet(v.k),
        Br(0),
        End, End,
        End,
        LocalGet(v.x), I32Const(1), I32Shl, LocalSet(v.x),
    );
    slot_get(a, v, v.x);
    wasm!(a; LocalSet(v.k), LocalGet(v.x), I32Const(1), I32Add, LocalSet(v.x));
    slot_get(a, v, v.x);
    wasm!(a;
        LocalTee(v.z), LocalGet(v.k), I32Or, I32Const(0), I32LtS, If(BlockType::Empty),
    );
    advance(a, v, 2, labels);
    wasm!(a; End, LocalGet(v.pos), LocalSet(v.t), LocalGet(v.dir), If(BlockType::Empty));
    backref_backward(a, v, labels, helpers);
    wasm!(a; End, Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.k), LocalGet(v.z), I32GeU);
    a.br_if(done);
    read_char(a, v.input(), v.k, v.z, v.c2, v.n);
    wasm!(a; LocalGet(v.t), LocalGet(v.len), I32GeU);
    a.br_if(labels.fail);
    read_char(a, v.input(), v.t, v.len, v.ch, v.nxt);
    wasm!(a;
        LocalGet(v.icase), If(BlockType::Empty),
        LocalGet(v.ch), LocalGet(v.umode), Call(helpers.rx_canon()), LocalSet(v.ch),
        LocalGet(v.c2), LocalGet(v.umode), Call(helpers.rx_canon()), LocalSet(v.c2),
        End,
        LocalGet(v.ch), LocalGet(v.c2), I32Ne,
    );
    a.br_if(labels.fail);
    wasm!(a; LocalGet(v.n), LocalSet(v.k), LocalGet(v.nxt), LocalSet(v.t));
    a.br(again);
    wasm!(a; End, End, LocalGet(v.t), LocalSet(v.pos));
    advance(a, v, 2, labels);
}

/// A backward `BACKREF` (capture `k .. z`, `t` = `pos`): compare from the
/// capture's end and the position leftward, then continue at the start.
fn backref_backward(a: &mut Asm<'_>, v: Vm, labels: Labels, helpers: Helpers<'_>) {
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.z), LocalGet(v.k), I32LeU);
    a.br_if(done);
    read_char_back(a, v.input(), v.z, |a| wasm!(a; LocalGet(v.k)), v.c2, v.n);
    wasm!(a; LocalGet(v.t), I32Eqz);
    a.br_if(labels.fail);
    read_char_back(a, v.input(), v.t, |a| wasm!(a; I32Const(0)), v.ch, v.nxt);
    wasm!(a;
        LocalGet(v.icase), If(BlockType::Empty),
        LocalGet(v.ch), LocalGet(v.umode), Call(helpers.rx_canon()), LocalSet(v.ch),
        LocalGet(v.c2), LocalGet(v.umode), Call(helpers.rx_canon()), LocalSet(v.c2),
        End,
        LocalGet(v.ch), LocalGet(v.c2), I32Ne,
    );
    a.br_if(labels.fail);
    wasm!(a; LocalGet(v.n), LocalSet(v.z), LocalGet(v.nxt), LocalSet(v.t));
    a.br(again);
    wasm!(a; End, End, LocalGet(v.t), LocalSet(v.pos));
    advance(a, v, 2, labels);
}

/// `LOOK_END`: find the innermost lookaround mark (every inner one is gone:
/// a finished positive body compacted its own, a negative one popped it).
fn emit_look_end(a: &mut Asm<'_>, v: Vm, labels: Labels) {
    wasm!(a; LocalGet(v.sp), LocalSet(v.k), Loop(BlockType::Empty));
    let find = a.label();
    wasm!(a; LocalGet(v.k), I32Const(1), I32Sub, LocalSet(v.k));
    entry_at(a, v, v.k);
    wasm!(a;
        LocalGet(v.e), I32Load(m32(8)), I32Const(KIND_SHIFT), I32ShrU, LocalTee(v.t),
        I32Const(LOOK_POS), I32Sub, I32Const(2), I32GeU,
    );
    a.br_if(find);
    wasm!(a;
        End,
        LocalGet(v.t), I32Const(LOOK_POS), I32Eq, If(BlockType::Empty),
        // Success: back to the mark's position; keep only the undo (and
        // mode) entries above it, moved down over it.
        LocalGet(v.e), I32Load(m32(12)), LocalSet(v.pos),
        LocalGet(v.k), LocalSet(v.n),
        LocalGet(v.k), I32Const(1), I32Add, LocalSet(v.x),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.x), LocalGet(v.sp), I32GeU);
    a.br_if(done);
    entry_at(a, v, v.x);
    wasm!(a;
        LocalGet(v.e), I32Load(m32(8)), I32Const(KIND_SHIFT), I32ShrU, LocalTee(v.y),
        I32Const(UNDO), I32Eq, LocalGet(v.y), I32Const(MODE), I32Eq, I32Or,
        If(BlockType::Empty),
        LocalGet(v.stk), LocalGet(v.n), I32Const(ENTRY_SIZE), I32Mul, I32Add, LocalTee(v.y),
        LocalGet(v.e), I64Load(m64(8)), I64Store(m64(8)),
        LocalGet(v.y), LocalGet(v.e), I32Load(m32(16)), I32Store(m32(16)),
        LocalGet(v.n), I32Const(1), I32Add, LocalSet(v.n),
        End,
        LocalGet(v.x), I32Const(1), I32Add, LocalSet(v.x),
    );
    a.br(again);
    wasm!(a; End, End, LocalGet(v.n), LocalSet(v.sp));
    advance(a, v, 1, labels);
    // Negative: the body matched, so the assertion fails: undo everything
    // above the mark, drop it, and backtrack.
    wasm!(a; End, LocalGet(v.sp), LocalSet(v.x), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(v.x), I32Const(1), I32Sub, LocalTee(v.x), LocalGet(v.k), I32LeU,
    );
    a.br_if(done);
    entry_at(a, v, v.x);
    undo_entry(a, v);
    a.br(again);
    wasm!(a; End, End, LocalGet(v.k), LocalSet(v.sp));
    a.br(labels.fail);
}

/// Apply the entry at `e` when it is an undo or mode entry.
fn undo_entry(a: &mut Asm<'_>, v: Vm) {
    wasm!(a;
        LocalGet(v.e), I32Load(m32(8)), LocalTee(v.y), I32Const(KIND_SHIFT), I32ShrU,
        I32Const(UNDO), I32Eq, If(BlockType::Empty),
        LocalGet(v.y), I32Const(PC_MASK), I32And, LocalSet(v.y),
    );
    slot_addr(a, v, v.y);
    wasm!(a;
        LocalGet(v.e), I32Load(m32(12)), I32Store(m32(8)),
        End,
        LocalGet(v.e), I32Load(m32(8)), I32Const(KIND_SHIFT), I32ShrU, I32Const(MODE), I32Eq,
        If(BlockType::Empty),
        LocalGet(v.e), I32Load(m32(12)),
    );
    set_mode(a, v);
    wasm!(a; End);
}

/// `REPEAT` / `REPEAT_LAZY reg min max exit`.
fn emit_repeat(a: &mut Asm<'_>, v: Vm, labels: Labels) {
    word(a, v, 1);
    wasm!(a; LocalSet(v.x));
    slot_get(a, v, v.x);
    wasm!(a; LocalSet(v.k), LocalGet(v.k));
    word(a, v, 2);
    wasm!(a; I32LtU, If(BlockType::Empty));
    advance(a, v, 5, labels);
    wasm!(a; End);
    word(a, v, 4);
    wasm!(a; LocalSet(v.y), LocalGet(v.k));
    word(a, v, 3);
    wasm!(a; I32GeU, If(BlockType::Empty), LocalGet(v.y), LocalSet(v.pc));
    a.br(labels.run);
    wasm!(a; End, LocalGet(v.op), I32Const(OP_REPEAT), I32Eq, If(BlockType::Empty));
    push_choice(a, v, |a| wasm!(a; LocalGet(v.y)));
    wasm!(a; LocalGet(v.pc), I32Const(5), I32Add, LocalSet(v.pc), Else);
    push_choice(a, v, |a| wasm!(a; LocalGet(v.pc), I32Const(5), I32Add));
    wasm!(a; LocalGet(v.y), LocalSet(v.pc), End);
    a.br(labels.run);
}

/// `PROGRESS count start min loop`.
fn emit_progress(a: &mut Asm<'_>, v: Vm, labels: Labels) {
    word(a, v, 1);
    wasm!(a; LocalSet(v.x));
    word(a, v, 2);
    wasm!(a; LocalSet(v.y));
    slot_get(a, v, v.x);
    wasm!(a; LocalTee(v.k));
    word(a, v, 3);
    wasm!(a; I32GeU, LocalGet(v.pos));
    slot_get(a, v, v.y);
    wasm!(a; I32Eq, I32And);
    a.br_if(labels.fail);
    trail(a, v, v.x);
    slot_addr(a, v, v.x);
    wasm!(a; LocalGet(v.k), I32Const(1), I32Add, I32Store(m32(8)));
    word(a, v, 4);
    wasm!(a; LocalSet(v.pc));
    a.br(labels.run);
}

/// `STAR` / `STAR_LAZY min max atom arg`.
fn emit_star(a: &mut Asm<'_>, v: Vm, labels: Labels, helpers: Helpers<'_>) {
    word(a, v, 3);
    wasm!(a; LocalSet(v.y));
    word(a, v, 4);
    wasm!(a; LocalSet(v.z), I32Const(0), LocalSet(v.n), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.n));
    word(a, v, 1);
    wasm!(a; I32GeU);
    a.br_if(done);
    step(a, v, v.y, v.z, helpers);
    wasm!(a; I32Eqz);
    a.br_if(labels.fail);
    wasm!(a; LocalGet(v.nxt), LocalSet(v.pos), LocalGet(v.n), I32Const(1), I32Add, LocalSet(v.n));
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(v.op), I32Const(OP_STAR), I32Eq, If(BlockType::Empty),
        LocalGet(v.pos), LocalSet(v.t),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.n));
    word(a, v, 2);
    wasm!(a; I32GeU);
    a.br_if(done);
    step(a, v, v.y, v.z, helpers);
    wasm!(a; I32Eqz);
    a.br_if(done);
    wasm!(a; LocalGet(v.nxt), LocalSet(v.pos), LocalGet(v.n), I32Const(1), I32Add, LocalSet(v.n));
    a.br(again);
    wasm!(a; End, End, LocalGet(v.pos), LocalGet(v.t), I32Ne, If(BlockType::Empty));
    push(
        a,
        v,
        first_word(STAR, |a| wasm!(a; LocalGet(v.pc))),
        |a| wasm!(a; LocalGet(v.pos)),
        |a| wasm!(a; LocalGet(v.t)),
    );
    wasm!(a; End, Else, LocalGet(v.n));
    word(a, v, 2);
    wasm!(a; I32LtU, If(BlockType::Empty));
    push(
        a,
        v,
        first_word(STAR_LAZY, |a| wasm!(a; LocalGet(v.pc))),
        |a| wasm!(a; LocalGet(v.pos)),
        |a| wasm!(a; LocalGet(v.n)),
    );
    wasm!(a; End, End);
    advance(a, v, 5, labels);
}

/// `CLASS_STR class set` (design §5.9): from entry `resume` (`0`: the
/// first) of string set `set`, the first entry that matches at `pos`.
fn emit_class_str(a: &mut Asm<'_>, v: Vm, labels: Labels, helpers: Helpers<'_>) {
    // `sq` = the pool base, `so` / `se` = the entry / set end (pool offsets).
    word(a, v, 2);
    wasm!(a;
        LocalSet(v.so),
        LocalGet(v.prog), LocalGet(v.prog), I32Load(m32(PROG_STRINGS)), I32Add, LocalTee(v.sq),
        LocalGet(v.so), I32Add, I32Load(m32(0)), LocalSet(v.se),
        LocalGet(v.resume), LocalGet(v.so), I32Const(4), I32Add, LocalGet(v.resume), Select,
        LocalSet(v.so),
        I32Const(0), LocalSet(v.resume),
        I32Const(OP_CLASS), LocalSet(v.y),
    );
    word(a, v, 1);
    wasm!(a; LocalSet(v.z), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (matched, next) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.so), LocalGet(v.se), I32GeU);
    a.br_if(labels.fail);
    wasm!(a;
        LocalGet(v.sq), LocalGet(v.so), I32Add, I32Load(m32(0)), LocalTee(v.sl),
        I32Const(1), I32Eq, If(BlockType::Empty),
        LocalGet(v.so), I32Const(4), I32Add, LocalSet(v.so),
    );
    step(a, v, v.y, v.z, helpers);
    a.br_if(matched);
    a.br(next);
    wasm!(a; End);
    // A string: `t` walks the input, `k` the code points (backward from
    // the last one inside a lookbehind).
    wasm!(a;
        LocalGet(v.pos), LocalSet(v.t),
        LocalGet(v.so), I32Const(4), I32Add, LocalGet(v.sl), I32Const(2), I32Shl, I32Add,
        LocalGet(v.so), I32Const(4), I32Add, LocalGet(v.dir), Select, LocalSet(v.k),
        LocalGet(v.so), I32Const(4), I32Add, LocalGet(v.sl), I32Const(2), I32Shl, I32Add,
        LocalSet(v.so),
        LocalGet(v.sl), LocalSet(v.n),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (compared, compare) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(v.n), I32Eqz);
    a.br_if(compared);
    wasm!(a; LocalGet(v.dir), If(BlockType::Empty), LocalGet(v.t), I32Eqz);
    a.br_if(next);
    read_char_back(a, v.input(), v.t, |a| wasm!(a; I32Const(0)), v.ch, v.nxt);
    wasm!(a;
        LocalGet(v.k), I32Const(4), I32Sub, LocalSet(v.k),
        Else,
        LocalGet(v.t), LocalGet(v.len), I32GeU,
    );
    a.br_if(next);
    read_char(a, v.input(), v.t, v.len, v.ch, v.nxt);
    wasm!(a;
        End,
        LocalGet(v.icase), If(BlockType::Empty),
        LocalGet(v.ch), LocalGet(v.umode), Call(helpers.rx_canon()), LocalSet(v.ch),
        End,
        LocalGet(v.ch), LocalGet(v.sq), LocalGet(v.k), I32Add, I32Load(m32(0)), I32Ne,
    );
    a.br_if(next);
    wasm!(a;
        LocalGet(v.dir), I32Eqz, If(BlockType::Empty),
        LocalGet(v.k), I32Const(4), I32Add, LocalSet(v.k),
        End,
        LocalGet(v.nxt), LocalSet(v.t),
        LocalGet(v.n), I32Const(1), I32Sub, LocalSet(v.n),
    );
    a.br(compare);
    wasm!(a; End, End, LocalGet(v.t), LocalSet(v.nxt));
    a.br(matched);
    wasm!(a; End, End);
    // `nxt` = the position after the match; a later entry stays a choice.
    wasm!(a; LocalGet(v.so), LocalGet(v.se), I32LtU, If(BlockType::Empty));
    push(
        a,
        v,
        first_word(CLASS_STR, |a| wasm!(a; LocalGet(v.pc))),
        |a| wasm!(a; LocalGet(v.pos)),
        |a| wasm!(a; LocalGet(v.so)),
    );
    wasm!(a; End, LocalGet(v.nxt), LocalSet(v.pos));
    advance(a, v, 3, labels);
}

/// The failure path: pop entries until one resumes the match.
fn backtrack(a: &mut Asm<'_>, v: Vm, run: u32, helpers: Helpers<'_>) {
    wasm!(a; Loop(BlockType::Empty));
    let again = a.label();
    wasm!(a; LocalGet(v.sp), I32Eqz, If(BlockType::Empty));
    release(a, v);
    wasm!(a; I32Const(0), Return, End, LocalGet(v.sp), I32Const(1), I32Sub, LocalSet(v.sp));
    entry_at(a, v, v.sp);
    wasm!(a;
        LocalGet(v.e), I32Load(m32(8)), LocalTee(v.x), I32Const(KIND_SHIFT), I32ShrU, LocalSet(v.k),
        LocalGet(v.x), I32Const(PC_MASK), I32And, LocalSet(v.x),
        // CHOICE, LOOK_NEG: resume; CLASS_STR: rerun from its next entry.
        LocalGet(v.k), I32Const(CHOICE), I32Eq, LocalGet(v.k), I32Const(LOOK_NEG), I32Eq, I32Or,
        LocalGet(v.k), I32Const(CLASS_STR), I32Eq, I32Or,
        If(BlockType::Empty),
        LocalGet(v.e), I32Load(m32(12)), LocalSet(v.pos), LocalGet(v.x), LocalSet(v.pc),
        LocalGet(v.e), I32Load(m32(16)), LocalSet(v.resume),
    );
    a.br(run);
    wasm!(a; End);
    // UNDO: restore and keep popping.
    wasm!(a; LocalGet(v.k), I32Const(UNDO), I32Eq, If(BlockType::Empty));
    slot_addr(a, v, v.x);
    wasm!(a; LocalGet(v.e), I32Load(m32(12)), I32Store(m32(8)));
    a.br(again);
    wasm!(a; End);
    // MODE: restore the bits and keep popping.
    wasm!(a; LocalGet(v.k), I32Const(MODE), I32Eq, If(BlockType::Empty), LocalGet(v.e), I32Load(m32(12)));
    set_mode(a, v);
    a.br(again);
    wasm!(a; End);
    // STAR: give back one character, down to the minimum.
    wasm!(a; LocalGet(v.k), I32Const(STAR), I32Eq, If(BlockType::Empty));
    star_dir(a, v);
    wasm!(a;
        LocalGet(v.e), I32Load(m32(16)), LocalSet(v.t),
        LocalGet(v.dir), If(BlockType::Empty),
    );
    star_give_back_backward(a, v);
    wasm!(a;
        Else,
        LocalGet(v.e), I32Load(m32(12)), I32Const(1), I32Sub, LocalSet(v.pos),
        LocalGet(v.umode), LocalGet(v.w), I32And, LocalGet(v.pos), LocalGet(v.t), I32GtU, I32And,
        If(BlockType::Empty),
    );
    unit(a, v.s, v.pos, v.w);
    wasm!(a;
        I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq,
        LocalGet(v.pos), I32Const(1), I32Sub, LocalSet(v.n),
    );
    unit(a, v.s, v.n, v.w);
    wasm!(a;
        I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq, I32And,
        If(BlockType::Empty), LocalGet(v.n), LocalSet(v.pos), End,
        End,
        LocalGet(v.pos), LocalGet(v.t), I32GtU, If(BlockType::Empty),
        LocalGet(v.e), LocalGet(v.pos), I32Store(m32(12)),
        LocalGet(v.sp), I32Const(1), I32Add, LocalSet(v.sp),
        End,
        End,
        LocalGet(v.x), I32Const(5), I32Add, LocalSet(v.pc),
    );
    a.br(run);
    wasm!(a; End);
    // STAR_LAZY: take one more character, up to the maximum.
    wasm!(a; LocalGet(v.k), I32Const(STAR_LAZY), I32Eq, If(BlockType::Empty));
    star_dir(a, v);
    wasm!(a;
        LocalGet(v.e), I32Load(m32(12)), LocalSet(v.pos),
        LocalGet(v.e), I32Load(m32(16)), LocalSet(v.n),
        LocalGet(v.x), LocalSet(v.pc),
    );
    word(a, v, 3);
    wasm!(a; LocalSet(v.y));
    word(a, v, 4);
    wasm!(a; LocalSet(v.z));
    step(a, v, v.y, v.z, helpers);
    wasm!(a; I32Eqz);
    a.br_if(again);
    wasm!(a;
        LocalGet(v.nxt), LocalSet(v.pos),
        LocalGet(v.n), I32Const(1), I32Add, LocalTee(v.n),
    );
    word(a, v, 2);
    wasm!(a;
        I32LtU, If(BlockType::Empty),
        LocalGet(v.e), LocalGet(v.pos), I32Store(m32(12)),
        LocalGet(v.e), LocalGet(v.n), I32Store(m32(16)),
        LocalGet(v.sp), I32Const(1), I32Add, LocalSet(v.sp),
        End,
        LocalGet(v.pc), I32Const(5), I32Add, LocalSet(v.pc),
    );
    a.br(run);
    // LOOK_POS: its body failed; keep popping.
    wasm!(a; End);
    a.br(again);
    wasm!(a; End);
}

/// `dir` = the direction of the star instruction at `x`.
fn star_dir(a: &mut Asm<'_>, v: Vm) {
    wasm!(a;
        LocalGet(v.code), LocalGet(v.x), I32Const(2), I32Shl, I32Add, I32Load(m32(0)),
        I32Const(OP_BACKWARD), I32And, LocalSet(v.dir),
    );
}

/// A backward greedy star's entry at `e` (minimum position `t`, above
/// `pos`): give back the character starting at its `pos` (a whole
/// surrogate pair under `u`), keeping the entry while above the minimum.
fn star_give_back_backward(a: &mut Asm<'_>, v: Vm) {
    wasm!(a;
        LocalGet(v.e), I32Load(m32(12)), LocalTee(v.n), I32Const(1), I32Add, LocalSet(v.pos),
        LocalGet(v.umode), LocalGet(v.w), I32And, LocalGet(v.pos), LocalGet(v.t), I32LtU, I32And,
        If(BlockType::Empty),
    );
    unit(a, v.s, v.n, v.w);
    wasm!(a; I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq);
    unit(a, v.s, v.pos, v.w);
    wasm!(a;
        I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq, I32And,
        If(BlockType::Empty), LocalGet(v.pos), I32Const(1), I32Add, LocalSet(v.pos), End,
        End,
        LocalGet(v.pos), LocalGet(v.t), I32LtU, If(BlockType::Empty),
        LocalGet(v.e), LocalGet(v.pos), I32Store(m32(12)),
        LocalGet(v.sp), I32Const(1), I32Add, LocalSet(v.sp),
        End,
    );
}

/// `__rx_canon(cp, mode) -> cp` (design §5.6): `mode` `0` is the
/// non-unicode `Canonicalize` (`toUppercase` of the one unit, kept when the
/// result is not one unit or maps a non-ASCII unit to ASCII: the single
/// scalar case runs of `emit/unicode.rs` hold exactly the one-scalar
/// mappings); `1` is simple case folding over `FOLD`.
pub(super) fn emit_canon(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut a = Asm::new(helper_builder(leaves, &[RAW_I32; 2], &[RAW_I32; 3]));
    let (cp, mode, record, offset, stride) = (0, 1, 2, 3, 4);
    wasm!(a;
        LocalGet(cp), I32Const(0x80), I32LtU, If(BlockType::Empty),
        LocalGet(mode), If(BlockType::Result(ValType::I32)),
        LocalGet(cp), I32Const(0x20), I32Add, LocalGet(cp),
        LocalGet(cp), I32Const(0x41), I32Sub, I32Const(26), I32LtU, Select,
        Else,
        LocalGet(cp), I32Const(0x20), I32Sub, LocalGet(cp),
        LocalGet(cp), I32Const(0x61), I32Sub, I32Const(26), I32LtU, Select,
        End,
        Return,
        End,
        LocalGet(mode), I32Eqz, If(BlockType::Empty),
        LocalGet(cp),
        LocalGet(cp), I32Const(1), Call(case_simple(helpers)), LocalTee(record),
        LocalGet(record), I32Const(0x80), I32LtU, LocalGet(record), I32Const(0xFFFF), I32GtU, I32Or,
        Select, Return,
        End,
        GlobalGet(super::super::RX_FOLD_GLOBAL), I32Const(super::RAW_DATA), I32Add,
        I32Const(fold_runs()), I32Const(FOLD_RECORD), LocalGet(cp), Call(unicode_find(helpers)),
        LocalTee(record), I32Eqz, If(BlockType::Empty), LocalGet(cp), Return, End,
        LocalGet(cp), LocalGet(record), I32Load(m8(0)), I32Const(0x00FF_FFFF), I32And, I32Sub,
        LocalSet(offset),
        LocalGet(record), I32Load8U(m8(8)), LocalSet(stride),
        LocalGet(offset),
        LocalGet(record), I32Load8U(m8(3)), I32Const(1), I32Sub, LocalGet(stride), I32Mul, I32GtU,
        LocalGet(offset), LocalGet(stride), I32RemU, I32Or,
        If(BlockType::Empty), LocalGet(cp), Return, End,
        LocalGet(cp), LocalGet(record), I32Load(m8(4)), I32Add,
        End,
    );
    a.finish()
}

/// `__rx_class_has(prog, class, cp) -> bool`: whether `cp` is in one of the
/// sorted ranges of the class at `prog + class`.
pub(super) fn emit_class_has(leaves: &LeafSet) -> Function {
    let mut a = Asm::new(helper_builder(leaves, &[RAW_I32; 3], &[RAW_I32; 4]));
    let (prog, class, cp, base, lo, hi, mid) = (0, 1, 2, 3, 4, 5, 6);
    wasm!(a;
        LocalGet(prog), LocalGet(class), I32Add, LocalTee(base), I32Load(m32(0)), LocalSet(hi),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(lo), LocalGet(hi), I32GeU, BrIf(1),
        LocalGet(lo), LocalGet(hi), I32Add, I32Const(1), I32ShrU, LocalSet(mid),
        LocalGet(base), LocalGet(mid), I32Const(3), I32Shl, I32Add, I32Load(m32(4)),
        LocalGet(cp), I32LeU,
        If(BlockType::Empty),
        LocalGet(mid), I32Const(1), I32Add, LocalSet(lo),
        Else,
        LocalGet(mid), LocalSet(hi),
        End,
        Br(0), End, End,
        LocalGet(lo), I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(cp),
        LocalGet(base), LocalGet(lo), I32Const(3), I32Shl, I32Add, I32Load(m32(0)),
        I32LeU,
        End,
    );
    a.finish()
}

/// The `regexp_vm` harness: each case emits a module whose `main` is
/// replaced by a driver that calls `__rx_compile` and `__rx_match` directly,
/// then reads the capture slots from the final memory.
#[cfg(test)]
#[cfg(feature = "native-run")]
mod regexp_vm {
    use std::ops::Range;

    use wasm_encoder::{CodeSection, Function, Instruction, MemArg, RawSection, ValType};
    use wasmparser::{Parser, Payload};

    use crate::emit::{
        CompileOptions, EXC_PENDING_GLOBAL, FnLayout, HEAP_BITS, Helpers, SP_GLOBAL, StackGuard,
        UNDEFINED_BITS, Unwind, collect_strings, realm::DisposalScope,
        sections::build_type_and_function_sections,
    };
    use crate::ir::{IrNode, IrProgram, IrStmt, JsStr};
    use crate::regexp::SyntaxIssue;

    /// What a match produced.
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        /// The capture slots `(start, end)` of the groups, `-1` when unset.
        Match(Vec<i32>),
        NoMatch,
        /// The uncaught exception's report on fd 2.
        Threw(String),
    }

    fn units(text: &str) -> JsStr {
        text.encode_utf16().collect()
    }

    fn memarg(offset: u64, align: u32) -> MemArg {
        MemArg {
            offset,
            align,
            memory_index: 0,
        }
    }

    /// `main`: compile `src` / `flags`, root the program and a capture block
    /// on the shadow stack, then match `input` at each unit index from `at`
    /// on (the scan of `RegExpBuiltinExec`, by units); the capture block's
    /// address as the completion, `-1` for no match, or the exception left
    /// pending for `_start` to report.
    fn driver(helpers: Helpers<'_>, src: i32, flags: i32, input: i32, at: i32) -> Function {
        use Instruction::*;
        use wasm_encoder::BlockType;
        let mut f = Function::new([(4, ValType::I32)]);
        let (prog, caps, result, pos) = (0, 1, 2, 3);
        let root = |f: &mut Function, local: u32, offset: u64| {
            f.instruction(&GlobalGet(SP_GLOBAL));
            f.instruction(&LocalGet(local));
            f.instruction(&I64ExtendI32U);
            f.instruction(&I64Const(HEAP_BITS));
            f.instruction(&I64Or);
            f.instruction(&I64Store(memarg(offset, 3)));
        };
        for op in [
            I32Const(src),
            I32Const(flags),
            Call(helpers.rx_compile()),
            LocalTee(prog),
            I32Eqz,
            If(BlockType::Empty),
            I64Const(UNDEFINED_BITS),
            Return,
            End,
            GlobalGet(SP_GLOBAL),
            I32Const(16),
            I32Sub,
            GlobalSet(SP_GLOBAL),
        ] {
            f.instruction(&op);
        }
        root(&mut f, prog, 8);
        for op in [
            LocalGet(prog),
            I32Load(memarg(12, 2)),
            I32Const(1),
            I32Shl,
            LocalGet(prog),
            I32Load(memarg(16, 2)),
            I32Add,
            I32Const(2),
            I32Shl,
            LocalTee(result),
            I32Const(8),
            I32Add,
            Call(helpers.alloc),
            LocalTee(caps),
            I32Const(i32::from(crate::abi::TYPE_RAW)),
            I32Store8(memarg(0, 0)),
            LocalGet(caps),
            LocalGet(result),
            I32Store(memarg(4, 2)),
        ] {
            f.instruction(&op);
        }
        root(&mut f, caps, 16);
        for op in [
            I32Const(at),
            LocalSet(pos),
            Loop(BlockType::Empty),
            LocalGet(prog),
            I32Const(input),
            LocalGet(pos),
            LocalGet(caps),
            Call(helpers.rx_match()),
            LocalSet(result),
            GlobalGet(EXC_PENDING_GLOBAL),
            If(BlockType::Empty),
            I64Const(UNDEFINED_BITS),
            Return,
            End,
            LocalGet(result),
            If(BlockType::Empty),
            LocalGet(caps),
            F64ConvertI32U,
            I64ReinterpretF64,
            Return,
            End,
            LocalGet(pos),
            I32Const(input),
            I32Load(memarg(u64::from(crate::abi::STR_LEN_OFFSET), 2)),
            I32GeU,
            If(BlockType::Empty),
            F64Const((-1.0).into()),
            I64ReinterpretF64,
            Return,
            End,
            LocalGet(pos),
            I32Const(1),
            I32Add,
            LocalSet(pos),
            Br(0),
            End,
            Unreachable,
            End,
        ] {
            f.instruction(&op);
        }
        f
    }

    /// `bytes` with the body of `main` (the first defined function)
    /// replaced by `main`.
    fn replace_main(bytes: &[u8], main: &Function) -> Vec<u8> {
        let mut module = wasm_encoder::Module::new();
        let mut code: Option<CodeSection> = None;
        let slice = |range: Range<usize>| &bytes[range];
        for payload in Parser::new(0).parse_all(bytes) {
            match payload.expect("valid payload") {
                Payload::CodeSectionStart { .. } => code = Some(CodeSection::new()),
                Payload::CodeSectionEntry(body) => {
                    let section = code.as_mut().expect("in the code section");
                    if section.is_empty() {
                        section.function(main);
                    } else {
                        let range = body.range();
                        let start = usize::try_from(range.start).expect("start");
                        let end = usize::try_from(range.end).expect("end");
                        section.raw(slice(start..end));
                    }
                }
                payload => {
                    if let Some(section) = code.take() {
                        module.section(&section);
                    }
                    if let Some((id, range)) = payload.as_section() {
                        let start = usize::try_from(range.start).expect("start");
                        let end = usize::try_from(range.end).expect("end");
                        module.section(&RawSection {
                            id,
                            data: slice(start..end),
                        });
                    }
                }
            }
        }
        module.finish()
    }

    /// Compile `pattern` under `flags` and match `input` from `at`; `slots`
    /// capture slots are read back.
    fn run(pattern: &JsStr, flags: &str, input: &JsStr, at: i32, slots: usize) -> Outcome {
        run_with(
            pattern,
            flags,
            input,
            at,
            slots,
            crate::emit::gc_stress_from_env(),
        )
    }

    /// [`run`] built with the `gc_stress` interval `gc_stress`.
    fn run_with(
        pattern: &JsStr,
        flags: &str,
        input: &JsStr,
        at: i32,
        slots: usize,
        gc_stress: u32,
    ) -> Outcome {
        let program = IrProgram {
            entry: crate::ir::EntryKind::Script,
            locals: 0,
            stmts: [
                pattern.clone(),
                units(flags),
                input.clone(),
                units("RegExp"),
            ]
            .into_iter()
            .map(|text| IrStmt::Expr(IrNode::Str(text)))
            .collect(),
            functions: Vec::new(),
            module_cells: 0,
        };
        // Lay out under the disposal scope `emit` enters, held until after
        // `emit` returns, so the baked addresses match the module.
        let _disposal = DisposalScope::of(&program);
        let (offsets, strings_end) = collect_strings(&program);
        let address = |text: &JsStr| *offsets.get_str(text).expect("interned");
        let layout = FnLayout {
            info: strings_end,
            blocks: strings_end,
            realm: strings_end,
            unicode: strings_end,
        };
        let unwind = std::cell::RefCell::new(Unwind::default());
        let (split, boxed) = crate::emit::direct::split(&program);
        let (.., helpers, _) = build_type_and_function_sections(&split, boxed, &unwind, layout);
        let main = driver(
            helpers,
            address(pattern),
            address(&units(flags)),
            address(input),
            at,
        );
        let bytes = crate::emit::emit(
            &program,
            CompileOptions {
                print_completion: true,
                gc_stress,
                stack_guard: StackGuard::Runner,
                full_runtime: true,
            },
        );
        let bytes = replace_main(&bytes, &main);
        wasmparser::Validator::new()
            .validate_all(&bytes)
            .expect("valid module");
        let done = crate::run::run_inspect(&bytes).expect("module runs");
        if done.code != 0 {
            return Outcome::Threw(done.stderr);
        }
        let completion: i64 = done.stdout.trim().parse().expect("an integer");
        if completion < 0 {
            return Outcome::NoMatch;
        }
        let caps = usize::try_from(completion).expect("address") + 8;
        Outcome::Match(
            (0..slots)
                .map(|k| {
                    let at = caps + 4 * k;
                    i32::from_le_bytes(done.memory[at..at + 4].try_into().expect("slot"))
                })
                .collect(),
        )
    }

    /// Match `pattern` / `flags` on `input` from 0.
    fn exec(pattern: &str, flags: &str, input: &str, slots: usize) -> Outcome {
        run(&units(pattern), flags, &units(input), 0, slots)
    }

    /// [`exec`] with a collection at every allocation.
    fn exec_gc_stress(pattern: &str, flags: &str, input: &str, slots: usize) -> Outcome {
        run_with(&units(pattern), flags, &units(input), 0, slots, 1)
    }

    fn matched(slots: &[i32]) -> Outcome {
        Outcome::Match(slots.to_vec())
    }

    /// The report of a thrown `kind` contains `message`.
    fn assert_threw(outcome: &Outcome, kind: &str, message: &str) {
        assert!(
            matches!(outcome, Outcome::Threw(stderr) if stderr.contains(kind) && stderr.contains(message)),
            "expected {kind}: {message}, got {outcome:?}"
        );
    }

    #[test]
    fn alternation_and_quantifier_backtracking() {
        assert_eq!(exec("a(b|bc)d", "", "abcd", 4), matched(&[0, 4, 1, 3]));
        // ECMA-262 §22.2.2.3 examples.
        assert_eq!(
            exec("((a)|(ab))((c)|(bc))", "", "abc", 14),
            matched(&[0, 3, 0, 1, 0, 1, -1, -1, 1, 3, -1, -1, 1, 3])
        );
        assert_eq!(exec("a[a-z]{2,4}", "", "abcdefghi", 2), matched(&[0, 5]));
        assert_eq!(exec("a[a-z]{2,4}?", "", "abcdefghi", 2), matched(&[0, 3]));
        assert_eq!(
            exec("(aa|aabaac|ba|b|c)*", "", "aabaac", 4),
            matched(&[0, 4, 2, 4])
        );
        assert_eq!(
            exec("(a|ab)(c|bcd)(d*)", "", "abcd", 8),
            matched(&[0, 4, 0, 1, 1, 4, 4, 4])
        );
        assert_eq!(exec("x*y+$", "", "xxyyz", 2), Outcome::NoMatch);
        assert_eq!(exec("(?:ab){2,}c", "", "abababc", 2), matched(&[0, 7]));
    }

    #[test]
    fn empty_check_terminates() {
        assert_eq!(exec("(a*)*", "", "b", 4), matched(&[0, 0, -1, -1]));
        assert_eq!(exec("(a*)b\\1+", "", "baaaac", 4), matched(&[0, 1, 0, 0]));
        assert_eq!(exec("(?:a?)*?b", "", "aab", 2), matched(&[0, 3]));
        assert_eq!(exec("(?:|a)*", "", "aaa", 2), matched(&[0, 3]));
        assert_eq!(exec("(?:a|)*", "", "aaa", 2), matched(&[0, 3]));
    }

    #[test]
    fn captures_reset_per_iteration() {
        assert_eq!(
            exec("(z)((a+)?(b+)?(c))*", "", "zaacbbbcac", 12),
            matched(&[0, 10, 0, 1, 8, 10, 8, 9, -1, -1, 9, 10])
        );
        assert_eq!(exec("(?:(a)|b)*", "", "ab", 4), matched(&[0, 2, -1, -1]));
    }

    #[test]
    fn backreference_forward_and_case_insensitive() {
        assert_eq!(exec("\\1(a)", "", "aa", 4), matched(&[0, 1, 0, 1]));
        assert_eq!(exec("(a)\\1", "i", "aA", 4), matched(&[0, 2, 0, 1]));
        assert_eq!(exec("(a)\\1", "", "aA", 4), Outcome::NoMatch);
        assert_eq!(exec("(?:(a)|b)\\1c", "", "bc", 4), matched(&[0, 2, -1, -1]));
        assert_eq!(
            exec("(\u{e5})\\1", "iu", "\u{e5}\u{c5}", 4),
            matched(&[0, 2, 0, 1])
        );
    }

    #[test]
    fn lookahead_atomic() {
        assert_eq!(exec("(?=(a+))", "", "baaabac", 4), matched(&[1, 1, 1, 4]));
        assert_eq!(
            exec("(?=(a+))a*b\\1", "", "baaabac", 4),
            matched(&[3, 6, 3, 4])
        );
        assert_eq!(
            exec("(.*?)a(?!(a+)b\\2c)\\2(.*)", "", "baaabaac", 8),
            matched(&[0, 8, 0, 2, -1, -1, 3, 8])
        );
        assert_eq!(exec("(?!a)\\w", "", "ab", 2), matched(&[1, 2]));
    }

    /// Inside a lookbehind every reading instruction takes the character
    /// ending at the position and moves left: `CHAR` runs, `CLASS` /
    /// `NCLASS`, `ANY`, the star loops (a greedy one gives back a whole
    /// surrogate pair under `u`) and backreferences.
    #[test]
    fn lookbehind_backward_reads() {
        assert_eq!(exec("(?<=ab)c", "", "abc", 2), matched(&[2, 3]));
        assert_eq!(exec("(?<=ab)c", "", "bac", 2), Outcome::NoMatch);
        assert_eq!(exec("(?<=ab)c", "i", "ABc", 2), matched(&[2, 3]));
        assert_eq!(exec("(?<=[a-c][0-9])x", "", "zb7x", 2), matched(&[3, 4]));
        assert_eq!(exec("(?<![0-9])x", "", "1x x", 2), matched(&[3, 4]));
        assert_eq!(exec("(?<=^.)x", "", "\nx", 2), Outcome::NoMatch);
        assert_eq!(exec("(?<=^.)x", "s", "\nx", 2), matched(&[1, 2]));
        // Under `u` a pair ending at the position is one character, a lone
        // surrogate its own.
        assert_eq!(
            exec("(?<=(.))x", "u", "\u{1f600}x", 4),
            matched(&[2, 3, 0, 2])
        );
        assert_eq!(
            exec("(?<=(.))x", "", "\u{1f600}x", 4),
            matched(&[2, 3, 1, 2])
        );
        assert_eq!(
            exec("(?<=\\uDE00)x", "u", "\u{1f600}x", 2),
            Outcome::NoMatch
        );
        assert_eq!(exec("(?<=\\uDE00)x", "", "\u{1f600}x", 2), matched(&[2, 3]));
        assert_eq!(
            exec("(?<=[\u{1f600}])x", "u", "\u{1f600}x", 2),
            matched(&[2, 3])
        );
        let lone: JsStr = [0xDE00, u16::from(b'x')].into_iter().collect();
        assert_eq!(
            run(&units("(?<=(.))x"), "u", &lone, 0, 4),
            matched(&[1, 2, 0, 1])
        );
        // Backward stars.
        assert_eq!(exec("(?<=(a*))b", "", "aab", 4), matched(&[2, 3, 0, 2]));
        assert_eq!(exec("(?<=(a*?))b", "", "aab", 4), matched(&[2, 3, 2, 2]));
        assert_eq!(exec("(?<=^(a*?))b", "", "aab", 4), matched(&[2, 3, 0, 2]));
        assert_eq!(
            exec("(?<=\\uD83D.*)x", "u", "\u{1f600}x", 2),
            Outcome::NoMatch
        );
        assert_eq!(
            exec("(?<=\\uD83D.*)x", "", "\u{1f600}x", 2),
            matched(&[2, 3])
        );
        // A counted loop's body and a group run backward too.
        assert_eq!(exec("(?<=(?:ab){2})c", "", "ababc", 2), matched(&[4, 5]));
        assert_eq!(
            exec("(?<=(\\w){3})d", "", "abcd", 4),
            matched(&[3, 4, 0, 1])
        );
        // Backreferences compare backward, also over pairs.
        assert_eq!(exec("(?<=\\1(a))b", "", "aab", 4), matched(&[2, 3, 1, 2]));
        assert_eq!(
            exec("(.)(?<=\\1\\1)", "u", "a\u{1f600}\u{1f600}", 4),
            matched(&[3, 5, 3, 5])
        );
        // A negative lookbehind's captures are unset after it.
        assert_eq!(exec("(?<!x(a))b", "", "ab", 4), matched(&[1, 2, -1, -1]));
    }

    /// Named groups are numbered with the others; `\k<name>` resolves
    /// forward through the name table; a duplicate name's `BACKREF`
    /// compares the participating group of its list (none: empty).
    #[test]
    fn named_groups_and_backreferences() {
        assert_eq!(exec("(?<a>x)\\k<a>", "", "xx", 4), matched(&[0, 2, 0, 1]));
        assert_eq!(exec("\\k<a>(?<a>x)", "", "x", 4), matched(&[0, 1, 0, 1]));
        assert_eq!(
            exec("(.)(?<n>.)\\k<n>\\1", "", "abba", 6),
            matched(&[0, 4, 0, 1, 1, 2])
        );
        assert_eq!(
            exec("(?:(?<a>x)|(?<a>y))\\k<a>", "", "yy", 6),
            matched(&[0, 2, -1, -1, 0, 1])
        );
        assert_eq!(
            exec("^(?:(?<a>x)|(?<a>y))\\k<a>$", "", "yx", 6),
            Outcome::NoMatch
        );
        assert_eq!(
            exec("(?<b>.)(?:(?<a>x)|(?<a>y))?\\k<a>\\k<b>", "", "qq", 8),
            matched(&[0, 2, 0, 1, -1, -1, -1, -1])
        );
        assert_eq!(
            exec("(?<\\u0061>.)\\k<\\u{61}>", "u", "\u{1F600}\u{1F600}", 4),
            matched(&[0, 4, 0, 2])
        );
        assert_eq!(exec("(?<=(?<a>x))y", "", "xy", 4), matched(&[1, 2, 0, 1]));
        assert_eq!(
            exec("(?<=\\k<a>(?<a>.))z", "", "aaz", 4),
            matched(&[2, 3, 1, 2])
        );
    }

    #[test]
    fn modifiers_scope_and_restore() {
        assert_eq!(exec("(?i:a)b", "", "Ab", 2), matched(&[0, 2]));
        assert_eq!(exec("(?i:a)b", "", "AB", 2), Outcome::NoMatch);
        assert_eq!(exec("a(?-i:b)", "i", "Ab", 2), matched(&[0, 2]));
        assert_eq!(exec("a(?-i:b)", "i", "AB", 2), Outcome::NoMatch);
        assert_eq!(exec("(?i:[a-z])", "", "Q", 2), matched(&[0, 1]));
        assert_eq!(exec("(?i:x[^a-z])", "", "X1", 2), matched(&[0, 2]));
        assert_eq!(exec("(?i:x[^a-z])", "", "XQ", 2), Outcome::NoMatch);
        assert_eq!(exec("(a)(?i:\\1)", "", "aA", 4), matched(&[0, 2, 0, 1]));
        assert_eq!(exec("(a)\\1", "", "aA", 4), Outcome::NoMatch);
        assert_eq!(exec("(?i:a+)b", "", "aAAb", 2), matched(&[0, 4]));
        assert_eq!(exec("(?m:^b)", "", "a\nb", 2), matched(&[2, 3]));
        assert_eq!(exec("(?m:a$)|b$", "", "a\nb", 2), matched(&[0, 1]));
        assert_eq!(exec("(?-m:^b)", "m", "a\nb", 2), Outcome::NoMatch);
        assert_eq!(exec("(?s:.)", "", "\n", 2), matched(&[0, 1]));
        assert_eq!(exec("(?s:a).", "", "a\n", 2), Outcome::NoMatch);
        assert_eq!(exec("(?-s:.)", "s", "\n", 2), Outcome::NoMatch);
        // Backtracking out of a group restores the enclosing bits.
        assert_eq!(exec("(?:(?i:a)z|a)b", "", "aB", 2), Outcome::NoMatch);
        assert_eq!(exec("(?:(?i:a)z|a)b", "", "ab", 2), matched(&[0, 2]));
        assert_eq!(exec("(?!(?i:a)x)a", "", "a", 2), matched(&[0, 1]));
        assert_eq!(exec("(?!(?i:a)x)a", "", "A", 2), Outcome::NoMatch);
        assert_eq!(exec("(?=(?i:a))a", "", "A", 2), Outcome::NoMatch);
        assert_eq!(exec("(?i:(?-i:a)b)", "", "aB", 2), matched(&[0, 2]));
        assert_eq!(exec("(?i:(?-i:a)b)", "", "AB", 2), Outcome::NoMatch);
        // Inside a lookbehind (compiled backward).
        assert_eq!(exec("(?<=(?i:a)b)c", "", "Abc", 2), matched(&[2, 3]));
        assert_eq!(exec("(?<=(?i:a)b)c", "", "ABc", 2), Outcome::NoMatch);
        // `i` in `u` mode: simple case folding, the extended `\w` and `\b`.
        assert_eq!(exec("(?i:\u{17f})", "u", "S", 2), matched(&[0, 1]));
        assert_eq!(exec("\u{17f}", "u", "S", 2), Outcome::NoMatch);
        assert_eq!(exec("(?i:\\w)", "u", "\u{17f}", 2), matched(&[0, 1]));
        assert_eq!(exec("\\w", "u", "\u{17f}", 2), Outcome::NoMatch);
        assert_eq!(exec("(?i:\\b)\u{17f}", "u", "\u{17f}", 2), matched(&[0, 1]));
        assert_eq!(exec("\\b\u{17f}", "u", "\u{17f}", 2), Outcome::NoMatch);
        assert_eq!(
            exec("a(?i:\\B)\u{17f}", "u", "a\u{17f}", 2),
            matched(&[0, 2])
        );
    }

    #[test]
    fn canonicalize_non_unicode_keeps_non_ascii() {
        // U+017F uppercases to ASCII `S`, U+212A is its own uppercase: both
        // keep themselves without `u`.
        assert_eq!(exec("\u{17f}", "i", "s", 2), Outcome::NoMatch);
        assert_eq!(exec("\u{212a}", "i", "k", 2), Outcome::NoMatch);
        assert_eq!(exec("[a-z]", "i", "K", 2), matched(&[0, 1]));
        assert_eq!(exec("[^a-z]", "i", "K", 2), Outcome::NoMatch);
        assert_eq!(exec("\u{e5}", "i", "\u{c5}", 2), matched(&[0, 1]));
        assert_eq!(exec("[\u{e0}-\u{e5}]", "i", "\u{c3}", 2), matched(&[0, 1]));
        assert_eq!(exec("\u{df}", "i", "\u{1e9e}", 2), Outcome::NoMatch);
    }

    #[test]
    fn unicode_mode_surrogate_pairs() {
        assert_eq!(exec("^.$", "u", "\u{1f600}", 2), matched(&[0, 2]));
        assert_eq!(exec("^.$", "", "\u{1f600}", 2), Outcome::NoMatch);
        assert_eq!(exec("\\uD83D", "u", "\u{1f600}", 2), Outcome::NoMatch);
        assert_eq!(exec("\\uD83D", "", "\u{1f600}", 2), matched(&[0, 1]));
        assert_eq!(exec("[\u{1f600}]", "u", "\u{1f600}", 2), matched(&[0, 2]));
        assert_eq!(exec("\\u{1F600}", "u", "x\u{1f600}", 2), matched(&[1, 3]));
        assert_eq!(
            exec("\\uD83D\\uDE00", "u", "\u{1f600}", 2),
            matched(&[0, 2])
        );
        let lone: JsStr = [0xD83D].into_iter().collect();
        assert_eq!(run(&units("^.$"), "u", &lone, 0, 2), matched(&[0, 1]));
        // A greedy star gives back a whole pair.
        assert_eq!(exec("^.*\\uDE00", "u", "\u{1f600}", 2), Outcome::NoMatch);
        assert_eq!(exec(".*x", "u", "\u{1f600}\u{1f600}x", 2), matched(&[0, 5]));
    }

    #[test]
    fn simple_case_folding_unicode() {
        assert_eq!(exec("\u{212a}", "iu", "k", 2), matched(&[0, 1]));
        assert_eq!(exec("\u{17f}", "iu", "S", 2), matched(&[0, 1]));
        assert_eq!(exec("\u{df}", "iu", "\u{1e9e}", 2), matched(&[0, 1]));
        assert_eq!(exec("[\u{10400}]", "iu", "\u{10428}", 2), matched(&[0, 2]));
        assert_eq!(exec("\\w", "iu", "\u{17f}", 2), matched(&[0, 1]));
        assert_eq!(exec("\\W", "iu", "S", 2), Outcome::NoMatch);
        // U+212A is a word character under `i` + `u`: no boundary before `k`.
        assert_eq!(exec("\\Bk", "iu", "\u{212a}k", 2), matched(&[1, 2]));
        assert_eq!(exec("\\Bk", "i", "\u{212a}k", 2), Outcome::NoMatch);
    }

    #[test]
    fn dotall_and_multiline() {
        assert_eq!(exec("^b$", "m", "a\nb\nc", 2), matched(&[2, 3]));
        assert_eq!(exec("^b$", "", "a\nb\nc", 2), Outcome::NoMatch);
        assert_eq!(exec("a.c", "", "a\nc", 2), Outcome::NoMatch);
        assert_eq!(exec("a.c", "s", "a\nc", 2), matched(&[0, 3]));
        assert_eq!(exec("a.c", "", "a\u{2028}c", 2), Outcome::NoMatch);
        assert_eq!(exec("$", "m", "a\r\nb", 2), matched(&[1, 1]));
    }

    #[test]
    fn quantifier_bound_saturates() {
        assert_eq!(exec("a{0,4294967296}", "", "aaa", 2), matched(&[0, 3]));
        assert_eq!(exec("a{9007199254740991}", "", "aaa", 2), Outcome::NoMatch);
        assert_eq!(exec("(?:a){2,}?", "", "aaaa", 2), matched(&[0, 2]));
        assert_threw(
            &exec("a{2,1}", "", "aa", 2),
            "SyntaxError",
            "Invalid regular expression: /a{2,1}/: numbers out of order in {} quantifier",
        );
    }

    #[test]
    fn backtrack_stack_overflow_is_range_error() {
        let input = "a".repeat(1 << 20);
        assert_threw(
            &exec("(a)*c", "", &input, 2),
            "RangeError",
            "Maximum call stack size exceeded",
        );
    }

    #[test]
    fn syntax_errors_and_property_resolution() {
        // Properties and the `v` flag run; unknown names are SyntaxErrors.
        assert_eq!(exec("\\p{Lu}", "u", "aB", 2), matched(&[1, 2]));
        assert_eq!(exec("\\P{Lu}+", "u", "Ab1", 2), matched(&[1, 3]));
        assert_eq!(exec("(?i:a)", "dv", "A", 2), matched(&[0, 1]));
        assert_eq!(exec("a", "v", "ba", 2), matched(&[1, 2]));
        for pattern in ["\\p{UnknownName}", "\\p{lu}", "\\p{gc=Latin}", "\\p{Latin}"] {
            for flags in ["u", "v"] {
                assert_threw(
                    &exec(pattern, flags, "a", 2),
                    "SyntaxError",
                    &SyntaxIssue::InvalidPropertyName.render(pattern, flags),
                );
            }
        }
        // Invalid patterns are SyntaxErrors, whatever the flags.
        let invalid = |pattern: &str, flags: &str, issue: SyntaxIssue| {
            assert_threw(
                &exec(pattern, flags, "a", 2),
                "SyntaxError",
                &issue.render(pattern, flags),
            );
        };
        invalid("(", "g", SyntaxIssue::UnterminatedGroup);
        invalid("a", "gg", SyntaxIssue::InvalidFlags);
        invalid("\\p{L}", "", SyntaxIssue::InvalidEscape);
        invalid("(?ii:a)", "", SyntaxIssue::ModifiersRepeatedFlag);
        invalid("]", "", SyntaxIssue::LoneBracket);
        invalid("a{", "", SyntaxIssue::LoneBracket);
        invalid("a**", "", SyntaxIssue::NothingToRepeat);
        invalid("\\2(a)", "", SyntaxIssue::DecimalEscapeOutOfRange);
        invalid("[z-a]", "", SyntaxIssue::ClassRangeOutOfOrder);
        invalid("[\\d-z]", "u", SyntaxIssue::ClassEscapeInRange);
        invalid("(?<x>a)(", "", SyntaxIssue::UnterminatedGroup);
        invalid("(?<=a)\\2", "", SyntaxIssue::DecimalEscapeOutOfRange);
        invalid("\\k<y>(?<x>a)", "", SyntaxIssue::UndefinedGroupName);
        invalid("(?<x>a)(?<x>b)", "", SyntaxIssue::DuplicateGroupName);
        invalid("(", "d", SyntaxIssue::UnterminatedGroup);
        invalid("[a&&&b]", "v", SyntaxIssue::InvalidClassSetOperation);
        invalid("[a&&b--c]", "v", SyntaxIssue::MixedClassSetOperators);
        invalid("[(]", "v", SyntaxIssue::InvalidClassSetCharacter);
        invalid("[^\\q{ab}]", "v", SyntaxIssue::NegatedMayContainStrings);
        invalid(
            "\\p{Basic_Emoji}",
            "u",
            SyntaxIssue::PropertyOfStringsWithoutV,
        );
        invalid("\\\u{e9}", "", SyntaxIssue::InvalidEscape);
        // Outside `u` a class escape range end is a union of the atoms.
        assert_eq!(exec("[\\d-z]", "", "-", 2), matched(&[0, 1]));
        assert_eq!(exec("^[\\d-z]+$", "", "1-z", 2), matched(&[0, 3]));
        assert_eq!(exec("[\\d-z]", "", "y", 2), Outcome::NoMatch);
        // A non-ASCII identity escape outside `u`: valid unless `ID_Continue`.
        assert_eq!(exec("\\\u{20ac}", "", "\u{20ac}", 2), matched(&[0, 1]));
    }

    /// A `\\p` operand of a `v`-mode class: first, negated, before `--` /
    /// `&&`, nested. The validator's scratch block (its open class levels)
    /// stays rooted across the `__rx_load_names` of the `\\p`, so a
    /// collection there does not leave the levels to the `NAMES` block.
    #[test]
    fn v_mode_property_operands_survive_collection() {
        for exec_in in [exec, exec_gc_stress] {
            assert_eq!(exec_in("[^\\p{Ll}]", "v", "aB", 2), matched(&[1, 2]));
            assert_eq!(exec_in("[^\\p{Ll}]", "vi", "a", 2), Outcome::NoMatch);
            assert_eq!(
                exec_in("^[\\p{RGI_Emoji}--\\q{x}]$", "v", "\u{1F600}", 2),
                matched(&[0, 2])
            );
            assert_eq!(exec_in("[\\p{L}&&\\p{Ll}]", "v", "Ab", 2), matched(&[1, 2]));
            assert_eq!(exec_in("[\\P{Ll}--[A-Z]]", "v", "Ab1", 2), matched(&[2, 3]));
            assert_eq!(exec_in("[[\\p{Lu}]x]", "v", "aB", 2), matched(&[1, 2]));
            assert_threw(
                &exec_in("[^\\p{RGI_Emoji}]", "v", "a", 2),
                "SyntaxError",
                &SyntaxIssue::NegatedMayContainStrings.render("[^\\p{RGI_Emoji}]", "v"),
            );
            assert_threw(
                &exec_in("[\\p{Ll}--\\p{Lu}&&a]", "v", "a", 2),
                "SyntaxError",
                &SyntaxIssue::MixedClassSetOperators.render("[\\p{Ll}--\\p{Lu}&&a]", "v"),
            );
        }
    }

    /// `CLASS_STR` (design §5.9): the strings longest first, then the
    /// single code points, then the empty string; each a choice on
    /// backtracking; backward inside a lookbehind; folded under `i`.
    #[test]
    fn class_str_longest_first_and_backtracking() {
        assert_eq!(exec("[\\q{a|abc|ab}]", "v", "abcd", 2), matched(&[0, 3]));
        assert_eq!(
            exec("[\\q{a|abc|ab}]c", "v", "abd abc", 2),
            matched(&[4, 7])
        );
        assert_eq!(exec("[\\q{abc|ab}d]", "v", "xd", 2), matched(&[1, 2]));
        assert_eq!(exec("^[\\q{ab|}c]a", "v", "ab", 2), matched(&[0, 1]));
        assert_eq!(exec("^[\\q{ab|}]ab", "v", "ab", 2), matched(&[0, 2]));
        assert_eq!(exec("[\\q{ab|cd}]+", "v", "xabcdab", 2), matched(&[1, 7]));
        assert_eq!(exec("(?<=[\\q{ab|b}])c", "v", "abc", 2), matched(&[2, 3]));
        assert_eq!(exec("(?<=^[\\q{ab|b}])c", "v", "abc", 2), matched(&[2, 3]));
        assert_eq!(exec("[\\q{AB}]", "iv", "xab", 2), matched(&[1, 3]));
        assert_eq!(
            exec("[\\q{\u{1F600}\u{1F601}}]", "v", "\u{1F600}\u{1F601}", 2),
            matched(&[0, 4])
        );
        assert_eq!(exec("[\\q{ab}--\\q{ab}]", "v", "ab", 2), Outcome::NoMatch);
        assert_eq!(
            exec("[[\\q{ab|cd}]&&\\q{cd}]", "v", "abcd", 2),
            matched(&[2, 4])
        );
    }

    /// The `{n,m}` order is decided on the exact decimal values; matching
    /// uses the saturated bounds.
    #[test]
    fn quantifier_order_is_exact() {
        assert_threw(
            &exec("a{9007199254740992,9007199254740991}", "", "a", 2),
            "SyntaxError",
            &SyntaxIssue::QuantifierOutOfOrder.render("a{9007199254740992,9007199254740991}", ""),
        );
        assert_eq!(exec("a{00002,3}", "", "aaaa", 2), matched(&[0, 3]));
        assert_threw(
            &exec("a{010,9}", "", "a", 2),
            "SyntaxError",
            "numbers out of order in {} quantifier",
        );
        assert_eq!(
            exec("a{0,99999999999999999999}", "", "aa", 2),
            matched(&[0, 2])
        );
    }
}
