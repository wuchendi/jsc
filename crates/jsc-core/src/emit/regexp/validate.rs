//! `__rx_validate(src, bits)`: the guest port of the compile-time pattern
//! parser (`crate::regexp`, design/regexp.md §3.6, §4), so `new RegExp(p, f)`
//! and a literal reject exactly the same patterns with exactly the same
//! [`SyntaxIssue`]. It mirrors `Parser` routine by routine (same order of
//! checks, so the same issue wins): a real syntax error anywhere in the
//! pattern wins over a construct of a later stage, and of those the first
//! (the `d`, then the `v` flag, then pattern order) is reported. It builds
//! nothing; [`super::parse`] builds the nodes of a pattern it accepted.
//!
//! Its state lives in one scratch `TYPE_RAW` block: the alternatives (for
//! `MightBothParticipate`), the open groups, the group names and `\k`
//! references with their decoded code points, and the open `v`-mode class
//! levels, all sized by the pattern length. Nothing recurses.
//!
//! Result: `0` valid; a message key (a static string offset) for a
//! `SyntaxError`; a message key with bit 31 set for a later-stage
//! construct; [`VALIDATE_PENDING`] when out of memory left a `RangeError`
//! pending.

use wasm_encoder::{BlockType, Function, Instruction, ValType};

use super::super::{
    FnBuilder, Helpers, LeafSet, RAW_I32, RAW_I64, ROOT_BASE, StrOffsets, abi, emit_str_two_byte,
    static_key,
};
use super::data::{id_continue, id_start};
use super::parse::clamped;
use super::{
    Asm, FLAG_D, FLAG_U, FLAG_V, Input, RAW_DATA, alloc_raw, m32, read_char, unicode_in, unit,
};
use crate::regexp::SyntaxIssue;

/// The result of `__rx_validate` when an exception (out of memory) is
/// pending: no static string lives at offset 1.
pub(super) const VALIDATE_PENDING: i32 = 1;

/// The bit of a later-stage construct's result.
pub(super) const NOT_SUPPORTED: i32 = i32::MIN;

/// The seven binary properties of strings (`crate::regexp`).
const STRING_PROPERTIES: [&str; 7] = [
    "Basic_Emoji",
    "Emoji_Keycap_Sequence",
    "RGI_Emoji_Modifier_Sequence",
    "RGI_Emoji_Flag_Sequence",
    "RGI_Emoji_Tag_Sequence",
    "RGI_Emoji_ZWJ_Sequence",
    "RGI_Emoji",
];

/// The property names of the `name=value` form (`crate::regexp`).
const NON_BINARY_PROPERTIES: [&str; 6] = [
    "General_Category",
    "gc",
    "Script",
    "sc",
    "Script_Extensions",
    "scx",
];

/// Scratch bytes per pattern unit: an alternative (12), an open group (8), a
/// name (12), a reference (8), a code point (4), a class level (16).
const SCRATCH_PER_UNIT: i64 = 60;

/// `SetOp` of a `v`-mode class level.
const OP_UNKNOWN: i32 = 0;
const OP_UNION: i32 = 1;
const OP_INTERSECTION: i32 = 2;
const OP_SUBTRACTION: i32 = 3;
/// `SetLast` of a `v`-mode class level.
const LAST_START: i32 = 0;
const LAST_OPERAND: i32 = 1;
const LAST_RANGE: i32 = 2;
const LAST_OPERATOR: i32 = 3;

/// Define [`Locals`]: the parameters, then one local of the given class per
/// field in order.
macro_rules! locals {
    ($($name:ident: $class:ident),* $(,)?) => {
        /// The locals of `__rx_validate`.
        #[derive(Clone, Copy)]
        struct Locals {
            src: u32,
            bits: u32,
            $($name: u32,)*
        }

        impl Locals {
            fn declare(f: &mut FnBuilder<'_>) -> Self {
                let src = f.param(ROOT_BASE);
                let bits = f.param(RAW_I32);
                $(let $name = f.local($class);)*
                Self { src, bits, $($name,)* }
            }
        }
    };
}

locals! {
    sb: ROOT_BASE, maxbr: RAW_I64, num: RAW_I64,
    len: RAW_I32, w: RAW_I32, umode: RAW_I32, sets: RAW_I32, pos: RAW_I32, c: RAW_I32,
    nxt: RAW_I32, t: RAW_I32, et: RAW_I32, ht: RAW_I32, x: RAW_I32, y: RAW_I32, z: RAW_I32,
    res: RAW_I32, unsup: RAW_I32, quant: RAW_I32, alt: RAW_I32, ndisj: RAW_I32, nalts: RAW_I32,
    ngs: RAW_I32, captures: RAW_I32, nnames: RAW_I32, nrefs: RAW_I32, npool: RAW_I32,
    nsets: RAW_I32, aoff: RAW_I32, goff: RAW_I32, noff: RAW_I32, roff: RAW_I32, poff: RAW_I32,
    soff: RAW_I32, nstart: RAW_I32, val: RAW_I32, uflag: RAW_I32, digits: RAW_I32, gq: RAW_I32,
    ms: RAW_I32, me: RAW_I32, xs: RAW_I32, xe: RAW_I32, hasmax: RAW_I32, ps: RAW_I32,
    pe: RAW_I32, vs: RAW_I32, ve: RAW_I32, hasv: RAW_I32, neg: RAW_I32, pstr: RAW_I32,
    fa: RAW_I32, kind: RAW_I32, inr: RAW_I32, lo: RAW_I32, cls: RAW_I32, length: RAW_I32,
    strs: RAW_I32, range: RAW_I32, mx: RAW_I32, my: RAW_I32, j: RAW_I32, q: RAW_I32,
    tables: RAW_I32, usave: RAW_I32, utrail: RAW_I32, k: RAW_I32,
}

/// What every piece of the validator needs.
struct Vx<'a> {
    l: Locals,
    err: u32,
    strings: &'a StrOffsets,
    helpers: Helpers<'a>,
}

impl Vx<'_> {
    fn input(&self) -> Input {
        Input {
            s: self.l.src,
            w: self.l.w,
            umode: self.l.umode,
        }
    }

    fn key(&self, issue: SyntaxIssue) -> i32 {
        static_key(self.strings, issue.message())
    }
}

/// Every message key the validator can return, for the string table.
pub(super) fn strings() -> impl Iterator<Item = &'static str> {
    SyntaxIssue::ALL.iter().map(|issue| issue.message())
}

/// `__rx_validate(src, bits) -> 0 | key | key | NOT_SUPPORTED | 1`.
pub(super) fn emit_validate(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = FnBuilder::new(leaves);
    let l = Locals::declare(&mut f);
    let mut a = Asm::new(f);
    wasm!(a; Block(BlockType::Empty));
    let pending = a.label();
    wasm!(a; Block(BlockType::Empty));
    let err = a.label();
    let v = Vx {
        l,
        err,
        strings,
        helpers,
    };
    setup(&mut a, &v, pending);
    pattern(&mut a, &v);
    wasm!(a; LocalGet(l.unsup), Return, End, LocalGet(l.res), Return, End);
    wasm!(a; I32Const(VALIDATE_PENDING), End);
    a.finish()
}

/// Mode, tables, scratch, and the `d` / `v` flags (recorded first).
fn setup(a: &mut Asm<'_>, v: &Vx<'_>, pending: u32) {
    let l = &v.l;
    wasm!(a;
        LocalGet(l.bits), I32Const(FLAG_U | FLAG_V), I32And, I32Const(0), I32Ne, LocalSet(l.umode),
        LocalGet(l.bits), I32Const(FLAG_V), I32And, I32Const(0), I32Ne, LocalSet(l.sets),
        LocalGet(l.src), I32Load(m32(abi::STR_LEN_OFFSET)), LocalSet(l.len),
    );
    emit_str_two_byte(a, l.src);
    wasm!(a;
        LocalSet(l.w),
        Call(v.helpers.rx_load_fold()), LocalTee(l.tables), I32Eqz,
    );
    a.br_if(pending);
    alloc_raw(
        a,
        v.helpers,
        l.sb,
        |a| {
            clamped(a, |a| {
                wasm!(a;
                    LocalGet(l.len), I64ExtendI32U, I64Const(SCRATCH_PER_UNIT), I64Mul,
                    I64Const(128), I64Add,
                );
            });
        },
        pending,
    );
    // The areas, each sized for one entry per unit plus slack.
    wasm!(a; LocalGet(l.sb), I32Const(RAW_DATA), I32Add, LocalSet(l.t));
    for (local, per) in [
        (l.aoff, 12),
        (l.goff, 8),
        (l.noff, 12),
        (l.roff, 8),
        (l.poff, 4),
        (l.soff, 16),
    ] {
        wasm!(a;
            LocalGet(l.t), LocalSet(local),
            LocalGet(l.t), LocalGet(l.len), I32Const(2), I32Add, I32Const(per), I32Mul, I32Add,
            LocalSet(l.t),
        );
    }
    wasm!(a;
        I32Const(0), LocalSet(l.unsup), I32Const(0), LocalSet(l.pos), I32Const(0), LocalSet(l.nalts),
        I32Const(0), LocalSet(l.ngs), I32Const(0), LocalSet(l.captures), I32Const(0), LocalSet(l.nnames),
        I32Const(0), LocalSet(l.nrefs), I32Const(0), LocalSet(l.npool), I32Const(0), LocalSet(l.nsets),
        I32Const(0), LocalSet(l.ndisj), I64Const(0), LocalSet(l.maxbr),
    );
    for (flag, issue) in [
        (FLAG_D, SyntaxIssue::UnsupportedHasIndices),
        (FLAG_V, SyntaxIssue::UnsupportedUnicodeSets),
    ] {
        wasm!(a; LocalGet(l.bits), I32Const(flag), I32And, If(BlockType::Empty));
        not_supported(a, v, issue);
        wasm!(a; End);
    }
}

