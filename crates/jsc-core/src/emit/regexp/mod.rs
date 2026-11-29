//! The guest `RegExp` engine (design/regexp.md §3): a pattern parser, a
//! bytecode compiler and a backtracking VM, emitted as runtime helpers in
//! one registry group ([`super::registry::Group::Regexp`]), so the shake
//! drops the whole engine when no kept body references it.
//!
//! - [`validate`]: `__rx_validate`, the guest port of the compile-time
//!   parser (`crate::regexp`): the same verdict, the same `SyntaxIssue`.
//! - [`parse`]: the pattern string → a node buffer (design §3.3).
//! - [`compile`]: `__rx_compile`, `__rx_flags`: the node buffer → a program
//!   block (the §3.3 layout below).
//! - [`vm`]: `__rx_match`, `__rx_canon`, `__rx_class_has` (design §3.4).
//! - [`data`]: the passive data segments (fold and identifiers, properties,
//!   properties of strings, names), their loaders `__rx_load_fold`,
//!   `__rx_load_props`, `__rx_load_strings`, `__rx_load_names` (§3.8), and
//!   `__rx_name`, the property-name lookup both parsers share (§5.8).
//! - the object helpers `__rx_alloc`, `__rx_init`, `__rx_exec`,
//!   `__rx_exec_generic`, `__rx_literal` and `__rx_escape` (§3.2) close the
//!   group; their bodies live with the `RegExp` builtins in
//!   `emit/builtins/regexp.rs`.
//!
//! Nothing here recurses on the wasm stack: the parser keeps its open
//! groups in the node buffer, the compiler walks the nodes with an explicit
//! frame stack, and the VM backtracks through a heap stack.
//!
//! # Program block (`TYPE_RAW`, design §3.3)
//!
//! | offset | field |
//! |---|---|
//! | 8 | `bits`: the flags `i m s u v` ([`FLAG_I`] ..) plus [`BIT_UNICODE_MODE`] and [`BIT_IGNORE_CASE_UNICODE`]: the bits at the pattern start (a modifiers group changes `i m s` with [`OP_MOD`]) |
//! | 12 | `ncap`: capturing groups + 1 |
//! | 16 | `nregs`: loop counter and progress registers |
//! | 20 | `names`: offset of the group-name table, `0` without named groups |
//! | 24, 28 | `code` (offset from the block base), `code_len` (u32 words) |
//! | 32 | `classes`: offset of the class pool: per class `count: u32`, then sorted, merged `(lo, hi)` u32 pairs, canonicalized under `i` |
//! | 36 | `strings`: offset of the string-set pool of the `v`-mode classes with strings (design §5.9), `0` without any |
//! | 40 | the name table, the class pool, the string-set pool, then the code |
//!
//! The name table (design §3.3, §5.4) is `count: u32`, then per distinct name
//! in first-appearance order: `len: u32` (UTF-16 units), `ngroups: u32`, the
//! `ngroups` group numbers ascending (several for a duplicate name), then the
//! name's units as u16, padded to 4 bytes. A class operand is the class's
//! offset from the program base. A string set of the pool (operand: its
//! offset from the pool) is `end: u32` (the pool offset after it), then
//! entries `(n: u32, n code points as u32)` by length, longest first: the
//! strings of two or more code points, then one entry with `n = 1` (no
//! code point stored: the class's single code points), then the empty
//! string when the set holds it; under `i` the code points are
//! canonicalized. The block holds no heap reference: it is a plain
//! collector leaf.
//!
//! # Instructions
//!
//! One opcode word, operands in the following words; positions (`alt`,
//! `to`, `end`, `exit`, `loop`) are word indices into the code. The opcode
//! word's [`OP_BACKWARD`] bit is the `dir` bit (design §3.3): set on `CHAR`,
//! `ANY`, `ANY_ALL`, `CLASS`, `NCLASS`, `CLASS_STR`, `BACKREF`, `STAR` and
//! `STAR_LAZY` inside a lookbehind body, it reads the character ending at the position
//! (under `u` a surrogate pair ending there) and moves left; a backward
//! `BACKREF` compares the capture from its end. The other instructions
//! have no direction.
//!
//! | opcode | operands | meaning |
//! |---|---|---|
//! | [`OP_MATCH`] | — | success |
//! | [`OP_CHAR`] | `c` | one character equal to `c` (canonicalized under the current `i`) |
//! | [`OP_ANY`] / [`OP_ANY_ALL`] | `0` | any character but a line terminator / any character (`s`) |
//! | [`OP_CLASS`] / [`OP_NCLASS`] | `class` | class membership / its negation |
//! | [`OP_CLASS_STR`] | `class`, `set` | a `v`-mode class with strings (design §5.9): each entry of string set `set` in order (the `n = 1` entry is class `class`), a choice entry resuming at the next one |
//! | [`OP_BOL`] / [`OP_EOL`] | — | `^` / `$` (with `m`: also after / before a line terminator) |
//! | [`OP_WORDB`] / [`OP_NWORDB`] | — | `\b` / `\B` |
//! | [`OP_SPLIT`] / [`OP_SPLIT_LAZY`] | `alt` | push a choice for `alt` and continue / push the next instruction and go to `alt` |
//! | [`OP_JMP`] | `to` | |
//! | [`OP_SAVE`] | `slot` | capture slot `slot` = position (trailed) |
//! | [`OP_CLEAR`] | `lo`, `hi` | capture slots `lo..hi` = `-1` (trailed): each quantifier iteration |
//! | [`OP_BACKREF`] | `group` | the text of capture `group` (empty when unset), canonicalized under `i`; a duplicate name's operand is [`BACKREF_LIST`] with the offset of its name-table `ngroups` word: the first participating group of the list |
//! | [`OP_LOOK`] | `negative`, `end` | lookaround mark; the body (backward for a lookbehind) ends in [`OP_LOOK_END`], `end` follows it |
//! | [`OP_LOOK_END`] | — | positive: cut the stack to the mark keeping its undo entries (atomic), back to the mark's position; negative: undo to the mark and fail |
//! | [`OP_REG_SET`] | `reg`, `n` | register = `n` (trailed) |
//! | [`OP_REPEAT`] / [`OP_REPEAT_LAZY`] | `reg`, `min`, `max`, `exit` | a counted loop's head: below `min` iterate, at `max` exit, else push the other choice |
//! | [`OP_POS_SET`] | `reg` | register = position (trailed): an iteration's start |
//! | [`OP_PROGRESS`] | `count`, `start`, `min`, `loop` | the empty check (fail when an iteration past `min` consumed nothing), then count + 1 and back to `loop` |
//! | [`OP_STAR`] / [`OP_STAR_LAZY`] | `min`, `max`, `atom`, `arg` | a quantified single-character atom (`CHAR` / `ANY` / `ANY_ALL` / `CLASS` / `NCLASS`): one backtrack entry for the whole loop |
//! | [`OP_MOD`] | `bits` | the `i` / `m` / `s` bits ([`FLAG_I`] ..) plus [`BIT_IGNORE_CASE_UNICODE`] from here on (trailed): a modifiers group's entry, and its exit with the enclosing bits |
//!
//! Registers live in the capture block after the capture slots, so an
//! operand `reg` is a slot index too. Quantifier bounds saturate at
//! `0xFFFF_FFFF` = ∞.

