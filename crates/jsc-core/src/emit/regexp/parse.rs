//! The guest pattern parser (design/regexp.md §3.3, §4): the pattern string
//! → a node buffer, inside `__rx_compile`.
//!
//! A first pass counts the capturing groups (a decimal escape may name a
//! later group) and records each group name, decoded to UTF-16 units, with
//! its group number; the records then become the program's name table
//! (`super` module docs: one entry per distinct name with its groups), so a
//! `\k<name>` resolves forward references too. The second pass reads the pattern as code points under `u`
//! and as code units otherwise, and builds 16-byte nodes `(kind: u8,
//! flags: u8, a: u16, b: u32, c: u32, next: u32)` in a `TYPE_RAW` block,
//! index `0` being "none": an alternative is an [`N_ALT`] (`b` its first
//! term, `c` the next alternative), terms link through `next`. Open groups
//! are kept in the buffer itself, so nesting never recurses: a group node is
//! followed by a state node holding, while it is open, the enclosing
//! alternative and term and the enclosing open group (and, for good, the
//! number of its first capturing group). Class items live after the nodes
//! as `(lo, hi)` u32 pairs: a character range, or with [`ESCAPE`] set in
//! `lo` a tagged item: a class escape `(ESCAPE | letter, 0)`, a property
//! escape ([`ITEM_PROP`]), a `\q{…}` string ([`ITEM_STR`]), or a set
//! operation of a `v`-mode class ([`ITEM_MARK`] ..).
//!
//! A `v`-mode class (design §4.1, §5.9) is a postfix program over sets of
//! (code-point ranges, strings): operands push their sets, a union level
//! just concatenates them; an intersection or subtraction level opens with
//! [`ITEM_MARK`] (the start of its first operand), puts an [`ITEM_MARK`]
//! before each further operand and its operator ([`ITEM_INTER`] /
//! [`ITEM_SUB`]) after it, and ends with [`ITEM_DROP`]; a nested `[^…]`
//! opens with [`ITEM_MARK`] and ends with [`ITEM_COMPL`]. Each nesting
//! level keeps one item slot open while it is parsed (its operator, a
//! pending operator, its negation, and its parent level's slot), which
//! becomes that opening [`ITEM_MARK`] or an [`ITEM_NOP`] when it closes.
//! Every item takes at least one pattern unit, so the items fit the one
//! item per unit the buffer reserves.
//!
//! It runs after [`super::validate`] accepted the pattern (the grammar of
//! design §4.1, exactly as the compile-time parser reads it), so its own
//! error exits only guard parity. Outside `u` a class range with a class
//! escape end is the union of its three atoms, as the compile-time parser
//! accepts it.

use wasm_encoder::{BlockType, Instruction, ValType};

use super::super::static_key;
use super::compile::{Ctx, E_SYNTAX};
use super::data::{NS_BINARY, NS_GENERAL_CATEGORY, NS_PROPERTY, NS_SCRIPT, NS_STRINGS};
use super::{
    Asm, BACKREF_LIST, Input, PROG_DATA, alloc_raw, m8, m16, m32, read_char, tables_unreachable,
    unit,
};
use crate::regexp::SyntaxIssue;

/// Bytes of a node.
pub(super) const NODE_SIZE: i32 = 16;
/// Node field offsets; a node's address is `nb + 16 * index`, its fields at
/// `NODE_DATA + field`.
pub(super) const KIND: u32 = 0;
/// See [`KIND`].
pub(super) const FLAGS: u32 = 1;
/// See [`KIND`].
pub(super) const B: u32 = 4;
/// See [`KIND`].
pub(super) const C: u32 = 8;
/// See [`KIND`].
pub(super) const NEXT: u32 = 12;
/// The data offset of the node block.
pub(super) const NODE_DATA: u32 = 8;
/// The data offset of the name scratch block.
const NAME_DATA: u32 = 8;

/// An alternative: `b` its first term, `c` the next alternative.
pub(super) const N_ALT: i32 = 1;
/// A character `b`.
pub(super) const N_CHAR: i32 = 2;
/// `.`.
pub(super) const N_ANY: i32 = 3;
/// A class: items `b .. b + c`, `flags` `1` when negated.
pub(super) const N_CLASS: i32 = 4;
/// `^`.
pub(super) const N_BOL: i32 = 5;
/// `$`.
pub(super) const N_EOL: i32 = 6;
/// `\b`.
pub(super) const N_WORDB: i32 = 7;
/// `\B`.
pub(super) const N_NWORDB: i32 = 8;
/// A capturing group: `b` its first alternative, `c` its number.
pub(super) const N_GROUP: i32 = 9;
/// `(?:…)` or modifiers `(?ims-ims:…)`: `b` its first alternative, `flags`
/// the modifiers (`0` for `(?:`): the added [`MOD_I`] / [`MOD_M`] /
/// [`MOD_S`] bits, the removed ones shifted left by [`MOD_REMOVE_SHIFT`].
pub(super) const N_NCGROUP: i32 = 10;
/// A modifiers bit of [`N_NCGROUP`] `flags`: `i`.
pub(super) const MOD_I: i32 = 1;
/// See [`MOD_I`]: `m`.
pub(super) const MOD_M: i32 = 2;
/// See [`MOD_I`]: `s`.
pub(super) const MOD_S: i32 = 4;
/// The shift of the removed modifiers in [`N_NCGROUP`] `flags`.
pub(super) const MOD_REMOVE_SHIFT: i32 = 3;
/// A lookaround: `b` its first alternative, `flags` [`LOOK_NEGATIVE`] |
/// [`LOOK_BEHIND`].
pub(super) const N_LOOK: i32 = 11;
/// [`N_LOOK`] `flags`: `(?!…)` / `(?<!…)`.
pub(super) const LOOK_NEGATIVE: i32 = 1;
/// [`N_LOOK`] `flags`: `(?<=…)` / `(?<!…)`.
pub(super) const LOOK_BEHIND: i32 = 2;
/// `\N` / `\k<name>`: `b` the `BACKREF` operand (a group number, or a
/// duplicate name's group list).
pub(super) const N_BACKREF: i32 = 12;
/// A quantified term: `b` its term (a copy, followed by a node holding
/// `max` in `b`, the first capture group inside in `c` and the one after
/// the last in `next`), `c` `min`, `flags` `1` when lazy.
pub(super) const N_QUANT: i32 = 13;
/// A class that may contain strings (`v` mode, design §5.9): items
/// `b .. b + c`, never negated; compiled to `CLASS_STR` when its set has
/// strings.
pub(super) const N_CLASS_STR: i32 = 14;

/// The marker bit of a tagged class item.
pub(super) const ESCAPE: i32 = i32::MIN;
/// The tag bits of a tagged item's `lo` (`0`: a class escape letter).
pub(super) const ITEM_TAG: i32 = 0xF00;
/// A property escape: `lo` bit 0 set for `\P`, `hi` = [`PROP_SHIFT`]ed
/// kind ([`PROP_GC`] ..) | id.
pub(super) const ITEM_PROP: i32 = 0x100;
/// A string of `hi` code points (`0` or at least two), each in the `lo` of
/// the `hi` items after it.
pub(super) const ITEM_STR: i32 = 0x200;
/// Push the current set boundary.
pub(super) const ITEM_MARK: i32 = 0x300;
/// Pop the boundary of the right operand; the left one starts at the
/// boundary below it: replace both by their intersection.
pub(super) const ITEM_INTER: i32 = 0x400;
/// As [`ITEM_INTER`], the difference.
pub(super) const ITEM_SUB: i32 = 0x500;
/// Pop a boundary and complement the set above it (no strings).
pub(super) const ITEM_COMPL: i32 = 0x600;
/// Pop a boundary.
pub(super) const ITEM_DROP: i32 = 0x700;
/// Nothing (a union level's slot).
pub(super) const ITEM_NOP: i32 = 0x800;
/// An open level's slot (while parsing only): operator bits [`LV_OP`],
/// [`LV_PENDING`], [`LV_NEG`]; `hi` the parent level's slot (`-1` none).
const ITEM_LEVEL: i32 = 0x900;
/// [`ITEM_LEVEL`]: `0` union, `1` intersection, `2` subtraction.
const LV_OP: i32 = 3;
/// [`ITEM_LEVEL`]: an operator waits for its right operand.
const LV_PENDING: i32 = 4;
/// [`ITEM_LEVEL`]: a nested `[^…]`.
const LV_NEG: i32 = 8;
/// The kind shift of a property item's `hi`.
pub(super) const PROP_SHIFT: i32 = 8;
/// Property kind: a `General_Category` value.
pub(super) const PROP_GC: i32 = 0;
/// Property kind: a `Script` value.
pub(super) const PROP_SC: i32 = 1;
/// Property kind: a `Script_Extensions` value.
pub(super) const PROP_SCX: i32 = 2;
/// Property kind: a binary property.
pub(super) const PROP_BINARY: i32 = 3;
/// Property kind: a property of strings.
pub(super) const PROP_STRINGS: i32 = 4;
const _: () = assert!(
    PROP_GC == 0 && PROP_SC == 1 && PROP_SCX == 2,
    "the name=value kinds are the NAMES namespace-0 ids"
);

/// A saturated quantifier bound: ∞.
pub(super) const INFINITE: i32 = -1;

/// The `SyntaxCharacter`s (§22.2.1).
const SYNTAX_CHARACTERS: &[u8] = b"^$\\.*+?()[]{}|";
/// The `ClassSetReservedPunctuator`s (§22.2.1), escapable in a `v` class.
const CLASS_SET_RESERVED_PUNCTUATORS: &[u8] = b"&-!#%,:;<=>@`~";