/// Return the `SyntaxError` `issue`.
fn raise(a: &mut Asm<'_>, v: &Vx<'_>, issue: SyntaxIssue) {
    wasm!(a; I32Const(v.key(issue)), LocalSet(v.l.res));
    a.br(v.err);
}

/// Return `issue` when the i32 on the stack is non-zero.
fn raise_if(a: &mut Asm<'_>, v: &Vx<'_>, issue: SyntaxIssue) {
    wasm!(a; If(BlockType::Empty));
    raise(a, v, issue);
    wasm!(a; End);
}

/// Record the later-stage construct `issue` unless one is recorded.
fn not_supported(a: &mut Asm<'_>, v: &Vx<'_>, issue: SyntaxIssue) {
    let l = &v.l;
    wasm!(a;
        LocalGet(l.unsup), I32Eqz, If(BlockType::Empty),
        I32Const(v.key(issue) | NOT_SUPPORTED), LocalSet(l.unsup),
        End,
    );
}

/// Push unit `pos + offset`, `-1` past the end.
fn peek_unit(a: &mut Asm<'_>, v: &Vx<'_>, offset: i32) {
    let l = &v.l;
    wasm!(a;
        LocalGet(l.pos), I32Const(offset), I32Add, LocalTee(l.t), LocalGet(l.len), I32LtU,
        If(BlockType::Result(ValType::I32)),
    );
    unit(a, l.src, l.t, l.w);
    wasm!(a; Else, I32Const(-1), End);
}

/// Push whether unit `pos + offset` is `ch`.
fn is_at(a: &mut Asm<'_>, v: &Vx<'_>, offset: i32, ch: u8) {
    peek_unit(a, v, offset);
    wasm!(a; I32Const(i32::from(ch)), I32Eq);
}

/// Push whether the next unit is `ch`, consuming it when it is.
fn eat(a: &mut Asm<'_>, v: &Vx<'_>, ch: u8) {
    let l = &v.l;
    is_at(a, v, 0, ch);
    wasm!(a;
        LocalTee(l.et), If(BlockType::Empty),
        LocalGet(l.pos), I32Const(1), I32Add, LocalSet(l.pos),
        End,
        LocalGet(l.et),
    );
}

/// `pos += n`.
fn skip(a: &mut Asm<'_>, v: &Vx<'_>, n: i32) {
    wasm!(a; LocalGet(v.l.pos), I32Const(n), I32Add, LocalSet(v.l.pos));
}

/// `bump(issue)`: the character at `pos` in `c`, consumed; `issue` at the
/// end of the pattern.
fn bump(a: &mut Asm<'_>, v: &Vx<'_>, issue: SyntaxIssue) {
    let l = &v.l;
    wasm!(a; LocalGet(l.pos), LocalGet(l.len), I32GeU);
    raise_if(a, v, issue);
    read_char(a, v.input(), l.pos, l.len, l.c, l.nxt);
    wasm!(a; LocalGet(l.nxt), LocalSet(l.pos));
}

/// Push whether the i32 local `ch` is one of the ASCII `set`.
fn one_of(a: &mut Asm<'_>, ch: u32, set: &[u8]) {
    wasm!(a; I32Const(0));
    for &byte in set {
        wasm!(a; LocalGet(ch), I32Const(i32::from(byte)), I32Eq, I32Or);
    }
}

/// Push whether the i32 local `ch` is an ASCII letter.
fn is_alpha(a: &mut Asm<'_>, ch: u32) {
    wasm!(a;
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61), I32Sub, I32Const(26), I32LtU,
        LocalGet(ch), I32Const(0x80), I32LtU, I32And,
    );
}

/// Push whether the i32 local `ch` is a decimal digit.
fn is_digit(a: &mut Asm<'_>, ch: u32) {
    wasm!(a; LocalGet(ch), I32Const(0x30), I32Sub, I32Const(10), I32LtU);
}

/// Push the value of the hex digit in i32 local `ch`, `-1` for none.
fn hex_of(a: &mut Asm<'_>, v: &Vx<'_>, ch: u32) {
    let ht = v.l.ht;
    wasm!(a;
        LocalGet(ch), I32Const(0x30), I32Sub, LocalTee(ht),
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61 - 10), I32Sub,
        I32Const(-1),
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61), I32Sub, I32Const(6), I32LtU,
        LocalGet(ch), I32Const(0x80), I32LtU, I32And, Select,
        LocalGet(ht), I32Const(10), I32LtU, Select,
    );
}

/// Push whether the code point in i32 local `ch` is in the identifier table
/// `(offset, count)` (non-ASCII, not a surrogate).
fn in_identifier_table(a: &mut Asm<'_>, v: &Vx<'_>, ch: u32, (offset, count): (i32, i32)) {
    let l = &v.l;
    wasm!(a;
        LocalGet(ch), I32Const(0xF800), I32And, I32Const(0xD800), I32Eq,
        LocalGet(ch), I32Const(0x10_FFFF), I32GtU, I32Or,
        If(BlockType::Result(ValType::I32)), I32Const(0), Else,
        LocalGet(l.tables), I32Const(RAW_DATA + offset), I32Add, I32Const(count), LocalGet(ch),
        Call(unicode_in(v.helpers)),
        End,
    );
}

/// Push `UnicodeIDContinue(ch)` (identity escapes: no `$`).
fn id_continue_char(a: &mut Asm<'_>, v: &Vx<'_>, ch: u32) {
    wasm!(a; LocalGet(ch), I32Const(0x80), I32LtU, If(BlockType::Result(ValType::I32)));
    is_alpha(a, ch);
    is_digit(a, ch);
    wasm!(a; I32Or, LocalGet(ch), I32Const(0x5F), I32Eq, I32Or, Else);
    in_identifier_table(a, v, ch, id_continue());
    wasm!(a; End);
}

/// Push `IdentifierStartChar(ch)` (`$`, `_`, `ID_Start`).
fn id_start_char(a: &mut Asm<'_>, v: &Vx<'_>, ch: u32) {
    wasm!(a; LocalGet(ch), I32Const(0x80), I32LtU, If(BlockType::Result(ValType::I32)));
    is_alpha(a, ch);
    one_of(a, ch, b"$_");
    wasm!(a; I32Or, Else);
    in_identifier_table(a, v, ch, id_start());
    wasm!(a; End);
}

/// Push `IdentifierPartChar(ch)` (`$`, `_`, ZWNJ, ZWJ, `ID_Continue`).
fn id_part_char(a: &mut Asm<'_>, v: &Vx<'_>, ch: u32) {
    wasm!(a;
        LocalGet(ch), I32Const(0x200C), I32Eq, LocalGet(ch), I32Const(0x200D), I32Eq, I32Or,
        If(BlockType::Result(ValType::I32)), I32Const(1), Else,
        LocalGet(ch), I32Const(0x80), I32LtU, If(BlockType::Result(ValType::I32)),
    );
    is_alpha(a, ch);
    is_digit(a, ch);
    wasm!(a; I32Or);
    one_of(a, ch, b"$_");
    wasm!(a; I32Or, Else);
    in_identifier_table(a, v, ch, id_continue());
    wasm!(a; End, End);
}