use wasm_encoder::{BlockType, Encode, Function, Instruction, MemArg, ValType};

use super::builder::{FnBuilder, Sink, TempClass};
use super::registry::Group;
use super::{
    CF_KIND_GLOBAL, EXC_PENDING_GLOBAL, HEAP_BITS, Helpers, IMPORT_FUNC_COUNT, IrNode, LeafSet,
    StrOffsets, emit_node, emit_set_exc_value, emit_str_unit, finish_builder, static_key,
};
use crate::abi;
use crate::ir::ErrorKind;

/// Emit each listed instruction in order.
macro_rules! wasm {
    ($function:expr; $($op:expr),* $(,)?) => {{
        #[allow(unused_imports)]
        use Instruction::*;
        $( $function.instruction(&$op); )*
    }};
}

mod compile;
mod data;
mod parse;
mod validate;
mod vm;

/// The `d` flag bit (design §4.3); the bits are the flag order `dgimsuvy`.
pub(super) const FLAG_D: i32 = 1;
/// The `g` flag bit.
pub(super) const FLAG_G: i32 = 2;
/// The `i` flag bit.
pub(super) const FLAG_I: i32 = 4;
/// The `m` flag bit.
pub(super) const FLAG_M: i32 = 8;
/// The `s` flag bit.
pub(super) const FLAG_S: i32 = 16;
/// The `u` flag bit.
pub(super) const FLAG_U: i32 = 32;
/// The `v` flag bit.
pub(super) const FLAG_V: i32 = 64;
/// The `y` flag bit.
pub(super) const FLAG_Y: i32 = 128;
/// Program `bits`: `u` or `v` (code points, simple case folding).
pub(super) const BIT_UNICODE_MODE: i32 = 1 << 8;
/// Program `bits`: `i` with `u` or `v` (`\w` / `\b` add U+017F and U+212A).
pub(super) const BIT_IGNORE_CASE_UNICODE: i32 = 1 << 9;
/// The flag bits a program keeps; `d g y` are read by `RegExpBuiltinExec`.
const PROGRAM_FLAGS: i32 = FLAG_I | FLAG_M | FLAG_S | FLAG_U | FLAG_V;