/// Push `1` when the ASCII unit in i32 local `ch` is one of `set`.
fn in_set(a: &mut Asm<'_>, ch: u32, set: &[u8]) {
    let (mut low, mut high) = (0u64, 0u64);
    for &byte in set {
        if byte < 64 {
            low |= 1 << byte;
        } else {
            high |= 1 << (byte - 64);
        }
    }
    wasm!(a;
        I64Const(low.cast_signed()), I64Const(high.cast_signed()),
        LocalGet(ch), I32Const(64), I32LtU, Select,
        LocalGet(ch), I64ExtendI32U, I64ShrU, I64Const(1), I64And, I32WrapI64,
        LocalGet(ch), I32Const(128), I32LtU, I32And,
    );
}

/// Push `1` when the unit in i32 local `ch` is an ASCII `IDContinue`
/// character (`[0-9A-Za-z_]`).
fn is_ascii_word(a: &mut Asm<'_>, ch: u32) {
    wasm!(a;
        LocalGet(ch), I32Const(0x30), I32Sub, I32Const(10), I32LtU,
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61), I32Sub, I32Const(26), I32LtU, I32Or,
        LocalGet(ch), I32Const(0x5F), I32Eq, I32Or,
    );
}

/// Raise the `SyntaxError` `issue`. [`super::validate`] has accepted every
/// pattern this parser sees, so these exits are a parity guard only: they
/// throw the issue the shared table names rather than build a wrong
/// program.
pub(super) fn fail(a: &mut Asm<'_>, cx: &Ctx<'_>, issue: SyntaxIssue) {
    let l = &cx.l;
    wasm!(a;
        I32Const(static_key(cx.strings, issue.message())), LocalSet(l.reason),
        I32Const(E_SYNTAX), LocalSet(l.ekind),
    );
    a.br(cx.err);
}

/// Raise `issue` when the i32 on the stack is non-zero.
fn fail_if(a: &mut Asm<'_>, cx: &Ctx<'_>, issue: SyntaxIssue) {
    wasm!(a; If(BlockType::Empty));
    fail(a, cx, issue);
    wasm!(a; End);
}

/// Push unit `i` of the pattern, `-1` past its end.
fn peek(a: &mut Asm<'_>, cx: &Ctx<'_>, at: impl Fn(&mut Asm<'_>)) {
    let l = &cx.l;
    at(a);
    wasm!(a; LocalTee(l.t), LocalGet(l.len), I32LtU, If(BlockType::Result(wasm_encoder::ValType::I32)));
    unit(a, l.src, l.t, l.w);
    wasm!(a; Else, I32Const(-1), End);
}

/// Push unit `i + offset` of the pattern, `-1` past its end.
fn peek_at(a: &mut Asm<'_>, cx: &Ctx<'_>, offset: i32) {
    let i = cx.l.i;
    peek(a, cx, |a| wasm!(a; LocalGet(i), I32Const(offset), I32Add));
}

/// Push the address of node `index` (i32 local), before [`NODE_DATA`].
pub(super) fn node(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32) {
    wasm!(a; LocalGet(cx.l.nb), LocalGet(index), I32Const(4), I32Shl, I32Add);
}

/// Push field `field` (u32) of node `index`.
pub(super) fn node_get(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32, field: u32) {
    node(a, cx, index);
    wasm!(a; I32Load(m32(NAME_DATA + field)));
}

/// Push the `kind` byte of node `index`.
pub(super) fn node_kind(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32) {
    node(a, cx, index);
    wasm!(a; I32Load8U(m8(NODE_DATA + KIND)));
}

/// Store the value `value` pushes in field `field` (u32) of node `index`.
fn node_set(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32, field: u32, value: impl Fn(&mut Asm<'_>)) {
    node(a, cx, index);
    value(a);
    wasm!(a; I32Store(m32(NODE_DATA + field)));
}

/// Store the byte `value` pushes in byte field `field` of node `index`.
fn node_set8(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32, field: u32, value: impl Fn(&mut Asm<'_>)) {
    node(a, cx, index);
    value(a);
    wasm!(a; I32Store8(m8(NODE_DATA + field)));
}

/// `x` = a fresh node of `kind`.
fn new_node(a: &mut Asm<'_>, cx: &Ctx<'_>, kind: i32) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.nn), LocalTee(l.x), I32Const(1), I32Add, LocalSet(l.nn));
    node_set8(a, cx, l.x, KIND, |a| wasm!(a; I32Const(kind)));
}

/// Append node `x` to the current alternative.
fn append(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.tail), If(BlockType::Empty));
    node_set(a, cx, l.tail, NEXT, |a| wasm!(a; LocalGet(l.x)));
    wasm!(a; Else);
    node_set(a, cx, l.alt, B, |a| wasm!(a; LocalGet(l.x)));
    wasm!(a; End, LocalGet(l.x), LocalSet(l.tail));
}

/// Append a fresh node of `kind` with `b` from `b`; `quantifiable` says
/// whether a quantifier may follow it.
fn term(a: &mut Asm<'_>, cx: &Ctx<'_>, kind: i32, b: impl Fn(&mut Asm<'_>), quantifiable: bool) {
    let l = &cx.l;
    new_node(a, cx, kind);
    node_set(a, cx, l.x, B, b);
    append(a, cx);
    wasm!(a; I32Const(i32::from(quantifiable)), LocalSet(l.qok));
}

/// Push the i64 size `size` pushes as an i32, clamped to a size no
/// allocation satisfies.
pub(super) fn clamped(a: &mut Asm<'_>, size: impl Fn(&mut Asm<'_>)) {
    size(a);
    wasm!(a; I64Const(0x7FFF_0000));
    size(a);
    wasm!(a; I64Const(0x7FFF_0000), I64LtU, Select, I32WrapI64);
}

/// Continue the parse loop.
fn next(a: &mut Asm<'_>, parse: u32) {
    a.br(parse);
}

/// The parse phase of `__rx_compile`: the node block in `nb`, the node
/// count in `nn`, the capturing groups in `ncap`.
pub(super) fn emit_parse(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    names(a, cx);
    // At most three nodes per unit (a group: its node, its state, its first
    // alternative) plus the null node and the top alternative; at most one
    // class item per unit. A size past the memory limit is clamped, so the
    // allocation fails with the out-of-memory `RangeError` (this also keeps
    // every program offset within the 28 bits of a backtrack entry).
    wasm!(a; LocalGet(l.len), I32Const(3), I32Mul, I32Const(2), I32Add, LocalSet(l.nmax));
    alloc_raw(
        a,
        cx.helpers,
        l.nb,
        |a| {
            clamped(a, |a| {
                wasm!(a;
                    LocalGet(l.len), I64ExtendI32U, I64Const(3 * i64::from(NODE_SIZE) + 8), I64Mul,
                    I64Const(2 * i64::from(NODE_SIZE) + 8), I64Add,
                );
            });
        },
        cx.oom,
    );
    wasm!(a;
        LocalGet(l.nb), I32Const(i32::try_from(NODE_DATA).unwrap_or(0)), I32Add,
        LocalGet(l.nmax), I32Const(NODE_SIZE), I32Mul, I32Add, LocalSet(l.raddr),
        I32Const(1), LocalSet(l.alt),
        I32Const(2), LocalSet(l.nn),
    );
    node_set8(a, cx, l.alt, KIND, |a| wasm!(a; I32Const(N_ALT)));
    wasm!(a;
        I32Const(0), LocalSet(l.tail), I32Const(0), LocalSet(l.open), I32Const(0), LocalSet(l.qok),
        I32Const(0), LocalSet(l.gnum), I32Const(0), LocalSet(l.nr), I32Const(0), LocalSet(l.i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, parse) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.i), LocalGet(l.len), I32GeU);
    a.br_if(done);
    read_char(a, cx.input(), l.i, l.len, l.c, l.t);
    wasm!(a; LocalGet(l.t), LocalSet(l.i));
    let is = |a: &mut Asm<'_>, ch: u8| {
        wasm!(a; LocalGet(l.c), I32Const(i32::from(ch)), I32Eq, If(BlockType::Empty));
    };
    is(a, b'|');
    new_node(a, cx, N_ALT);
    node_set(a, cx, l.alt, C, |a| wasm!(a; LocalGet(l.x)));
    wasm!(a;
        LocalGet(l.x), LocalSet(l.alt), I32Const(0), LocalSet(l.tail), I32Const(0), LocalSet(l.qok),
    );
    next(a, parse);
    wasm!(a; End);
    is(a, b'(');
    open_group(a, cx);
    next(a, parse);
    wasm!(a; End);
    is(a, b')');
    close_group(a, cx);
    next(a, parse);
    wasm!(a; End);
    for (ch, kind, quantifiable) in [
        (b'^', N_BOL, false),
        (b'$', N_EOL, false),
        (b'.', N_ANY, true),
    ] {
        is(a, ch);
        term(a, cx, kind, |a| wasm!(a; I32Const(0)), quantifiable);
        next(a, parse);
        wasm!(a; End);
    }
    is(a, b'[');
    wasm!(a; LocalGet(l.vmode), If(BlockType::Empty));
    class_set(a, cx);
    wasm!(a; Else);
    class(a, cx);
    wasm!(a; End);
    next(a, parse);
    wasm!(a; End);
    is(a, b'\\');
    escape(a, cx);
    next(a, parse);
    wasm!(a; End);
    for (ch, min, max) in [(b'*', 0i64, INFINITE), (b'+', 1, INFINITE), (b'?', 0, 1)] {
        is(a, ch);
        wasm!(a; I64Const(min), LocalSet(l.num), I64Const(i64::from(max)), LocalSet(l.num2));
        quantifier(a, cx);
        next(a, parse);
        wasm!(a; End);
    }
    is(a, b'{');
    braces(a, cx);
    quantifier(a, cx);
    next(a, parse);
    wasm!(a; End);
    wasm!(a;
        LocalGet(l.c), I32Const(i32::from(b'}')), I32Eq,
        LocalGet(l.c), I32Const(i32::from(b']')), I32Eq, I32Or,
    );
    fail_if(a, cx, SyntaxIssue::LoneBracket);
    term(a, cx, N_CHAR, |a| wasm!(a; LocalGet(l.c)), true);
    next(a, parse);
    wasm!(a; End, End, LocalGet(l.open));
    fail_if(a, cx, SyntaxIssue::UnterminatedGroup);
}