/// `Pattern`: the driver loop, then the pattern-wide checks.
fn pattern(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    new_disjunction(a, v);
    wasm!(a; I32Const(-1), LocalSet(l.x), LocalGet(l.ndisj), LocalSet(l.y));
    new_alternative(a, v);
    wasm!(a;
        I32Const(0), LocalSet(l.quant),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, next) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.pos), LocalGet(l.len), I32GeU);
    a.br_if(done);
    read_char(a, v.input(), l.pos, l.len, l.c, l.nxt);
    let is = |a: &mut Asm<'_>, ch: u8| {
        wasm!(a; LocalGet(l.c), I32Const(i32::from(ch)), I32Eq, If(BlockType::Empty));
    };
    is(a, b'|');
    skip(a, v, 1);
    // A sibling of the current alternative.
    alt_field(a, v, l.alt, 0);
    wasm!(a; I32Const(1), I32Sub, LocalSet(l.x));
    alt_field(a, v, l.alt, 4);
    wasm!(a; LocalSet(l.y));
    new_alternative(a, v);
    wasm!(a; I32Const(0), LocalSet(l.quant));
    a.br(next);
    wasm!(a; End);
    is(a, b'(');
    skip(a, v, 1);
    group_opening(a, v);
    // Push the frame `(outer, quantifiable)`, open a disjunction.
    wasm!(a;
        LocalGet(l.goff), LocalGet(l.ngs), I32Const(3), I32Shl, I32Add, LocalTee(l.t),
        LocalGet(l.alt), I32Store(m32(0)),
        LocalGet(l.t), LocalGet(l.gq), I32Store(m32(4)),
        LocalGet(l.ngs), I32Const(1), I32Add, LocalSet(l.ngs),
    );
    new_disjunction(a, v);
    wasm!(a; LocalGet(l.alt), LocalSet(l.x), LocalGet(l.ndisj), LocalSet(l.y));
    new_alternative(a, v);
    wasm!(a; I32Const(0), LocalSet(l.quant));
    a.br(next);
    wasm!(a; End);
    is(a, b')');
    skip(a, v, 1);
    wasm!(a; LocalGet(l.ngs), I32Eqz);
    raise_if(a, v, SyntaxIssue::UnmatchedParen);
    wasm!(a;
        LocalGet(l.ngs), I32Const(1), I32Sub, LocalTee(l.ngs), I32Const(3), I32Shl,
        LocalGet(l.goff), I32Add, LocalTee(l.t), I32Load(m32(0)), LocalSet(l.alt),
        LocalGet(l.t), I32Load(m32(4)), LocalSet(l.quant),
    );
    a.br(next);
    wasm!(a; End);
    one_of(a, l.c, b"*+?{");
    wasm!(a; If(BlockType::Empty));
    quantifier(a, v);
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::LoneBracket);
    wasm!(a; LocalGet(l.quant), I32Eqz);
    raise_if(a, v, SyntaxIssue::NothingToRepeat);
    wasm!(a; I32Const(0), LocalSet(l.quant));
    a.br(next);
    wasm!(a; End);
    one_of(a, l.c, b"}]");
    raise_if(a, v, SyntaxIssue::LoneBracket);
    one_of(a, l.c, b"^$");
    wasm!(a; If(BlockType::Empty));
    skip(a, v, 1);
    wasm!(a; I32Const(0), LocalSet(l.quant));
    a.br(next);
    wasm!(a; End);
    is(a, b'\\');
    skip(a, v, 1);
    atom_escape(a, v);
    wasm!(a; LocalSet(l.quant));
    a.br(next);
    wasm!(a; End);
    is(a, b'[');
    skip(a, v, 1);
    character_class(a, v);
    wasm!(a; I32Const(1), LocalSet(l.quant));
    a.br(next);
    wasm!(a; End);
    wasm!(a; LocalGet(l.nxt), LocalSet(l.pos), I32Const(1), LocalSet(l.quant));
    a.br(next);
    wasm!(a; End, End, LocalGet(l.ngs));
    raise_if(a, v, SyntaxIssue::UnterminatedGroup);
    wasm!(a; LocalGet(l.maxbr), LocalGet(l.captures), I64ExtendI32U, I64GtU);
    raise_if(a, v, SyntaxIssue::DecimalEscapeOutOfRange);
    undefined_references(a, v);
}

/// Push field `offset` of alternative `index` (i32 local).
fn alt_field(a: &mut Asm<'_>, v: &Vx<'_>, index: u32, offset: u32) {
    let l = &v.l;
    wasm!(a;
        LocalGet(l.aoff), LocalGet(index), I32Const(12), I32Mul, I32Add, I32Load(m32(offset)),
    );
}

/// `ndisj += 1`.
fn new_disjunction(a: &mut Asm<'_>, v: &Vx<'_>) {
    wasm!(a; LocalGet(v.l.ndisj), I32Const(1), I32Add, LocalSet(v.l.ndisj));
}

/// `alt` = a new alternative with parent `x` (`-1` none) in disjunction
/// `y`: `(parent + 1, disjunction, depth)`.
fn new_alternative(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a;
        LocalGet(l.aoff), LocalGet(l.nalts), I32Const(12), I32Mul, I32Add, LocalTee(l.t),
        LocalGet(l.x), I32Const(1), I32Add, I32Store(m32(0)),
        LocalGet(l.t), LocalGet(l.y), I32Store(m32(4)),
        LocalGet(l.t),
        LocalGet(l.x), I32Const(0), I32LtS, If(BlockType::Result(ValType::I32)), I32Const(0), Else,
    );
    alt_field(a, v, l.x, 8);
    wasm!(a;
        I32Const(1), I32Add, End,
        I32Store(m32(8)),
        LocalGet(l.nalts), LocalTee(l.alt), I32Const(1), I32Add, LocalSet(l.nalts),
    );
}

/// The group forms after `(`: `gq` = whether the group is quantifiable.
fn group_opening(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; Block(BlockType::Empty));
    let done = a.label();
    eat(a, v, b'?');
    wasm!(a;
        I32Eqz, If(BlockType::Empty),
        LocalGet(l.captures), I32Const(1), I32Add, LocalSet(l.captures),
        I32Const(1), LocalSet(l.gq),
    );
    a.br(done);
    wasm!(a; End);
    eat(a, v, b':');
    wasm!(a; If(BlockType::Empty), I32Const(1), LocalSet(l.gq));
    a.br(done);
    wasm!(a; End);
    eat(a, v, b'=');
    wasm!(a; If(BlockType::Empty), I32Const(0), LocalSet(l.gq));
    a.br(done);
    wasm!(a; End);
    eat(a, v, b'!');
    wasm!(a; If(BlockType::Empty), I32Const(0), LocalSet(l.gq));
    a.br(done);
    wasm!(a; End);
    is_at(a, v, 0, b'<');
    is_at(a, v, 1, b'=');
    is_at(a, v, 1, b'!');
    wasm!(a; I32Or, I32And, If(BlockType::Empty));
    skip(a, v, 2);
    not_supported(a, v, SyntaxIssue::UnsupportedLookbehind);
    wasm!(a; I32Const(0), LocalSet(l.gq));
    a.br(done);
    wasm!(a; End);
    is_at(a, v, 0, b'<');
    wasm!(a; If(BlockType::Empty));
    group_specifier(a, v);
    wasm!(a; I32Const(1), LocalSet(l.gq));
    a.br(done);
    wasm!(a; End);
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    one_of(a, l.z, b"ims-");
    wasm!(a; If(BlockType::Empty));
    modifiers(a, v);
    wasm!(a; I32Const(1), LocalSet(l.gq));
    a.br(done);
    wasm!(a; End);
    raise(a, v, SyntaxIssue::InvalidGroup);
    wasm!(a; End);
}

/// `(?<name>`: the name, a capture, the duplicate check
/// (`MightBothParticipate` against every earlier group of the name).
fn group_specifier(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    group_name(a, v, SyntaxIssue::InvalidGroupName);
    wasm!(a; LocalGet(l.captures), I32Const(1), I32Add, LocalSet(l.captures));
    not_supported(a, v, SyntaxIssue::UnsupportedNamedGroup);
    // `q` = a clash, over the earlier names `j`.
    wasm!(a; I32Const(0), LocalSet(l.q), I32Const(0), LocalSet(l.j), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.nnames), I32GeU);
    a.br_if(done);
    wasm!(a;
        LocalGet(l.noff), LocalGet(l.j), I32Const(12), I32Mul, I32Add, LocalTee(l.t),
        I32Load(m32(0)), LocalSet(l.xs), LocalGet(l.t), I32Load(m32(4)), LocalSet(l.xe),
        LocalGet(l.t), I32Load(m32(8)), LocalSet(l.mx),
        LocalGet(l.nstart), LocalSet(l.ms), LocalGet(l.npool), LocalGet(l.nstart), I32Sub, LocalSet(l.me),
    );
    same_name(a, v);
    wasm!(a; If(BlockType::Empty), LocalGet(l.alt), LocalSet(l.my));
    might_both_participate(a, v);
    wasm!(a;
        LocalGet(l.q), I32Or, LocalSet(l.q),
        End,
        LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j),
    );
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(l.noff), LocalGet(l.nnames), I32Const(12), I32Mul, I32Add, LocalTee(l.t),
        LocalGet(l.nstart), I32Store(m32(0)),
        LocalGet(l.t), LocalGet(l.npool), LocalGet(l.nstart), I32Sub, I32Store(m32(4)),
        LocalGet(l.t), LocalGet(l.alt), I32Store(m32(8)),
        LocalGet(l.nnames), I32Const(1), I32Add, LocalSet(l.nnames),
        LocalGet(l.q),
    );
    raise_if(a, v, SyntaxIssue::DuplicateGroupName);
}