/// Program block field offsets (design §3.3).
pub(super) const PROG_BITS: u32 = 8;
/// See [`PROG_BITS`].
pub(super) const PROG_NCAP: u32 = 12;
/// See [`PROG_BITS`].
pub(super) const PROG_NREGS: u32 = 16;
/// See [`PROG_BITS`].
pub(super) const PROG_NAMES: u32 = 20;
/// See [`PROG_BITS`].
pub(super) const PROG_CODE: u32 = 24;
/// See [`PROG_BITS`].
pub(super) const PROG_CODE_LEN: u32 = 28;
/// See [`PROG_BITS`].
pub(super) const PROG_CLASSES: u32 = 32;
/// See [`PROG_BITS`].
pub(super) const PROG_STRINGS: u32 = 36;
/// See [`PROG_BITS`]: the first byte of table data.
pub(super) const PROG_DATA: u32 = 40;

pub(super) const OP_MATCH: i32 = 0;
pub(super) const OP_CHAR: i32 = 1;
pub(super) const OP_ANY: i32 = 2;
pub(super) const OP_ANY_ALL: i32 = 3;
pub(super) const OP_CLASS: i32 = 4;
pub(super) const OP_NCLASS: i32 = 5;
pub(super) const OP_BOL: i32 = 6;
pub(super) const OP_EOL: i32 = 7;
pub(super) const OP_WORDB: i32 = 8;
pub(super) const OP_NWORDB: i32 = 9;
pub(super) const OP_SPLIT: i32 = 10;
pub(super) const OP_SPLIT_LAZY: i32 = 11;
pub(super) const OP_JMP: i32 = 12;
pub(super) const OP_SAVE: i32 = 13;
pub(super) const OP_CLEAR: i32 = 14;
pub(super) const OP_BACKREF: i32 = 15;
pub(super) const OP_LOOK: i32 = 16;
pub(super) const OP_LOOK_END: i32 = 17;
pub(super) const OP_REG_SET: i32 = 18;
pub(super) const OP_REPEAT: i32 = 19;
pub(super) const OP_REPEAT_LAZY: i32 = 20;
pub(super) const OP_POS_SET: i32 = 21;
pub(super) const OP_PROGRESS: i32 = 22;
pub(super) const OP_STAR: i32 = 23;
pub(super) const OP_STAR_LAZY: i32 = 24;
pub(super) const OP_MOD: i32 = 25;
pub(super) const OP_CLASS_STR: i32 = 26;
/// The number of opcodes.
const OP_COUNT: u32 = 27;
/// The `dir` bit of an opcode word: the instruction reads backward.
pub(super) const OP_BACKWARD: i32 = 0x100;
/// The opcode bits of an opcode word.
const OP_MASK: i32 = 0xFF;
/// The marker bit of a [`OP_BACKREF`] operand naming a duplicate name's
/// group list (the rest is the offset of its `ngroups` word in the program).
pub(super) const BACKREF_LIST: i32 = i32::MIN;

/// The backtrack-stack limit in entries (design §3.4, Q3): past it a match
/// throws `RangeError: Maximum call stack size exceeded`.
pub(super) const REGEXP_STACK_LIMIT: i32 = 4 << 20;
/// The first backtrack-stack capacity in entries.
const REGEXP_STACK_INITIAL: i32 = 256;
/// Bytes of a backtrack-stack entry `(kind << 28 | pc, pos, aux)`.
const ENTRY_SIZE: i32 = 12;