/// The names of pass 1: the name scratch `nt`, the records, the table.
fn names(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    // The name scratch: the records of pass 1 (later the decoded name of a
    // `\k<name>`) in its first `6 · len + 8` bytes, the name table after
    // them (each at most that size: a record takes at least five pattern
    // units, `(?<x>`).
    alloc_raw(
        a,
        cx.helpers,
        l.nt,
        |a| {
            clamped(a, |a| {
                wasm!(a; LocalGet(l.len), I64ExtendI32U, I64Const(12), I64Mul, I64Const(16), I64Add);
            });
        },
        cx.oom,
    );
    wasm!(a;
        LocalGet(l.len), I32Const(6), I32Mul, I32Const(8), I32Add, LocalSet(l.nfin),
        I32Const(0), LocalSet(l.nrec),
    );
    count_groups(a, cx);
    build_names(a, cx);
}

/// Pass 1: `ncap` = the capturing groups (a `(` outside a class not
/// followed by `?`, or a `(?<name>`); each name is recorded at `nrec` of
/// the name scratch as `group, units, unit…` (u32 words).
fn count_groups(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a;
        I32Const(0), LocalSet(l.i), I32Const(0), LocalSet(l.ncap), I32Const(0), LocalSet(l.x),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.i), LocalGet(l.len), I32GeU);
    a.br_if(done);
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalTee(l.c), I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty),
        LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i),
    );
    a.br(again);
    wasm!(a;
        End,
        LocalGet(l.x), If(BlockType::Empty),
        LocalGet(l.c), I32Const(i32::from(b']')), I32Ne, LocalSet(l.x),
        Else,
        LocalGet(l.c), I32Const(i32::from(b'[')), I32Eq, LocalSet(l.x),
        LocalGet(l.c), I32Const(i32::from(b'(')), I32Eq,
    );
    peek_at(a, cx, 1);
    wasm!(a;
        I32Const(i32::from(b'?')), I32Ne, I32And,
        If(BlockType::Empty), LocalGet(l.ncap), I32Const(1), I32Add, LocalSet(l.ncap), End,
        LocalGet(l.c), I32Const(i32::from(b'(')), I32Eq,
    );
    peek_at(a, cx, 1);
    wasm!(a; I32Const(i32::from(b'?')), I32Eq, I32And);
    peek_at(a, cx, 2);
    wasm!(a; I32Const(i32::from(b'<')), I32Eq, I32And);
    peek_at(a, cx, 3);
    wasm!(a;
        LocalTee(l.y), I32Const(i32::from(b'=')), I32Ne, I32And,
        LocalGet(l.y), I32Const(i32::from(b'!')), I32Ne, I32And,
        If(BlockType::Empty),
        LocalGet(l.ncap), I32Const(1), I32Add, LocalSet(l.ncap),
        LocalGet(l.nt), LocalGet(l.nrec), I32Add, LocalGet(l.ncap), I32Store(m32(NAME_DATA)),
        LocalGet(l.nrec), I32Const(8), I32Add, LocalSet(l.j),
        LocalGet(l.i), I32Const(3), I32Add, LocalSet(l.i),
    );
    decode_name(a, cx);
    wasm!(a;
        LocalGet(l.nt), LocalGet(l.nrec), I32Add,
        LocalGet(l.j), LocalGet(l.nrec), I32Sub, I32Const(8), I32Sub, I32Const(2), I32ShrU,
        I32Store(m32(NAME_DATA + 4)),
        LocalGet(l.j), LocalSet(l.nrec),
    );
    a.br(again);
    wasm!(a;
        End,
        End,
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
    );
    a.br(again);
    wasm!(a; End, End);
}

/// The `RegExpIdentifierName` at `i` through its `>` (accepted by
/// [`super::validate`]) as UTF-16 units, one u32 word each from byte `j`
/// of the name scratch on (`j` past them); `i` past the `>`. A `\u` escape
/// is `\u{H…}` or four digits (a pair of them stays two units).
fn decode_name(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let store = |a: &mut Asm<'_>, value: &dyn Fn(&mut Asm<'_>)| {
        wasm!(a; LocalGet(l.nt), LocalGet(l.j), I32Add);
        value(a);
        wasm!(a; I32Store(m32(NAME_DATA)), LocalGet(l.j), I32Const(4), I32Add, LocalSet(l.j));
    };
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalTee(l.c), LocalSet(l.n), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        LocalGet(l.c), I32Const(i32::from(b'>')), I32Eq,
    );
    a.br_if(done);
    wasm!(a;
        LocalGet(l.c), I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty),
        // `y` = the digits left (unbounded for the braced form, which ends
        // at its `}`).
        I32Const(0), LocalSet(l.n), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
    );
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        I32Const(i32::from(b'{')), I32Eq, LocalTee(l.y), LocalGet(l.i), I32Add, LocalSet(l.i),
        I32Const(i32::MAX), I32Const(4), LocalGet(l.y), Select, LocalSet(l.y),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalTee(l.c), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        I32Const(i32::from(b'}')), I32Eq, BrIf(1),
        LocalGet(l.n), I32Const(4), I32Shl,
        LocalGet(l.c), I32Const(15), I32And, I32Add,
        LocalGet(l.c), I32Const(6), I32ShrU, I32Const(1), I32And, I32Const(9), I32Mul, I32Add,
        LocalSet(l.n),
        LocalGet(l.y), I32Const(1), I32Sub, LocalTee(l.y), BrIf(0),
        End, End,
        End,
        LocalGet(l.n), I32Const(0xFFFF), I32GtU, If(BlockType::Empty),
    );
    store(a, &|a| {
        wasm!(a; LocalGet(l.n), I32Const(0x1_0000), I32Sub, I32Const(10), I32ShrU, I32Const(0xD800), I32Or);
    });
    wasm!(a; LocalGet(l.n), I32Const(0x3FF), I32And, I32Const(0xDC00), I32Or, LocalSet(l.n), End);
    store(a, &|a| wasm!(a; LocalGet(l.n)));
    a.br(again);
    wasm!(a; End, End);
}

/// Push word `field` (a byte offset) of the name scratch at the byte
/// offset `at` (i32 local) plus `4 · index` (i32 local).
fn scratch_word(a: &mut Asm<'_>, cx: &Ctx<'_>, at: u32, index: Option<u32>, field: u32) {
    wasm!(a; LocalGet(cx.l.nt), LocalGet(at), I32Add);
    if let Some(index) = index {
        wasm!(a; LocalGet(index), I32Const(2), I32Shl, I32Add);
    }
    wasm!(a; I32Load(m32(NAME_DATA + field)));
}

/// The byte offset after the name record at `at` (i32 local).
fn next_record(a: &mut Asm<'_>, cx: &Ctx<'_>, at: u32) {
    wasm!(a; LocalGet(at), I32Const(8), I32Add);
    scratch_word(a, cx, at, None, 4);
    wasm!(a; I32Const(2), I32Shl, I32Add, LocalSet(at));
}

/// Push whether the name records at byte offsets `p` and `q` (i32 locals)
/// hold the same name.
fn same_record(a: &mut Asm<'_>, cx: &Ctx<'_>, p: u32, q: u32) {
    let k = cx.l.k;
    wasm!(a; Block(BlockType::Result(ValType::I32)));
    let result = a.label();
    scratch_word(a, cx, p, None, 4);
    wasm!(a; LocalTee(k));
    scratch_word(a, cx, q, None, 4);
    wasm!(a; I32Ne, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End, Loop(BlockType::Empty));
    let again = a.label();
    wasm!(a; LocalGet(k), I32Eqz, If(BlockType::Empty), I32Const(1));
    a.br(result);
    wasm!(a; End, LocalGet(k), I32Const(1), I32Sub, LocalSet(k));
    scratch_word(a, cx, p, Some(k), 8);
    scratch_word(a, cx, q, Some(k), 8);
    wasm!(a; I32Ne, If(BlockType::Empty), I32Const(0));
    a.br(result);
    wasm!(a; End);
    a.br(again);
    wasm!(a; End, Unreachable, End);
}