/// Push whether the pool names `[xs, xs + xe)` and `[ms, ms + me)` (start,
/// length) are equal.
fn same_name(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a;
        Block(BlockType::Result(ValType::I32)),
        LocalGet(l.xe), LocalGet(l.me), I32Ne, If(BlockType::Empty), I32Const(0), Br(1), End,
        I32Const(0), LocalSet(l.k),
        Loop(BlockType::Empty),
        LocalGet(l.k), LocalGet(l.me), I32GeU, If(BlockType::Empty), I32Const(1), Br(2), End,
        LocalGet(l.poff), LocalGet(l.xs), LocalGet(l.k), I32Add, I32Const(2), I32Shl, I32Add, I32Load(m32(0)),
        LocalGet(l.poff), LocalGet(l.ms), LocalGet(l.k), I32Add, I32Const(2), I32Shl, I32Add, I32Load(m32(0)),
        I32Ne, If(BlockType::Empty), I32Const(0), Br(2), End,
        LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k),
        Br(0),
        End,
        Unreachable,
        End,
    );
}

/// Push `MightBothParticipate` of the groups in alternatives `mx` and `my`.
fn might_both_participate(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let result = a.label();
    // Climb the deeper one to the other's depth.
    for (deep, other) in [(l.mx, l.my), (l.my, l.mx)] {
        wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
        let (done, again) = (a.label() - 1, a.label());
        alt_field(a, v, deep, 8);
        alt_field(a, v, other, 8);
        wasm!(a; I32LeU);
        a.br_if(done);
        alt_field(a, v, deep, 0);
        wasm!(a; LocalTee(l.t), I32Eqz, If(BlockType::Empty), I32Const(1));
        a.br(result);
        wasm!(a; End, LocalGet(l.t), I32Const(1), I32Sub, LocalSet(deep));
        a.br(again);
        wasm!(a; End, End);
    }
    wasm!(a; Loop(BlockType::Empty));
    let again = a.label();
    wasm!(a; LocalGet(l.mx), LocalGet(l.my), I32Eq, If(BlockType::Empty), I32Const(1));
    a.br(result);
    wasm!(a; End);
    alt_field(a, v, l.mx, 4);
    alt_field(a, v, l.my, 4);
    wasm!(a; I32Eq, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End);
    alt_field(a, v, l.mx, 0);
    wasm!(a; LocalSet(l.t));
    alt_field(a, v, l.my, 0);
    wasm!(a; LocalTee(l.z), I32Eqz, LocalGet(l.t), I32Eqz, I32Or, If(BlockType::Empty), I32Const(1));
    a.br(result);
    wasm!(a;
        End,
        LocalGet(l.t), I32Const(1), I32Sub, LocalSet(l.mx),
        LocalGet(l.z), I32Const(1), I32Sub, LocalSet(l.my),
    );
    a.br(again);
    wasm!(a; End, Unreachable, End);
}

/// `GroupName` :: `<` `RegExpIdentifierName` `>` into the pool from
/// `nstart`; `issue` when malformed.
fn group_name(a: &mut Asm<'_>, v: &Vx<'_>, issue: SyntaxIssue) {
    let l = &v.l;
    eat(a, v, b'<');
    wasm!(a; I32Eqz);
    raise_if(a, v, issue);
    wasm!(a; LocalGet(l.npool), LocalSet(l.nstart), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.pos), LocalSet(l.lo), LocalGet(l.pos), LocalGet(l.len), I32GeU);
    a.br_if(done);
    unit(a, l.src, l.pos, l.w);
    wasm!(a; LocalSet(l.c));
    skip(a, v, 1);
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty));
    eat(a, v, b'u');
    wasm!(a; I32Eqz);
    raise_if(a, v, issue);
    wasm!(a; I32Const(1), LocalSet(l.uflag));
    unicode_escape_sequence(a, v);
    wasm!(a; I32Eqz);
    raise_if(a, v, issue);
    wasm!(a; LocalGet(l.val), LocalSet(l.c), Else);
    // A surrogate pair, escaped or not, in every mode.
    wasm!(a; LocalGet(l.c), I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq, If(BlockType::Empty));
    peek_unit(a, v, 0);
    wasm!(a;
        LocalTee(l.z), I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq, If(BlockType::Empty),
        LocalGet(l.c), I32Const(0xD800), I32Sub, I32Const(10), I32Shl,
        LocalGet(l.z), I32Const(0xDC00), I32Sub, I32Add, I32Const(0x1_0000), I32Add, LocalSet(l.c),
    );
    skip(a, v, 1);
    wasm!(a; End, End, End, LocalGet(l.npool), LocalGet(l.nstart), I32Eq, If(BlockType::Result(ValType::I32)));
    id_start_char(a, v, l.c);
    wasm!(a; Else);
    id_part_char(a, v, l.c);
    wasm!(a; End, I32Eqz, If(BlockType::Empty), LocalGet(l.lo), LocalSet(l.pos));
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.poff), LocalGet(l.npool), I32Const(2), I32Shl, I32Add, LocalGet(l.c), I32Store(m32(0)),
        LocalGet(l.npool), I32Const(1), I32Add, LocalSet(l.npool),
    );
    a.br(again);
    wasm!(a; End, End, LocalGet(l.npool), LocalGet(l.nstart), I32Eq);
    raise_if(a, v, issue);
    eat(a, v, b'>');
    wasm!(a; I32Eqz);
    raise_if(a, v, issue);
}

/// Every `\k<name>` must name a group.
fn undefined_references(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; I32Const(0), LocalSet(l.j), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.j), LocalGet(l.nrefs), I32GeU,
    );
    a.br_if(done);
    wasm!(a;
        LocalGet(l.roff), LocalGet(l.j), I32Const(3), I32Shl, I32Add, LocalTee(l.t),
        I32Load(m32(0)), LocalSet(l.ms), LocalGet(l.t), I32Load(m32(4)), LocalSet(l.me),
        I32Const(0), LocalSet(l.q), I32Const(0), LocalSet(l.y),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (found, scan) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.y), LocalGet(l.nnames), I32GeU);
    a.br_if(found);
    wasm!(a;
        LocalGet(l.noff), LocalGet(l.y), I32Const(12), I32Mul, I32Add, LocalTee(l.t),
        I32Load(m32(0)), LocalSet(l.xs), LocalGet(l.t), I32Load(m32(4)), LocalSet(l.xe),
    );
    same_name(a, v);
    wasm!(a; LocalTee(l.q));
    a.br_if(found);
    wasm!(a; LocalGet(l.y), I32Const(1), I32Add, LocalSet(l.y));
    a.br(scan);
    wasm!(a; End, End, LocalGet(l.q), I32Eqz);
    raise_if(a, v, SyntaxIssue::UndefinedGroupName);
    wasm!(a; LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j));
    a.br(again);
    wasm!(a; End, End);
}