/// `SyntaxError: Invalid regular expression: /<source>/<flags>: <message>`
/// (`SyntaxIssue::render`, `crate::regexp::syntax`).
pub(super) const SYNTAX_PREFIX: &str = "Invalid regular expression: /";
/// See [`SYNTAX_PREFIX`].
const SLASH: &str = "/";
/// See [`SYNTAX_PREFIX`].
const COLON: &str = ": ";
/// `SyntaxError: Invalid flags supplied to RegExp constructor '<flags>'`
/// (design §4.3).
pub(super) const FLAGS_PREFIX: &str = "Invalid flags supplied to RegExp constructor '";
/// See [`FLAGS_PREFIX`].
pub(super) const FLAGS_SUFFIX: &str = "'";
/// The `.stack` prefix of a `SyntaxError`.
const SYNTAX_STACK: &str = "SyntaxError: ";

/// Every static string the engine looks up, interned only in a program that
/// can create a `RegExp` (`Helpers::regexp`, design/regexp.md §3.8).
pub(super) fn strings() -> impl Iterator<Item = &'static str> {
    [
        SYNTAX_PREFIX,
        SLASH,
        COLON,
        FLAGS_PREFIX,
        FLAGS_SUFFIX,
        SYNTAX_STACK,
    ]
    .into_iter()
    .chain(validate::strings())
}

/// The wasm signatures of the engine's helpers, in [`emit_helpers`] order.
pub(super) const TYPES: [(&[ValType], &[ValType]); 17] = {
    use ValType::{I32, I64};
    [
        (&[I32, I32], &[I32]),           // __rx_compile(src, flags) -> prog | 0
        (&[I32], &[I32]),                // __rx_flags(flags) -> bits | -1
        (&[I32, I32, I32, I32], &[I32]), // __rx_match(prog, s, at, caps) -> 1 | 0
        (&[I32, I32], &[I32]),           // __rx_canon(cp, mode) -> cp
        (&[I32, I32, I32], &[I32]),      // __rx_class_has(prog, class, cp) -> bool
        (&[], &[I32]),                   // __rx_load_fold() -> base | 0
        (&[I32, I32], &[I32]),           // __rx_validate(src, bits) -> 0 | key | 1
        (&[I64], &[I64]),                // __rx_alloc(proto) -> RegExp
        (&[I64, I64, I64], &[I64]),      // __rx_init(r, pattern, flags) -> r
        (&[I64, I64], &[I64]),           // __rx_exec(r, s) -> array | null
        (&[I64, I64], &[I64]),           // __rx_exec_generic(r, s) -> object | null
        (&[I32, I32, I32], &[I64]),      // __rx_literal(cell, src, flags) -> RegExp
        (&[I32], &[I32]),                // __rx_escape(src) -> string
        (&[], &[I32]),                   // __rx_load_props() -> base | 0
        (&[], &[I32]),                   // __rx_load_strings() -> base | 0
        (&[], &[I32]),                   // __rx_load_names() -> base | 0
        (&[I32, I32, I32, I32], &[I32]), // __rx_name(src, start, end, space) -> id | -1
    ]
};