/// The name table (the `super` module docs) from the records, at byte
/// `nfin` of the name scratch, `nlen` bytes (`0`: no named groups): per
/// record whose name is new, the entry with the groups of every record of
/// that name.
fn build_names(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    let store = |a: &mut Asm<'_>, at: u32, value: &dyn Fn(&mut Asm<'_>)| {
        wasm!(a; LocalGet(l.nt), LocalGet(at), I32Add);
        value(a);
        wasm!(a; I32Store(m32(NAME_DATA)));
    };
    // `r` the record, `j` the scan, `m` the entries, `out` the next byte,
    // `pb` the entry's `ngroups` word, `gap` "named before".
    wasm!(a;
        I32Const(0), LocalSet(l.nlen),
        LocalGet(l.nrec), If(BlockType::Empty),
        LocalGet(l.nfin), I32Const(4), I32Add, LocalSet(l.out),
        I32Const(0), LocalSet(l.m), I32Const(0), LocalSet(l.r),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (records_done, next) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.r), LocalGet(l.nrec), I32GeU);
    a.br_if(records_done);
    scratch_word(a, cx, l.r, None, 4);
    wasm!(a;
        LocalSet(l.rlen),
        I32Const(0), LocalSet(l.gap), I32Const(0), LocalSet(l.j),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (scan_done, scan) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.r), I32GeU);
    a.br_if(scan_done);
    same_record(a, cx, l.j, l.r);
    wasm!(a; LocalTee(l.gap));
    a.br_if(scan_done);
    next_record(a, cx, l.j);
    a.br(scan);
    wasm!(a;
        End, End,
        LocalGet(l.gap), I32Eqz, If(BlockType::Empty),
        LocalGet(l.m), I32Const(1), I32Add, LocalSet(l.m),
    );
    store(a, l.out, &|a| wasm!(a; LocalGet(l.rlen)));
    wasm!(a;
        LocalGet(l.out), I32Const(4), I32Add, LocalSet(l.pb),
        LocalGet(l.out), I32Const(8), I32Add, LocalSet(l.out),
        LocalGet(l.r), LocalSet(l.j),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (groups_done, groups) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.j), LocalGet(l.nrec), I32GeU);
    a.br_if(groups_done);
    same_record(a, cx, l.j, l.r);
    wasm!(a; If(BlockType::Empty));
    store(a, l.out, &|a| scratch_word(a, cx, l.j, None, 0));
    wasm!(a; LocalGet(l.out), I32Const(4), I32Add, LocalSet(l.out), End);
    next_record(a, cx, l.j);
    a.br(groups);
    wasm!(a; End, End);
    store(a, l.pb, &|a| {
        wasm!(a; LocalGet(l.out), LocalGet(l.pb), I32Sub, I32Const(4), I32Sub, I32Const(2), I32ShrU);
    });
    wasm!(a; I32Const(0), LocalSet(l.k), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (units_done, units) = (a.label() - 1, a.label());
    wasm!(a;
        LocalGet(l.k), LocalGet(l.rlen), I32GeU,
    );
    a.br_if(units_done);
    wasm!(a; LocalGet(l.nt), LocalGet(l.out), I32Add, LocalGet(l.k), I32Const(1), I32Shl, I32Add);
    scratch_word(a, cx, l.r, Some(l.k), 8);
    wasm!(a;
        I32Store16(m16(NAME_DATA)),
        LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k),
    );
    a.br(units);
    wasm!(a;
        End, End,
        LocalGet(l.out), LocalGet(l.rlen), I32Const(1), I32Shl, I32Const(3), I32Add, I32Const(-4),
        I32And, I32Add, LocalSet(l.out),
        End,
    );
    next_record(a, cx, l.r);
    a.br(next);
    wasm!(a; End, End);
    store(a, l.nfin, &|a| wasm!(a; LocalGet(l.m)));
    wasm!(a;
        LocalGet(l.out), LocalGet(l.nfin), I32Sub, LocalSet(l.nlen),
        End,
    );
}

/// `\k<name>` (`i` past the `<`): `out` = the `BACKREF` operand of the name
/// decoded into the name scratch from byte `0` (`j` past it): its group, or
/// for a duplicate name [`BACKREF_LIST`] with the offset of the entry's
/// `ngroups` word in the program.
fn named_reference(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; I32Const(0), LocalSet(l.j));
    decode_name(a, cx);
    // `r` the entry, `gap` the entries left, `pb` its groups, `rlen` the
    // name's units.
    wasm!(a;
        LocalGet(l.j), I32Const(2), I32ShrU, LocalSet(l.rlen),
        LocalGet(l.nfin), I32Const(4), I32Add, LocalSet(l.r),
    );
    scratch_word(a, cx, l.nfin, None, 0);
    wasm!(a; LocalSet(l.gap), Block(BlockType::Empty), Loop(BlockType::Empty));
    let (found, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.gap), I32Eqz);
    fail_if(a, cx, SyntaxIssue::UndefinedGroupName);
    scratch_word(a, cx, l.r, None, 4);
    wasm!(a; LocalSet(l.pb));
    scratch_word(a, cx, l.r, None, 0);
    wasm!(a;
        LocalGet(l.rlen), I32Eq, If(BlockType::Empty),
        I32Const(0), LocalSet(l.k),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (differs, units) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.k), LocalGet(l.rlen), I32GeU);
    a.br_if(found);
    wasm!(a;
        LocalGet(l.nt), LocalGet(l.r), I32Add, LocalGet(l.pb), I32Const(2), I32Shl, I32Add,
        LocalGet(l.k), I32Const(1), I32Shl, I32Add, I32Load16U(m16(NAME_DATA + 8)),
    );
    wasm!(a;
        LocalGet(l.nt), LocalGet(l.k), I32Const(2), I32Shl, I32Add, I32Load(m32(NAME_DATA)),
        I32Ne,
    );
    a.br_if(differs);
    wasm!(a; LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k));
    a.br(units);
    wasm!(a;
        End, End,
        End,
        LocalGet(l.r), I32Const(8), I32Add, LocalGet(l.pb), I32Const(2), I32Shl, I32Add,
    );
    scratch_word(a, cx, l.r, None, 0);
    wasm!(a;
        I32Const(1), I32Shl, I32Const(3), I32Add, I32Const(-4), I32And, I32Add, LocalSet(l.r),
        LocalGet(l.gap), I32Const(1), I32Sub, LocalSet(l.gap),
    );
    a.br(again);
    wasm!(a; End, End);
    wasm!(a; LocalGet(l.pb), I32Const(1), I32Eq, If(BlockType::Empty));
    scratch_word(a, cx, l.r, None, 8);
    wasm!(a;
        LocalSet(l.out),
        Else,
        LocalGet(l.r), LocalGet(l.nfin), I32Sub,
        I32Const((i32::try_from(PROG_DATA).unwrap_or(0) + 4) | BACKREF_LIST), I32Add, LocalSet(l.out),
        End,
    );
}

/// `(`: a capturing group, `(?<name>` (pass 1 recorded the name), `(?:`,
/// `(?=`, `(?!`, `(?<=`, `(?<!`, or modifiers `(?ims-ims:`.
fn open_group(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; I32Const(N_GROUP), LocalSet(l.k), I32Const(0), LocalSet(l.y));
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'?')), I32Eq, If(BlockType::Empty));
    peek_at(a, cx, 1);
    wasm!(a; LocalSet(l.z));
    for (ch, kind, negative) in [
        (b':', N_NCGROUP, 0),
        (b'=', N_LOOK, 0),
        (b'!', N_LOOK, LOOK_NEGATIVE),
    ] {
        wasm!(a;
            LocalGet(l.z), I32Const(i32::from(ch)), I32Eq, If(BlockType::Empty),
            I32Const(kind), LocalSet(l.k), I32Const(negative), LocalSet(l.y),
            LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i),
            End,
        );
    }
    wasm!(a; LocalGet(l.k), I32Const(N_GROUP), I32Eq, If(BlockType::Empty));
    wasm!(a; LocalGet(l.z), I32Const(i32::from(b'<')), I32Eq, If(BlockType::Empty));
    peek_at(a, cx, 2);
    wasm!(a;
        LocalTee(l.z), I32Const(i32::from(b'=')), I32Eq,
        LocalGet(l.z), I32Const(i32::from(b'!')), I32Eq, I32Or,
        If(BlockType::Empty),
        I32Const(N_LOOK), LocalSet(l.k),
        I32Const(LOOK_BEHIND | LOOK_NEGATIVE), I32Const(LOOK_BEHIND),
        LocalGet(l.z), I32Const(i32::from(b'!')), I32Eq, Select, LocalSet(l.y),
        LocalGet(l.i), I32Const(3), I32Add, LocalSet(l.i),
        Else,
        // A named capturing group: skip through the name's `>`.
        LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i),
        Loop(BlockType::Empty),
    );
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        I32Const(i32::from(b'>')), I32Ne, BrIf(0),
        End,
        End, Else,
    );
    modifiers(a, cx);
    wasm!(a; End, End, End);
    // The group node `x`, its state node `x + 1`, its first alternative.
    wasm!(a; LocalGet(l.nn), LocalTee(l.x), I32Const(2), I32Add, LocalSet(l.nn));
    node_set8(a, cx, l.x, KIND, |a| wasm!(a; LocalGet(l.k)));
    node_set8(a, cx, l.x, FLAGS, |a| wasm!(a; LocalGet(l.y)));
    node_set(
        a,
        cx,
        l.x,
        16,
        |a| wasm!(a; LocalGet(l.gnum), I32Const(1), I32Add),
    );
    wasm!(a;
        LocalGet(l.k), I32Const(N_GROUP), I32Eq, If(BlockType::Empty),
        LocalGet(l.gnum), I32Const(1), I32Add, LocalSet(l.gnum),
    );
    node_set(a, cx, l.x, C, |a| wasm!(a; LocalGet(l.gnum)));
    wasm!(a; End);
    append(a, cx);
    node_set(a, cx, l.x, 16 + B, |a| wasm!(a; LocalGet(l.alt)));
    node_set(a, cx, l.x, 16 + C, |a| wasm!(a; LocalGet(l.tail)));
    node_set(a, cx, l.x, 16 + NEXT, |a| wasm!(a; LocalGet(l.open)));
    wasm!(a; LocalGet(l.x), LocalSet(l.open), LocalGet(l.x), LocalSet(l.z));
    new_node(a, cx, N_ALT);
    node_set(a, cx, l.z, B, |a| wasm!(a; LocalGet(l.x)));
    wasm!(a;
        LocalGet(l.x), LocalSet(l.alt), I32Const(0), LocalSet(l.tail), I32Const(0), LocalSet(l.qok),
    );
}