/// The modifiers of `(?ims-ims:` through the `:`.
fn modifiers(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    // `x` = add, `y` = remove.
    let bit = |a: &mut Asm<'_>, v: &Vx<'_>| {
        peek_unit(a, v, 0);
        wasm!(a;
            LocalTee(l.z), I32Const(i32::from(b'i')), I32Eq,
            LocalGet(l.z), I32Const(i32::from(b'm')), I32Eq, I32Const(2), I32Mul, I32Or,
            LocalGet(l.z), I32Const(i32::from(b's')), I32Eq, I32Const(4), I32Mul, I32Or,
            LocalTee(l.k),
        );
    };
    wasm!(a; I32Const(0), LocalSet(l.x), I32Const(0), LocalSet(l.y), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    bit(a, v);
    wasm!(a; I32Eqz);
    a.br_if(done);
    wasm!(a; LocalGet(l.x), LocalGet(l.k), I32And);
    raise_if(a, v, SyntaxIssue::ModifiersRepeatedFlag);
    wasm!(a; LocalGet(l.x), LocalGet(l.k), I32Or, LocalSet(l.x));
    skip(a, v, 1);
    a.br(again);
    wasm!(a; End, End);
    eat(a, v, b'-');
    wasm!(a; If(BlockType::Empty), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    bit(a, v);
    wasm!(a; I32Eqz);
    a.br_if(done);
    wasm!(a; LocalGet(l.y), LocalGet(l.k), I32And);
    raise_if(a, v, SyntaxIssue::ModifiersRepeatedFlag);
    wasm!(a; LocalGet(l.x), LocalGet(l.k), I32And);
    raise_if(a, v, SyntaxIssue::ModifiersAddAndRemove);
    wasm!(a; LocalGet(l.y), LocalGet(l.k), I32Or, LocalSet(l.y));
    skip(a, v, 1);
    a.br(again);
    wasm!(a; End, End);
    is_at(a, v, 0, b':');
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidGroup);
    wasm!(a; LocalGet(l.x), LocalGet(l.y), I32Or, I32Eqz);
    raise_if(a, v, SyntaxIssue::ModifiersEmpty);
    wasm!(a; End);
    eat(a, v, b':');
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidGroup);
    not_supported(a, v, SyntaxIssue::UnsupportedModifiers);
}

/// `DecimalDigits` at `pos` into `[start, end)` locals; push whether any.
fn decimal_digits(a: &mut Asm<'_>, v: &Vx<'_>, start: u32, end: u32) {
    let l = &v.l;
    wasm!(a; LocalGet(l.pos), LocalSet(start), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    is_digit(a, l.z);
    wasm!(a; I32Eqz);
    a.br_if(done);
    skip(a, v, 1);
    a.br(again);
    wasm!(a; End, End, LocalGet(l.pos), LocalSet(end), LocalGet(l.pos), LocalGet(start), I32GtU);
}

/// `Quantifier` at `*`, `+`, `?` or `{`: push `0` (nothing consumed) when a
/// `{` starts no well-formed `QuantifierPrefix`.
fn quantifier(a: &mut Asm<'_>, v: &Vx<'_>) {
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let result = a.label();
    is_at(a, v, 0, b'{');
    wasm!(a; If(BlockType::Empty));
    braced_quantifier(a, v);
    wasm!(a; I32Eqz, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End, Else);
    skip(a, v, 1);
    wasm!(a; End);
    eat(a, v, b'?');
    wasm!(a; Drop, I32Const(1), End);
}

/// `{n}`, `{n,}`, `{n,m}`: push `0` (position restored) when malformed;
/// the bounds are compared exactly.
fn braced_quantifier(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; Block(BlockType::Result(ValType::I32)), LocalGet(l.pos), LocalSet(l.lo));
    let result = a.label();
    let malformed = |a: &mut Asm<'_>| {
        wasm!(a; LocalGet(l.lo), LocalSet(l.pos), I32Const(0));
        a.br(result);
    };
    skip(a, v, 1);
    decimal_digits(a, v, l.ms, l.me);
    wasm!(a; I32Eqz, If(BlockType::Empty));
    malformed(a);
    wasm!(a; End, I32Const(1), LocalSet(l.hasmax), LocalGet(l.ms), LocalSet(l.xs), LocalGet(l.me), LocalSet(l.xe));
    eat(a, v, b',');
    wasm!(a; If(BlockType::Empty));
    is_at(a, v, 0, b'}');
    wasm!(a; If(BlockType::Empty), I32Const(0), LocalSet(l.hasmax), Else);
    decimal_digits(a, v, l.xs, l.xe);
    wasm!(a; I32Eqz, If(BlockType::Empty));
    malformed(a);
    wasm!(a; End, End, End);
    eat(a, v, b'}');
    wasm!(a; I32Eqz, If(BlockType::Empty));
    malformed(a);
    wasm!(a; End, LocalGet(l.hasmax), If(BlockType::Empty));
    compare_decimal(a, v);
    raise_if(a, v, SyntaxIssue::QuantifierOutOfOrder);
    wasm!(a; End, I32Const(1), End);
}

/// Push whether the digits `[ms, me)` exceed `[xs, xe)` by value: leading
/// zeros stripped, then length, then digit order.
fn compare_decimal(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    for (start, end) in [(l.ms, l.me), (l.xs, l.xe)] {
        wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
        let (done, again) = (a.label() - 1, a.label());
        wasm!(a; LocalGet(start), LocalGet(end), I32GeU);
        a.br_if(done);
        unit(a, l.src, start, l.w);
        wasm!(a; I32Const(0x30), I32Ne);
        a.br_if(done);
        wasm!(a; LocalGet(start), I32Const(1), I32Add, LocalSet(start));
        a.br(again);
        wasm!(a; End, End);
    }
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let result = a.label();
    wasm!(a;
        LocalGet(l.me), LocalGet(l.ms), I32Sub, LocalTee(l.y),
        LocalGet(l.xe), LocalGet(l.xs), I32Sub, LocalTee(l.z), I32Ne,
        If(BlockType::Empty), LocalGet(l.y), LocalGet(l.z), I32GtU,
    );
    a.br(result);
    wasm!(a; End, Loop(BlockType::Empty));
    let again = a.label();
    wasm!(a; LocalGet(l.ms), LocalGet(l.me), I32GeU, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End);
    unit(a, l.src, l.ms, l.w);
    wasm!(a; LocalSet(l.y));
    unit(a, l.src, l.xs, l.w);
    wasm!(a; LocalTee(l.z), LocalGet(l.y), I32Ne, If(BlockType::Empty), LocalGet(l.y), LocalGet(l.z), I32GtU);
    a.br(result);
    wasm!(a;
        End,
        LocalGet(l.ms), I32Const(1), I32Add, LocalSet(l.ms),
        LocalGet(l.xs), I32Const(1), I32Add, LocalSet(l.xs),
    );
    a.br(again);
    wasm!(a; End, Unreachable, End);
}

/// `\` `AtomEscape` or `\b` / `\B` (the `\` read): push whether the escape
/// is a quantifiable atom.
fn atom_escape(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; LocalGet(l.pos), LocalGet(l.len), I32GeU);
    raise_if(a, v, SyntaxIssue::TrailingBackslash);
    read_char(a, v.input(), l.pos, l.len, l.c, l.nxt);
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let result = a.label();
    one_of(a, l.c, b"bB");
    wasm!(a; If(BlockType::Empty));
    skip(a, v, 1);
    wasm!(a; I32Const(0));
    a.br(result);
    wasm!(a; End, LocalGet(l.c), I32Const(0x31), I32Sub, I32Const(9), I32LtU, If(BlockType::Empty));
    decimal_escape(a, v);
    wasm!(a; I32Const(1));
    a.br(result);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'k')), I32Eq, If(BlockType::Empty));
    skip(a, v, 1);
    group_name(a, v, SyntaxIssue::InvalidNamedReference);
    wasm!(a;
        LocalGet(l.roff), LocalGet(l.nrefs), I32Const(3), I32Shl, I32Add, LocalTee(l.t),
        LocalGet(l.nstart), I32Store(m32(0)),
        LocalGet(l.t), LocalGet(l.npool), LocalGet(l.nstart), I32Sub, I32Store(m32(4)),
        LocalGet(l.nrefs), I32Const(1), I32Add, LocalSet(l.nrefs),
    );
    not_supported(a, v, SyntaxIssue::UnsupportedNamedReference);
    wasm!(a; I32Const(1));
    a.br(result);
    wasm!(a; End);
    one_of(a, l.c, b"dDsSwW");
    wasm!(a; If(BlockType::Empty));
    skip(a, v, 1);
    wasm!(a; I32Const(1));
    a.br(result);
    wasm!(a; End);
    one_of(a, l.c, b"pP");
    wasm!(a; LocalGet(l.umode), I32And, If(BlockType::Empty));
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'P')), I32Eq, LocalSet(l.neg));
    skip(a, v, 1);
    property(a, v);
    wasm!(a; I32Const(1));
    a.br(result);
    wasm!(a; End, LocalGet(l.nxt), LocalSet(l.pos));
    character_escape(a, v);
    wasm!(a; I32Const(1), End);
}

/// `DecimalEscape`: the largest one so far in `maxbr` (saturated).
fn decimal_escape(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; I64Const(0), LocalSet(l.num), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    is_digit(a, l.z);
    wasm!(a; I32Eqz);
    a.br_if(done);
    skip(a, v, 1);
    wasm!(a;
        LocalGet(l.num), I64Const(10), I64Mul, LocalGet(l.z), I32Const(0x30), I32Sub,
        I64ExtendI32U, I64Add, LocalTee(l.num), I64Const(1 << 53), I64GtU,
        If(BlockType::Empty), I64Const(1 << 53), LocalSet(l.num), End,
    );
    a.br(again);
    wasm!(a;
        End, End,
        LocalGet(l.num), LocalGet(l.maxbr), LocalGet(l.num), LocalGet(l.maxbr), I64GtU, Select,
        LocalSet(l.maxbr),
    );
}