impl Helpers<'_> {
    /// `__rx_compile(src, flags) -> prog | 0` (design §3.2): parse,
    /// validate and compile the pattern string `src` under the flags string
    /// `flags`; `0` leaves the `SyntaxError` (or the out-of-memory
    /// `RangeError`) pending.
    pub(super) fn rx_compile(self) -> u32 {
        self.group(Group::Regexp)
    }
    /// `__rx_flags(flags) -> bits | -1` (design §4.3): the flag bits of the
    /// flags string, `-1` when invalid. Throws nothing.
    pub(super) fn rx_flags(self) -> u32 {
        self.rx_compile() + 1
    }
    /// `__rx_match(prog, s, at, caps) -> 1 | 0` (design §3.4): run program
    /// `prog` on string `s` from unit index `at`. `caps` is a `TYPE_RAW`
    /// block of at least `2 · ncap + nregs` i32 slots (program fields 12
    /// and 16); on `1` slots `0 .. 2 · ncap` hold the capture `(start, end)`
    /// unit indices, `-1` when unset. `0` is a failure, or an exception
    /// (backtrack-stack `RangeError`, out of memory) left pending.
    pub(super) fn rx_match(self) -> u32 {
        self.rx_compile() + 2
    }
    /// `__rx_canon(cp, mode) -> cp` (design §5.6): `Canonicalize`; `mode`
    /// `1` is simple case folding (`u` / `v`, requires `__rx_load_fold`),
    /// `0` the non-unicode `toUppercase` rule. A non-allocating leaf.
    pub(super) fn rx_canon(self) -> u32 {
        self.rx_compile() + 3
    }
    /// `__rx_class_has(prog, class, cp) -> bool`: binary search of a class's
    /// ranges. A non-allocating leaf.
    pub(super) fn rx_class_has(self) -> u32 {
        self.rx_compile() + 4
    }
    /// `__rx_load_fold() -> base | 0` (design §3.8): the `FOLD` table block,
    /// loaded from its passive segment on first use; `0` leaves the
    /// out-of-memory `RangeError` pending.
    pub(super) fn rx_load_fold(self) -> u32 {
        self.rx_compile() + 5
    }
    /// `__rx_validate(src, bits) -> 0 | key | 1`: the guest port of the
    /// compile-time parser (`emit/regexp/validate.rs`), called by
    /// `__rx_compile` before it builds anything.
    fn rx_validate(self) -> u32 {
        self.rx_compile() + 6
    }
    /// `__rx_alloc(proto) -> RegExp` (`RegExpAlloc`, design/regexp.md §3.2):
    /// a fresh `CLASS_REGEXP` object over `proto` whose own `lastIndex`
    /// (writable, non-enumerable, non-configurable) is `0`, program `0`;
    /// `emit/builtins/regexp.rs`.
    pub(super) fn rx_alloc(self) -> u32 {
        self.rx_compile() + 7
    }
    /// `__rx_init(r, pattern, flags) -> r` (`RegExpInitialize`): `ToString`
    /// of each (`undefined` is `""`), then `__rx_compile`; a throw leaves
    /// the error pending (and `undefined`).
    pub(super) fn rx_init(self) -> u32 {
        self.rx_compile() + 8
    }
    /// `__rx_exec(r, s) -> array | null` (`RegExpBuiltinExec`, design §5.2)
    /// of the `RegExp` `r` on the string jsval `s`.
    pub(super) fn rx_exec(self) -> u32 {
        self.rx_compile() + 9
    }
    /// `__rx_exec_generic(r, s) -> object | null` (`RegExpExec`, design
    /// §6.3): a callable `exec` of the object `r` is called, else
    /// `RegExpBuiltinExec`.
    pub(super) fn rx_exec_generic(self) -> u32 {
        self.rx_compile() + 10
    }
    /// `__rx_literal(cell, src, flags) -> RegExp` (design §3.5): a fresh
    /// `RegExp` over the program the module cell `cell` caches (compiled
    /// on the first evaluation) and the static strings `src` / `flags`.
    pub(super) fn rx_literal(self) -> u32 {
        self.rx_compile() + 11
    }
    /// `__rx_escape(src) -> string` (`EscapeRegExpPattern`, design §6.4):
    /// the `source` text of the pattern string `src`.
    pub(super) fn rx_escape(self) -> u32 {
        self.rx_compile() + 12
    }
    /// `__rx_load_props() -> base | 0` (design §3.8, §5.8): the property
    /// tables block (`GC`, `SC`, `SCX`, `BINARY`; layout in [`data`]),
    /// loaded from its passive segment on first use; `0` leaves the
    /// out-of-memory `RangeError` pending.
    pub(super) fn rx_load_props(self) -> u32 {
        self.rx_compile() + 13
    }
    /// `__rx_load_strings() -> base | 0`: the `EMOJI_STRINGS` block, as
    /// [`Self::rx_load_props`].
    pub(super) fn rx_load_strings(self) -> u32 {
        self.rx_compile() + 14
    }
    /// `__rx_load_names() -> base | 0`: the `NAMES` block, as
    /// [`Self::rx_load_props`].
    pub(super) fn rx_load_names(self) -> u32 {
        self.rx_compile() + 15
    }
    /// `__rx_name(src, start, end, space) -> id | -1` (design §5.8): the id
    /// of the name spelled by units `start .. end` of the pattern string
    /// `src` in `NAMES` namespace `space` (layout in [`data`]); the caller
    /// has loaded `NAMES` (`__rx_load_names`). A non-allocating leaf.
    pub(super) fn rx_name(self) -> u32 {
        self.rx_compile() + 16
    }
}