/// `(?` followed by anything else: modifiers `(?ims-ims:` open an
/// [`N_NCGROUP`] whose `flags` are the added [`MOD_I`] .. bits and the
/// removed ones shifted by [`MOD_REMOVE_SHIFT`] (`i` past the `:`);
/// anything else is an invalid group.
fn modifiers(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    // `y` the added flags, `z` the removed ones, `k` after the `-`, `t` at.
    wasm!(a;
        I32Const(0), LocalSet(l.y), I32Const(0), LocalSet(l.z), I32Const(0), LocalSet(l.k),
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.n),
        Loop(BlockType::Empty),
    );
    let again = a.label();
    peek(a, cx, |a| wasm!(a; LocalGet(l.n)));
    wasm!(a;
        LocalTee(l.c), I32Const(i32::from(b'i')), I32Eq,
        LocalGet(l.c), I32Const(i32::from(b'm')), I32Eq, I32Const(2), I32Mul, I32Or,
        LocalGet(l.c), I32Const(i32::from(b's')), I32Eq, I32Const(4), I32Mul, I32Or,
        LocalTee(l.t), If(BlockType::Empty),
        LocalGet(l.y), LocalGet(l.z), I32Or, LocalGet(l.t), I32And,
    );
    fail_if(a, cx, SyntaxIssue::InvalidGroup);
    wasm!(a;
        LocalGet(l.k), If(BlockType::Empty),
        LocalGet(l.z), LocalGet(l.t), I32Or, LocalSet(l.z),
        Else,
        LocalGet(l.y), LocalGet(l.t), I32Or, LocalSet(l.y),
        End,
        LocalGet(l.n), I32Const(1), I32Add, LocalSet(l.n),
    );
    a.br(again);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(i32::from(b'-')), I32Eq, LocalGet(l.k), I32Eqz, I32And,
        If(BlockType::Empty),
        I32Const(1), LocalSet(l.k), LocalGet(l.n), I32Const(1), I32Add, LocalSet(l.n),
    );
    a.br(again);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(i32::from(b':')), I32Ne,
        LocalGet(l.y), LocalGet(l.z), I32Or, I32Eqz, I32Or,
    );
    fail_if(a, cx, SyntaxIssue::InvalidGroup);
    wasm!(a;
        LocalGet(l.z), I32Const(MOD_REMOVE_SHIFT), I32Shl, LocalGet(l.y), I32Or, LocalSet(l.y),
        I32Const(N_NCGROUP), LocalSet(l.k),
        LocalGet(l.n), I32Const(1), I32Add, LocalSet(l.i),
        End,
    );
}

/// `)`: close the innermost open group.
fn close_group(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.open), I32Eqz);
    fail_if(a, cx, SyntaxIssue::UnmatchedParen);
    wasm!(a; LocalGet(l.open), LocalSet(l.x));
    node_get(a, cx, l.x, 16 + B);
    wasm!(a; LocalSet(l.alt));
    node_get(a, cx, l.x, 16 + C);
    wasm!(a; LocalSet(l.tail));
    node_get(a, cx, l.x, 16 + NEXT);
    wasm!(a; LocalSet(l.open));
    node_kind(a, cx, l.x);
    wasm!(a; I32Const(N_LOOK), I32Ne, LocalSet(l.qok));
}

/// Parse the decimal digits at `i` into the i64 local `num` (saturating at
/// 2^53); push `1` when there was at least one.
fn digits(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a;
        I64Const(0), LocalSet(l.num), LocalGet(l.i), LocalSet(l.n),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    peek_at(a, cx, 0);
    wasm!(a; I32Const(0x30), I32Sub, LocalTee(l.t), I32Const(10), I32GeU);
    a.br_if(done);
    wasm!(a;
        LocalGet(l.num), I64Const(10), I64Mul, LocalGet(l.t), I64ExtendI32U, I64Add, LocalTee(l.num),
        I64Const(1 << 53), I64GtU, If(BlockType::Empty), I64Const(1 << 53), LocalSet(l.num), End,
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
    );
    a.br(again);
    wasm!(a; End, End, LocalGet(l.i), LocalGet(l.n), I32Ne);
}

/// `{n}`, `{n,}`, `{n,m}` after the `{`: `num` = `min`, `num2` = `max`
/// ([`INFINITE`] for none).
fn braces(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    digits(a, cx);
    wasm!(a; I32Eqz);
    fail_if(a, cx, SyntaxIssue::LoneBracket);
    wasm!(a; LocalGet(l.num), LocalSet(l.num2));
    peek_at(a, cx, 0);
    wasm!(a;
        I32Const(i32::from(b',')), I32Eq, If(BlockType::Empty),
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        LocalGet(l.num), LocalSet(l.num3),
    );
    digits(a, cx);
    wasm!(a;
        If(BlockType::Empty), LocalGet(l.num), LocalSet(l.num2),
        Else, I64Const(i64::from(INFINITE)), LocalSet(l.num2), End,
        LocalGet(l.num3), LocalSet(l.num),
        End,
    );
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'}')), I32Ne);
    fail_if(a, cx, SyntaxIssue::LoneBracket);
    wasm!(a;
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        LocalGet(l.num2), I64Const(0), I64GeS, LocalGet(l.num), LocalGet(l.num2), I64GtS, I32And,
    );
    fail_if(a, cx, SyntaxIssue::QuantifierOutOfOrder);
}

/// Quantify the last term by `num` .. `num2` (`num2` [`INFINITE`] = ∞),
/// lazy when a `?` follows.
fn quantifier(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.qok), I32Eqz);
    fail_if(a, cx, SyntaxIssue::NothingToRepeat);
    peek_at(a, cx, 0);
    wasm!(a;
        I32Const(i32::from(b'?')), I32Eq, LocalTee(l.y),
        LocalGet(l.i), I32Add, LocalSet(l.i),
        // The term's copy `x` and the bounds node `x + 1`.
        LocalGet(l.nn), LocalTee(l.x), I32Const(2), I32Add, LocalSet(l.nn),
    );
    node(a, cx, l.x);
    wasm!(a; I32Const(i32::try_from(NODE_DATA).unwrap_or(0)), I32Add);
    node(a, cx, l.tail);
    wasm!(a;
        I32Const(i32::try_from(NODE_DATA).unwrap_or(0)), I32Add, I32Const(NODE_SIZE),
        super::COPY,
    );
    node_set(a, cx, l.x, NEXT, |a| wasm!(a; I32Const(0)));
    // The first capture group inside: a group's, from its state node.
    wasm!(a; LocalGet(l.gnum), I32Const(1), I32Add, LocalSet(l.z));
    node_kind(a, cx, l.tail);
    wasm!(a; LocalTee(l.t), I32Const(N_GROUP), I32Eq, LocalGet(l.t), I32Const(N_NCGROUP), I32Eq, I32Or);
    wasm!(a; If(BlockType::Empty));
    node_get(a, cx, l.tail, 16);
    wasm!(a; LocalSet(l.z), End);
    let bound = |a: &mut Asm<'_>, num: u32| {
        wasm!(a;
            I64Const(0xFFFF_FFFF), LocalGet(num),
            LocalGet(num), I64Const(0), I64LtS, LocalGet(num), I64Const(0xFFFF_FFFF), I64GtS, I32Or,
            Select, I32WrapI64,
        );
    };
    node_set(a, cx, l.x, 16 + B, |a| bound(a, l.num2));
    node_set(a, cx, l.x, 16 + C, |a| wasm!(a; LocalGet(l.z)));
    node_set(
        a,
        cx,
        l.x,
        16 + NEXT,
        |a| wasm!(a; LocalGet(l.gnum), I32Const(1), I32Add),
    );
    node_set8(a, cx, l.tail, KIND, |a| wasm!(a; I32Const(N_QUANT)));
    node_set8(a, cx, l.tail, FLAGS, |a| wasm!(a; LocalGet(l.y)));
    node_set(a, cx, l.tail, B, |a| wasm!(a; LocalGet(l.x)));
    node_set(a, cx, l.tail, C, |a| bound(a, l.num));
    wasm!(a; I32Const(0), LocalSet(l.qok));
}

/// Store a class item `(lo, hi)` (pushed by `lo`, `hi`).
fn item(a: &mut Asm<'_>, cx: &Ctx<'_>, lo: impl Fn(&mut Asm<'_>), hi: impl Fn(&mut Asm<'_>)) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.raddr), LocalGet(l.nr), I32Const(3), I32Shl, I32Add, LocalTee(l.t));
    lo(a);
    wasm!(a; I32Store(m32(0)), LocalGet(l.t));
    hi(a);
    wasm!(a; I32Store(m32(4)), LocalGet(l.nr), I32Const(1), I32Add, LocalSet(l.nr));
}

/// Push `1` when the unit in i32 local `ch` is a class-escape letter
/// (`d D s S w W`).
fn is_class_escape(a: &mut Asm<'_>, ch: u32) {
    in_set(a, ch, b"dDsSwW");
}

/// `\` outside a class.
fn escape(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.i), LocalGet(l.len), I32GeU);
    fail_if(a, cx, SyntaxIssue::TrailingBackslash);
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalSet(l.c), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        Block(BlockType::Empty),
    );
    let done = a.label();
    for (ch, kind) in [(b'b', N_WORDB), (b'B', N_NWORDB)] {
        wasm!(a; LocalGet(l.c), I32Const(i32::from(ch)), I32Eq, If(BlockType::Empty));
        term(a, cx, kind, |a| wasm!(a; I32Const(0)), false);
        a.br(done);
        wasm!(a; End);
    }
    is_class_escape(a, l.c);
    wasm!(a; If(BlockType::Empty));
    let first = |a: &mut Asm<'_>| wasm!(a; LocalGet(l.nr));
    new_node(a, cx, N_CLASS);
    node_set(a, cx, l.x, B, first);
    node_set(a, cx, l.x, C, |a| wasm!(a; I32Const(1)));
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.c), I32Const(ESCAPE), I32Or),
        |a| wasm!(a; I32Const(0)),
    );
    append(a, cx);
    wasm!(a; I32Const(1), LocalSet(l.qok));
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(0x31), I32Sub, I32Const(9), I32LtU, If(BlockType::Empty),
        LocalGet(l.i), I32Const(1), I32Sub, LocalSet(l.i),
    );
    digits(a, cx);
    wasm!(a; Drop, LocalGet(l.num), LocalGet(l.ncap), I64ExtendI32U, I64GtU);
    fail_if(a, cx, SyntaxIssue::DecimalEscapeOutOfRange);
    term(
        a,
        cx,
        N_BACKREF,
        |a| wasm!(a; LocalGet(l.num), I32WrapI64),
        true,
    );
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'k')), I32Eq, If(BlockType::Empty));
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'<')), I32Ne);
    fail_if(a, cx, SyntaxIssue::InvalidNamedReference);
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i));
    named_reference(a, cx);
    term(a, cx, N_BACKREF, |a| wasm!(a; LocalGet(l.out)), true);
    a.br(done);
    wasm!(a; End);
    is_property_letter(a, cx);
    wasm!(a; If(BlockType::Empty));
    property_item(a, cx);
    new_node(a, cx, N_CLASS);
    wasm!(a; LocalGet(l.sel), I32Const(PROP_SHIFT), I32ShrU, I32Const(PROP_STRINGS), I32Eq, If(BlockType::Empty));
    node_set8(a, cx, l.x, KIND, |a| wasm!(a; I32Const(N_CLASS_STR)));
    wasm!(a; End);
    node_set(a, cx, l.x, B, |a| wasm!(a; LocalGet(l.nr)));
    node_set(a, cx, l.x, C, |a| wasm!(a; I32Const(1)));
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.lo)),
        |a| wasm!(a; LocalGet(l.sel)),
    );
    append(a, cx);
    wasm!(a; I32Const(1), LocalSet(l.qok));
    a.br(done);
    wasm!(a; End);
    char_escape(a, cx);
    term(a, cx, N_CHAR, |a| wasm!(a; LocalGet(l.c)), true);
    wasm!(a; End);
}