/// Push whether the source units `[start, end)` spell one of `words`.
fn spells(a: &mut Asm<'_>, v: &Vx<'_>, start: u32, end: u32, words: &[&str]) {
    let l = &v.l;
    wasm!(a; I32Const(0));
    for word in words {
        let n = i32::try_from(word.len()).unwrap_or(0);
        wasm!(a;
            LocalGet(end), LocalGet(start), I32Sub, I32Const(n), I32Eq,
            If(BlockType::Result(ValType::I32)), I32Const(1),
        );
        for (offset, byte) in (0..).zip(word.bytes()) {
            wasm!(a; LocalGet(start), I32Const(offset), I32Add, LocalSet(l.t));
            unit(a, l.src, l.t, l.w);
            wasm!(a; I32Const(i32::from(byte)), I32Eq, I32And);
        }
        wasm!(a; Else, I32Const(0), End, I32Or);
    }
}

/// `UnicodePropertyValueCharacters` from `pos` into `[start, end)`.
fn property_characters(a: &mut Asm<'_>, v: &Vx<'_>, start: u32, end: u32) {
    let l = &v.l;
    wasm!(a; LocalGet(l.pos), LocalSet(start), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    is_alpha(a, l.z);
    is_digit(a, l.z);
    wasm!(a; I32Or, LocalGet(l.z), I32Const(0x5F), I32Eq, I32Or, I32Eqz);
    a.br_if(done);
    skip(a, v, 1);
    a.br(again);
    wasm!(a; End, End, LocalGet(l.pos), LocalSet(end));
}

/// `\p{…}` / `\P{…}` (the letter read; `neg` for `\P`): `pstr` =
/// `MayContainStrings`.
fn property(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    eat(a, v, b'{');
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidPropertyName);
    property_characters(a, v, l.ps, l.pe);
    eat(a, v, b'=');
    wasm!(a; LocalTee(l.hasv), If(BlockType::Empty));
    // A name with a digit cannot take a value.
    wasm!(a; I32Const(0), LocalSet(l.q), LocalGet(l.ps), LocalSet(l.j), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.pe), I32GeU);
    a.br_if(done);
    unit(a, l.src, l.j, l.w);
    wasm!(a; LocalSet(l.z));
    is_digit(a, l.z);
    wasm!(a; LocalGet(l.q), I32Or, LocalSet(l.q), LocalGet(l.j), I32Const(1), I32Add, LocalSet(l.j));
    a.br(again);
    wasm!(a; End, End, LocalGet(l.q));
    raise_if(a, v, SyntaxIssue::InvalidPropertyName);
    property_characters(a, v, l.vs, l.ve);
    wasm!(a; End, LocalGet(l.pe), LocalGet(l.ps), I32Eq, LocalGet(l.hasv), LocalGet(l.ve), LocalGet(l.vs), I32Eq, I32And, I32Or);
    raise_if(a, v, SyntaxIssue::InvalidPropertyName);
    eat(a, v, b'}');
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidPropertyName);
    not_supported(a, v, SyntaxIssue::UnsupportedPropertyEscape);
    wasm!(a; I32Const(0), LocalSet(l.pstr), LocalGet(l.hasv), If(BlockType::Empty));
    spells(a, v, l.ps, l.pe, &NON_BINARY_PROPERTIES);
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidPropertyName);
    wasm!(a; Else);
    spells(a, v, l.ps, l.pe, &STRING_PROPERTIES);
    wasm!(a; If(BlockType::Empty), LocalGet(l.sets), I32Eqz);
    raise_if(a, v, SyntaxIssue::PropertyOfStringsWithoutV);
    wasm!(a; LocalGet(l.neg));
    raise_if(a, v, SyntaxIssue::NegatedMayContainStrings);
    wasm!(a; I32Const(1), LocalSet(l.pstr), End, End);
}

/// `RegExpUnicodeEscapeSequence` (the `u` read; `uflag` for
/// `[+UnicodeMode]`): `val`, push whether well-formed.
fn unicode_escape_sequence(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let result = a.label();
    is_at(a, v, 0, b'{');
    wasm!(a; LocalGet(l.uflag), I32And, If(BlockType::Empty));
    skip(a, v, 1);
    wasm!(a; I32Const(0), LocalSet(l.val), I32Const(0), LocalSet(l.digits), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    hex_of(a, v, l.z);
    wasm!(a; LocalTee(l.z), I32Const(0), I32LtS);
    a.br_if(done);
    skip(a, v, 1);
    wasm!(a;
        LocalGet(l.digits), I32Const(1), I32Add, LocalSet(l.digits),
        LocalGet(l.val), I32Const(4), I32Shl, LocalGet(l.z), I32Or, LocalTee(l.val),
        I32Const(0x10_FFFF), I32GtU, If(BlockType::Empty), I32Const(0),
    );
    a.br(result);
    wasm!(a; End);
    a.br(again);
    wasm!(a; End, End, LocalGet(l.digits), I32Eqz, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End);
    eat(a, v, b'}');
    a.br(result);
    wasm!(a; End);
    hex_digits(a, v, 4, l.val);
    wasm!(a; I32Eqz, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End);
    skip(a, v, 4);
    wasm!(a;
        LocalGet(l.uflag), LocalGet(l.val), I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq, I32And,
    );
    is_at(a, v, 0, b'\\');
    wasm!(a; I32And);
    is_at(a, v, 1, b'u');
    wasm!(a; I32And, If(BlockType::Empty), LocalGet(l.pos), LocalSet(l.usave));
    skip(a, v, 2);
    hex_digits(a, v, 4, l.utrail);
    wasm!(a;
        LocalGet(l.utrail), I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq, I32And,
        If(BlockType::Empty),
        LocalGet(l.val), I32Const(0xD800), I32Sub, I32Const(10), I32Shl,
        LocalGet(l.utrail), I32Const(0xDC00), I32Sub, I32Add, I32Const(0x1_0000), I32Add,
        LocalSet(l.val),
    );
    skip(a, v, 4);
    wasm!(a; Else, LocalGet(l.usave), LocalSet(l.pos), End, End, I32Const(1), End);
}

/// Exactly `count` hex digits at `pos` into `out` (not consumed); push
/// whether they are there.
fn hex_digits(a: &mut Asm<'_>, v: &Vx<'_>, count: i32, out: u32) {
    let l = &v.l;
    wasm!(a; I32Const(0), LocalSet(out), I32Const(1));
    for offset in 0..count {
        peek_unit(a, v, offset);
        wasm!(a; LocalSet(l.z));
        hex_of(a, v, l.z);
        wasm!(a;
            LocalTee(l.z), I32Const(0), I32GeS, I32And,
            LocalGet(out), I32Const(4), I32Shl, LocalGet(l.z), I32Const(15), I32And, I32Or, LocalSet(out),
        );
    }
}

/// `CharacterEscape` (its first character `c` read): `val`.
fn character_escape(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; Block(BlockType::Empty));
    let done = a.label();
    for (ch, value) in [
        (b'f', 0x0C),
        (b'n', 0x0A),
        (b'r', 0x0D),
        (b't', 0x09),
        (b'v', 0x0B),
    ] {
        wasm!(a;
            LocalGet(l.c), I32Const(i32::from(ch)), I32Eq, If(BlockType::Empty),
            I32Const(value), LocalSet(l.val),
        );
        a.br(done);
        wasm!(a; End);
    }
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'c')), I32Eq, If(BlockType::Empty));
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    is_alpha(a, l.z);
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidEscape);
    skip(a, v, 1);
    wasm!(a; LocalGet(l.z), I32Const(31), I32And, LocalSet(l.val));
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'0')), I32Eq, If(BlockType::Empty));
    peek_unit(a, v, 0);
    wasm!(a; LocalSet(l.z));
    is_digit(a, l.z);
    raise_if(a, v, SyntaxIssue::InvalidDecimalEscape);
    wasm!(a; I32Const(0), LocalSet(l.val));
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'x')), I32Eq, If(BlockType::Empty));
    hex_digits(a, v, 2, l.val);
    wasm!(a; I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidEscape);
    skip(a, v, 2);
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'u')), I32Eq, If(BlockType::Empty));
    wasm!(a; LocalGet(l.umode), LocalSet(l.uflag));
    unicode_escape_sequence(a, v);
    wasm!(a; I32Eqz, If(BlockType::Empty), LocalGet(l.umode), If(BlockType::Empty));
    raise(a, v, SyntaxIssue::InvalidUnicodeEscape);
    wasm!(a; End);
    raise(a, v, SyntaxIssue::InvalidEscape);
    wasm!(a; End);
    a.br(done);
    wasm!(a; End);
    // `IdentityEscape`.
    wasm!(a; LocalGet(l.umode), If(BlockType::Result(ValType::I32)));
    one_of(a, l.c, b"^$\\.*+?()[]{}|/");
    wasm!(a; Else);
    id_continue_char(a, v, l.c);
    wasm!(a; I32Eqz, End, I32Eqz);
    raise_if(a, v, SyntaxIssue::InvalidEscape);
    wasm!(a; LocalGet(l.c), LocalSet(l.val), End);
}