/// Every helper body, in [`TYPES`] order.
pub(super) fn emit_helpers(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Vec<Function> {
    vec![
        compile::emit_compile(strings, helpers, leaves),
        compile::emit_flags(leaves),
        vm::emit_match(helpers, leaves),
        vm::emit_canon(helpers, leaves),
        vm::emit_class_has(leaves),
        data::emit_load(helpers, leaves, data::Segment::Fold),
        validate::emit_validate(strings, helpers, leaves),
        super::builtins::emit_rx_alloc(strings, helpers, leaves),
        super::builtins::emit_rx_init(strings, helpers, leaves),
        super::builtins::emit_rx_exec(strings, helpers, leaves),
        super::builtins::emit_rx_exec_generic(strings, helpers, leaves),
        super::builtins::emit_rx_literal(helpers, leaves),
        super::builtins::emit_rx_escape(strings, helpers, leaves),
        data::emit_load(helpers, leaves, data::Segment::Props),
        data::emit_load(helpers, leaves, data::Segment::Strings),
        data::emit_load(helpers, leaves, data::Segment::Names),
        data::emit_name(leaves),
    ]
}

/// The engine's helpers with their declared callees: the leaves, and
/// `__rx_match` and the table loaders, whose only allocation is `__alloc`
/// (so none recurses).
pub(super) fn helper_graph(helpers: Helpers<'_>) -> Vec<(u32, Vec<u32>)> {
    vec![
        (
            helpers.rx_match(),
            vec![
                helpers.rx_canon(),
                helpers.rx_class_has(),
                helpers.stack_overflow(),
                helpers.alloc,
            ],
        ),
        (helpers.rx_load_fold(), vec![helpers.alloc]),
        (helpers.rx_load_props(), vec![helpers.alloc]),
        (helpers.rx_load_strings(), vec![helpers.alloc]),
        (helpers.rx_load_names(), vec![helpers.alloc]),
        (helpers.rx_flags(), vec![]),
        (helpers.rx_name(), vec![]),
        (
            helpers.rx_canon(),
            vec![unicode_find(helpers), case_simple(helpers)],
        ),
        (helpers.rx_class_has(), vec![]),
    ]
}

/// `__unicode_find(base, count, record, cp)`, the first Unicode helper
/// (`emit/unicode.rs`).
fn unicode_find(helpers: Helpers<'_>) -> u32 {
    helpers.group(Group::Unicode)
}

/// `__unicode_in(base, count, cp)`, the second Unicode helper
/// (`emit/unicode.rs`).
fn unicode_in(helpers: Helpers<'_>) -> u32 {
    helpers.group(Group::Unicode) + 1
}

/// `__case_simple(cp, upper)`, the third Unicode helper (`emit/unicode.rs`).
fn case_simple(helpers: Helpers<'_>) -> u32 {
    helpers.group(Group::Unicode) + 2
}

/// Emit `unreachable` in place of a property or `v`-mode path of the guest
/// parsers or compiler when the program's patterns cannot need it
/// ([`Helpers::regexp_tables`] false: every compiled pattern is a literal's
/// without `\p` / `\P` or `v`, DESIGN.md §6.4); `true` when emitted. The
/// table loaders lose their only callers, so the shake drops them and the
/// segments they load ([`passive_segments`]).
fn tables_unreachable(a: &mut Asm<'_>, helpers: Helpers<'_>) -> bool {
    if helpers.regexp_tables() {
        return false;
    }
    a.instruction(&Instruction::Unreachable);
    true
}

/// The passive data segments, in data-section order (indices `0..`): their
/// bytes, or none when the shake dropped their loader from `bodies`
/// (design §3.8).
pub(super) fn passive_segments(bodies: &[Function], helpers: Helpers<'_>) -> [Vec<u8>; 4] {
    data::Segment::ALL.map(|segment| {
        let kept = kept(bodies, segment.loader(helpers));
        if kept { segment.bytes() } else { Vec::new() }
    })
}

/// Whether the shake kept helper `index` among `bodies` (`main`, the user
/// functions, then the helpers in function-index order).
fn kept(bodies: &[Function], index: u32) -> bool {
    let mut stub = Function::new([]);
    stub.instruction(&Instruction::Unreachable);
    stub.instruction(&Instruction::End);
    let encoded = |body: &Function| {
        let mut bytes = Vec::new();
        body.encode(&mut bytes);
        bytes
    };
    index
        .checked_sub(IMPORT_FUNC_COUNT)
        .and_then(|slot| bodies.get(slot as usize))
        .is_some_and(|body| encoded(body) != encoded(&stub))
}

/// A function builder that tracks the block depth, so a branch names its
/// target block by the label [`Asm::label`] returned when it was opened.
pub(super) struct Asm<'a> {
    pub(super) f: FnBuilder<'a>,
    depth: u32,
}