/// Push whether the escape letter in `c` is `p` / `P`; outside `u` / `v`
/// that is an invalid escape (a parity guard).
fn is_property_letter(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a;
        LocalGet(l.c), I32Const(0x20), I32Or, I32Const(i32::from(b'p')), I32Eq,
        LocalGet(l.umode), I32Eqz, I32And,
    );
    fail_if(a, cx, SyntaxIssue::InvalidEscape);
    wasm!(a; LocalGet(l.c), I32Const(0x20), I32Or, I32Const(i32::from(b'p')), I32Eq);
}

/// Scan `UnicodePropertyValueCharacters` from `i` (`i` past them).
fn property_characters(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    peek_at(a, cx, 0);
    wasm!(a; LocalSet(l.z));
    is_ascii_word(a, l.z);
    wasm!(a; I32Eqz);
    a.br_if(done);
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i));
    a.br(again);
    wasm!(a; End, End);
}

/// `\p{…}` / `\P{…}` (the letter in `c`, `i` past it): `lo` = the item's
/// `lo` ([`ITEM_PROP`], bit 0 for `\P`), `sel` = its kind and id, resolved
/// through `__rx_name` exactly as [`super::validate`] resolved them; a
/// property of strings sets `hs`.
fn property_item(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    if tables_unreachable(a, cx.helpers) {
        return;
    }
    let l = &cx.l;
    let (name, rx_name) = (cx.helpers.rx_load_names(), cx.helpers.rx_name());
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'{')), I32Ne);
    fail_if(a, cx, SyntaxIssue::InvalidPropertyName);
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalTee(l.i), LocalSet(l.pstart));
    property_characters(a, cx);
    wasm!(a; LocalGet(l.i), LocalSet(l.pend), LocalGet(l.i), LocalSet(l.vstart), LocalGet(l.i), LocalSet(l.vend));
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'=')), I32Eq, LocalTee(l.y), If(BlockType::Empty));
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalTee(l.i), LocalSet(l.vstart));
    property_characters(a, cx);
    wasm!(a; LocalGet(l.i), LocalSet(l.vend), End);
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'}')), I32Ne);
    fail_if(a, cx, SyntaxIssue::InvalidPropertyName);
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i), Call(name), I32Eqz);
    a.br_if(cx.oom);
    let lookup = |a: &mut Asm<'_>, start: u32, end: u32, space: &dyn Fn(&mut Asm<'_>)| {
        wasm!(a; LocalGet(l.src), LocalGet(start), LocalGet(end));
        space(a);
        wasm!(a; Call(rx_name));
    };
    let space = |n: usize| move |a: &mut Asm<'_>| wasm!(a; I32Const(i32::try_from(n).unwrap_or(0)));
    // `z` = the kind, `sel` = the id.
    wasm!(a; LocalGet(l.y), If(BlockType::Empty));
    lookup(a, l.pstart, l.pend, &space(NS_PROPERTY));
    wasm!(a; LocalTee(l.z), I32Const(0), I32LtS);
    fail_if(a, cx, SyntaxIssue::InvalidPropertyName);
    lookup(a, l.vstart, l.vend, &|a| {
        wasm!(a;
            I32Const(i32::try_from(NS_GENERAL_CATEGORY).unwrap_or(0)),
            I32Const(i32::try_from(NS_SCRIPT).unwrap_or(0)),
            LocalGet(l.z), I32Eqz, Select,
        );
    });
    wasm!(a; LocalSet(l.sel), Else, I32Const(PROP_GC), LocalSet(l.z));
    lookup(a, l.pstart, l.pend, &space(NS_GENERAL_CATEGORY));
    wasm!(a; LocalTee(l.sel), I32Const(0), I32LtS, If(BlockType::Empty), I32Const(PROP_BINARY), LocalSet(l.z));
    lookup(a, l.pstart, l.pend, &space(NS_BINARY));
    wasm!(a; LocalTee(l.sel), I32Const(0), I32LtS, If(BlockType::Empty), I32Const(PROP_STRINGS), LocalSet(l.z));
    lookup(a, l.pstart, l.pend, &space(NS_STRINGS));
    wasm!(a;
        LocalSet(l.sel), I32Const(1), LocalSet(l.hs),
        End, End, End,
        LocalGet(l.sel), I32Const(0), I32LtS,
    );
    fail_if(a, cx, SyntaxIssue::InvalidPropertyName);
    wasm!(a;
        LocalGet(l.z), I32Const(PROP_SHIFT), I32Shl, LocalGet(l.sel), I32Or, LocalSet(l.sel),
        LocalGet(l.c), I32Const(i32::from(b'P')), I32Eq, I32Const(ESCAPE | ITEM_PROP), I32Or,
        LocalSet(l.lo),
    );
}

/// Push the value of the hex digit in i32 local `ch`, `-1` when it is none.
fn hex_value(a: &mut Asm<'_>, cx: &Ctx<'_>, ch: u32) {
    let t = cx.l.t;
    wasm!(a;
        LocalGet(ch), I32Const(0x30), I32Sub, LocalTee(t),
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61 - 10), I32Sub,
        I32Const(-1),
        LocalGet(ch), I32Const(0x20), I32Or, I32Const(0x61), I32Sub, I32Const(6), I32LtU, Select,
        LocalGet(t), I32Const(10), I32LtU, Select,
    );
}

/// Read `count` hex digits from unit index `at` (i32 local) into `out`;
/// push `1` when all are there.
fn hex_digits(a: &mut Asm<'_>, cx: &Ctx<'_>, at: u32, count: i32, out: u32) {
    let l = &cx.l;
    wasm!(a;
        I32Const(0), LocalSet(out), I32Const(0), LocalSet(l.k),
        Block(BlockType::Result(wasm_encoder::ValType::I32)), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; I32Const(1), LocalGet(l.k), I32Const(count), I32GeU);
    a.br_if(done);
    wasm!(a; Drop);
    peek(a, cx, |a| wasm!(a; LocalGet(at), LocalGet(l.k), I32Add));
    wasm!(a; LocalSet(l.z));
    hex_value(a, cx, l.z);
    wasm!(a; LocalTee(l.z), I32Const(0), I32LtS, If(BlockType::Empty), I32Const(0));
    a.br(done);
    wasm!(a;
        End,
        LocalGet(out), I32Const(4), I32Shl, LocalGet(l.z), I32Or, LocalSet(out),
        LocalGet(l.k), I32Const(1), I32Add, LocalSet(l.k),
    );
    a.br(again);
    wasm!(a; End, Unreachable, End);
}

/// The `CharacterEscape` after `\` whose letter is in `c` (`i` past it):
/// the character in `c`.
fn char_escape(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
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
            I32Const(value), LocalSet(l.c),
        );
        a.br(done);
        wasm!(a; End);
    }
    // `\c` + an ASCII letter.
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'c')), I32Eq, If(BlockType::Empty));
    peek_at(a, cx, 0);
    wasm!(a;
        LocalTee(l.z), I32Const(0x20), I32Or, I32Const(0x61), I32Sub, I32Const(26), I32GeU,
        LocalGet(l.z), I32Const(0x80), I32GeU, I32Or,
    );
    fail_if(a, cx, SyntaxIssue::InvalidEscape);
    wasm!(a;
        LocalGet(l.z), I32Const(31), I32And, LocalSet(l.c),
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
    );
    a.br(done);
    // `\0` not followed by a digit.
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'0')), I32Eq, If(BlockType::Empty));
    peek_at(a, cx, 0);
    wasm!(a; I32Const(0x30), I32Sub, I32Const(10), I32LtU);
    fail_if(a, cx, SyntaxIssue::InvalidDecimalEscape);
    wasm!(a; I32Const(0), LocalSet(l.c));
    a.br(done);
    // `\xHH`.
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'x')), I32Eq, If(BlockType::Empty));
    hex_digits(a, cx, l.i, 2, l.c);
    wasm!(a; I32Eqz);
    fail_if(a, cx, SyntaxIssue::InvalidEscape);
    wasm!(a; LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i));
    a.br(done);
    wasm!(a; End, LocalGet(l.c), I32Const(i32::from(b'u')), I32Eq, If(BlockType::Empty));
    unicode_escape(a, cx);
    a.br(done);
    wasm!(a; End);
    identity_escape(a, cx);
    wasm!(a; End);
}