/// `CharacterClass` (the `[` read).
fn character_class(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    eat(a, v, b'^');
    wasm!(a; LocalSet(l.neg), LocalGet(l.sets), If(BlockType::Empty));
    class_set_expression(a, v);
    wasm!(a; Else);
    class_ranges(a, v);
    wasm!(a; End);
}

/// `NonemptyClassRanges` through the `]`.
fn class_ranges(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, next) = (a.label() - 1, a.label());
    eat(a, v, b']');
    a.br_if(done);
    wasm!(a; I32Const(0), LocalSet(l.inr), Loop(BlockType::Empty));
    let atom = a.label();
    class_atom(a, v);
    wasm!(a; LocalGet(l.inr), If(BlockType::Empty));
    // The second end: both characters in order, or (`u` / `v` only) an
    // error for a class escape end.
    wasm!(a; LocalGet(l.cls), LocalGet(l.range), I32Or, I32Eqz, If(BlockType::Empty), LocalGet(l.lo), LocalGet(l.val), I32GtU);
    raise_if(a, v, SyntaxIssue::ClassRangeOutOfOrder);
    wasm!(a; Else, LocalGet(l.umode));
    raise_if(a, v, SyntaxIssue::ClassEscapeInRange);
    wasm!(a; End);
    a.br(next);
    wasm!(a; End);
    is_at(a, v, 0, b'-');
    peek_unit(a, v, 1);
    wasm!(a; I32Const(-1), I32Ne, I32And);
    is_at(a, v, 1, b']');
    wasm!(a; I32Eqz, I32And, If(BlockType::Empty));
    skip(a, v, 1);
    wasm!(a; LocalGet(l.val), LocalSet(l.lo), LocalGet(l.cls), LocalSet(l.range), I32Const(1), LocalSet(l.inr));
    a.br(atom);
    wasm!(a; End);
    a.br(next);
    wasm!(a; End, End, End);
}

/// `ClassAtom`: `val` the character, or `cls` for a class escape.
fn class_atom(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    bump(a, v, SyntaxIssue::UnterminatedClass);
    wasm!(a;
        I32Const(0), LocalSet(l.cls), LocalGet(l.c), LocalSet(l.val),
        LocalGet(l.c), I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty),
        Block(BlockType::Empty),
    );
    let done = a.label();
    bump(a, v, SyntaxIssue::TrailingBackslash);
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'b')), I32Eq, If(BlockType::Empty), I32Const(8), LocalSet(l.val));
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(i32::from(b'-')), I32Eq, LocalGet(l.umode), I32And,
        If(BlockType::Empty), LocalGet(l.c), LocalSet(l.val),
    );
    a.br(done);
    wasm!(a; End);
    one_of(a, l.c, b"dDsSwW");
    wasm!(a; If(BlockType::Empty), I32Const(1), LocalSet(l.cls));
    a.br(done);
    wasm!(a; End);
    one_of(a, l.c, b"pP");
    wasm!(a; LocalGet(l.umode), I32And, If(BlockType::Empty));
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'P')), I32Eq, LocalSet(l.neg));
    property(a, v);
    wasm!(a; I32Const(1), LocalSet(l.cls));
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(0x31), I32Sub, I32Const(9), I32LtU);
    raise_if(a, v, SyntaxIssue::InvalidDecimalEscape);
    character_escape(a, v);
    wasm!(a; End, End);
}

/// The address of the innermost class level in `fa`.
fn top_level(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a;
        LocalGet(l.soff), LocalGet(l.nsets), I32Const(1), I32Sub, I32Const(4), I32Shl, I32Add,
        LocalSet(l.fa),
    );
}

/// Push field `offset` of the level at `fa` (`0` negated, `4` op, `8`
/// last, `12` strings).
fn level(a: &mut Asm<'_>, v: &Vx<'_>, offset: u32) {
    wasm!(a; LocalGet(v.l.fa), I32Load(m32(offset)));
}

/// Store the value `value` pushes in field `offset` of the level at `fa`.
fn set_level(a: &mut Asm<'_>, v: &Vx<'_>, offset: u32, value: impl Fn(&mut Asm<'_>)) {
    wasm!(a; LocalGet(v.l.fa));
    value(a);
    wasm!(a; I32Store(m32(offset)));
}

/// Open a class level, negated per `neg`.
fn push_level(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; LocalGet(l.nsets), I32Const(1), I32Add, LocalSet(l.nsets));
    top_level(a, v);
    set_level(a, v, 0, |a| wasm!(a; LocalGet(l.neg)));
    set_level(a, v, 4, |a| wasm!(a; I32Const(OP_UNKNOWN)));
    set_level(a, v, 8, |a| wasm!(a; I32Const(LAST_START)));
    set_level(a, v, 12, |a| wasm!(a; I32Const(0)));
}

/// `SetFrame::operator` of the level at `fa` for `op`.
fn level_operator(a: &mut Asm<'_>, v: &Vx<'_>, op: i32) {
    level(a, v, 8);
    wasm!(a; LocalTee(v.l.z), I32Const(LAST_START), I32Eq, LocalGet(v.l.z), I32Const(LAST_OPERATOR), I32Eq, I32Or);
    raise_if(a, v, SyntaxIssue::InvalidClassSetOperation);
    level(a, v, 4);
    wasm!(a; I32Const(OP_UNKNOWN), I32Eq, If(BlockType::Empty), LocalGet(v.l.z), I32Const(LAST_RANGE), I32Eq);
    raise_if(a, v, SyntaxIssue::InvalidClassSetOperation);
    set_level(a, v, 4, |a| wasm!(a; I32Const(op)));
    wasm!(a; Else);
    level(a, v, 4);
    wasm!(a; I32Const(op), I32Ne);
    raise_if(a, v, SyntaxIssue::MixedClassSetOperators);
    wasm!(a; End);
    set_level(a, v, 8, |a| wasm!(a; I32Const(LAST_OPERATOR)));
}

/// `SetFrame::operand` of the level at `fa` (`range`, `strs` locals).
fn level_operand(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    level(a, v, 4);
    wasm!(a; LocalSet(l.x));
    level(a, v, 8);
    wasm!(a; LocalSet(l.y), LocalGet(l.x), I32Const(OP_UNKNOWN), I32Eq, If(BlockType::Empty));
    wasm!(a; LocalGet(l.y), I32Const(LAST_START), I32Ne, If(BlockType::Empty), I32Const(OP_UNION), LocalSet(l.x));
    set_level(a, v, 4, |a| wasm!(a; I32Const(OP_UNION)));
    wasm!(a; End, Else, LocalGet(l.x), I32Const(OP_UNION), I32Ne, If(BlockType::Empty), LocalGet(l.y), I32Const(LAST_OPERATOR), I32Ne);
    raise_if(a, v, SyntaxIssue::MixedClassSetOperators);
    wasm!(a; LocalGet(l.range));
    raise_if(a, v, SyntaxIssue::InvalidClassSetOperation);
    wasm!(a; End, End);
    set_level(a, v, 12, |a| {
        wasm!(a;
            LocalGet(l.strs),
            // Intersection: both; subtraction: the left; union: either.
            LocalGet(l.fa), I32Load(m32(12)), LocalGet(l.strs), I32And,
            LocalGet(l.fa), I32Load(m32(12)),
            LocalGet(l.fa), I32Load(m32(12)), LocalGet(l.strs), I32Or,
            LocalGet(l.x), I32Const(OP_SUBTRACTION), I32Eq, Select,
            LocalGet(l.x), I32Const(OP_INTERSECTION), I32Eq, Select,
            LocalGet(l.y), I32Const(LAST_START), I32Eq, Select,
        );
    });
    set_level(a, v, 8, |a| {
        wasm!(a; I32Const(LAST_RANGE), I32Const(LAST_OPERAND), LocalGet(l.range), Select);
    });
}