impl<'a> Asm<'a> {
    fn new(f: FnBuilder<'a>) -> Self {
        Self { f, depth: 0 }
    }

    /// The label of the innermost open block, loop or `if`.
    fn label(&self) -> u32 {
        self.depth
    }

    /// `br` to the block of `label`.
    fn br(&mut self, label: u32) {
        let depth = self.depth - label;
        self.f.instruction(&Instruction::Br(depth));
    }

    /// `br_if` to the block of `label`.
    fn br_if(&mut self, label: u32) {
        let depth = self.depth - label;
        self.f.instruction(&Instruction::BrIf(depth));
    }

    /// `br_table` over `targets` (labels), `default` otherwise.
    fn br_table(&mut self, targets: &[u32], default: u32) {
        let depths: Vec<u32> = targets.iter().map(|label| self.depth - label).collect();
        let default = self.depth - default;
        self.f
            .instruction(&Instruction::BrTable(depths.into(), default));
    }

    /// Append one instruction (the [`Sink`] one, callable without the trait
    /// in scope).
    fn instruction(&mut self, instruction: &Instruction<'_>) -> &mut Self {
        Sink::instruction(self, instruction)
    }

    fn finish(self) -> Function {
        finish_builder(self.f)
    }
}

impl Sink for Asm<'_> {
    fn instruction(&mut self, instruction: &Instruction<'_>) -> &mut Self {
        match instruction {
            Instruction::Block(_) | Instruction::Loop(_) | Instruction::If(_) => self.depth += 1,
            Instruction::End => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        self.f.instruction(instruction);
        self
    }
    fn root_node(&mut self, value: &IrNode) {
        self.f.root_node(value);
    }
    fn root_temp(&mut self, class: TempClass) {
        self.f.root_temp(class);
    }
    fn temp_mark(&self) -> u32 {
        self.f.temp_mark()
    }
    fn release_temps(&mut self, mark: u32) {
        self.f.release_temps(mark);
    }
    fn note_def(&mut self, local: u32, value: &IrNode) {
        self.f.note_def(local, value);
    }
}

/// A 4-byte access at `offset`.
fn m32(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 2,
        memory_index: 0,
    }
}

/// A 2-byte access at `offset`.
fn m16(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 1,
        memory_index: 0,
    }
}

/// A byte access at `offset`.
fn m8(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 0,
        memory_index: 0,
    }
}

/// An 8-byte access at `offset`.
fn m64(offset: u32) -> MemArg {
    MemArg {
        offset: u64::from(offset),
        align: 3,
        memory_index: 0,
    }
}

/// The data offset of a `TYPE_RAW` block.
const RAW_DATA: i32 = 8;

/// `memory.copy` within memory 0: `(dst, src, n)`.
const COPY: Instruction<'static> = Instruction::MemoryCopy {
    src_mem: 0,
    dst_mem: 0,
};