/// `\u` (`i` past the `u`): `\uHHHH` (under `u` a lead and trail pair of
/// them combines) or, under `u`, `\u{H…}`.
fn unicode_escape(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'{')), I32Eq, LocalGet(l.umode), I32And, If(BlockType::Empty));
    wasm!(a;
        I32Const(0), LocalSet(l.c), LocalGet(l.i), I32Const(1), I32Add, LocalTee(l.i), LocalSet(l.n),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    peek_at(a, cx, 0);
    wasm!(a; LocalTee(l.z), I32Const(i32::from(b'}')), I32Eq);
    a.br_if(done);
    hex_value(a, cx, l.z);
    wasm!(a;
        LocalTee(l.z), I32Const(0), I32LtS,
        LocalGet(l.c), I32Const(4), I32Shl, LocalGet(l.z), I32Or, LocalTee(l.c),
        I32Const(0x10_FFFF), I32GtU, I32Or,
    );
    fail_if(a, cx, SyntaxIssue::InvalidUnicodeEscape);
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i));
    a.br(again);
    wasm!(a; End, End, LocalGet(l.i), LocalGet(l.n), I32Eq);
    fail_if(a, cx, SyntaxIssue::InvalidUnicodeEscape);
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i), Else);
    hex_digits(a, cx, l.i, 4, l.c);
    wasm!(a; I32Eqz);
    fail_if(a, cx, SyntaxIssue::InvalidUnicodeEscape);
    wasm!(a;
        LocalGet(l.i), I32Const(4), I32Add, LocalSet(l.i),
        LocalGet(l.umode), LocalGet(l.c), I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq, I32And,
        If(BlockType::Empty),
    );
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'\\')), I32Eq);
    peek_at(a, cx, 1);
    wasm!(a;
        I32Const(i32::from(b'u')), I32Eq, I32And, If(BlockType::Empty),
        LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.n),
    );
    hex_digits(a, cx, l.n, 4, l.y);
    wasm!(a;
        LocalGet(l.y), I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq, I32And,
        If(BlockType::Empty),
        LocalGet(l.c), I32Const(0xD800), I32Sub, I32Const(10), I32Shl,
        LocalGet(l.y), I32Const(0xDC00), I32Sub, I32Add, I32Const(0x1_0000), I32Add, LocalSet(l.c),
        LocalGet(l.i), I32Const(6), I32Add, LocalSet(l.i),
        End,
        End,
        End,
        End,
    );
}

/// An `IdentityEscape` of the letter in `c`: under `u` a `SyntaxCharacter`
/// or `/`; otherwise any character but `IDContinue` (non-ASCII ones are
/// decided by [`super::validate`]).
fn identity_escape(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; LocalGet(l.umode), If(BlockType::Empty));
    in_set(a, l.c, SYNTAX_CHARACTERS);
    wasm!(a; LocalGet(l.c), I32Const(i32::from(b'/')), I32Eq, I32Or, I32Eqz);
    fail_if(a, cx, SyntaxIssue::InvalidEscape);
    wasm!(a; Else);
    is_ascii_word(a, l.c);
    fail_if(a, cx, SyntaxIssue::InvalidEscape);
    wasm!(a; End);
}

/// `[`: a class; its items follow the last one stored.
fn class(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    peek_at(a, cx, 0);
    wasm!(a;
        I32Const(i32::from(b'^')), I32Eq, LocalTee(l.cneg), LocalGet(l.i), I32Add, LocalSet(l.i),
        LocalGet(l.nr), LocalSet(l.cfirst),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.i), LocalGet(l.len), I32GeU);
    fail_if(a, cx, SyntaxIssue::UnterminatedClass);
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b']')), I32Eq, If(BlockType::Empty));
    wasm!(a; LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i));
    a.br(done);
    wasm!(a; End);
    class_atom(a, cx);
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'-')), I32Eq);
    peek_at(a, cx, 1);
    wasm!(a;
        LocalTee(l.z), I32Const(i32::from(b']')), I32Ne, I32And,
        LocalGet(l.z), I32Const(-1), I32Ne, I32And,
        If(BlockType::Empty),
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        LocalGet(l.lo), LocalSet(l.hi), LocalGet(l.esc), LocalSet(l.cesc),
    );
    class_atom(a, cx);
    // Outside `u` a class escape end makes the three atoms a union (the
    // compile-time parser accepts it there).
    wasm!(a; LocalGet(l.esc), LocalGet(l.cesc), I32Or, If(BlockType::Empty), LocalGet(l.umode));
    fail_if(a, cx, SyntaxIssue::ClassEscapeInRange);
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.hi)),
        |a| wasm!(a; LocalGet(l.hi), LocalGet(l.sel), LocalGet(l.cesc), I32Eqz, Select),
    );
    item(
        a,
        cx,
        |a| wasm!(a; I32Const(i32::from(b'-'))),
        |a| wasm!(a; I32Const(i32::from(b'-'))),
    );
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.lo)),
        |a| wasm!(a; LocalGet(l.lo), LocalGet(l.sel), LocalGet(l.esc), I32Eqz, Select),
    );
    wasm!(a; Else, LocalGet(l.hi), LocalGet(l.lo), I32GtU);
    fail_if(a, cx, SyntaxIssue::ClassRangeOutOfOrder);
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.hi)),
        |a| wasm!(a; LocalGet(l.lo)),
    );
    wasm!(a; End, Else);
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.lo)),
        |a| wasm!(a; LocalGet(l.lo), LocalGet(l.sel), LocalGet(l.esc), I32Eqz, Select),
    );
    wasm!(a; End);
    a.br(again);
    wasm!(a; End, End);
    new_node(a, cx, N_CLASS);
    node_set8(a, cx, l.x, FLAGS, |a| wasm!(a; LocalGet(l.cneg)));
    node_set(a, cx, l.x, B, |a| wasm!(a; LocalGet(l.cfirst)));
    node_set(
        a,
        cx,
        l.x,
        C,
        |a| wasm!(a; LocalGet(l.nr), LocalGet(l.cfirst), I32Sub),
    );
    append(a, cx);
    wasm!(a; I32Const(1), LocalSet(l.qok));
}

/// Push the address of item `index` (i32 local).
fn item_addr(a: &mut Asm<'_>, cx: &Ctx<'_>, index: u32) {
    wasm!(a; LocalGet(cx.l.raddr), LocalGet(index), I32Const(3), I32Shl, I32Add);
}

/// Store a tagged item `(ESCAPE | tag, 0)`.
fn tagged(a: &mut Asm<'_>, cx: &Ctx<'_>, tag: impl Fn(&mut Asm<'_>)) {
    item(
        a,
        cx,
        |a| {
            tag(a);
            wasm!(a; I32Const(ESCAPE), I32Or);
        },
        |a| wasm!(a; I32Const(0)),
    );
}

/// Open a class level (`y` = `1` for a nested `[^`): its slot, whose parent
/// is the current level `lv`, becomes `lv`.
fn open_level(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    item(
        a,
        cx,
        |a| wasm!(a; I32Const(ESCAPE | ITEM_LEVEL | LV_NEG), I32Const(ESCAPE | ITEM_LEVEL), LocalGet(l.y), Select),
        |a| wasm!(a; LocalGet(l.lv)),
    );
    wasm!(a; LocalGet(l.nr), I32Const(1), I32Sub, LocalSet(l.lv));
}

/// After an operand of level `lv`: emit its pending operator.
fn after_operand(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    item_addr(a, cx, l.lv);
    wasm!(a; I32Load(m32(0)), LocalTee(l.z), I32Const(LV_PENDING), I32And, If(BlockType::Empty));
    tagged(a, cx, |a| {
        wasm!(a;
            I32Const(ITEM_INTER), I32Const(ITEM_SUB),
            LocalGet(l.z), I32Const(LV_OP), I32And, I32Const(1), I32Eq, Select,
        );
    });
    item_addr(a, cx, l.lv);
    wasm!(a;
        LocalGet(l.z), I32Const(!LV_PENDING), I32And, I32Store(m32(0)),
        End,
    );
}

/// `&&` / `--` (`y` = the operator, `1` / `2`) in level `lv`: record it as
/// pending and mark the start of its right operand.
fn level_operator(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    item_addr(a, cx, l.lv);
    item_addr(a, cx, l.lv);
    wasm!(a;
        I32Load(m32(0)), I32Const(!LV_OP), I32And, LocalGet(l.y), I32Or, I32Const(LV_PENDING), I32Or,
        I32Store(m32(0)),
    );
    tagged(a, cx, |a| wasm!(a; I32Const(ITEM_MARK)));
}

/// `]`: close level `lv`: its slot becomes the opening [`ITEM_MARK`] of an
/// intersection, subtraction or negation (closed by [`ITEM_DROP`] /
/// [`ITEM_COMPL`]) or an [`ITEM_NOP`]; `lv` = its parent, `-1` after the
/// outermost.
fn close_level(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    item_addr(a, cx, l.lv);
    wasm!(a; I32Load(m32(0)), LocalSet(l.z));
    item_addr(a, cx, l.lv);
    wasm!(a;
        I32Const(ESCAPE | ITEM_MARK), I32Const(ESCAPE | ITEM_NOP),
        LocalGet(l.z), I32Const(LV_OP | LV_NEG), I32And, Select,
        I32Store(m32(0)),
        LocalGet(l.z), I32Const(LV_NEG), I32And, If(BlockType::Empty),
    );
    tagged(a, cx, |a| wasm!(a; I32Const(ITEM_COMPL)));
    wasm!(a; Else, LocalGet(l.z), I32Const(LV_OP), I32And, If(BlockType::Empty));
    tagged(a, cx, |a| wasm!(a; I32Const(ITEM_DROP)));
    wasm!(a; End, End);
    item_addr(a, cx, l.lv);
    wasm!(a; I32Load(m32(4)), LocalSet(l.lv));
}

/// A `ClassSetCharacter` at `i` (`i` past it): the character in `c`.
fn class_set_character(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    read_char(a, cx.input(), l.i, l.len, l.c, l.t);
    wasm!(a;
        LocalGet(l.t), LocalSet(l.i),
        LocalGet(l.c), I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty),
    );
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalSet(l.c), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        LocalGet(l.c), I32Const(i32::from(b'b')), I32Eq, If(BlockType::Empty),
        I32Const(8), LocalSet(l.c),
        Else,
    );
    in_set(a, l.c, CLASS_SET_RESERVED_PUNCTUATORS);
    wasm!(a; I32Eqz, If(BlockType::Empty));
    char_escape(a, cx);
    wasm!(a; End, End, End);
}