/// `ClassSetExpression` (`[` and `[^` read, `neg` set) through its `]`.
fn class_set_expression(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    push_level(a, v);
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, next) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.pos), LocalGet(l.len), I32GeU);
    raise_if(a, v, SyntaxIssue::UnterminatedClass);
    top_level(a, v);
    eat(a, v, b']');
    wasm!(a; If(BlockType::Empty));
    // Close the level: `SetFrame::close`, then an operand of the parent.
    level(a, v, 8);
    wasm!(a; LocalTee(l.y), I32Const(LAST_OPERATOR), I32Eq);
    raise_if(a, v, SyntaxIssue::InvalidClassSetOperation);
    wasm!(a; LocalGet(l.y), I32Const(LAST_START), I32Ne);
    level(a, v, 12);
    wasm!(a; I32And, LocalTee(l.strs));
    level(a, v, 0);
    wasm!(a; I32And);
    raise_if(a, v, SyntaxIssue::NegatedMayContainStrings);
    wasm!(a; LocalGet(l.nsets), I32Const(1), I32Sub, LocalTee(l.nsets), I32Eqz);
    a.br_if(done);
    top_level(a, v);
    wasm!(a; I32Const(0), LocalSet(l.range));
    level_operand(a, v);
    a.br(next);
    wasm!(a; End);
    is_at(a, v, 0, b'&');
    is_at(a, v, 1, b'&');
    wasm!(a; I32And, If(BlockType::Empty));
    level_operator(a, v, OP_INTERSECTION);
    skip(a, v, 2);
    is_at(a, v, 0, b'&');
    raise_if(a, v, SyntaxIssue::InvalidClassSetOperation);
    a.br(next);
    wasm!(a; End);
    is_at(a, v, 0, b'-');
    is_at(a, v, 1, b'-');
    wasm!(a; I32And, If(BlockType::Empty));
    level_operator(a, v, OP_SUBTRACTION);
    skip(a, v, 2);
    a.br(next);
    wasm!(a; End);
    class_set_operands(a, v, next);
    wasm!(a; End, End);
}

/// One `ClassSetOperand`, or a `ClassSetRange` (its second end read by a
/// second pass, `inr`); continues at `next`.
fn class_set_operands(a: &mut Asm<'_>, v: &Vx<'_>, next: u32) {
    let l = &v.l;
    wasm!(a; I32Const(0), LocalSet(l.inr), Loop(BlockType::Empty));
    let again = a.label();
    // `kind`: 0 a character (`val`), 1 a set (`strs`), 2 a nested class.
    wasm!(a; Block(BlockType::Empty));
    let parsed = a.label();
    eat(a, v, b'[');
    wasm!(a; If(BlockType::Empty), I32Const(2), LocalSet(l.kind));
    eat(a, v, b'^');
    wasm!(a; LocalSet(l.neg));
    a.br(parsed);
    wasm!(a; End);
    is_at(a, v, 0, b'\\');
    wasm!(a; If(BlockType::Empty));
    peek_unit(a, v, 1);
    wasm!(a; LocalSet(l.c));
    one_of(a, l.c, b"dDsSwW");
    wasm!(a; If(BlockType::Empty));
    skip(a, v, 2);
    wasm!(a; I32Const(1), LocalSet(l.kind), I32Const(0), LocalSet(l.strs));
    a.br(parsed);
    wasm!(a; End);
    one_of(a, l.c, b"pP");
    wasm!(a; If(BlockType::Empty), LocalGet(l.c), I32Const(i32::from(b'P')), I32Eq, LocalSet(l.neg));
    skip(a, v, 2);
    property(a, v);
    wasm!(a; I32Const(1), LocalSet(l.kind), LocalGet(l.pstr), LocalSet(l.strs));
    a.br(parsed);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'q')), I32Eq);
    is_at(a, v, 2, b'{');
    wasm!(a; I32And, If(BlockType::Empty));
    skip(a, v, 3);
    string_disjunction(a, v);
    wasm!(a; I32Const(1), LocalSet(l.kind));
    a.br(parsed);
    wasm!(a; End, End);
    class_set_character(a, v);
    wasm!(a; I32Const(0), LocalSet(l.kind), End);
    // A range's second end must be a character, in order.
    wasm!(a; LocalGet(l.inr), If(BlockType::Empty), LocalGet(l.kind));
    raise_if(a, v, SyntaxIssue::InvalidClassSetOperation);
    wasm!(a; LocalGet(l.lo), LocalGet(l.val), I32GtU);
    raise_if(a, v, SyntaxIssue::ClassRangeOutOfOrder);
    top_level(a, v);
    wasm!(a; I32Const(1), LocalSet(l.range), I32Const(0), LocalSet(l.strs));
    level_operand(a, v);
    a.br(next);
    wasm!(a; End, LocalGet(l.kind), I32Const(2), I32Eq, If(BlockType::Empty));
    push_level(a, v);
    a.br(next);
    wasm!(a; End, LocalGet(l.kind), If(BlockType::Empty));
    top_level(a, v);
    wasm!(a; I32Const(0), LocalSet(l.range));
    level_operand(a, v);
    a.br(next);
    wasm!(a; End);
    // A character: a range when a single `-` follows.
    is_at(a, v, 0, b'-');
    is_at(a, v, 1, b'-');
    wasm!(a; I32Eqz, I32And, If(BlockType::Empty));
    skip(a, v, 1);
    wasm!(a; LocalGet(l.pos), LocalGet(l.len), I32GeU);
    raise_if(a, v, SyntaxIssue::UnterminatedClass);
    wasm!(a; LocalGet(l.val), LocalSet(l.lo), I32Const(1), LocalSet(l.inr));
    a.br(again);
    wasm!(a; End);
    top_level(a, v);
    wasm!(a; I32Const(0), LocalSet(l.range), I32Const(0), LocalSet(l.strs));
    level_operand(a, v);
    a.br(next);
    wasm!(a; End);
}

/// `\q{…}` (the `\q{` read): `strs` = `MayContainStrings`.
fn string_disjunction(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    wasm!(a; I32Const(0), LocalSet(l.strs), I32Const(0), LocalSet(l.length), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.pos), LocalGet(l.len), I32GeU);
    raise_if(a, v, SyntaxIssue::UnterminatedClass);
    eat(a, v, b'}');
    wasm!(a;
        If(BlockType::Empty),
        LocalGet(l.strs), LocalGet(l.length), I32Const(1), I32Ne, I32Or, LocalSet(l.strs),
    );
    a.br(done);
    wasm!(a; End);
    eat(a, v, b'|');
    wasm!(a;
        If(BlockType::Empty),
        LocalGet(l.strs), LocalGet(l.length), I32Const(1), I32Ne, I32Or, LocalSet(l.strs),
        I32Const(0), LocalSet(l.length),
    );
    a.br(again);
    wasm!(a; End);
    // The disjunction's `strs` survives the character's escape parse.
    wasm!(a; LocalGet(l.strs), LocalSet(l.j));
    class_set_character(a, v);
    wasm!(a; LocalGet(l.j), LocalSet(l.strs), LocalGet(l.length), I32Const(1), I32Add, LocalSet(l.length));
    a.br(again);
    wasm!(a; End, End);
}

/// `ClassSetCharacter`: `val`.
fn class_set_character(a: &mut Asm<'_>, v: &Vx<'_>) {
    let l = &v.l;
    bump(a, v, SyntaxIssue::UnterminatedClass);
    wasm!(a; LocalGet(l.c), LocalSet(l.val), Block(BlockType::Empty));
    let done = a.label();
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty));
    bump(a, v, SyntaxIssue::TrailingBackslash);
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'b')), I32Eq, If(BlockType::Empty), I32Const(8), LocalSet(l.val));
    a.br(done);
    wasm!(a; End);
    one_of(a, l.c, b"&-!#%,:;<=>@`~");
    wasm!(a; If(BlockType::Empty), LocalGet(l.c), LocalSet(l.val));
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(0x31), I32Sub, I32Const(9), I32LtU);
    raise_if(a, v, SyntaxIssue::InvalidDecimalEscape);
    character_escape(a, v);
    a.br(done);
    wasm!(a; End);
    one_of(a, l.c, b"()[]{}/-|");
    raise_if(a, v, SyntaxIssue::InvalidClassSetCharacter);
    one_of(a, l.c, b"&!#$%*+,.:;<=>?@^`~");
    peek_unit(a, v, 0);
    wasm!(a; LocalGet(l.c), I32Eq, I32And);
    raise_if(a, v, SyntaxIssue::InvalidClassSetCharacter);
    wasm!(a; End);
}