/// `local = __alloc(8 + size)` as a `TYPE_RAW` block of `size` data bytes
/// (pushed by `size`); a failed allocation (out of memory, pending) runs
/// `br oom`.
fn alloc_raw(
    a: &mut Asm<'_>,
    helpers: Helpers<'_>,
    local: u32,
    size: impl Fn(&mut Asm<'_>),
    oom: u32,
) {
    size(a);
    wasm!(a; I32Const(RAW_DATA), I32Add, Call(helpers.alloc), LocalTee(local), I32Eqz);
    a.br_if(oom);
    wasm!(a; LocalGet(local), I32Const(i32::from(abi::TYPE_RAW)), I32Store8(m8(0)), LocalGet(local));
    size(a);
    wasm!(a; I32Store(m32(abi::HEADER_SIZE)));
}

/// Push unit `i` (i32 local) of the string block `s` at width `w`.
fn unit(a: &mut Asm<'_>, s: u32, i: u32, w: u32) {
    emit_str_unit(a, s, i, w);
}

/// The string a helper reads: its block `s`, width `w` (`0` one-byte, `1`
/// two-byte) and whether surrogate pairs are one character (`umode`), all
/// i32 locals.
#[derive(Clone, Copy)]
struct Input {
    s: u32,
    w: u32,
    umode: u32,
}

/// Read the character at unit `at` of `input` below unit `bound` (`at <
/// bound` holds): `ch` = its unit, or under `umode` the code point of a
/// surrogate pair starting there; `next` = the unit after it.
fn read_char(a: &mut Asm<'_>, input: Input, at: u32, bound: u32, ch: u32, next: u32) {
    let Input { s, w, umode } = input;
    unit(a, s, at, w);
    wasm!(a;
        LocalSet(ch),
        LocalGet(at), I32Const(1), I32Add, LocalSet(next),
        LocalGet(umode), LocalGet(w), I32And,
        LocalGet(ch), I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq, I32And,
        LocalGet(next), LocalGet(bound), I32LtU, I32And,
        If(BlockType::Empty),
    );
    unit(a, s, next, w);
    wasm!(a;
        LocalTee(next), I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq,
        If(BlockType::Empty),
        LocalGet(ch), I32Const(0xD800), I32Sub, I32Const(10), I32Shl,
        LocalGet(next), I32Const(0xDC00), I32Sub, I32Add, I32Const(0x1_0000), I32Add, LocalSet(ch),
        LocalGet(at), I32Const(2), I32Add, LocalSet(next),
        Else,
        LocalGet(at), I32Const(1), I32Add, LocalSet(next),
        End,
        End,
    );
}

/// Read the character ending at unit `at` of `input` above unit `bound`
/// (`at > bound` holds): `ch` = unit `at - 1`, or under `umode` the code
/// point of a surrogate pair ending there and starting at or after
/// `bound`; `next` = the unit it starts at.
fn read_char_back(
    a: &mut Asm<'_>,
    input: Input,
    at: u32,
    bound: impl Fn(&mut Asm<'_>),
    ch: u32,
    next: u32,
) {
    let Input { s, w, umode } = input;
    wasm!(a; LocalGet(at), I32Const(1), I32Sub, LocalSet(next));
    unit(a, s, next, w);
    wasm!(a;
        LocalSet(ch),
        LocalGet(umode), LocalGet(w), I32And,
        LocalGet(ch), I32Const(0xFC00), I32And, I32Const(0xDC00), I32Eq, I32And,
        LocalGet(next),
    );
    bound(a);
    wasm!(a;
        I32GtU, I32And,
        If(BlockType::Empty),
        LocalGet(next), I32Const(1), I32Sub, LocalSet(next),
    );
    unit(a, s, next, w);
    wasm!(a;
        LocalTee(next), I32Const(0xFC00), I32And, I32Const(0xD800), I32Eq,
        If(BlockType::Empty),
        LocalGet(next), I32Const(0xD800), I32Sub, I32Const(10), I32Shl,
        LocalGet(ch), I32Const(0xDC00), I32Sub, I32Add, I32Const(0x1_0000), I32Add, LocalSet(ch),
        LocalGet(at), I32Const(2), I32Sub, LocalSet(next),
        Else,
        LocalGet(at), I32Const(1), I32Sub, LocalSet(next),
        End,
        End,
    );
}

/// Push `1` when the code point in i32 local `ch` is a line terminator.
fn is_line_terminator(a: &mut Asm<'_>, ch: u32) {
    wasm!(a;
        LocalGet(ch), I32Const(0x0A), I32Eq,
        LocalGet(ch), I32Const(0x0D), I32Eq, I32Or,
        LocalGet(ch), I32Const(1), I32Or, I32Const(0x2029), I32Eq, I32Or,
    );
}

/// The locals an error is raised through: the message string (an i32 base)
/// in `text`, the jsval locals `msg` and `stack`, and the first of the 24
/// expression-scratch locals.
#[derive(Clone, Copy)]
struct ErrorLocals {
    text: u32,
    msg: u32,
    stack: u32,
    scratch: u32,
}

/// Leave the `SyntaxError` pending whose message is in `locals.text`.
fn raise(a: &mut Asm<'_>, locals: ErrorLocals, strings: &StrOffsets, helpers: Helpers<'_>) {
    let ErrorLocals {
        text,
        msg,
        stack,
        scratch,
    } = locals;
    wasm!(a;
        LocalGet(text), I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(msg),
        I32Const(static_key(strings, SYNTAX_STACK)), LocalGet(text), Call(helpers.concat),
        I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(stack),
    );
    let error = IrNode::error_object(
        ErrorKind::SyntaxError,
        Some(IrNode::Local(msg)),
        IrNode::Local(stack),
    );
    emit_node(&error, a, scratch, strings, helpers);
    emit_set_exc_value(a, helpers);
    wasm!(a;
        I32Const(1), GlobalSet(EXC_PENDING_GLOBAL),
        I32Const(0), GlobalSet(CF_KIND_GLOBAL),
    );
}