/// `\q{` (`i` past the `{`): each alternative is an [`ITEM_STR`] with its
/// code points, or a plain character item when it has exactly one.
fn string_disjunction(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, alternative) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.nr), LocalSet(l.qh), I32Const(0), LocalSet(l.qn));
    tagged(a, cx, |a| wasm!(a; I32Const(ITEM_STR)));
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (ended, chars) = (a.label() - 1, a.label());
    peek_at(a, cx, 0);
    wasm!(a;
        LocalTee(l.z), I32Const(i32::from(b'|')), I32Eq,
        LocalGet(l.z), I32Const(i32::from(b'}')), I32Eq, I32Or,
        LocalGet(l.z), I32Const(-1), I32Eq, I32Or,
    );
    a.br_if(ended);
    class_set_character(a, cx);
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.c)),
        |a| wasm!(a; LocalGet(l.c)),
    );
    wasm!(a; LocalGet(l.qn), I32Const(1), I32Add, LocalSet(l.qn));
    a.br(chars);
    wasm!(a; End, End, LocalGet(l.qn), I32Const(1), I32Eq, If(BlockType::Empty));
    item_addr(a, cx, l.qh);
    wasm!(a;
        LocalGet(l.c), I64ExtendI32U, LocalGet(l.c), I64ExtendI32U, I64Const(32), I64Shl, I64Or,
        I64Store(super::m64(0)),
        LocalGet(l.qh), I32Const(1), I32Add, LocalSet(l.nr),
        Else,
    );
    item_addr(a, cx, l.qh);
    wasm!(a; LocalGet(l.qn), I32Store(m32(4)), I32Const(1), LocalSet(l.hs), End);
    peek_at(a, cx, 0);
    wasm!(a; LocalSet(l.z), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i), LocalGet(l.z), I32Const(i32::from(b'|')), I32Ne);
    a.br_if(done);
    a.br(alternative);
    wasm!(a; End, End);
}

/// A `ClassSetOperand` or `ClassSetRange` at `i` of level `lv`.
fn class_set_operand(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    wasm!(a; Block(BlockType::Empty));
    let done = a.label();
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'\\')), I32Eq, If(BlockType::Empty));
    peek_at(a, cx, 1);
    wasm!(a; LocalSet(l.c));
    is_class_escape(a, l.c);
    wasm!(a; If(BlockType::Empty), LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i));
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.c), I32Const(ESCAPE), I32Or),
        |a| wasm!(a; I32Const(0)),
    );
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(0x20), I32Or, I32Const(i32::from(b'p')), I32Eq, If(BlockType::Empty),
        LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i),
    );
    property_item(a, cx);
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.lo)),
        |a| wasm!(a; LocalGet(l.sel)),
    );
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(i32::from(b'q')), I32Eq, If(BlockType::Empty),
        LocalGet(l.i), I32Const(3), I32Add, LocalSet(l.i),
    );
    string_disjunction(a, cx);
    a.br(done);
    wasm!(a; End, End);
    class_set_character(a, cx);
    // `a-b` (not `--`).
    wasm!(a; LocalGet(l.c), LocalSet(l.lo));
    peek_at(a, cx, 0);
    wasm!(a; I32Const(i32::from(b'-')), I32Eq);
    peek_at(a, cx, 1);
    wasm!(a;
        I32Const(i32::from(b'-')), I32Ne, I32And, If(BlockType::Empty),
        LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
    );
    class_set_character(a, cx);
    wasm!(a; LocalGet(l.lo), LocalGet(l.c), I32GtU);
    fail_if(a, cx, SyntaxIssue::ClassRangeOutOfOrder);
    wasm!(a; End);
    item(
        a,
        cx,
        |a| wasm!(a; LocalGet(l.lo)),
        |a| wasm!(a; LocalGet(l.c)),
    );
    wasm!(a; End);
}

/// `[` in `v` mode: a `ClassSetExpression` (design §4.1) as the postfix
/// items of the module docs; an [`N_CLASS_STR`] node when an operand may
/// hold strings and the class is not negated, else an [`N_CLASS`].
fn class_set(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    if tables_unreachable(a, cx.helpers) {
        return;
    }
    let l = &cx.l;
    peek_at(a, cx, 0);
    wasm!(a;
        I32Const(i32::from(b'^')), I32Eq, LocalTee(l.cneg), LocalGet(l.i), I32Add, LocalSet(l.i),
        LocalGet(l.nr), LocalSet(l.cfirst),
        I32Const(0), LocalSet(l.hs), I32Const(-1), LocalSet(l.lv), I32Const(0), LocalSet(l.y),
    );
    open_level(a, cx);
    wasm!(a; Block(BlockType::Empty), Loop(BlockType::Empty));
    let (done, again) = (a.label() - 1, a.label());
    wasm!(a; LocalGet(l.i), LocalGet(l.len), I32GeU);
    fail_if(a, cx, SyntaxIssue::UnterminatedClass);
    peek_at(a, cx, 0);
    wasm!(a; LocalSet(l.z));
    let is = |a: &mut Asm<'_>, ch: u8| {
        wasm!(a; LocalGet(l.z), I32Const(i32::from(ch)), I32Eq);
    };
    is(a, b']');
    wasm!(a; If(BlockType::Empty), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i));
    close_level(a, cx);
    wasm!(a; LocalGet(l.lv), I32Const(-1), I32Eq);
    a.br_if(done);
    after_operand(a, cx);
    a.br(again);
    wasm!(a; End);
    is(a, b'[');
    wasm!(a; If(BlockType::Empty));
    peek_at(a, cx, 1);
    wasm!(a;
        I32Const(i32::from(b'^')), I32Eq, LocalTee(l.y), I32Const(1), I32Add, LocalGet(l.i), I32Add,
        LocalSet(l.i),
    );
    open_level(a, cx);
    a.br(again);
    wasm!(a; End);
    for (ch, op) in [(b'&', 1), (b'-', 2)] {
        is(a, ch);
        peek_at(a, cx, 1);
        wasm!(a; I32Const(i32::from(ch)), I32Eq, I32And, If(BlockType::Empty));
        wasm!(a; LocalGet(l.i), I32Const(2), I32Add, LocalSet(l.i), I32Const(op), LocalSet(l.y));
        level_operator(a, cx);
        a.br(again);
        wasm!(a; End);
    }
    class_set_operand(a, cx);
    after_operand(a, cx);
    a.br(again);
    wasm!(a; End, End);
    new_node(a, cx, N_CLASS);
    wasm!(a; LocalGet(l.hs), LocalGet(l.cneg), I32Eqz, I32And, If(BlockType::Empty));
    node_set8(a, cx, l.x, KIND, |a| wasm!(a; I32Const(N_CLASS_STR)));
    wasm!(a; End);
    node_set8(a, cx, l.x, FLAGS, |a| wasm!(a; LocalGet(l.cneg)));
    node_set(a, cx, l.x, B, |a| wasm!(a; LocalGet(l.cfirst)));
    node_set(
        a,
        cx,
        l.x,
        C,
        |a| wasm!(a; LocalGet(l.nr), LocalGet(l.cfirst), I32Sub),
    );
    append(a, cx);
    wasm!(a; I32Const(1), LocalSet(l.qok));
}

/// A `ClassAtom`: `lo` = the character, or `ESCAPE | letter` with `esc`
/// set for a class escape.
fn class_atom(a: &mut Asm<'_>, cx: &Ctx<'_>) {
    let l = &cx.l;
    read_char(a, cx.input(), l.i, l.len, l.c, l.t);
    wasm!(a;
        LocalGet(l.t), LocalSet(l.i), I32Const(0), LocalSet(l.esc),
        LocalGet(l.c), I32Const(i32::from(b'\\')), I32Ne, If(BlockType::Empty),
        LocalGet(l.c), LocalSet(l.lo),
        Else,
        LocalGet(l.i), LocalGet(l.len), I32GeU,
    );
    fail_if(a, cx, SyntaxIssue::TrailingBackslash);
    unit(a, l.src, l.i, l.w);
    wasm!(a;
        LocalSet(l.c), LocalGet(l.i), I32Const(1), I32Add, LocalSet(l.i),
        Block(BlockType::Empty),
    );
    let done = a.label();
    is_class_escape(a, l.c);
    wasm!(a;
        If(BlockType::Empty),
        LocalGet(l.c), I32Const(ESCAPE), I32Or, LocalSet(l.lo), I32Const(1), LocalSet(l.esc),
        I32Const(0), LocalSet(l.sel),
    );
    a.br(done);
    wasm!(a; End);
    is_property_letter(a, cx);
    wasm!(a; If(BlockType::Empty));
    property_item(a, cx);
    wasm!(a; I32Const(1), LocalSet(l.esc));
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(i32::from(b'b')), I32Eq, If(BlockType::Empty),
        I32Const(8), LocalSet(l.lo),
    );
    a.br(done);
    wasm!(a;
        End,
        LocalGet(l.c), I32Const(i32::from(b'-')), I32Eq, LocalGet(l.umode), I32And,
        If(BlockType::Empty),
        LocalGet(l.c), LocalSet(l.lo),
    );
    a.br(done);
    wasm!(a; End);
    char_escape(a, cx);
    wasm!(a; LocalGet(l.c), LocalSet(l.lo), End, End);
}

impl Ctx<'_> {
    /// The pattern string.
    pub(super) fn input(&self) -> Input {
        Input {
            s: self.l.src,
            w: self.l.w,
            umode: self.l.umode,
        }
    }
}
