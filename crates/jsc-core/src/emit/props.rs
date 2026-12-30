//! Own-property tables, key interning, and the generic property algorithms
//! (DESIGN.md §5.3, §6.3).
//!
//! Every object-family block (arrays included: their named and sparse-index
//! properties) carries a `props` slot pointing at a [`TYPE_PROPS`] table of
//! `(key, attrs, value)` entries and a `proto` slot; keys are interned string
//! blocks compared by pointer. The helpers here are the only code that reads
//! or writes those tables:
//!
//! - interning: `__str_hash`, `__intern_slot`, `__intern_find`, `__intern`,
//!   plus the `ToPropertyKey` conversion `__to_key` and the array-index helpers
//!   `__index_string` / `__index_value`;
//! - the table primitives `__prop_find` (own lookup, materializing a lazy
//!   function first) and `__define` (`CreateDataProperty` / accessor install,
//!   growing the table), and `__fn_materialize`;
//! - the algorithms `__get`, `__set`, `__has`, `__delete`, `__own_keys`,
//!   `__for_in_keys`, and `__copy_data`.
//!
//! The compile-time half — the initial intern table holding every static
//! string — is built by [`intern_table`] and laid into the data segment.

// Wasm locals are named by their role in the emitted helper (o = object, e = entry, ...).
#![allow(clippy::many_single_char_names)]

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

mod descriptor;
mod namespace;
mod proxy;
pub(super) use descriptor::*;
pub(super) use namespace::*;
pub(super) use proxy::*;

/// Kind byte of an own-property table (see [`abi::TYPE_PROPS`]).
const TYPE_PROPS: i32 = abi::TYPE_PROPS as i32;
/// Object-family `props` slot offset (see [`abi::OBJ_PROPS_OFFSET`]).
const OBJ_PROPS: u64 = abi::OBJ_PROPS_OFFSET as u64;
/// Header `flags` byte offset (see [`abi::HEADER_FLAGS_OFFSET`]).
const FLAGS: u64 = abi::HEADER_FLAGS_OFFSET as u64;
/// Table field offsets (see [`abi::TYPE_PROPS`]).
const P_TFLAGS: u64 = abi::PROPS_TFLAGS_OFFSET as u64;
const P_COUNT: u64 = abi::PROPS_COUNT_OFFSET as u64;
const P_CAP: u64 = abi::PROPS_CAP_OFFSET as u64;
const P_LIVE: u64 = abi::PROPS_LIVE_OFFSET as u64;
const P_HEADER: i32 = abi::PROPS_HEADER_SIZE.cast_signed();
const ENTRY: i32 = abi::PROP_ENTRY_SIZE.cast_signed();
const E_KEY: u64 = abi::PROP_KEY_OFFSET as u64;
const E_ATTRS: u64 = abi::PROP_ATTRS_OFFSET as u64;
const E_VALUE: u64 = abi::PROP_VALUE_OFFSET as u64;
/// Property attribute bits (see [`abi::ATTR_WRITABLE`] ..).
const ATTR_WRITABLE: i32 = abi::ATTR_WRITABLE.cast_signed();
const ATTR_ENUMERABLE: i32 = abi::ATTR_ENUMERABLE.cast_signed();
const ATTR_CONFIGURABLE: i32 = abi::ATTR_CONFIGURABLE.cast_signed();
const ATTR_ACCESSOR: i32 = abi::ATTR_ACCESSOR.cast_signed();
const ATTRS_DEFAULT: i32 = abi::ATTRS_DEFAULT.cast_signed();
/// Table `tflags` bits.
const HAS_INDEX_KEYS: i32 = abi::PROPS_HAS_INDEX_KEYS as i32;
const HAS_NON_ENUM: i32 = abi::PROPS_HAS_NON_ENUM as i32;
const WATCHED: i32 = abi::PROPS_WATCHED as i32;
const HAS_SYMBOL_KEYS: i32 = abi::PROPS_HAS_SYMBOL_KEYS as i32;
const P_WATCH_BIT: u64 = abi::PROPS_WATCH_BIT_OFFSET as u64;
/// String `flags` bits.
const STR_INTERNED: i32 = abi::STR_FLAG_INTERNED as i32;
const STR_ARRAY_INDEX: i32 = abi::STR_FLAG_ARRAY_INDEX as i32;
const STR_TWO_BYTE: i32 = abi::STR_FLAG_TWO_BYTE as i32;
/// Object-family `flags` bit: not extensible.
const NOT_EXTENSIBLE: i32 = abi::OBJ_FLAG_NOT_EXTENSIBLE as i32;
/// Function `flags` bits (see [`abi::FUNC_FLAG_LAZY`] ..).
const FUNC_LAZY: i32 = abi::FUNC_FLAG_LAZY as i32;
const FUNC_CONSTRUCTOR: i32 = abi::FUNC_FLAG_CONSTRUCTOR as i32;
const FUNC_CLASS_CTOR: i32 = abi::FUNC_FLAG_CLASS_CTOR as i32;
const FUNC_GENERATOR: i32 = abi::FUNC_FLAG_GENERATOR as i32;
const FUNC_ASYNC: i32 = abi::FUNC_FLAG_ASYNC as i32;
/// The header word (as a little-endian u32) of a lazy function, under
/// [`LAZY_FN_MASK`]: kind byte `TYPE_FUNCTION`, `flags` bit `LAZY`.
const LAZY_FN_WORD: i32 = TYPE_FUNCTION | FUNC_LAZY << 16;
const LAZY_FN_MASK: i32 = 0xFF | FUNC_LAZY << 16;

/// The 32-bit FNV-1a offset basis and prime the intern table hashes with.
const FNV_OFFSET: u32 = 0x811C_9DC5;
const FNV_PRIME: u32 = 0x0100_0193;

/// The dense bound of an array store (DESIGN.md §5.4): an element store at
/// `i >= len + DENSE_GAP`, or a `length` growth past it, makes the array
/// `SPARSE` instead of allocating the gap (contiguous stores from the store's
/// end grow it back, `emit_sparse_regrow`). The bound is a gap, not a multiple
/// of the capacity, so each store can add at most this many hole slots and
/// stores that keep doubling the index stay small.
const DENSE_GAP: i32 = 1024;

/// `__own_keys` mode: the enumerable string keys.
pub(super) const OWN_KEYS: i32 = 0;
/// `__own_keys` mode: the values of the enumerable string keys.
pub(super) const OWN_VALUES: i32 = 1;
/// `__own_keys` mode: `[key, value]` pairs of the enumerable string keys.
pub(super) const OWN_ENTRIES: i32 = 2;
/// `__own_keys` mode: every string key, enumerable or not.
pub(super) const OWN_ALL: i32 = 3;
/// `__own_keys` mode: every symbol key, enumerable or not, in creation order.
pub(super) const OWN_SYMBOLS: i32 = 4;
/// `__own_keys` mode: every key, enumerable or not — the string keys in
/// [`OWN_ALL`] order, then the symbol keys in creation order
/// (`OrdinaryOwnPropertyKeys`).
pub(super) const OWN_ALL_KEYS: i32 = 5;

fn m8(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 0,
        memory_index: 0,
    }
}

fn m16(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 1,
        memory_index: 0,
    }
}

fn m32(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 2,
        memory_index: 0,
    }
}

fn m64(offset: u64) -> MemArg {
    MemArg {
        offset,
        align: 3,
        memory_index: 0,
    }
}

/// The 32-bit FNV-1a hash of a string's code units, one round per unit
/// (the compile-time twin of `__str_hash`). For ASCII it equals the byte hash.
pub(super) fn fnv1a(units: impl IntoIterator<Item = u16>) -> u32 {
    units.into_iter().fold(FNV_OFFSET, |h, unit| {
        (h ^ u32::from(unit)).wrapping_mul(FNV_PRIME)
    })
}

/// Whether the code units `units` spell a canonical array index: `"0"`, or a
/// nonzero digit followed by digits, with value `< 2^32 - 1` (the
/// compile-time twin of `__index_value`).
pub(super) fn is_array_index(units: &[u16]) -> bool {
    let mut value = 0u64;
    let mut len = 0;
    for &unit in units {
        let Some(digit) = char::from_u32(u32::from(unit)).and_then(|c| c.to_digit(10)) else {
            return false;
        };
        if (len == 1 && value == 0) || len == 10 {
            return false;
        }
        value = value * 10 + u64::from(digit);
        len += 1;
    }
    len > 0 && value < u64::from(u32::MAX)
}

/// The compile-time intern table: a power-of-two array of u32 slots at
/// `base`, each `0` or the offset of an interned static string, filled by
/// open addressing on [`fnv1a`] with linear probing (load ≤ 1/2).
pub(super) struct InternTable {
    /// Byte offset of slot 0 in linear memory.
    pub(super) base: i32,
    /// The slot count (a power of two).
    pub(super) cap: i32,
    /// The occupied slot count.
    pub(super) count: i32,
    /// The slot contents, in slot order.
    pub(super) slots: Vec<u32>,
}

/// Build the initial intern table holding every static string in `offsets`,
/// placed at the 8-aligned `base`.
pub(super) fn intern_table(offsets: &StrOffsets, base: i32) -> InternTable {
    let cap = (offsets.len() * 2).max(8).next_power_of_two();
    let mut slots = vec![0u32; cap];
    let mut entries: Vec<(&JsStr, i32)> = offsets.iter().collect();
    entries.sort_by_key(|(_, offset)| *offset);
    for (text, offset) in entries {
        let mut i = fnv1a(text.as_units().iter().copied()) as usize & (cap - 1);
        while slots[i] != 0 {
            i = (i + 1) & (cap - 1);
        }
        slots[i] = offset.cast_unsigned();
    }
    InternTable {
        base,
        cap: i32::try_from(cap).unwrap_or(i32::MAX),
        count: i32::try_from(offsets.len()).unwrap_or(i32::MAX),
        slots,
    }
}

/// The interned key constant a literal-key site passes: the static string's
/// data-segment offset (every static string is interned at compile time).
pub(super) fn static_key(strings: &StrOffsets, key: &str) -> i32 {
    strings.get(key).copied().unwrap_or(HEAP_BASE)
}

/// [`static_key`] of a literal ([`IrNode::Str`] / [`PropKey`]) key.
pub(super) fn static_str_key(strings: &StrOffsets, key: &JsStr) -> i32 {
    strings.get_str(key).copied().unwrap_or(HEAP_BASE)
}

/// Push the interned `u32` key of the property key `index` whose jsval is
/// stashed in `local`: a static string key is a constant; any other key is
/// converted by `__to_key` (`insert` = intern on a miss, else `0`).
pub(super) fn emit_prop_key(
    function: &mut impl Sink,
    index: &IrNode,
    local: u32,
    insert: bool,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    if let IrNode::Str(key) = index {
        wasm!(function; I32Const(static_str_key(strings, key)));
    } else {
        shake::note_key(index);
        wasm!(function; LocalGet(local), I32Const(i32::from(insert)), Call(helpers.to_key));
    }
}

/// Evaluate the property key `key` and push its interned `u32` lookup key: a
/// static string key is a constant; any other key is converted by `__to_key`
/// without inserting (`0` when never interned, i.e. absent everywhere).
pub(super) fn emit_key_lookup(
    key: &IrNode,
    function: &mut impl Sink,
    scratch: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    if let IrNode::Str(name) = key {
        wasm!(function; I32Const(static_str_key(strings, name)));
    } else {
        shake::note_key(key);
        emit_node(key, function, scratch, strings, helpers);
        wasm!(function; I32Const(0), Call(helpers.to_key));
    }
}

/// Push `1` when the i32 kind byte in `local` is a string or an array (the two
/// kinds with exotic own keys; an array's `props` table stays empty), else `0`.
fn emit_is_string_or_array_kind(function: &mut impl Sink, local: u32) {
    wasm!(function;
        LocalGet(local), I32Const(TYPE_STRING), I32Eq,
        LocalGet(local), I32Const(TYPE_ARRAY), I32Eq,
        I32Or,
    );
}

/// Box the i32 heap block base on the stack as a heap jsval.
fn emit_box_heap(function: &mut impl Sink) {
    wasm!(function; I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// Push the address of element `i` (i32 local) of the array whose handle base
/// is in i32 local `arr`, less [`ELEMS_DATA_OFFSET`] (the load/store `MemArg`
/// adds it).
fn emit_elem_addr(function: &mut impl Sink, arr: u32, i: u32) {
    wasm!(function;
        LocalGet(arr), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalGet(i), I32Const(3), I32Shl, I32Add,
    );
}

/// Push `1` when element `i` (i32 local) of the array whose base is in i32
/// local `o` lives in its store — the array is not `SPARSE`, or it is and
/// `i < cap` — else `0` (the element, if any, is a table entry). `a` is i32
/// scratch.
fn emit_in_store(function: &mut impl Sink, o: u32, i: u32, a: u32) {
    emit_is_sparse(function, o);
    wasm!(function;
        I32Eqz,
        If(BlockType::Result(ValType::I32)),
        I32Const(1),
        Else,
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(a),
        If(BlockType::Result(ValType::I32)),
        LocalGet(i), LocalGet(a), I32Load(m32(ELEMS_CAP_OFFSET)), I32LtU,
        Else, I32Const(0),
        End,
        End,
    );
}

/// Push slot `i` (i32 local) of the element store whose base is in i32 local
/// `a`.
fn emit_store_elem(function: &mut impl Sink, a: u32, i: u32) {
    wasm!(function;
        LocalGet(a), LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(m64(ELEMS_DATA_OFFSET)),
    );
}

/// Put the array whose base is in i32 local `o` in dictionary mode (DESIGN.md
/// §5.4) unless it already is: every present store element (`i < min(len,
/// cap)`) becomes an own data property of its index key with the default
/// attributes, the store is dropped (`elems = 0`), and the array is flagged
/// `SPARSE | DICTIONARY`. Every element then lives in the table, where it can
/// carry any attributes. `i`, `n`, `a` are i32 scratch.
pub(super) fn emit_dictionize(
    function: &mut impl Sink,
    o: u32,
    i: u32,
    n: u32,
    a: u32,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_DICTIONARY), I32And, I32Eqz,
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(a),
        If(BlockType::Empty),
        // n = min(len, cap)
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), LocalTee(n),
        LocalGet(a), I32Load(m32(ELEMS_CAP_OFFSET)), LocalTee(i),
        LocalGet(n), LocalGet(i), I32LtU, Select, LocalSet(n),
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
    );
    emit_store_elem(function, a, i);
    wasm!(function;
        I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(i), Call(helpers.index_string), Call(helpers.intern),
    );
    emit_store_elem(function, a, i);
    wasm!(function;
        I32Const(ATTRS_DEFAULT), Call(helpers.define),
        End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(o), I32Const(0), I32Store(m32(ARRAY_ELEMS_OFFSET)),
        End,
        LocalGet(o),
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_SPARSE | ARRAY_DICTIONARY), I32Or,
        I32Store8(m8(FLAGS)),
        End,
    );
}

/// Push the u32 length of the string or array whose base is in i32 local `o`.
fn emit_exotic_len(function: &mut impl Sink, o: u32) {
    wasm!(function;
        LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Result(ValType::I32)),
        LocalGet(o), I32Load(m32(STR_LEN_OFFSET)),
        Else,
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)),
        End,
    );
}

/// Invoke the accessor function value in i64 local `callee` with `this` = the
/// i64 local `this`, passing `arg` (an i64 local) as its only argument when
/// given; the result stays on the stack. Only emitted when the program has
/// accessors (so the funcref table exists). With `K = 0` (no setter declares
/// a parameter; the callee may be a builtin setter such as `__proto__`'s) the
/// argument goes in a fresh one-element spread argument array, as for any
/// call passing more than `K` arguments.
pub(super) fn emit_accessor_call(
    function: &mut impl Sink,
    callee: u32,
    this: u32,
    arg: Option<u32>,
    base: u32,
    helpers: Helpers<'_>,
) {
    let mut pushed = 0;
    // With `K = 0` the argument goes in a fresh one-element spread argument
    // array. When that allocation runs out of memory the callee is not
    // called: the call yields `undefined` with the `RangeError` pending (every
    // caller propagates a pending exception after the call).
    let spill = arg.is_some() && helpers.max_args == 0;
    if let Some(arg) = arg {
        if helpers.max_args >= 1 {
            wasm!(function; LocalGet(arg));
            pushed = 1;
        } else {
            wasm!(function;
                I32Const(1), Call(helpers.new_array()), LocalSet(base),
                GlobalGet(EXC_PENDING_GLOBAL),
                If(BlockType::Result(ValType::I64)), I64Const(UNDEFINED_BITS),
                Else,
                LocalGet(base),
            );
            emit_array_elems(function);
            wasm!(function; LocalGet(arg), I64Store(elem_slot(0)));
            emit_publish_spread_args(base, function);
        }
    }
    for _ in pushed..helpers.max_args {
        wasm!(function; I64Const(UNDEFINED_BITS));
    }
    wasm!(function;
        LocalGet(this), GlobalSet(THIS_GLOBAL),
        LocalGet(callee), I32WrapI64, LocalTee(base),
        I64Load(m64(FUNC_ENV_OFFSET)),
    );
    emit_argc(usize::from(arg.is_some()), function);
    wasm!(function;
        LocalGet(base), I32Load(m32(FUNC_INDEX_OFFSET)),
    );
    emit_callback(function, helpers);
    if spill {
        wasm!(function; End);
    }
}

/// Raise the `__prop_throw` `TypeError` of `mode` for the receiver jsval in
/// local `recv` and the interned key in i32 local `key`, then return from the
/// helper (the caller propagates the pending exception).
fn emit_prop_throw_return(
    function: &mut impl Sink,
    recv: u32,
    key: u32,
    mode: i32,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(recv), LocalGet(key));
    emit_box_heap(function);
    wasm!(function; I32Const(mode), Call(helpers.prop_throw), Return);
}

/// Set the dirty bit of the property table in the i32 local `table` when it
/// belongs to a watched intrinsic (DESIGN.md §6.4).
fn emit_mark_dirty(function: &mut impl Sink, table: u32) {
    wasm!(function;
        LocalGet(table), I32Load8U(m8(P_TFLAGS)), I32Const(WATCHED), I32And,
        If(BlockType::Empty),
        GlobalGet(DIRTY_GLOBAL), I32Const(1), LocalGet(table), I32Load8U(m8(P_WATCH_BIT)), I32Shl,
        I32Or, GlobalSet(DIRTY_GLOBAL),
        End,
    );
}

/// `__str_hash(s: i32) -> i32`: the 32-bit FNV-1a hash of the string's code
/// units, one round per unit: a byte per round for a one-byte string, a
/// UTF-16 unit per round for a `TWO_BYTE` one ([`fnv1a`]).
pub(super) fn emit_str_hash(leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE], &[RAW_I32, RAW_I32, RAW_I32]);
    let (s, h, p, end) = (0, 1, 2, 3);
    wasm!(f; I32Const(FNV_OFFSET.cast_signed()), LocalSet(h));
    emit_str_data(&mut f, s);
    wasm!(f; LocalSet(p), LocalGet(s));
    emit_load_str_len(&mut f);
    wasm!(f;
        LocalSet(end),
        LocalGet(s), I32Load8U(m8(FLAGS)), I32Const(STR_TWO_BYTE), I32And,
        If(BlockType::Empty),
        LocalGet(p), LocalGet(end), I32Const(1), I32Shl, I32Add, LocalSet(end),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(p), LocalGet(end), I32GeU, BrIf(1),
        LocalGet(h), LocalGet(p), I32Load16U(m16(0)), I32Xor,
        I32Const(FNV_PRIME.cast_signed()), I32Mul, LocalSet(h),
        LocalGet(p), I32Const(2), I32Add, LocalSet(p),
        Br(0),
        End, End,
        Else,
        LocalGet(p), LocalGet(end), I32Add, LocalSet(end),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(p), LocalGet(end), I32GeU, BrIf(1),
        LocalGet(h), LocalGet(p), I32Load8U(m8(0)), I32Xor,
        I32Const(FNV_PRIME.cast_signed()), I32Mul, LocalSet(h),
        LocalGet(p), I32Const(1), I32Add, LocalSet(p),
        Br(0),
        End, End,
        End,
        LocalGet(h),
        End,
    );
    finish_builder(f)
}

/// `__intern_slot(s: i32) -> i32`: the address of the intern-table slot that
/// holds the string with `s`'s content, or of the empty slot where it belongs.
/// The table is weak (design/runtime-memory.md §5.6): a collection turns the
/// slot of an unreachable heap string into the tombstone `1`, which the probe
/// passes over and an insertion never reuses.
pub(super) fn emit_intern_slot(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE], &[RAW_I32, RAW_I32, RAW_I32, RAW_I32]);
    let (s, mask, i, a, c) = (0, 1, 2, 3, 4);
    wasm!(f;
        GlobalGet(INTERN_CAP_GLOBAL), I32Const(1), I32Sub, LocalSet(mask),
        LocalGet(s), Call(helpers.str_hash), LocalGet(mask), I32And, LocalSet(i),
        Loop(BlockType::Empty),
        GlobalGet(INTERN_BASE_GLOBAL), LocalGet(i), I32Const(2), I32Shl, I32Add, LocalTee(a),
        I32Load(m32(0)), LocalTee(c), I32Eqz,
        If(BlockType::Empty), LocalGet(a), Return, End,
        // A tombstone (`1`, a collected string) is probed past.
        LocalGet(c), I32Const(1), I32Ne,
        If(BlockType::Empty),
        LocalGet(c), LocalGet(s), Call(helpers.str_eq),
        If(BlockType::Empty), LocalGet(a), Return, End,
        End,
        LocalGet(i), I32Const(1), I32Add, LocalGet(mask), I32And, LocalSet(i),
        Br(0),
        End,
        Unreachable,
        End,
    );
    finish_builder(f)
}

/// `__intern_find(s: i32) -> i32`: the interned block with `s`'s content, or
/// `0` when no such string was ever interned (so no property has that key).
pub(super) fn emit_intern_find(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE], &[]);
    wasm!(f; LocalGet(0), Call(helpers.intern_slot), I32Load(m32(0)), End);
    finish_builder(f)
}

/// `__intern(s: i32) -> i32`: the interned block with `s`'s content, inserting
/// `s` itself (flagged `INTERNED`, plus `ARRAY_INDEX` for a canonical index
/// spelling) on a miss. The table doubles, rehashing into a fresh heap copy,
/// once more than half its slots are used (tombstones included); the copy
/// keeps only the strings, and `$__intern_count` restarts from them. When the
/// copy cannot be had (out of memory, design/runtime-memory.md §5.8) the
/// table stays as it is, with the `RangeError` pending.
pub(super) fn emit_intern(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE],
        &[RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32],
    );
    let (s, a, c, old, cap, i) = (0, 1, 2, 3, 4, 5);
    wasm!(f;
        LocalGet(s), Call(helpers.intern_slot), LocalTee(a), I32Load(m32(0)), LocalTee(c),
        If(BlockType::Empty), LocalGet(c), Return, End,
        LocalGet(a), LocalGet(s), I32Store(m32(0)),
        // flags |= INTERNED | (is_index << 1)
        LocalGet(s),
        LocalGet(s), I32Load8U(m8(FLAGS)), I32Const(STR_INTERNED), I32Or,
        I32Const(STR_ARRAY_INDEX), I32Const(0),
        LocalGet(s), Call(helpers.index_value), I32Const(-1), I32Ne,
        Select, I32Or,
        I32Store8(m8(FLAGS)),
        // count += 1; grow when 2 * count > cap.
        GlobalGet(INTERN_COUNT_GLOBAL), I32Const(1), I32Add, GlobalSet(INTERN_COUNT_GLOBAL),
        GlobalGet(INTERN_COUNT_GLOBAL), I32Const(1), I32Shl, GlobalGet(INTERN_CAP_GLOBAL), I32GtU,
        If(BlockType::Empty),
    );
    f.frame_begin();
    wasm!(f;
        GlobalGet(INTERN_BASE_GLOBAL), LocalSet(old),
        GlobalGet(INTERN_CAP_GLOBAL), LocalSet(cap),
        // The new table is a `TYPE_RAW` block; `$__intern_base` is its data.
        LocalGet(cap), I32Const(3), I32Shl, I32Const(HEADER_SIZE + 4), I32Add,
        Call(helpers.alloc), LocalTee(a),
        // Out of memory (design/runtime-memory.md §5.8): no growth.
        I32Eqz, If(BlockType::Empty), LocalGet(s), Return, End,
        LocalGet(a), I32Const(0), LocalGet(cap), I32Const(3), I32Shl, I32Const(HEADER_SIZE + 4), I32Add,
        MemoryFill(0),
        LocalGet(a), I32Const(i32::from(abi::TYPE_RAW)), I32Store8(m8(0)),
        LocalGet(a), LocalGet(cap), I32Const(3), I32Shl, I32Store(m32(u64::from(HEADER_SIZE.cast_unsigned()))),
        LocalGet(a), I32Const(HEADER_SIZE + 4), I32Add, GlobalSet(INTERN_BASE_GLOBAL),
        LocalGet(cap), I32Const(1), I32Shl, GlobalSet(INTERN_CAP_GLOBAL),
        // Only the strings move (slots `> 1`); the count restarts without
        // the tombstones.
        I32Const(0), LocalSet(i),
        I32Const(0), GlobalSet(INTERN_COUNT_GLOBAL),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(cap), I32GeU, BrIf(1),
        LocalGet(old), LocalGet(i), I32Const(2), I32Shl, I32Add, I32Load(m32(0)), LocalTee(c),
        I32Const(1), I32GtU,
        If(BlockType::Empty),
        LocalGet(c), Call(helpers.intern_slot), LocalGet(c), I32Store(m32(0)),
        GlobalGet(INTERN_COUNT_GLOBAL), I32Const(1), I32Add, GlobalSet(INTERN_COUNT_GLOBAL),
        End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
    );
    f.frame_end();
    wasm!(f;
        End,
        LocalGet(s),
        End,
    );
    finish_builder(f)
}

/// `__index_value(s: i32) -> i32`: the value of the string `s` when it is a
/// canonical array index (`"0"`, or a nonzero digit then digits, `< 2^32 - 1`),
/// else `-1` (`2^32 - 1`, never an index). A canonical index is ASCII, so a
/// `TWO_BYTE` string is never one.
pub(super) fn emit_index_value(leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE], &[RAW_I32, RAW_I32, RAW_I32, RAW_I64]);
    let (s, len, p, c, v) = (0, 1, 2, 3, 4);
    wasm!(f;
        LocalGet(s), I32Load8U(m8(FLAGS)), I32Const(STR_TWO_BYTE), I32And,
        If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(s), I32Load(m32(STR_LEN_OFFSET)), LocalTee(len),
        I32Eqz, LocalGet(len), I32Const(10), I32GtU, I32Or,
        If(BlockType::Empty), I32Const(-1), Return, End,
    );
    emit_str_data(&mut f, s);
    wasm!(f;
        LocalTee(p),
        I32Load8U(m8(0)), I32Const(i32::from(b'0')), I32Eq,
        If(BlockType::Empty),
        I32Const(0), I32Const(-1), LocalGet(len), I32Const(1), I32Eq, Select, Return,
        End,
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(len), I32Eqz, BrIf(1),
        LocalGet(p), I32Load8U(m8(0)), I32Const(i32::from(b'0')), I32Sub, LocalTee(c),
        I32Const(9), I32GtU,
        If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(v), I64Const(10), I64Mul, LocalGet(c), I64ExtendI32U, I64Add, LocalSet(v),
        LocalGet(p), I32Const(1), I32Add, LocalSet(p),
        LocalGet(len), I32Const(1), I32Sub, LocalSet(len),
        Br(0),
        End, End,
        I32Const(-1), LocalGet(v), I32WrapI64,
        LocalGet(v), I64Const(i64::from(u32::MAX)), I64GeU, Select,
        End,
    );
    finish_builder(f)
}

/// `__index_string(n: i32) -> i32`: a fresh string holding the decimal digits
/// of the unsigned `n`.
pub(super) fn emit_index_string(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[RAW_I32], &[RAW_I32, RAW_I32, RAW_I32]);
    let (n, len, t, p) = (0, 1, 2, 3);
    wasm!(f;
        I32Const(1), LocalSet(len), LocalGet(n), LocalSet(t),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(t), I32Const(10), I32LtU, BrIf(1),
        LocalGet(t), I32Const(10), I32DivU, LocalSet(t),
        LocalGet(len), I32Const(1), I32Add, LocalSet(len),
        Br(0),
        End, End,
        LocalGet(len), I32Const(0), Call(helpers.new_string), LocalTee(t),
        LocalGet(len), I32Add, I32Const(STR_DATA_OFFSET), I32Add, LocalSet(p),
        Loop(BlockType::Empty),
        LocalGet(p), I32Const(1), I32Sub, LocalTee(p),
        LocalGet(n), I32Const(10), I32RemU, I32Const(i32::from(b'0')), I32Add,
        I32Store8(m8(0)),
        LocalGet(n), I32Const(10), I32DivU, LocalTee(n),
        BrIf(0),
        End,
        LocalGet(t),
        End,
    );
    finish_builder(f)
}

/// Push `1` when the object-family block in i32 local `o` is a `String`
/// wrapper (`TYPE_OBJECT` of class `STRING`), else `0`.
fn emit_is_string_wrapper(function: &mut impl Sink, o: u32) {
    wasm!(function;
        LocalGet(o), I32Load(m32(0)), I32Const(0xff00_00ff_u32.cast_signed()), I32And,
        I32Const(TYPE_OBJECT | (i32::from(abi::CLASS_STRING) << 24)), I32Eq,
    );
}

/// Run `body` when the block in i32 local `o` is a `String` wrapper owning
/// the virtual index the key in i32 local `key` names (`__str_exotic_index`),
/// with that index in i32 local `i`.
pub(super) fn emit_if_str_exotic<S: Sink>(
    function: &mut S,
    o: u32,
    key: u32,
    i: u32,
    helpers: Helpers<'_>,
    body: impl FnOnce(&mut S),
) {
    emit_is_string_wrapper(function, o);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(o), LocalGet(key), Call(helpers.str_exotic_index()), LocalTee(i), I32Const(-1), I32Ne,
        If(BlockType::Empty),
    );
    body(function);
    wasm!(function; End, End);
}

/// Push the boxed one-unit string at code-unit index `i` (i32 local) of the
/// `String` wrapper in i32 local `o`.
pub(super) fn emit_str_exotic_value(
    function: &mut impl Sink,
    o: u32,
    i: u32,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(o), I64Load(m64(u64::from(abi::WRAPPER_VALUE_OFFSET))), I32WrapI64,
        LocalGet(i), Call(helpers.str_index),
    );
    emit_box_heap(function);
}

/// `__str_exotic_index(o: i32, key: i32) -> i32`: the String exotic own index
/// `key` names on the object-family block `o` — its value when `o` is a
/// `String` wrapper and `key` is a canonical array index below the length of
/// its `[[PrimitiveValue]]`, else `-1`. Such an index is a virtual own data
/// property `{value: s[i], writable: false, enumerable: true, configurable:
/// false}` (ECMA-262 10.4.3); the property and descriptor helpers consult it
/// before the table. `key` need not be interned.
pub(super) fn emit_str_exotic_index(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE, ROOT_BASE], &[RAW_I32]);
    let (o, key, i) = (0, 1, 2);
    wasm!(f; LocalGet(key), I32Eqz);
    emit_is_string_wrapper(&mut f, o);
    wasm!(f;
        I32Eqz, I32Or,
        If(BlockType::Empty), I32Const(-1), Return, End,
        LocalGet(key), Call(helpers.index_value), LocalTee(i),
        I32Const(-1),
        LocalGet(i),
        LocalGet(o), I64Load(m64(u64::from(abi::WRAPPER_VALUE_OFFSET))), I32WrapI64,
        I32Load(m32(STR_LEN_OFFSET)), I32LtU,
        Select,
        End,
    );
    finish_builder(f)
}

/// `__to_key(v: i64, insert: i32) -> i32`: `ToPropertyKey` of `v` as an interned
/// key. An interned string is its own key; a symbol is its own key (its block
/// address, never interned); an object is first converted with
/// `ToPrimitive(hint string)` (a `Symbol` wrapper yields its symbol; a user
/// `toString` / `valueOf` may throw: the exception stays pending and the key
/// is `""`) and its primitive converted again; an integer `0 <= v < 2^32 - 1`
/// is formatted in-guest; anything else goes through `__to_string`. The
/// resulting string is then interned (`insert`) or looked up (`0` on a miss).
/// A lookup still interns a canonical array index, so an array or string
/// element is found by an index key that no property ever used. When the
/// program can hold proxies every conversion interns (a trap receives the
/// key itself, DESIGN.md §6.11).
pub(super) fn emit_to_key(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, RAW_I32],
        &[ROOT_BASE, ROOT_BASE, RAW_F64],
    );
    let (v, insert, s, r, d) = (0, 1, 2, 3, 4);
    if helpers.proxies() {
        // A trap must receive the real key: every conversion interns.
        wasm!(f; I32Const(1), LocalSet(insert));
    }
    emit_is_string(&mut f, v);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(v), I32WrapI64, LocalTee(s), I32Load8U(m8(FLAGS)), I32Const(STR_INTERNED), I32And,
        If(BlockType::Empty), LocalGet(s), Return, End,
        Else,
    );
    emit_is_symbol(&mut f, v);
    wasm!(f; If(BlockType::Empty), LocalGet(v), I32WrapI64, Return, End);
    emit_is_object(&mut f, v);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(v), I32Const(HINT_STRING), Call(helpers.to_primitive()), LocalSet(v),
        GlobalGet(EXC_PENDING_GLOBAL),
        If(BlockType::Empty), I32Const(static_key(strings, "")), Return, End,
        LocalGet(v), LocalGet(insert), Call(helpers.to_key), Return,
        End,
    );
    emit_is_number(&mut f, v);
    wasm!(f;
        If(BlockType::Result(ValType::I32)),
        LocalGet(v), F64ReinterpretI64, LocalTee(d), F64Const(0.0.into()), F64Ge,
        LocalGet(d), F64Const(f64::from(u32::MAX).into()), F64Lt, I32And,
        LocalGet(d), F64Trunc, LocalGet(d), F64Eq, I32And,
        Else, I32Const(0),
        End,
        If(BlockType::Empty),
        LocalGet(d), I32TruncSatF64U, Call(helpers.index_string), LocalSet(s),
        Else,
        LocalGet(v), Call(helpers.to_str()), LocalSet(s),
        End,
        End,
        LocalGet(insert),
        If(BlockType::Result(ValType::I32)),
        LocalGet(s), Call(helpers.intern),
        Else,
        LocalGet(s), Call(helpers.intern_find), LocalTee(r),
        If(BlockType::Result(ValType::I32)),
        LocalGet(r),
        Else,
        LocalGet(s), Call(helpers.index_value), I32Const(-1), I32Ne,
        If(BlockType::Result(ValType::I32)), LocalGet(s), Call(helpers.intern), Else, I32Const(0), End,
        End,
        End,
        End,
    );
    finish_builder(f)
}

/// `__prop_find(o: i32, key: i32) -> i32`: the address of the own entry of the
/// object-family block `o` whose key is `key`, or `0` (also for `key == 0`, so
/// a missed key never matches a tombstone). A `LAZY` function (which has no
/// table yet) is materialized first, so every property operation sees its
/// `length`/`name`/`prototype`.
pub(super) fn emit_prop_find(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE, ROOT_BASE], &[RAW_I32, RAW_I32]);
    let (o, key, e, end) = (0, 1, 2, 3);
    wasm!(f;
        LocalGet(key), I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(e), I32Eqz,
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(0)), I32Const(LAZY_FN_MASK), I32And, I32Const(LAZY_FN_WORD), I32Ne,
        If(BlockType::Empty), I32Const(0), Return, End,
    );
    f.frame_begin();
    wasm!(f; LocalGet(o), Call(helpers.core(registry::Core::FnMaterialize)));
    f.frame_end();
    wasm!(f;
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalSet(e),
        End,
        LocalGet(e), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(e), I32Add,
        I32Const(P_HEADER), I32Add, LocalSet(end),
        LocalGet(e), I32Const(P_HEADER), I32Add, LocalSet(e),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(e), LocalGet(end), I32GeU, BrIf(1),
        LocalGet(e), I32Load(m32(E_KEY)), LocalGet(key), I32Eq,
        If(BlockType::Empty), LocalGet(e), Return, End,
        LocalGet(e), I32Const(ENTRY), I32Add, LocalSet(e),
        Br(0),
        End, End,
        I32Const(0),
        End,
    );
    finish_builder(f)
}

/// The locals of `define`: e, p, q, n, src, end, cap.
const DEFINE_LOCALS: [LocalClass; 7] = [
    RAW_I32, ROOT_BASE, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, RAW_I32,
];

/// `__define(o: i32, key: i32, v: i64, attrs: i32)`: define the own property
/// `key` of the object-family block `o` with the complete descriptor
/// `(v, attrs)` (`CreateDataProperty` / `DefinePropertyOrThrow` / accessor
/// install): overwrite in place when present, else append. Redefining a
/// non-configurable property throws `Cannot redefine property: k`, and adding
/// to a `NOT_EXTENSIBLE` object throws `Cannot define property k, object is
/// not extensible` (both left pending, nothing changed) unless `key` is a
/// private name. A missing table
/// starts at capacity 4; a full one is rebuilt with capacity `max(4, 2 *
/// live)` (the same nonzero capacity when tombstones free half), keeping the live
/// entries in order (and the table's watch flag and bit), and `o`'s `props`
/// slot is rewritten; when the new table cannot be had (out of memory,
/// design/runtime-memory.md §5.8) nothing changes and the `RangeError` is
/// left pending. A watched table sets its dirty bit when the program
/// tracks them. On a proxy a public key goes through the `defineProperty`
/// trap with the complete descriptor (a rejection throws `PROXY_FALSISH`);
/// a private name is appended to the proxy's own table (DESIGN.md §6.11).
pub(super) fn emit_define(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE, ROOT_BASE, ROOT_JS, RAW_I32],
        &DEFINE_LOCALS,
    );
    let (o, key, v, attrs, e, p, q, n, src, end, cap) = (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    // Throw the keyed `__prop_throw` TypeError of `mode` for `o` / `key`.
    let throw = |f: &mut FnBuilder<'_>, mode: i32| {
        wasm!(f; LocalGet(o));
        emit_box_heap(f);
        wasm!(f; LocalGet(key));
        emit_box_heap(f);
        wasm!(f; I32Const(mode), Call(helpers.prop_throw), Return);
    };
    emit_define_proxy(&mut f, [o, key, v, attrs, n], helpers);
    emit_ta_define_arm(&mut f, [o, key, v, attrs, n], helpers);
    wasm!(f;
        LocalGet(o), LocalGet(key), Call(helpers.prop_find), LocalTee(e), I32Eqz,
        If(BlockType::Empty),
        // A private name is added to a non-extensible object too (§7.6).
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(NOT_EXTENSIBLE), I32And,
        LocalGet(key),
    );
    emit_is_private_key(&mut f);
    wasm!(f; I32Eqz, I32And, If(BlockType::Empty));
    throw(&mut f, PROP_THROW_DEFINE_NOT_EXTENSIBLE);
    wasm!(f;
        End,
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(p), I32Eqz,
        If(BlockType::Empty),
    );
    // A fresh table: kind 12, count 0, cap 4, live 0.
    emit_alloc_const(&mut f, helpers, P_HEADER + 4 * ENTRY);
    wasm!(f;
        LocalTee(p), I64Const(i64::from(TYPE_PROPS)), I64Store(m64(0)),
        LocalGet(p), I64Const(4), I64Store(m64(P_CAP)),
        LocalGet(o), LocalGet(p), I32Store(m32(OBJ_PROPS)),
        Else,
        LocalGet(p), I32Load(m32(P_COUNT)), LocalGet(p), I32Load(m32(P_CAP)), LocalTee(cap), I32Eq,
        If(BlockType::Empty),
        // cap' = (2 * live <= cap) > (cap == 0) ? cap : max(4, 2 * live)
        LocalGet(cap),
        LocalGet(p), I32Load(m32(P_LIVE)), I32Const(1), I32Shl, LocalTee(n),
        I32Const(4), LocalGet(n), I32Const(4), I32GtU, Select,
        LocalGet(n), LocalGet(cap), I32LeU, LocalGet(cap), I32Eqz, I32GtU, Select, LocalSet(cap),
        LocalGet(cap), I32Const(4), I32Shl, I32Const(P_HEADER), I32Add, Call(helpers.alloc), LocalTee(q),
        I32Eqz, If(BlockType::Empty), Return, End, LocalGet(q), LocalGet(p), I32Load(m32(0)), I32Store(m32(0)),
        LocalGet(q), LocalGet(cap), I32Store(m32(P_CAP)),
        // Copy the live entries in slot order.
        LocalGet(p), I32Const(P_HEADER), I32Add, LocalTee(src),
        LocalGet(p), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, I32Add, LocalSet(end),
        LocalGet(q), I32Const(P_HEADER), I32Add, LocalSet(n),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(src), LocalGet(end), I32GeU, BrIf(1),
        LocalGet(src), I32Load(m32(E_KEY)),
        If(BlockType::Empty),
        LocalGet(n), LocalGet(src), I64Load(m64(0)), I64Store(m64(0)),
        LocalGet(n), LocalGet(src), I64Load(m64(E_VALUE)), I64Store(m64(E_VALUE)),
        LocalGet(n), I32Const(ENTRY), I32Add, LocalSet(n),
        End,
        LocalGet(src), I32Const(ENTRY), I32Add, LocalSet(src),
        Br(0),
        End, End,
        LocalGet(q), LocalGet(p), I32Load(m32(P_LIVE)), I32Store(m32(P_COUNT)),
        LocalGet(q), LocalGet(p), I32Load(m32(P_LIVE)), I32Store(m32(P_LIVE)),
        LocalGet(o), LocalGet(q), I32Store(m32(OBJ_PROPS)),
        LocalGet(q), LocalSet(p),
        End,
        End,
        // Append at slot `count`.
        LocalGet(p), I32Load(m32(P_COUNT)), LocalTee(n), I32Const(4), I32Shl, LocalGet(p), I32Add,
        I32Const(P_HEADER), I32Add, LocalTee(e), LocalGet(key), I32Store(m32(E_KEY)),
        LocalGet(p), LocalGet(n), I32Const(1), I32Add, I32Store(m32(P_COUNT)),
        LocalGet(p), LocalGet(p), I32Load(m32(P_LIVE)), I32Const(1), I32Add, I32Store(m32(P_LIVE)),
        // An array-index key sets HAS_INDEX_KEYS, a symbol key HAS_SYMBOL_KEYS.
        LocalGet(key), I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And,
        If(BlockType::Empty),
        LocalGet(p), LocalGet(p), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_INDEX_KEYS), I32Or,
        I32Store8(m8(P_TFLAGS)),
        End,
        LocalGet(key), I32Load8U(m8(0)), I32Const(TYPE_SYMBOL), I32Eq,
        If(BlockType::Empty),
        LocalGet(p), LocalGet(p), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_SYMBOL_KEYS), I32Or,
        I32Store8(m8(P_TFLAGS)),
        End,
        Else,
        LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_CONFIGURABLE), I32And, I32Eqz,
        If(BlockType::Empty),
    );
    throw(&mut f, PROP_THROW_REDEFINE);
    wasm!(f;
        End,
        End,
        LocalGet(e), LocalGet(attrs), I32Store(m32(E_ATTRS)),
        LocalGet(e), LocalGet(v), I64Store(m64(E_VALUE)),
        // A non-enumerable property sets HAS_NON_ENUM.
        LocalGet(attrs), I32Const(ATTR_ENUMERABLE), I32And, I32Eqz,
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(p),
        LocalGet(p), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_NON_ENUM), I32Or,
        I32Store8(m8(P_TFLAGS)),
        End,
    );
    emit_store_dirty(&mut f, o, p, helpers);
    wasm!(f; End);
    finish_builder(f)
}

/// The typed-array arm of `__define` (DESIGN.md §6.3): a numeric key never
/// reaches the table of the typed array in i32 `o` — a valid index with the
/// default attributes is `TypedArraySetElement` of `v`, anything else the
/// redefinition `TypeError` (left pending). `i` is i32 scratch.
fn emit_ta_define_arm(
    f: &mut FnBuilder<'_>,
    [o, key, v, attrs, i]: [u32; 5],
    helpers: Helpers<'_>,
) {
    emit_if_ta_numeric(f, o, key, i, helpers, |f| {
        emit_ta_valid(f, o, i, helpers);
        wasm!(f;
            LocalGet(attrs), I32Const(ATTRS_DEFAULT), I32Eq, I32And,
            If(BlockType::Empty),
            LocalGet(o), LocalGet(i), LocalGet(v), Call(helpers.ta_set_value()), Return,
            End,
            LocalGet(o), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
            LocalGet(key), I64ExtendI32U, I64Const(HEAP_BITS), I64Or,
            I32Const(PROP_THROW_REDEFINE), Call(helpers.prop_throw), Return,
        );
    });
}

/// `__fn_materialize(o: i32)`: clear the `LAZY` flag of the function block `o`
/// and define its own properties from its `__fn_info` entry (DESIGN.md §5.5):
/// `length` and `name` (configurable only); and for a plain `CONSTRUCTOR`
/// (not a class, whose definition installs its own `prototype`), `prototype`
/// (writable only) = a fresh object whose non-enumerable `constructor` is `o`;
/// for a `GENERATOR`, `prototype` (writable only) = a fresh object inheriting
/// `%GeneratorPrototype%` (`%AsyncGeneratorPrototype%` when also `ASYNC`),
/// with no `constructor`.
/// No own `caller` / `arguments`: every function is strict, so they resolve to
/// the `%Function.prototype%` `%ThrowTypeError%` accessors.
pub(super) fn emit_fn_materialize(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE], &[RAW_I32, ROOT_BASE]);
    let (o, i, p) = (0, 1, 2);
    // Finish a `__define(target, key, value, attrs)` whose first three
    // operands are on the stack.
    let define =
        |f: &mut FnBuilder<'_>, attrs: i32| wasm!(f; I32Const(attrs), Call(helpers.define));
    let key = |name: &str| static_key(strings, name);
    wasm!(f;
        LocalGet(o),
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(!FUNC_LAZY & 0xFF), I32And,
        I32Store8(m8(FLAGS)),
        LocalGet(o), I32Load(m32(FUNC_INDEX_OFFSET)), I32Const(abi::FN_INFO_ENTRY_SIZE.cast_signed()),
        I32Mul, I32Const(helpers.fn_info), I32Add, LocalSet(i),
        LocalGet(o), I32Const(key(INDEX_LENGTH_KEY)),
        LocalGet(i), I32Load(m32(abi::FN_INFO_LENGTH_OFFSET.into())), F64ConvertI32U, I64ReinterpretF64,
    );
    define(&mut f, ATTR_CONFIGURABLE);
    wasm!(f;
        LocalGet(o), I32Const(key("name")),
        LocalGet(i), I32Load(m32(abi::FN_INFO_NAME_OFFSET.into())),
    );
    emit_box_heap(&mut f);
    define(&mut f, ATTR_CONFIGURABLE);
    wasm!(f;
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(FUNC_CONSTRUCTOR | FUNC_CLASS_CTOR), I32And,
        I32Const(FUNC_CONSTRUCTOR), I32Eq,
        If(BlockType::Empty),
    );
    emit_alloc_const(&mut f, helpers, abi::OBJ_PREFIX_SIZE.cast_signed());
    wasm!(f;
        LocalSet(p),
    );
    emit_object_prefix(
        &mut f,
        p,
        TYPE_OBJECT,
        intrinsic_bits(Intrinsic::ObjectPrototype, helpers),
    );
    wasm!(f; LocalGet(p), I32Const(key("constructor")), LocalGet(o));
    emit_box_heap(&mut f);
    define(&mut f, ATTR_WRITABLE | ATTR_CONFIGURABLE);
    wasm!(f; LocalGet(o), I32Const(key("prototype")), LocalGet(p));
    emit_box_heap(&mut f);
    define(&mut f, ATTR_WRITABLE);
    wasm!(f;
        End,
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(FUNC_GENERATOR), I32And,
        If(BlockType::Empty),
    );
    emit_alloc_const(&mut f, helpers, abi::OBJ_PREFIX_SIZE.cast_signed());
    wasm!(f;
        LocalSet(p),
    );
    emit_object_prefix(
        &mut f,
        p,
        TYPE_OBJECT,
        intrinsic_bits(Intrinsic::GeneratorPrototype, helpers),
    );
    wasm!(f;
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(FUNC_ASYNC), I32And,
        If(BlockType::Empty),
        LocalGet(p), I64Const(intrinsic_bits(Intrinsic::AsyncGeneratorPrototype, helpers)),
        I64Store(m64(OBJ_PROTO_OFFSET)),
        End,
        LocalGet(o), I32Const(key("prototype")), LocalGet(p),
    );
    emit_box_heap(&mut f);
    define(&mut f, ATTR_WRITABLE);
    wasm!(f; End, End);
    finish_builder(f)
}

/// The proxy arm of `__define` (§6.11): a public key on a proxy `o` goes
/// through `__proxy_define_own` with the complete descriptor `(v, attrs)`
/// (an `ACCESSOR` value split into its getter and setter), a rejection
/// throwing `PROXY_FALSISH`, and returns; a private name falls through to the
/// proxy's own table. `b` is i32 scratch.
fn emit_define_proxy(
    function: &mut FnBuilder<'_>,
    [o, key, v, attrs, b]: [u32; 5],
    helpers: Helpers<'_>,
) {
    if !helpers.proxies() {
        return;
    }
    let both = DESC_HAS_ENUMERABLE | DESC_HAS_CONFIGURABLE;
    wasm!(function; LocalGet(key));
    emit_is_private_key(function);
    wasm!(function;
        I32Eqz,
        LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_PROXY), I32Eq, I32And,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(key),
        LocalGet(attrs), I32Const(ATTR_ACCESSOR), I32And, LocalTee(b),
        If(BlockType::Result(ValType::I32)),
        LocalGet(attrs), I32Const(ATTR_ENUMERABLE | ATTR_CONFIGURABLE), I32And,
        I32Const(both | DESC_HAS_GET | DESC_HAS_SET), I32Or,
        Else,
        LocalGet(attrs), I32Const(ATTRS_DEFAULT), I32And,
        I32Const(both | DESC_HAS_VALUE | DESC_HAS_WRITABLE), I32Or,
        End,
        I64Const(UNDEFINED_BITS), LocalGet(v), LocalGet(b), Select,
        LocalGet(b), If(BlockType::Result(ValType::I64)),
        LocalGet(v), I32WrapI64, I64Load(m64(ACCESSOR_GET_OFFSET)),
        Else, I64Const(UNDEFINED_BITS), End,
        LocalGet(b), If(BlockType::Result(ValType::I64)),
        LocalGet(v), I32WrapI64, I64Load(m64(ACCESSOR_SET_OFFSET)),
        Else, I64Const(UNDEFINED_BITS), End,
        Call(helpers.proxy_define_own()),
        I32Const(DEFINE_REJECT), I32Eq, GlobalGet(EXC_PENDING_GLOBAL), I32Eqz, I32And,
        If(BlockType::Empty),
        LocalGet(o),
    );
    emit_box_heap(function);
    wasm!(function; LocalGet(key));
    emit_box_heap(function);
    wasm!(function;
        I32Const(PROP_THROW_PROXY_FALSISH), Call(helpers.prop_throw),
        End,
        Return,
        End,
    );
}

/// Materialize the `LAZY` function whose block base is in i32 local `o` (a
/// no-op for any other block), so its own `length` / `name` / `prototype`
/// exist before a whole-table walk or an integrity change.
pub(super) fn emit_materialize(function: &mut impl Sink, o: u32, helpers: Helpers<'_>) {
    wasm!(function;
        LocalGet(o), I32Load(m32(0)), I32Const(LAZY_FN_MASK), I32And, I32Const(LAZY_FN_WORD), I32Eq,
        If(BlockType::Empty), LocalGet(o), Call(helpers.core(registry::Core::FnMaterialize)), End,
    );
}

/// Emit the string/array exotic own lookup of the interned `key` (i32 local,
/// nonzero) on the block base in i32 local `o` whose kind byte is in i32 local
/// `t`: `length` and a present in-range index (a string's character, an array
/// store element that is not a hole) return their value; anything else falls
/// through to the table and the `proto` chain (an array's named keys and a
/// `SPARSE` array's elements past its store live in its own table, a hole or
/// an index at or past the length is inherited). `a` is i32 and `p` i64
/// scratch.
#[allow(clippy::too_many_arguments)]
fn emit_exotic_get(
    function: &mut impl Sink,
    o: u32,
    t: u32,
    key: u32,
    i: u32,
    a: u32,
    p: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(key), I32Const(static_key(strings, INDEX_LENGTH_KEY)), I32Eq,
        If(BlockType::Empty),
    );
    emit_exotic_len(function, o);
    wasm!(function;
        F64ConvertI32U, I64ReinterpretF64, Return,
        End,
    );
    emit_exotic_index(function, key, i, helpers);
    emit_exotic_len(function, o);
    wasm!(function;
        I32LtU,
        If(BlockType::Empty),
        LocalGet(t), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(i), Call(helpers.str_index),
    );
    emit_box_heap(function);
    wasm!(function; Return, End);
    emit_in_store(function, o, i, a);
    wasm!(function; If(BlockType::Empty));
    emit_elem_addr(function, o, i);
    wasm!(function;
        I64Load(m64(ELEMS_DATA_OFFSET)), LocalTee(p), I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty), LocalGet(p), Return, End,
        End,
        End,
    );
}

/// Push the index of the interned `key` (i32 local, nonzero) into i32 local
/// `i`, leaving it on the stack: its value when it is a canonical array index
/// (`ARRAY_INDEX` flag), else `-1` (`2^32 - 1`, never an index).
fn emit_exotic_index(function: &mut impl Sink, key: u32, i: u32, helpers: Helpers<'_>) {
    wasm!(function;
        LocalGet(key), Call(helpers.index_value),
        I32Const(-1),
        LocalGet(key), I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And, Select,
        LocalTee(i),
    );
}

/// Kind byte of a typed array (see [`abi::TYPE_TYPEDARRAY`]).
const TYPE_TYPEDARRAY: i32 = abi::TYPE_TYPEDARRAY as i32;

/// The integer-indexed exotic arm (DESIGN.md §6.3), emitted only in a
/// program that can reach binary data: when the object-family block in i32
/// local `o` is a typed array and the `key` (i32 local, nonzero; interned or
/// a fresh index string from `__own_keys`) is a canonical numeric string,
/// run `body` with its integer index in i32 local `i` — the value of a
/// canonical array index (`__index_value`, by content), `-1` (never valid)
/// for any other canonical numeric key (`__ta_canonical`, which allocates)
/// and for an index past `2^31`, since a valid index is below `2^29`.
/// `body` decides and leaves the helper; other keys fall through to the
/// ordinary steps.
pub(super) fn emit_if_ta_numeric<S: Sink>(
    function: &mut S,
    o: u32,
    key: u32,
    i: u32,
    helpers: Helpers<'_>,
    body: impl FnOnce(&mut S),
) {
    if !helpers.has_binary() {
        return;
    }
    wasm!(function;
        LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_TYPEDARRAY), I32Eq,
        If(BlockType::Empty),
        LocalGet(key), I32Load8U(m8(0)), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Result(ValType::I32)),
        LocalGet(key), Call(helpers.index_value), LocalTee(i), I32Const(-1), I32Ne,
        If(BlockType::Result(ValType::I32)),
        LocalGet(i), I32Const(-1), LocalGet(i), I32Const(0), I32GeS, Select,
        Else,
        I32Const(-1), I32Const(-2), LocalGet(key), Call(helpers.ta_canonical()), Select,
        End,
        Else, I32Const(-2), End,
        LocalTee(i), I32Const(-2), I32Ne,
        If(BlockType::Empty),
    );
    body(function);
    wasm!(function; End, End);
}

/// Push `IsValidIntegerIndex` of the typed array in i32 local `o` and the
/// index in i32 local `i` (unsigned: `-1` is never valid).
pub(super) fn emit_ta_valid(function: &mut impl Sink, o: u32, i: u32, helpers: Helpers<'_>) {
    wasm!(function; LocalGet(i), LocalGet(o), Call(helpers.ta_length()), I32LtU);
}

/// `__get(recv: i64, key: i32) -> i64`: `OrdinaryGet` of the interned `key` on
/// any jsval. Each object on the way — `recv`, then each `proto` — answers
/// first from its exotic own keys when it is a string or an array (`length`,
/// a present index; a hole or an index past the length is not own, so it
/// reads through the chain) or a `String` wrapper (its indices), then from
/// its own table, calling an accessor's
/// getter with `this = recv` (`undefined` when it has none). A string, symbol,
/// number or boolean continues at its realm prototype without allocating a
/// wrapper;
/// `null`/`undefined` and a key of `0` (never interned) read `undefined`.
pub(super) fn emit_get(strings: &StrOffsets, helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    emit_get_from(strings, helpers, false, leaves)
}

/// `__super_get(home: i64, key: i32, recv: i64) -> i64`: `home.[[Get]](key,
/// recv)` — [`emit_get`]'s lookup starting at `home` (a `super` reference's
/// home object prototype), a getter called with `this = recv`.
pub(super) fn emit_super_get(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    emit_get_from(strings, helpers, true, leaves)
}

/// The body of [`emit_get`] (`receiver` = `false`: the lookup starts at the
/// receiver) and [`emit_super_get`] (an extra receiver param).
fn emit_get_from(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    receiver: bool,
    leaves: &LeafSet,
) -> Function {
    let mut f = FnBuilder::new(leaves);
    f.param(ROOT_JS);
    f.param(ROOT_BASE);
    if receiver {
        f.param(ROOT_JS);
    }
    for class in [ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, ROOT_JS] {
        f.local(class); // o, e, t (also the callee scratch), i, p
    }
    let shift = u32::from(receiver);
    let (recv, key) = (0, 1);
    let (o, e, t, i, p) = (2 + shift, 3 + shift, 4 + shift, 5 + shift, 6 + shift);
    let this = if receiver { 2 } else { recv };
    let base = t;
    let proto_base = |ctor| {
        let bits = intrinsic_bits(realm::prototype_of(ctor), helpers);
        Instruction::I32Const(u32::try_from(bits & 0xffff_ffff).unwrap_or(0).cast_signed())
    };
    wasm!(f; LocalGet(key), I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End);
    emit_is_pointer(&mut f, recv);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(recv), I32WrapI64, LocalTee(o), I32Load8U(m8(0)), I32Const(TYPE_SYMBOL), I32Eq,
        If(BlockType::Empty),
    );
    let bits = intrinsic_bits(SYMBOL_PROTOTYPE, helpers);
    wasm!(f; I32Const(u32::try_from(bits & 0xffff_ffff).unwrap_or(0).cast_signed()), LocalSet(o));
    // A BigInt receiver starts at `%BigInt.prototype%`; without the
    // `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    wasm!(f; End);
    if helpers.bigints() {
        let bits = intrinsic_bits(Intrinsic::BigIntPrototype, helpers);
        wasm!(f;
            LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_BIGINT), I32Eq,
            If(BlockType::Empty),
            I32Const(u32::try_from(bits & 0xffff_ffff).unwrap_or(0).cast_signed()), LocalSet(o),
            End,
        );
    }
    wasm!(f; Else);
    emit_is_number(&mut f, recv);
    wasm!(f;
        If(BlockType::Empty),
        proto_base(BuiltinCtor::Number), LocalSet(o),
        Else,
        LocalGet(recv), I64Const(TRUE_BITS), I64Eq, LocalGet(recv), I64Const(FALSE_BITS), I64Eq, I32Or,
        I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        proto_base(BuiltinCtor::Boolean), LocalSet(o),
        End,
        End,
        Loop(BlockType::Empty),
        LocalGet(o), I32Load8U(m8(0)), LocalSet(t),
    );
    // A proxy on the way takes the rest of the lookup (§6.11).
    emit_if_proxy(&mut f, o, helpers, |f| {
        wasm!(f; LocalGet(o), LocalGet(key), LocalGet(this), Call(helpers.proxy_get()), Return);
    });
    // A typed array answers a numeric key itself, on the receiver or as a
    // prototype; the chain is not consulted.
    emit_if_ta_numeric(&mut f, o, key, i, helpers, |f| {
        wasm!(f; LocalGet(o), LocalGet(i), Call(helpers.ta_get()), Return);
    });
    emit_is_string_or_array_kind(&mut f, t);
    wasm!(f; If(BlockType::Empty));
    emit_exotic_get(&mut f, o, t, key, i, e, p, strings, helpers);
    wasm!(f;
        LocalGet(t), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Empty), proto_base(BuiltinCtor::String), LocalSet(o), End,
        End,
    );
    emit_if_str_exotic(&mut f, o, key, i, helpers, |f| {
        emit_str_exotic_value(f, o, i, helpers);
        wasm!(f; Return);
    });
    wasm!(f;
        LocalGet(o), LocalGet(key), Call(helpers.prop_find), LocalTee(e),
        If(BlockType::Empty),
    );
    if helpers.has_accessors {
        wasm!(f;
            LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_ACCESSOR), I32And,
            If(BlockType::Empty),
            LocalGet(e), I64Load(m64(E_VALUE)), I32WrapI64, I64Load(m64(ACCESSOR_GET_OFFSET)),
            LocalSet(p),
        );
        emit_is_function(&mut f, p, helpers);
        wasm!(f; I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End);
        emit_accessor_call(&mut f, p, this, None, base, helpers);
        wasm!(f; Return, End);
    }
    wasm!(f;
        LocalGet(e), I64Load(m64(E_VALUE)), Return,
        End,
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(p),
    );
    emit_is_pointer(&mut f, p);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        LocalGet(p), I32WrapI64, LocalSet(o),
        Br(0),
        End,
        Unreachable,
        End,
    );
    finish_builder(f)
}

/// `__symbol_get(v: i64, sym: i32) -> i64`: `Get(v, sym)` for the symbol key
/// `sym`, looking only in the tables on `v`'s prototype chain (a primitive's
/// from its realm prototype; `null` / `undefined` have none) that have
/// `HAS_SYMBOL_KEYS`. The consult sites of the well-known symbols (DESIGN.md
/// §6.4) use it so an object that never held a symbol key pays one flag test
/// per chain level. An accessor hit always calls its getter with `this = v`,
/// even when the program builds no accessor of its own (so `__get` omits the
/// dispatch): the realm's `get [@@species]` / `%IteratorPrototype%`
/// `get [@@toStringTag]` are read by builtins alone.
pub(super) fn emit_symbol_get(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_BASE],
        &[ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, ROOT_JS, ROOT_JS],
    );
    let (v, sym, o, p, e, base, next, g) = (0, 1, 2, 3, 4, 5, 6, 7);
    let proto_base = |intrinsic| {
        let bits = intrinsic_bits(intrinsic, helpers);
        Instruction::I32Const(u32::try_from(bits & 0xffff_ffff).unwrap_or(0).cast_signed())
    };
    emit_is_pointer(&mut f, v);
    f.instruction(&Instruction::If(BlockType::Empty));
    wasm!(f;
        LocalGet(v), I32WrapI64, LocalTee(o), I32Load8U(m8(0)), LocalTee(p),
        I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Empty),
    );
    f.instruction(&proto_base(realm::prototype_of(BuiltinCtor::String)));
    wasm!(f; LocalSet(o), End, LocalGet(p), I32Const(TYPE_SYMBOL), I32Eq, If(BlockType::Empty));
    f.instruction(&proto_base(SYMBOL_PROTOTYPE));
    wasm!(f; LocalSet(o), End);
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        wasm!(f; LocalGet(p), I32Const(TYPE_BIGINT), I32Eq, If(BlockType::Empty));
        f.instruction(&proto_base(Intrinsic::BigIntPrototype));
        wasm!(f; LocalSet(o), End);
    }
    wasm!(f; Else);
    emit_is_number(&mut f, v);
    wasm!(f; If(BlockType::Empty));
    f.instruction(&proto_base(realm::prototype_of(BuiltinCtor::Number)));
    wasm!(f;
        LocalSet(o),
        Else,
        LocalGet(v), I64Const(TRUE_BITS), I64Eq, LocalGet(v), I64Const(FALSE_BITS), I64Eq, I32Or,
        I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
    );
    f.instruction(&proto_base(realm::prototype_of(BuiltinCtor::Boolean)));
    wasm!(f;
        LocalSet(o),
        End,
        End,
        Loop(BlockType::Empty),
    );
    // A proxy on the way takes the rest of the lookup (§6.11).
    emit_if_proxy(&mut f, o, helpers, |f| {
        wasm!(f; LocalGet(o), LocalGet(sym), LocalGet(v), Call(helpers.proxy_get()), Return);
    });
    wasm!(f;
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(p),
        If(BlockType::Empty),
        LocalGet(p), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_SYMBOL_KEYS), I32And,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(sym), Call(helpers.prop_find), LocalTee(e),
        If(BlockType::Empty),
        LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_ACCESSOR), I32And,
        If(BlockType::Empty),
        LocalGet(e), I64Load(m64(E_VALUE)), I32WrapI64, I64Load(m64(ACCESSOR_GET_OFFSET)),
        LocalSet(g),
    );
    emit_is_function(&mut f, g, helpers);
    wasm!(f; I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End);
    emit_accessor_call(&mut f, g, v, None, base, helpers);
    wasm!(f;
        Return,
        End,
        LocalGet(e), I64Load(m64(E_VALUE)), Return,
        End,
        End,
        End,
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(next),
    );
    emit_is_pointer(&mut f, next);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        LocalGet(next), I32WrapI64, LocalSet(o),
        Br(0),
        End,
        Unreachable,
        End,
    );
    finish_builder(f)
}

/// `__set(recv: i64, key: i32, v: i64)`: `OrdinarySet` (strict) of the interned
/// `key` on the object-family block `recv`. The first own-or-inherited hit
/// decides: an accessor calls its setter with `this = recv` (a getter-only one
/// throws), a non-writable data property (a `String` wrapper's index
/// included) throws, an own writable one is
/// overwritten; otherwise an own `0b0111` data property is added (a
/// non-extensible object throws). An own overwrite on a watched table sets its
/// dirty bit when the program tracks them (an add does so in `__define`). A
/// throw leaves the exception pending.
pub(super) fn emit_set(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    emit_set_from(SetForm::Set, None, helpers, leaves)
}

/// `__super_set(home: i64, key: i32, v: i64, recv: i64)`: `home.[[Set]](key,
/// v, recv)` (strict), the store of a `super` reference. The lookup of
/// [`emit_set`] starts at `home` (the home object's prototype, an object): an
/// accessor calls its setter with `this = recv` (a getter-only one throws), a
/// non-writable data property throws. A writable data property or a miss
/// writes `recv` instead (`OrdinarySetWithOwnDescriptor`): a primitive `recv`
/// throws; an own table property of `recv` that is an accessor or read-only
/// throws (as do a `String` wrapper's index and a read-only array `length`),
/// a writable one takes the value in place; an exotic own key (an array
/// element or `length`) is updated with `__define_own` of `{value}`, and a
/// missing key is created with `CreateDataProperty` (a non-extensible `recv`
/// throws). A proxy `recv` takes the store through its
/// `getOwnPropertyDescriptor` and `defineProperty` traps, a proxy on the
/// chain through its `set` trap (DESIGN.md §6.11). A throw leaves the
/// exception pending.
pub(super) fn emit_super_set(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    emit_set_from(SetForm::Super, Some(strings), helpers, leaves)
}

/// `__set_bool(target: i64, key: i32, v: i64, recv: i64) -> i32`:
/// `target.[[Set]](key, v, recv)` returning its boolean — the walk of
/// [`emit_super_set`] where every failure (a setter-less accessor, a
/// read-only property, a primitive or refusing receiver, a falsish `set`
/// trap) returns `0` instead of throwing; `1` on success. It backs the
/// trap-less `[[Set]]` of a proxy (DESIGN.md §6.11). A throw (a setter's, a
/// trap's) leaves the exception pending.
pub(super) fn emit_set_bool(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    emit_set_from(SetForm::Bool, Some(strings), helpers, leaves)
}

/// The three bodies of `[[Set]]`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SetForm {
    /// `__set`: the walk starts at the receiver; failures throw.
    Set,
    /// `__super_set`: an explicit receiver; failures throw.
    Super,
    /// `__set_bool`: an explicit receiver; failures return `0`.
    Bool,
}

impl SetForm {
    /// Fail with the `__prop_throw` `mode` for `recv` / `key` (or return `0`).
    fn fail(self, f: &mut impl Sink, recv: u32, key: u32, mode: i32, helpers: Helpers<'_>) {
        if self == Self::Bool {
            wasm!(f; I32Const(0), Return);
        } else {
            emit_prop_throw_return(f, recv, key, mode, helpers);
        }
    }

    /// Return after a success.
    fn ok(self, f: &mut impl Sink) {
        if self == Self::Bool {
            wasm!(f; I32Const(1));
        }
        wasm!(f; Return);
    }

    /// Return the failure value when an exception is pending.
    fn check(self, f: &mut impl Sink) {
        wasm!(f; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty));
        if self == Self::Bool {
            wasm!(f; I32Const(0));
        }
        wasm!(f; Return, End);
    }
}

/// The proxy arm of the `[[Set]]` walk (§6.11): a proxy `q` on the way
/// takes the rest of the store through `__proxy_set`; a falsish result
/// fails (`a` is i32 scratch).
fn emit_set_proxy(
    f: &mut FnBuilder<'_>,
    form: SetForm,
    [q, key, v, this, a]: [u32; 5],
    helpers: Helpers<'_>,
) {
    emit_if_proxy(f, q, helpers, |f| {
        wasm!(f; LocalGet(q), LocalGet(key), LocalGet(v), LocalGet(this), Call(helpers.proxy_set()));
        if form == SetForm::Bool {
            wasm!(f; Return);
        } else {
            wasm!(f; LocalSet(a));
            form.check(f);
            wasm!(f; LocalGet(a), I32Eqz, If(BlockType::Empty));
            form.fail(f, this, key, PROP_THROW_PROXY_FALSISH, helpers);
            wasm!(f; End, Return);
        }
    });
}

/// The accessor hit of the `[[Set]]` walk (entry `e`, attributes `a`): its
/// setter is called with `this` (the owner `q` as callee scratch, `s` the
/// setter), a getter-only accessor fails. Only emitted when the program has
/// accessors.
fn emit_set_accessor(
    f: &mut FnBuilder<'_>,
    form: SetForm,
    [e, a, s, q]: [u32; 4],
    [this, key, v]: [u32; 3],
    helpers: Helpers<'_>,
) {
    if !helpers.has_accessors {
        return;
    }
    wasm!(f;
        LocalGet(a), I32Const(ATTR_ACCESSOR), I32And,
        If(BlockType::Empty),
        LocalGet(e), I64Load(m64(E_VALUE)), I32WrapI64, I64Load(m64(ACCESSOR_SET_OFFSET)),
        LocalSet(s),
    );
    emit_is_function(f, s, helpers);
    wasm!(f; If(BlockType::Empty));
    emit_accessor_call(f, s, this, Some(v), q, helpers);
    wasm!(f; Drop);
    form.ok(f);
    wasm!(f; End);
    form.fail(f, this, key, PROP_THROW_GETTER_ONLY, helpers);
    wasm!(f; End);
}

/// The body of [`emit_set`], [`emit_super_set`] and [`emit_set_bool`] (the
/// last two take an extra receiver param; `strings` carries the static key
/// offsets they need).
fn emit_set_from(
    form: SetForm,
    strings: Option<&StrOffsets>,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let receiver = form != SetForm::Set;
    let mut f = FnBuilder::new(leaves);
    f.param(ROOT_JS);
    f.param(ROOT_BASE);
    f.param(ROOT_JS);
    if receiver {
        f.param(ROOT_JS);
    }
    for class in [
        ROOT_BASE, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, ROOT_JS, ROOT_BASE,
    ] {
        f.local(class); // o, q, e, own, a, s, list
    }
    let shift = u32::from(receiver);
    let (recv, key, v) = (0, 1, 2);
    let (o, q, e, own, a, s, list) = (
        3 + shift,
        4 + shift,
        5 + shift,
        6 + shift,
        7 + shift,
        8 + shift,
        9 + shift,
    );
    let this = if receiver { 3 } else { recv };
    wasm!(f;
        LocalGet(recv), I32WrapI64, LocalTee(o), LocalSet(q),
        I32Const(i32::from(!receiver)), LocalSet(own),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    emit_set_proxy(&mut f, form, [q, key, v, this, a], helpers);
    emit_ta_set_arm(&mut f, form, [q, key, v, this, own, a, e], helpers);
    // A String wrapper's index is a read-only data property.
    emit_if_str_exotic(&mut f, q, key, a, helpers, |f| {
        form.fail(f, this, key, PROP_THROW_READ_ONLY, helpers);
    });
    wasm!(f;
        LocalGet(q), LocalGet(key), Call(helpers.prop_find), LocalTee(e), BrIf(1),
        LocalGet(q), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(s),
    );
    emit_is_pointer(&mut f, s);
    wasm!(f;
        I32Eqz, BrIf(1),
        LocalGet(s), I32WrapI64, LocalSet(q),
        I32Const(0), LocalSet(own),
        Br(0),
        End, End,
        LocalGet(e),
        If(BlockType::Empty),
        LocalGet(e), I32Load(m32(E_ATTRS)), LocalSet(a),
    );
    emit_set_accessor(&mut f, form, [e, a, s, q], [this, key, v], helpers);
    wasm!(f;
        LocalGet(a), I32Const(ATTR_WRITABLE), I32And, I32Eqz,
        If(BlockType::Empty),
    );
    form.fail(&mut f, this, key, PROP_THROW_READ_ONLY, helpers);
    wasm!(f; End);
    let Some(strings) = strings else {
        wasm!(f;
            LocalGet(own),
            If(BlockType::Empty),
            LocalGet(e), LocalGet(v), I64Store(m64(E_VALUE)),
        );
        emit_store_dirty(&mut f, o, a, helpers);
        wasm!(f;
            Return,
            End,
            End,
            LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(NOT_EXTENSIBLE), I32And,
            If(BlockType::Empty),
        );
        emit_prop_throw_return(&mut f, recv, key, PROP_THROW_NOT_EXTENSIBLE, helpers);
        wasm!(f;
            End,
            LocalGet(o), LocalGet(key), LocalGet(v), I32Const(ATTRS_DEFAULT), Call(helpers.define),
            End,
        );
        return finish_builder(f);
    };
    // A writable data property or a miss: the receiver takes the value.
    wasm!(f; End);
    emit_receiver_set(
        &mut f,
        form,
        [this, key, v],
        [o, e, a, list],
        strings,
        helpers,
    );
    if form == SetForm::Bool {
        wasm!(f; I32Const(1));
    }
    wasm!(f; End);
    finish_builder(f)
}

/// The typed-array arm of [`emit_set_from`]'s chain walk at the object in
/// i32 `q` (DESIGN.md §6.3): the first typed array on the way decides a
/// numeric key — the receiver itself (`own` for `__set`; the jsval `this`
/// for the explicit-receiver forms) takes `TypedArraySetElement` of `v`
/// (success, or the form's failure when its conversion throws); on the chain
/// an invalid index is a silent success and a valid one acts as a writable
/// data property found there (`e = 0`, leaving the walk for the receiver
/// path). `a` is i32 scratch.
fn emit_ta_set_arm(
    f: &mut FnBuilder<'_>,
    form: SetForm,
    [q, key, v, this, own, a, e]: [u32; 7],
    helpers: Helpers<'_>,
) {
    emit_if_ta_numeric(f, q, key, a, helpers, |f| {
        if form == SetForm::Set {
            wasm!(f; LocalGet(own));
        } else {
            emit_is_pointer(f, this);
            wasm!(f;
                If(BlockType::Result(ValType::I32)),
                LocalGet(q), LocalGet(this), I32WrapI64, I32Eq,
                Else, I32Const(0), End,
            );
        }
        wasm!(f;
            If(BlockType::Empty),
            LocalGet(q), LocalGet(a), LocalGet(v), Call(helpers.ta_set_value()),
        );
        form.check(f);
        form.ok(f);
        wasm!(f; End);
        emit_ta_valid(f, q, a, helpers);
        wasm!(f; I32Eqz, If(BlockType::Empty));
        form.ok(f);
        wasm!(f; End, I32Const(0), LocalSet(e), Br(3));
    });
}

/// The receiver half of [`emit_super_set`] / [`emit_set_bool`]
/// (`OrdinarySetWithOwnDescriptor` steps 2.b-e): store the jsval `v` under
/// the interned `key` on the jsval `this`, with the i32 scratch locals `o`,
/// `e`, `a` and the rooted `list`. A proxy receiver goes through its
/// `getOwnPropertyDescriptor` and `defineProperty` traps (§6.11).
fn emit_receiver_set(
    f: &mut FnBuilder<'_>,
    form: SetForm,
    [this, key, v]: [u32; 3],
    [o, e, a, list]: [u32; 4],
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    emit_is_object(f, this);
    wasm!(f; I32Eqz, If(BlockType::Empty));
    form.fail(f, this, key, PROP_THROW_PRIMITIVE, helpers);
    wasm!(f; End, LocalGet(this), I32WrapI64, LocalSet(o));
    emit_if_proxy(f, o, helpers, |f| {
        wasm!(f;
            I32Const(0), Call(helpers.new_array()), LocalSet(list),
            LocalGet(this), LocalGet(key), LocalGet(list), Call(helpers.own_prop()), LocalSet(a),
        );
        form.check(f);
        wasm!(f; LocalGet(a), If(BlockType::Result(ValType::I32)));
        // An existing accessor or read-only property refuses; a writable one
        // is redefined with `{value}`.
        wasm!(f;
            LocalGet(list), I32Load(m32(ARRAY_ELEMS_OFFSET)), I64Load(m64(ELEMS_DATA_OFFSET)),
            F64ReinterpretI64, I32TruncSatF64U, LocalTee(a), I32Const(DESC_HAS_GET), I32And,
            If(BlockType::Empty),
        );
        form.fail(f, this, key, PROP_THROW_GETTER_ONLY, helpers);
        wasm!(f; End, LocalGet(a), I32Const(ATTR_WRITABLE), I32And, I32Eqz, If(BlockType::Empty));
        form.fail(f, this, key, PROP_THROW_READ_ONLY, helpers);
        wasm!(f;
            End,
            I32Const(DESC_HAS_VALUE),
            Else,
            I32Const(DESC_DATA_DEFAULT),
            End,
            LocalSet(a),
            LocalGet(o), LocalGet(key), LocalGet(a), LocalGet(v),
            I64Const(UNDEFINED_BITS), I64Const(UNDEFINED_BITS),
            Call(helpers.define_own()), LocalSet(a),
        );
        form.check(f);
        wasm!(f; LocalGet(a), I32Const(DEFINE_OK), I32Ne, If(BlockType::Empty));
        form.fail(f, this, key, PROP_THROW_PROXY_FALSISH, helpers);
        wasm!(f; End);
        form.ok(f);
    });
    emit_if_str_exotic(f, o, key, a, helpers, |f| {
        form.fail(f, this, key, PROP_THROW_READ_ONLY, helpers);
    });
    wasm!(f;
        LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_ARRAY), I32Eq,
        LocalGet(key), I32Const(static_key(strings, INDEX_LENGTH_KEY)), I32Eq, I32And,
        If(BlockType::Empty),
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_LENGTH_READONLY), I32And,
        If(BlockType::Empty),
    );
    form.fail(f, this, key, PROP_THROW_READ_ONLY, helpers);
    wasm!(f;
        End,
        End,
        LocalGet(o), LocalGet(key), Call(helpers.prop_find), LocalTee(e),
        If(BlockType::Empty),
        LocalGet(e), I32Load(m32(E_ATTRS)), LocalSet(a),
    );
    if helpers.has_accessors {
        wasm!(f; LocalGet(a), I32Const(ATTR_ACCESSOR), I32And, If(BlockType::Empty));
        form.fail(f, this, key, PROP_THROW_GETTER_ONLY, helpers);
        wasm!(f; End);
    }
    wasm!(f;
        LocalGet(a), I32Const(ATTR_WRITABLE), I32And, I32Eqz,
        If(BlockType::Empty),
    );
    form.fail(f, this, key, PROP_THROW_READ_ONLY, helpers);
    wasm!(f; End, LocalGet(e), LocalGet(v), I64Store(m64(E_VALUE)));
    emit_store_dirty(f, o, a, helpers);
    form.ok(f);
    // An exotic own key keeps its attributes; a missing one is created.
    wasm!(f;
        End,
        LocalGet(o), LocalGet(key),
        I32Const(DESC_HAS_VALUE), I32Const(DESC_DATA_DEFAULT),
        LocalGet(key), LocalGet(this), Call(helpers.has_own()), Select,
        LocalGet(v), I64Const(UNDEFINED_BITS), I64Const(UNDEFINED_BITS),
        Call(helpers.define_own()), LocalSet(a),
    );
    form.check(f);
    wasm!(f;
        LocalGet(a), I32Const(DEFINE_NOT_EXTENSIBLE), I32Eq,
        If(BlockType::Empty),
    );
    form.fail(f, this, key, PROP_THROW_NOT_EXTENSIBLE, helpers);
    wasm!(f;
        End,
        LocalGet(a), I32Const(DEFINE_REJECT), I32Eq,
        If(BlockType::Empty),
    );
    form.fail(f, this, key, PROP_THROW_READ_ONLY, helpers);
    wasm!(f; End);
}

/// Set the dirty bit of the own table of the object-family block `o` (i32
/// local; `table` is an i32 scratch local) after an in-place store, when the
/// program tracks dirty bits.
fn emit_store_dirty(function: &mut impl Sink, o: u32, table: u32, helpers: Helpers<'_>) {
    if helpers.dirty_tracking {
        wasm!(function; LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalSet(table));
        emit_mark_dirty(function, table);
    }
}

/// `__has(key: i32, obj: i64) -> i32`: `HasProperty` of the interned `key`
/// (`0` = a key never interned, absent everywhere): each object on the way —
/// `obj`, then each `proto` — has it when it is a string or an array owning
/// it exotically (`length`, an in-range index whose store slot is not a
/// hole) or a `String` wrapper owning it (an index), or when its own table
/// has it (an array's named keys, and a `SPARSE` array's elements past its
/// store). A proxy on the way answers with its `has` trap (DESIGN.md §6.11).
/// A primitive `obj` throws the `in` `TypeError` (left pending, result `0`).
pub(super) fn emit_has(strings: &StrOffsets, helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    emit_has_lookup(strings, helpers, false, leaves)
}

/// `__has_own(key: i32, obj: i64) -> i32`: [`emit_has`] without the `proto`
/// walk (`HasOwnProperty`, backing `Object.prototype.hasOwnProperty`).
pub(super) fn emit_has_own(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    emit_has_lookup(strings, helpers, true, leaves)
}

/// Set `o` to the block base on the stack, first returning `0` for a
/// `BigInt`, which has no own properties (and no `props` slot); none exists
/// without the `bigints` gate (DESIGN.md §6.10.9), so the test is left out.
fn set_base_unless_bigint(f: &mut impl Sink, o: u32, helpers: Helpers<'_>) {
    if helpers.bigints() {
        wasm!(f;
            LocalTee(o), I32Load8U(m8(0)), I32Const(TYPE_BIGINT), I32Eq,
            If(BlockType::Empty), I32Const(0), Return, End,
        );
    } else {
        wasm!(f; LocalSet(o));
    }
}

/// The body of [`emit_has`] (`own` = `false`) and [`emit_has_own`].
fn emit_has_lookup(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    own: bool,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE, ROOT_JS],
        &[ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, ROOT_JS, ROOT_BASE],
    );
    let (key, obj, o, t, i, a, p, list) = (0, 1, 2, 3, 4, 5, 6, 7);
    if !own {
        // `key in primitive` is a TypeError.
        emit_is_object(&mut f, obj);
        wasm!(f;
            I32Eqz,
            If(BlockType::Empty),
            LocalGet(obj), LocalGet(obj), I32Const(PROP_THROW_IN), Call(helpers.prop_throw),
            I32Const(0), Return,
            End,
        );
    }
    wasm!(f; LocalGet(key), I32Eqz, If(BlockType::Empty), I32Const(0), Return, End);
    emit_is_pointer(&mut f, obj);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(obj), I32WrapI64,
    );
    set_base_unless_bigint(&mut f, o, helpers);
    wasm!(f;
        Loop(BlockType::Empty),
        LocalGet(o), I32Load8U(m8(0)), LocalSet(t),
    );
    // A proxy on the way answers through its traps (§6.11).
    emit_if_proxy(&mut f, o, helpers, |f| {
        if own {
            wasm!(f;
                I32Const(0), Call(helpers.new_array()), LocalSet(list),
                LocalGet(o), LocalGet(key), LocalGet(list), Call(helpers.proxy_own_prop()), Return,
            );
        } else {
            wasm!(f; LocalGet(o), LocalGet(key), Call(helpers.proxy_has()), Return);
        }
    });
    // A typed array's numeric key is `IsValidIntegerIndex`; the chain is not
    // consulted.
    emit_if_ta_numeric(&mut f, o, key, i, helpers, |f| {
        emit_ta_valid(f, o, i, helpers);
        wasm!(f; Return);
    });
    emit_is_string_or_array_kind(&mut f, t);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(key), I32Const(static_key(strings, INDEX_LENGTH_KEY)), I32Eq,
        If(BlockType::Empty), I32Const(1), Return, End,
    );
    emit_exotic_index(&mut f, key, i, helpers);
    emit_exotic_len(&mut f, o);
    wasm!(f;
        I32LtU,
        If(BlockType::Empty),
        LocalGet(t), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Empty), I32Const(1), Return, End,
    );
    emit_in_store(&mut f, o, i, a);
    wasm!(f; If(BlockType::Empty));
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        I64Load(m64(ELEMS_DATA_OFFSET)), I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty), I32Const(1), Return, End,
        End,
        End,
        LocalGet(t), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Empty), I32Const(0), Return, End,
        End,
    );
    emit_if_str_exotic(
        &mut f,
        o,
        key,
        i,
        helpers,
        |f| wasm!(f; I32Const(1), Return),
    );
    wasm!(f;
        LocalGet(o), LocalGet(key), Call(helpers.prop_find),
        If(BlockType::Empty), I32Const(1), Return, End,
    );
    if own {
        wasm!(f; I32Const(0), Return);
    }
    wasm!(f;
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(p),
    );
    emit_is_pointer(&mut f, p);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(p), I32WrapI64, LocalSet(o),
        Br(0),
        End,
        Unreachable,
        End,
    );
    finish_builder(f)
}

/// `__delete(obj: i64, key: i32, strict: i32) -> i32`: `[[Delete]]` of the
/// own property `key` of an object-family `obj` by tombstoning its entry
/// (key `0`, value `undefined`, `live` decremented); `1` when deleted or
/// absent, `0` when non-configurable — with `strict` set (the `delete`
/// operator, `DeletePropertyOrThrow`) that throws instead (left pending). On
/// an array an in-range index becomes a hole and `length` (non-configurable)
/// refuses; its named keys (and a `SPARSE` array's elements past its store)
/// are table entries. A `String` wrapper's index (non-configurable) refuses.
/// A primitive (a string, symbol or `BigInt` included) is left unchanged
/// (`1`). A proxy asks its `deleteProperty` trap (DESIGN.md §6.11): a
/// falsish result is `0`, or with `strict` the `PROXY_FALSISH` `TypeError`.
/// A delete on a watched table sets its dirty bit when the program tracks
/// them.
pub(super) fn emit_delete(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_BASE, RAW_I32],
        &[ROOT_BASE, RAW_I32, RAW_I32, RAW_I32],
    );
    let (obj, key, strict, o, e, t, i) = (0, 1, 2, 3, 4, 5, 6);
    // Refuse: `0`, or with `strict` the `TypeError` of `mode`.
    let refuse = |f: &mut FnBuilder<'_>, mode: i32| {
        wasm!(f; LocalGet(strict), I32Eqz, If(BlockType::Empty), I32Const(0), Return, End);
        wasm!(f; LocalGet(obj), LocalGet(key));
        emit_box_heap(f);
        wasm!(f; I32Const(mode), Call(helpers.prop_throw), I32Const(0), Return);
    };
    emit_is_pointer(&mut f, obj);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I32Const(1), Return, End,
        LocalGet(key), I32Eqz, If(BlockType::Empty), I32Const(1), Return, End,
        LocalGet(obj), I32WrapI64, LocalTee(o), I32Load8U(m8(0)), LocalTee(t),
        I32Const(TYPE_STRING), I32Eq, LocalGet(t), I32Const(TYPE_SYMBOL), I32Eq, I32Or,
    );
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        wasm!(f; LocalGet(t), I32Const(TYPE_BIGINT), I32Eq, I32Or);
    }
    wasm!(f;
        If(BlockType::Empty), I32Const(1), Return, End,
    );
    emit_if_proxy(&mut f, o, helpers, |f| {
        wasm!(f;
            LocalGet(o), LocalGet(key), Call(helpers.proxy_delete()), LocalTee(e),
            GlobalGet(EXC_PENDING_GLOBAL), I32Or, If(BlockType::Empty), LocalGet(e), Return, End,
        );
        if helpers.namespaces() {
            wasm!(f; LocalGet(o));
            emit_is_namespace(f);
            wasm!(f; If(BlockType::Empty));
            refuse(f, PROP_THROW_DELETE);
            wasm!(f; End);
        }
        refuse(f, PROP_THROW_PROXY_FALSISH);
    });
    // A typed array's valid index is non-configurable; an invalid numeric
    // key has nothing to delete (the table is not touched).
    emit_if_ta_numeric(&mut f, o, key, i, helpers, |f| {
        emit_ta_valid(f, o, i, helpers);
        wasm!(f; If(BlockType::Empty));
        refuse(f, PROP_THROW_DELETE);
        wasm!(f; End, I32Const(1), Return);
    });
    wasm!(f;
        LocalGet(t), I32Const(TYPE_ARRAY), I32Eq,
        If(BlockType::Empty),
        LocalGet(key), I32Const(static_key(strings, INDEX_LENGTH_KEY)), I32Eq,
        If(BlockType::Empty),
    );
    refuse(&mut f, PROP_THROW_DELETE);
    wasm!(f; End);
    emit_exotic_index(&mut f, key, i, helpers);
    wasm!(f;
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), I32LtU,
        If(BlockType::Empty),
    );
    // A store slot (any index of a dense array, `i < cap` of a SPARSE one)
    // becomes a hole; a SPARSE element past the store is a table entry.
    emit_is_sparse(&mut f, o);
    wasm!(f;
        If(BlockType::Result(ValType::I32)),
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(e),
        If(BlockType::Result(ValType::I32)),
        LocalGet(i), LocalGet(e), I32Load(m32(ELEMS_CAP_OFFSET)), I32LtU,
        Else, I32Const(0),
        End,
        Else, I32Const(1),
        End,
        If(BlockType::Empty),
    );
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        I64Const(HOLE_BITS), I64Store(m64(ELEMS_DATA_OFFSET)), I32Const(1), Return,
        End,
        End,
        End,
    );
    // A String wrapper's index is non-configurable.
    emit_if_str_exotic(&mut f, o, key, i, helpers, |f| refuse(f, PROP_THROW_DELETE));
    wasm!(f;
        LocalGet(o), LocalGet(key), Call(helpers.prop_find), LocalTee(e), I32Eqz,
        If(BlockType::Empty), I32Const(1), Return, End,
        LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_CONFIGURABLE), I32And, I32Eqz,
        If(BlockType::Empty),
    );
    refuse(&mut f, PROP_THROW_DELETE);
    wasm!(f;
        End,
        LocalGet(e), I64Const(0), I64Store(m64(0)),
        LocalGet(e), I64Const(UNDEFINED_BITS), I64Store(m64(E_VALUE)),
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(e),
        LocalGet(e), I32Load(m32(P_LIVE)), I32Const(1), I32Sub, I32Store(m32(P_LIVE)),
    );
    if helpers.dirty_tracking {
        emit_mark_dirty(&mut f, e);
    }
    wasm!(f; I32Const(1), End);
    finish_builder(f)
}

/// `__array_set(recv: i64, key: i64, v: i64)`: the slow path of a member store
/// on the array `recv` (the inline path stores an in-range number index). An
/// array index — a number key or a canonical index string (DF9) — takes the
/// element path; `length` is `__array_set_length`; every other key is an
/// ordinary property set (`__set`). A store to a hole or at or past the
/// length first consults the prototype chain (`__proto_set`: an inherited
/// setter or read-only index consumes it). An index at or past the length grows the
/// array densely when `i < len + DENSE_GAP` (store capacity
/// `max(4, 2 * cap, i + 1)`, the gap `len..i` filled with holes, `len = i + 1`);
/// a larger gap makes the array `SPARSE`, and every element store on a
/// `SPARSE` array is `__sparse_set`. A throw leaves the exception pending.
///
/// With `define` this is `__array_define(recv, key, v)`, the array arm of
/// `CreateDataPropertyOrThrow` (result arrays, `defineProperty` of a default
/// element): the prototype chain is never consulted, a `SPARSE` array stores
/// through `__sparse_define`, and a named key is an own `__define`.
pub(super) fn emit_array_set(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    define: bool,
    leaves: &LeafSet,
) -> Function {
    let sparse_store = if define {
        helpers.sparse_define()
    } else {
        helpers.sparse_set()
    };
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_JS, ROOT_JS],
        &[
            ROOT_BASE, RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_F64, RAW_I32,
        ],
    );
    let (recv, key, v) = (0, 1, 2);
    let (o, i, k, len, a, d, j) = (3, 4, 5, 6, 7, 8, 9);
    wasm!(f;
        LocalGet(recv), I32WrapI64, LocalSet(o),
        Block(BlockType::Empty),
    );
    // A number key that is an array index: i = key.
    emit_is_number(&mut f, key);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(key), F64ReinterpretI64, LocalTee(d), F64Const(0.0.into()), F64Ge,
        LocalGet(d), F64Const(f64::from(u32::MAX).into()), F64Lt, I32And,
        LocalGet(d), F64Trunc, LocalGet(d), F64Eq, I32And,
        If(BlockType::Empty), LocalGet(d), I32TruncSatF64U, LocalSet(i), Br(2), End,
        End,
        // Any other key: ToPropertyKey; a canonical index string is the index.
        LocalGet(key), I32Const(1), Call(helpers.to_key), LocalTee(k),
        I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And,
        If(BlockType::Empty), LocalGet(k), Call(helpers.index_value), LocalSet(i), Br(1), End,
        LocalGet(k), I32Const(static_key(strings, INDEX_LENGTH_KEY)), I32Eq,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(v), Call(helpers.array_set_length()), Return,
        End,
    );
    if define {
        wasm!(f;
            LocalGet(o), LocalGet(k), LocalGet(v), I32Const(ATTRS_DEFAULT), Call(helpers.define),
            Return,
        );
    } else {
        wasm!(f; LocalGet(recv), LocalGet(k), LocalGet(v), Call(helpers.set), Return);
    }
    wasm!(f; End);
    // Element `i`: a SPARSE array stores through `__sparse_set`.
    emit_is_sparse(&mut f, o);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(o), LocalGet(i), LocalGet(v), Call(sparse_store), Return,
        End,
        // An own element in range -> store.
        LocalGet(i), LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), LocalTee(len), I32LtU,
        If(BlockType::Empty),
    );
    emit_elem_addr(&mut f, o, i);
    wasm!(f; I64Load(m64(ELEMS_DATA_OFFSET)), I64Const(HOLE_BITS), I64Ne, If(BlockType::Empty));
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        LocalGet(v), I64Store(m64(ELEMS_DATA_OFFSET)), Return,
        End,
        End,
    );
    if !define {
        // A hole or past the length: an inherited setter or read-only index
        // consumes the write, else the own element is created.
        wasm!(f;
            LocalGet(o), LocalGet(i), LocalGet(v), Call(helpers.proto_set()),
            If(BlockType::Empty), Return, End,
        );
    }
    wasm!(f;
        LocalGet(i), LocalGet(len), I32LtU,
        If(BlockType::Empty),
    );
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        LocalGet(v), I64Store(m64(ELEMS_DATA_OFFSET)), Return,
        End,
        // Past the length: dense only below len + DENSE_GAP.
        LocalGet(i), LocalGet(len), I32Const(DENSE_GAP), I32Add, I32GeU,
        If(BlockType::Empty),
    );
    // Too far: the array turns SPARSE and stores the element there.
    emit_sparsify(&mut f, o, j, a);
    wasm!(f;
        LocalGet(o), LocalGet(i), LocalGet(v), Call(sparse_store), Return,
        End,
        LocalGet(o), LocalGet(i), I32Const(1), I32Add, Call(helpers.array_reserve()),
        // Out of memory: no store (design/runtime-memory.md §5.8).
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), Return, End,
        // Fill len..i with holes, then store element i.
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(len), LocalGet(i), I32GeU, BrIf(1),
    );
    emit_elem_addr(&mut f, o, len);
    wasm!(f;
        I64Const(HOLE_BITS), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(len), I32Const(1), I32Add, LocalSet(len),
        Br(0),
        End, End,
    );
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        LocalGet(v), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(o), LocalGet(i), I32Const(1), I32Add, I32Store(m32(ARRAY_LEN_OFFSET)),
        End,
    );
    finish_builder(f)
}

/// Fill the store slots `from..to` (i32 locals; `from` ends at `to`) of the
/// array whose i32 base is in local `o` with holes.
fn emit_fill_holes(function: &mut impl Sink, o: u32, from: u32, to: u32) {
    wasm!(function;
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(from), LocalGet(to), I32GeU, BrIf(1),
    );
    emit_elem_addr(function, o, from);
    wasm!(function;
        I64Const(HOLE_BITS), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(from), I32Const(1), I32Add, LocalSet(from),
        Br(0),
        End, End,
    );
}

/// Mark the dense array whose i32 base is in local `o` `SPARSE`, filling its
/// store slots `len..cap` with holes (every slot of a sparse store is an
/// element or a hole). `j`/`a` are i32 scratch.
fn emit_sparsify(function: &mut impl Sink, o: u32, j: u32, a: u32) {
    wasm!(function;
        LocalGet(o), LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_SPARSE), I32Or,
        I32Store8(m8(FLAGS)),
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(a),
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), LocalSet(j),
        LocalGet(a), I32Load(m32(ELEMS_CAP_OFFSET)), LocalSet(a),
    );
    emit_fill_holes(function, o, j, a);
    wasm!(function; End);
}

/// `__sparse_get(o: i32, i: i32) -> i64`: element `i` of the `SPARSE` array
/// `o`, or [`HOLE_BITS`] when absent — its store slot when `i < cap`, else the
/// value of its own table's array-index key whose value is `i` (an accessor
/// element calls its getter with `this = o`, `undefined` without one).
pub(super) fn emit_sparse_get(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE, RAW_I32],
        &[RAW_I32, RAW_I32, RAW_I32, RAW_I32, ROOT_JS, ROOT_JS],
    );
    let (o, i, a, e, end, k) = (0, 1, 2, 3, 4, 5);
    let (g, this) = (6, 7);
    wasm!(f;
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(a),
        If(BlockType::Empty),
        LocalGet(i), LocalGet(a), I32Load(m32(ELEMS_CAP_OFFSET)), I32LtU,
        If(BlockType::Empty),
    );
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        I64Load(m64(ELEMS_DATA_OFFSET)), Return,
        End,
        End,
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(e), I32Eqz,
        If(BlockType::Empty), I64Const(HOLE_BITS), Return, End,
        LocalGet(e), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(e), I32Add,
        I32Const(P_HEADER), I32Add, LocalSet(end),
        LocalGet(e), I32Const(P_HEADER), I32Add, LocalSet(e),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(e), LocalGet(end), I32GeU, BrIf(1),
        LocalGet(e), I32Load(m32(E_KEY)), LocalTee(k),
        If(BlockType::Empty),
        LocalGet(k), I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And,
        If(BlockType::Empty),
        LocalGet(k), Call(helpers.index_value), LocalGet(i), I32Eq,
        If(BlockType::Empty),
    );
    if helpers.has_accessors {
        wasm!(f;
            LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_ACCESSOR), I32And,
            If(BlockType::Empty),
            LocalGet(e), I64Load(m64(E_VALUE)), I32WrapI64, I64Load(m64(ACCESSOR_GET_OFFSET)),
            LocalSet(g),
        );
        emit_is_function(&mut f, g, helpers);
        wasm!(f; I32Eqz, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End, LocalGet(o));
        emit_box_heap(&mut f);
        wasm!(f; LocalSet(this));
        emit_accessor_call(&mut f, g, this, None, k, helpers);
        wasm!(f; Return, End);
    }
    wasm!(f;
        LocalGet(e), I64Load(m64(E_VALUE)), Return,
        End,
        End,
        End,
        LocalGet(e), I32Const(ENTRY), I32Add, LocalSet(e),
        Br(0),
        End, End,
        I64Const(HOLE_BITS),
        End,
    );
    finish_builder(f)
}

/// `__sparse_set(o: i32, i: i32, v: i64)`: the strict `[[Set]]` of element
/// `i` of the `SPARSE` array `o` — a store slot when `i < cap` (a hole slot
/// after `__proto_set` leaves it to the array), at `i == cap` outside
/// dictionary mode a grown store (`emit_sparse_regrow`, which may make the
/// array dense again), else `__set`
/// of the interned index key `i` (so a read-only or accessor element and a
/// non-extensible array behave as on any object) — then raise `length` to
/// `i + 1` when `i` is at or past it (a push at the maximum length `2^32 - 1`
/// leaves it, since `i + 1` does not fit). Growing an array whose `length`
/// is read-only throws `Cannot add property i, object is not extensible`. A
/// throw leaves the exception pending and changes nothing.
///
/// With `define` this is `__sparse_define(o, i, v)`, the `SPARSE` arm of
/// `__array_define`: no prototype check, and a table element is an own
/// `__define` of the default attributes.
pub(super) fn emit_sparse_set(helpers: Helpers<'_>, define: bool, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE, RAW_I32, ROOT_JS],
        &[
            RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, RAW_I32, RAW_I32,
        ],
    );
    let (o, i, v, a, k) = (0, 1, 2, 3, 4);
    let (cap, j, e, end, m) = (5, 6, 7, 8, 9);
    wasm!(f;
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(a),
        If(BlockType::Result(ValType::I32)), LocalGet(a), I32Load(m32(ELEMS_CAP_OFFSET)), Else, I32Const(0), End,
        LocalTee(cap), LocalGet(i), I32GtU,
        If(BlockType::Empty),
    );
    if !define {
        // A store slot holding a hole is not own: the prototype chain may
        // consume the write.
        emit_elem_addr(&mut f, o, i);
        wasm!(f;
            I64Load(m64(ELEMS_DATA_OFFSET)), I64Const(HOLE_BITS), I64Eq,
            If(BlockType::Empty),
            LocalGet(o), LocalGet(i), LocalGet(v), Call(helpers.proto_set()),
            If(BlockType::Empty), Return, End,
            End,
        );
    }
    emit_elem_addr(&mut f, o, i);
    wasm!(f;
        LocalGet(v), I64Store(m64(ELEMS_DATA_OFFSET)),
        Else,
    );
    emit_sparse_regrow(&mut f, helpers, define, [o, i, v, a, cap, j, e, end, m, k]);
    wasm!(f;
        LocalGet(i), Call(helpers.index_string), Call(helpers.intern), LocalSet(k),
        LocalGet(i), LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), I32GeU,
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_LENGTH_READONLY), I32And, I32Const(0), I32Ne,
        I32And,
        If(BlockType::Empty),
        LocalGet(o),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalGet(k));
    emit_box_heap(&mut f);
    wasm!(f;
        I32Const(PROP_THROW_NOT_EXTENSIBLE), Call(helpers.prop_throw), Return,
        End,
    );
    if define {
        wasm!(f; LocalGet(o), LocalGet(k), LocalGet(v), I32Const(ATTRS_DEFAULT), Call(helpers.define));
    } else {
        wasm!(f; LocalGet(o));
        emit_box_heap(&mut f);
        wasm!(f; LocalGet(k), LocalGet(v), Call(helpers.set));
    }
    wasm!(f;
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), Return, End,
        End,
        LocalGet(i), LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), I32GeU,
        LocalGet(i), I32Const(-1), I32Ne, I32And,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(i), I32Const(1), I32Add, I32Store(m32(ARRAY_LEN_OFFSET)),
        End,
        End,
    );
    finish_builder(f)
}

/// The re-densify arm of `__sparse_set` / `__sparse_define` (DESIGN.md
/// §5.4), entered when element `i` is past the store (`cap`, `0` without
/// one): a store at `i == cap` on a `SPARSE` array outside dictionary mode
/// extends the store instead of adding a table key. `__array_reserve(o, i +
/// 1)` grows it to `cap'`, the slots `min(len, cap)..cap'` become holes, and
/// every array-index table key in `cap..cap'` moves into its slot (outside
/// dictionary mode an index key is a default data property, so the slot
/// represents it exactly). Then element `i` is stored (without `define`, an
/// absent one first offers the write to `__proto_set`), `length` rises past
/// `i`, and once `cap' >= length` no index key is left in the table and the
/// array is dense again (`SPARSE` cleared). Returns from the helper when it
/// applies (or on out of memory, with nothing stored), else falls through.
/// The locals are `[o, i, v, a, cap, j, e, end, m, k]`; `a` and the last
/// five are scratch.
fn emit_sparse_regrow(
    f: &mut FnBuilder<'_>,
    helpers: Helpers<'_>,
    define: bool,
    locals: [u32; 10],
) {
    let [o, i, v, a, cap, j, e, end, m, k] = locals;
    wasm!(f;
        LocalGet(i), LocalGet(cap), I32Eq,
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_DICTIONARY), I32And, I32Eqz, I32And,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(i), I32Const(1), I32Add, Call(helpers.array_reserve()),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), Return, End,
        // Hole the slots min(len, cap)..cap' the copy did not carry; j ends
        // at cap'.
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), LocalTee(j),
        LocalGet(cap), LocalGet(j), LocalGet(cap), I32LtU, Select, LocalSet(j),
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), I32Load(m32(ELEMS_CAP_OFFSET)), LocalSet(end),
    );
    emit_fill_holes(f, o, j, end);
    // Fold the table's index keys in cap..cap' into their slots.
    wasm!(f;
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(a),
        If(BlockType::Empty),
        LocalGet(a), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(a), I32Add,
        I32Const(P_HEADER), I32Add, LocalSet(end),
        LocalGet(a), I32Const(P_HEADER), I32Add, LocalSet(e),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(e), LocalGet(end), I32GeU, BrIf(1),
        LocalGet(e), I32Load(m32(E_KEY)), LocalTee(k),
        If(BlockType::Empty),
        LocalGet(k), I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And,
        If(BlockType::Empty),
        LocalGet(k), Call(helpers.index_value), LocalTee(m), LocalGet(cap), I32GeU,
        LocalGet(m), LocalGet(j), I32LtU, I32And,
        If(BlockType::Empty),
    );
    emit_elem_addr(f, o, m);
    wasm!(f;
        LocalGet(e), I64Load(m64(E_VALUE)), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(e), I64Const(0), I64Store(m64(0)),
        LocalGet(e), I64Const(UNDEFINED_BITS), I64Store(m64(E_VALUE)),
        LocalGet(a), LocalGet(a), I32Load(m32(P_LIVE)), I32Const(1), I32Sub, I32Store(m32(P_LIVE)),
        End,
        End,
        End,
        LocalGet(e), I32Const(ENTRY), I32Add, LocalSet(e),
        Br(0),
        End, End,
        End,
    );
    if !define {
        // An absent element: the prototype chain may consume the write.
        emit_elem_addr(f, o, i);
        wasm!(f;
            I64Load(m64(ELEMS_DATA_OFFSET)), I64Const(HOLE_BITS), I64Eq,
            If(BlockType::Empty),
            LocalGet(o), LocalGet(i), LocalGet(v), Call(helpers.proto_set()),
            If(BlockType::Empty), Return, End,
            End,
        );
    }
    emit_elem_addr(f, o, i);
    wasm!(f;
        LocalGet(v), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(i), LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), I32GeU,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(i), I32Const(1), I32Add, I32Store(m32(ARRAY_LEN_OFFSET)),
        End,
        // The store covers the length: dense again.
        LocalGet(j), LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), I32GeU,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(!ARRAY_SPARSE), I32And,
        I32Store8(m8(FLAGS)),
        End,
        Return,
        End,
    );
}

/// `__protos_indexless(o: i32) -> i32`: `1` when nothing on the `proto`
/// chain of the object-family block `o` can hold an integer-index property —
/// no prototype is an array outside dictionary mode or a `String` wrapper and
/// none has a table flagged `HAS_INDEX_KEYS` and none is a proxy — so every
/// index `o` does not own
/// is absent; else `0`. A dictionary-mode array (`%Array.prototype%`) keeps
/// every element in its table, so its table flag covers it. The builtins'
/// array fast paths that read a hole as absent run only under it.
pub(super) fn emit_protos_indexless(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE], &[ROOT_JS, RAW_I32]);
    let (o, p, t) = (0, 1, 2);
    wasm!(f;
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(p),
        Loop(BlockType::Empty),
    );
    emit_is_pointer(&mut f, p);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I32Const(1), Return, End,
        LocalGet(p), I32WrapI64, LocalTee(o), I32Load8U(m8(0)), I32Const(TYPE_ARRAY), I32Eq,
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_DICTIONARY), I32And, I32Eqz, I32And,
    );
    if helpers.proxies() {
        // A proxy may answer any index (§6.11).
        wasm!(f; LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_PROXY), I32Eq, I32Or);
    }
    emit_is_string_wrapper(&mut f, o);
    wasm!(f; I32Or);
    // A typed-array prototype answers its own indices (DESIGN.md §6.3).
    if helpers.has_binary() {
        wasm!(f; LocalGet(o), I32Load8U(m8(0)), I32Const(TYPE_TYPEDARRAY), I32Eq, I32Or);
    }
    wasm!(f;
        If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(t),
        If(BlockType::Empty),
        LocalGet(t), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_INDEX_KEYS), I32And,
        If(BlockType::Empty), I32Const(0), Return, End,
        End,
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(p),
        Br(0),
        End,
        Unreachable,
        End,
    );
    finish_builder(f)
}

/// `__proto_elem(o: i32, i: i32) -> i64`: element `i` of the object-family
/// block `o` that `o` does not own (an array hole, or an index at or past its
/// length), read through the `proto` chain: [`HOLE_BITS`] when
/// `HasProperty(o, i)` is false (at once under `__protos_indexless`), else
/// `Get(o, i)` (an inherited getter runs with `this = o`; its throw is left
/// pending). Every element read that meets a hole goes through here.
pub(super) fn emit_proto_elem(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_BASE, RAW_I32], &[ROOT_BASE]);
    let (o, i, k) = (0, 1, 2);
    wasm!(f;
        LocalGet(o), Call(helpers.protos_indexless()),
        If(BlockType::Empty), I64Const(HOLE_BITS), Return, End,
        LocalGet(i), Call(helpers.index_string), Call(helpers.intern), LocalTee(k),
        LocalGet(o),
    );
    emit_box_heap(&mut f);
    wasm!(f;
        Call(helpers.has), I32Eqz,
        If(BlockType::Empty), I64Const(HOLE_BITS), Return, End,
        LocalGet(o),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalGet(k), Call(helpers.get), End);
    finish_builder(f)
}

/// `__proto_set(o: i32, i: i32, v: i64) -> i32`: the inherited half of the
/// strict `OrdinarySet` of element `i` that the array `o` does not own (a
/// hole, or an index at or past its length). The first prototype owning `i`
/// (an array's present store element, else a table entry) decides: an
/// accessor calls its setter with `this = o` (a getter-only one throws), a
/// read-only data property throws, and the result is `1` — the write is
/// consumed (a throw left pending). A writable data property, no owner at
/// all, or `__protos_indexless(o)` (checked first) yield `0`: the caller
/// creates the own element.
pub(super) fn emit_proto_set(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_BASE, RAW_I32, ROOT_JS],
        &[ROOT_BASE, ROOT_BASE, RAW_I32, ROOT_JS, ROOT_JS],
    );
    let (o, i, v) = (0, 1, 2);
    let (k, q, e, p, recv) = (3, 4, 5, 6, 7);
    wasm!(f;
        LocalGet(o), Call(helpers.protos_indexless()),
        If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(i), Call(helpers.index_string), Call(helpers.intern), LocalSet(k),
        LocalGet(o),
    );
    emit_box_heap(&mut f);
    wasm!(f;
        LocalSet(recv),
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(p),
        Loop(BlockType::Empty),
    );
    emit_is_pointer(&mut f, p);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(p), I32WrapI64, LocalTee(q),
    );
    // A proxy prototype consumes the store through its `set` trap (§6.11).
    if helpers.proxies() {
        wasm!(f; Drop);
    }
    emit_if_proxy(&mut f, q, helpers, |f| {
        wasm!(f;
            LocalGet(q), LocalGet(k), LocalGet(v), LocalGet(recv), Call(helpers.proxy_set()),
            GlobalGet(EXC_PENDING_GLOBAL), I32Or, If(BlockType::Empty), I32Const(1), Return, End,
            I32Const(1),
        );
        emit_prop_throw_return(f, recv, k, PROP_THROW_PROXY_FALSISH, helpers);
    });
    if helpers.proxies() {
        wasm!(f; LocalGet(q));
    }
    // A typed-array prototype decides (DESIGN.md §6.3): a valid index is a
    // writable data property there (the own element is created), an invalid
    // one a silent success.
    if helpers.has_binary() {
        wasm!(f; LocalSet(q), LocalGet(q), I32Load8U(m8(0)), I32Const(TYPE_TYPEDARRAY), I32Eq, If(BlockType::Empty));
        emit_ta_valid(&mut f, q, i, helpers);
        wasm!(f; I32Eqz, Return, End, LocalGet(q));
    }
    wasm!(f;
        // A present store element of an array prototype is a writable data
        // property (an attributed one lives in a dictionary array's table).
        I32Load8U(m8(0)), I32Const(TYPE_ARRAY), I32Eq,
        If(BlockType::Empty),
        LocalGet(i), LocalGet(q), I32Load(m32(ARRAY_LEN_OFFSET)), I32LtU,
        LocalGet(q), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(e), I32Const(0), I32Ne, I32And,
        If(BlockType::Empty),
        LocalGet(i), LocalGet(e), I32Load(m32(ELEMS_CAP_OFFSET)), I32LtU,
        If(BlockType::Empty),
    );
    emit_elem_addr(&mut f, q, i);
    wasm!(f;
        I64Load(m64(ELEMS_DATA_OFFSET)), I64Const(HOLE_BITS), I64Ne,
        If(BlockType::Empty), I32Const(0), Return, End,
        End,
        End,
        End,
    );
    // A String wrapper's index is a read-only data property.
    emit_if_str_exotic(&mut f, q, k, e, helpers, |f| {
        wasm!(f; I32Const(1));
        emit_prop_throw_return(f, recv, k, PROP_THROW_READ_ONLY, helpers);
    });
    wasm!(f;
        LocalGet(q), LocalGet(k), Call(helpers.prop_find), LocalTee(e),
        If(BlockType::Empty),
    );
    if helpers.has_accessors {
        wasm!(f;
            LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_ACCESSOR), I32And,
            If(BlockType::Empty),
            LocalGet(e), I64Load(m64(E_VALUE)), I32WrapI64, I64Load(m64(ACCESSOR_SET_OFFSET)),
            LocalSet(p),
        );
        emit_is_function(&mut f, p, helpers);
        wasm!(f; If(BlockType::Empty));
        emit_accessor_call(&mut f, p, recv, Some(v), q, helpers);
        wasm!(f; Drop, I32Const(1), Return, End, I32Const(1));
        emit_prop_throw_return(&mut f, recv, k, PROP_THROW_GETTER_ONLY, helpers);
        wasm!(f; End);
    }
    wasm!(f;
        LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_WRITABLE), I32And, I32Eqz,
        If(BlockType::Empty), I32Const(1),
    );
    emit_prop_throw_return(&mut f, recv, k, PROP_THROW_READ_ONLY, helpers);
    wasm!(f;
        End,
        I32Const(0), Return,
        End,
        LocalGet(q), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(p),
        Br(0),
        End,
        Unreachable,
        End,
    );
    finish_builder(f)
}

/// `__array_set_length(o: i32, v: i64)`: the `length` write `o.length = v` on
/// the array `o` (`ArraySetLength`). A read-only `length` throws `Cannot
/// assign to read only property 'length'` before any conversion (the
/// `OrdinarySet` check). `n = ToUint32(v)`, then `ToNumber(v)` again (two
/// conversions of a non-number); an abrupt one propagates, and when the
/// second `!= n` it raises the `RangeError` "Invalid array length" (left
/// pending); both change nothing. A `length` a conversion made read-only
/// then throws the same `TypeError`. A shrink (`n < len`)
/// turns the slots `n..len` into holes and keeps the store (so a regrowth and
/// a GC walk see no stale element); a `SPARSE` array also drops its index
/// keys `>= n`, except that a non-configurable element `k >= n` stops the
/// deletion: the length becomes `k + 1` (the highest such `k`) and `Cannot
/// delete property 'k'` is left pending. Outside dictionary mode a `SPARSE`
/// array whose new length is within its store (`n <= cap`) is dense again. A
/// dense growth past the length fills holes densely while `n - 1 < len +
/// DENSE_GAP` and otherwise makes the array `SPARSE` without allocating the
/// gap: the store keeps the written prefix, the tail is holes past it, and a
/// later fill from the store's end re-densifies it (`__sparse_set`). Then
/// `len = n`.
#[allow(clippy::too_many_lines)] // one straight-line helper body
pub(super) fn emit_array_set_length(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let (o, v) = (0, 1);
    // The error object is built in the shared helper scratch layout after the
    // two params; this helper's own locals follow it.
    let scratch = 2;
    let base = scratch + 26;
    let mut f = helper_builder(leaves, &[ROOT_BASE, ROOT_JS], &[]);
    declare_error_scratch(&mut f);
    // `k` aliases the integer `j`, so neither is rooted: no key is held
    // across a safepoint here.
    f.locals(9, RAW_I32);
    f.locals(2, RAW_F64);
    let (n, len, a, cap, j, e, end) = (
        base,
        base + 1,
        base + 2,
        base + 3,
        base + 4,
        base + 5,
        base + 6,
    );
    let (m, stopped) = (base + 7, base + 8);
    let (d, x) = (base + 9, base + 10);
    let k = j;
    let length_key = static_key(strings, INDEX_LENGTH_KEY);
    // Walk the live array-index entries of the table in `a` (nonzero): `body`
    // runs with the entry address in `e` and its key in `k`.
    let index_entries = |f: &mut FnBuilder<'_>, body: &dyn Fn(&mut FnBuilder<'_>)| {
        wasm!(f;
            LocalGet(a), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(a), I32Add,
            I32Const(P_HEADER), I32Add, LocalSet(end),
            LocalGet(a), I32Const(P_HEADER), I32Add, LocalSet(e),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(e), LocalGet(end), I32GeU, BrIf(1),
            LocalGet(e), I32Load(m32(E_KEY)), LocalTee(k),
            If(BlockType::Empty),
            LocalGet(k), I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And,
            If(BlockType::Empty),
        );
        body(f);
        wasm!(f;
            End,
            End,
            LocalGet(e), I32Const(ENTRY), I32Add, LocalSet(e),
            Br(0),
            End, End,
        );
    };
    // A read-only `length` rejects any write.
    let read_only = |f: &mut FnBuilder<'_>| {
        wasm!(f;
            LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_LENGTH_READONLY), I32And,
            If(BlockType::Empty),
            LocalGet(o),
        );
        emit_box_heap(f);
        wasm!(f;
            I64Const(HEAP_BITS | i64::from(length_key)),
            I32Const(PROP_THROW_READ_ONLY), Call(helpers.prop_throw), Return,
            End,
        );
    };
    read_only(&mut f);
    // x = ToNumber(v) (for `ToUint32`), d = ToNumber(v); `n = ToUint32(x)`
    // must equal `d`.
    emit_is_number(&mut f, v);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(v), F64ReinterpretI64, LocalTee(x), LocalSet(d),
        Else,
        LocalGet(v), Call(helpers.to_number),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), Return, End,
        F64ReinterpretI64, LocalSet(x),
        LocalGet(v), Call(helpers.to_number),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), Return, End,
        F64ReinterpretI64, LocalSet(d),
        End,
        // ToUint32(x) = t - 2^32 * floor(t / 2^32), t = trunc(x) (NaN /
        // infinities saturate to 0).
        LocalGet(x), F64Trunc,
        LocalGet(x), F64Trunc, F64Const((1.0 / 4_294_967_296.0).into()), F64Mul,
        F64Floor, F64Const(4_294_967_296.0.into()), F64Mul, F64Sub,
        I32TruncSatF64U, LocalTee(n),
        F64ConvertI32U, LocalGet(d), F64Ne,
        If(BlockType::Empty),
    );
    let error = IrNode::error_object(
        ErrorKind::RangeError,
        Some(IrNode::Str(ARRAY_LENGTH_MSG.into())),
        IrNode::Str(ARRAY_LENGTH_STACK.into()),
    );
    emit_node(&error, &mut f, scratch, strings, helpers);
    emit_set_exc_value(&mut f, helpers);
    wasm!(f;
        I32Const(1), GlobalSet(EXC_PENDING_GLOBAL),
        I32Const(0), GlobalSet(CF_KIND_GLOBAL),
        Return,
        End,
    );
    // A conversion may have made `length` read-only.
    read_only(&mut f);
    wasm!(f;
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), LocalSet(len),
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(a),
        If(BlockType::Result(ValType::I32)), LocalGet(a), I32Load(m32(ELEMS_CAP_OFFSET)), Else, I32Const(0), End,
        LocalSet(cap),
    );
    // SPARSE: a shrink first raises n past the highest non-configurable
    // element at or above it, then holes the store slots n..min(len, cap) and
    // drops the index keys >= n; the length is set either way.
    emit_is_sparse(&mut f, o);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(n), LocalGet(len), I32LtU,
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(a),
        If(BlockType::Empty),
        LocalGet(n), LocalSet(stopped),
    );
    index_entries(&mut f, &|f| {
        wasm!(f;
            LocalGet(k), Call(helpers.index_value), LocalTee(m), LocalGet(n), I32GeU,
            LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_CONFIGURABLE), I32And, I32Eqz,
            I32And,
            If(BlockType::Empty), LocalGet(m), I32Const(1), I32Add, LocalSet(n), End,
        );
    });
    wasm!(f;
        LocalGet(n), LocalGet(stopped), I32Ne, LocalSet(stopped),
        End,
        LocalGet(n), LocalSet(j),
        LocalGet(len), LocalGet(cap), LocalGet(len), LocalGet(cap), I32LtU, Select, LocalSet(end),
    );
    emit_fill_holes(&mut f, o, j, end);
    wasm!(f;
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalTee(a),
        If(BlockType::Empty),
    );
    index_entries(&mut f, &|f| {
        wasm!(f;
            LocalGet(k), Call(helpers.index_value), LocalGet(n), I32GeU,
            If(BlockType::Empty),
            LocalGet(e), I64Const(0), I64Store(m64(0)),
            LocalGet(e), I64Const(UNDEFINED_BITS), I64Store(m64(E_VALUE)),
            LocalGet(a), LocalGet(a), I32Load(m32(P_LIVE)), I32Const(1), I32Sub, I32Store(m32(P_LIVE)),
            End,
        );
    });
    wasm!(f;
        End,
        End,
        LocalGet(o), LocalGet(n), I32Store(m32(ARRAY_LEN_OFFSET)),
        // Outside dictionary mode a length within the store leaves no index
        // key in the table: dense again.
        LocalGet(n), LocalGet(cap), I32LeU,
        LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(ARRAY_DICTIONARY), I32And, I32Eqz, I32And,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(o), I32Load8U(m8(FLAGS)), I32Const(!ARRAY_SPARSE), I32And,
        I32Store8(m8(FLAGS)),
        End,
        LocalGet(stopped),
        If(BlockType::Empty),
        LocalGet(o),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalGet(n), I32Const(1), I32Sub, Call(helpers.index_string), Call(helpers.intern));
    emit_box_heap(&mut f);
    wasm!(f;
        I32Const(PROP_THROW_DELETE), Call(helpers.prop_throw),
        End,
        Return,
        End,
        // Dense shrink (or no change): hole the slots n..len.
        LocalGet(n), LocalGet(len), I32LeU,
        If(BlockType::Empty),
        LocalGet(n), LocalSet(j),
    );
    emit_fill_holes(&mut f, o, j, len);
    wasm!(f;
        LocalGet(o), LocalGet(n), I32Store(m32(ARRAY_LEN_OFFSET)), Return,
        End,
        // Dense growth below len + DENSE_GAP, else SPARSE.
        LocalGet(n), I32Const(1), I32Sub,
        LocalGet(len), I32Const(DENSE_GAP), I32Add,
        I32LtU,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(n), Call(helpers.array_reserve()),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), Return, End,
        LocalGet(len), LocalSet(j),
    );
    emit_fill_holes(&mut f, o, j, n);
    wasm!(f; Else);
    emit_sparsify(&mut f, o, j, a);
    wasm!(f;
        End,
        LocalGet(o), LocalGet(n), I32Store(m32(ARRAY_LEN_OFFSET)),
        End,
    );
    finish_builder(f)
}

/// `__own_keys(obj: i64, mode: i32) -> i64`: a fresh array of `obj`'s own
/// string keys in own-key order (2.6) — integer keys ascending (only when the
/// table has `HAS_INDEX_KEYS`), then the other keys in slot order — filtered
/// to the enumerable ones unless `mode` is [`OWN_ALL`] or [`OWN_ALL_KEYS`],
/// and mapped to values ([`OWN_VALUES`]) or `[key, value]` pairs
/// ([`OWN_ENTRIES`]). Symbol keys are skipped, except that [`OWN_ALL_KEYS`]
/// appends them after the string keys and [`OWN_SYMBOLS`] lists only them
/// (both in slot order, the walk skipped when the table lacks
/// `HAS_SYMBOL_KEYS`; private names are never listed). A string lists its indices, a `String` wrapper its
/// indices before its table keys; an array its present
/// (non-hole) store indices, then its table keys (a `SPARSE` array's elements
/// past the store sort first as integer keys); a primitive has no own keys.
///
/// Values / entries follow `EnumerableOwnProperties` (ECMA-262 7.3.23): the
/// key list is taken once, then each key is re-checked as own and enumerable
/// (`__own_enum`) when visited, so a getter that deletes a later key or makes
/// it non-enumerable drops it. Only a getter can change the object between
/// the snapshot and a visit, so the re-check runs only when the own table
/// holds an accessor entry (a string, a store element and a data property
/// run no code).
#[allow(clippy::too_many_lines)] // one straight-line helper body
pub(super) fn emit_own_keys(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, RAW_I32],
        &[
            ROOT_BASE, RAW_I32, RAW_I32, ROOT_BASE, RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32,
            RAW_I32, RAW_I32, ROOT_JS, ROOT_JS, RAW_I32, RAW_I32,
        ],
    );
    let (obj, mode) = (0, 1);
    let (o, t, n, out, j, p, e, end, k, i, x) = (2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
    let (kv, val) = (13, 14);
    // `w`: the values/entries write index; `recheck`: the table has an accessor.
    let (w, recheck) = (15, 16);
    let new_array = helpers.new_array();
    // include(e) = key != 0 && (mode is ALL / SYMBOLS / ALL_KEYS || attrs & ENUMERABLE)
    let include = |f: &mut FnBuilder<'_>| {
        wasm!(f;
            LocalGet(e), I32Load(m32(E_KEY)), LocalTee(k), I32Const(0), I32Ne,
            LocalGet(mode), I32Const(OWN_ALL), I32GeS,
            LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_ENUMERABLE), I32And,
            I32Const(0), I32Ne, I32Or,
            I32And,
        );
    };
    // is_index(k) = (has_index & ARRAY_INDEX flag of k), with has_index in `x`.
    let is_index = |f: &mut FnBuilder<'_>| {
        wasm!(f; LocalGet(k), I32Load8U(m8(FLAGS)), I32Const(STR_ARRAY_INDEX), I32And, LocalGet(x), I32And);
    };
    // is_symbol(k): the key block's kind byte is TYPE_SYMBOL.
    let is_symbol = |f: &mut FnBuilder<'_>| {
        wasm!(f; LocalGet(k), I32Load8U(m8(0)), I32Const(TYPE_SYMBOL), I32Eq);
    };
    // has_symbols(p): the table `p` has HAS_SYMBOL_KEYS.
    let has_symbols = |f: &mut FnBuilder<'_>| {
        wasm!(f; LocalGet(p), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_SYMBOL_KEYS), I32And);
    };
    // Walk the entries: e = p + 16 .. end.
    let entry_loop_head = |f: &mut FnBuilder<'_>| {
        wasm!(f;
            LocalGet(p), I32Const(P_HEADER), I32Add, LocalSet(e),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(e), LocalGet(end), I32GeU, BrIf(1),
        );
    };
    let entry_loop_tail = |f: &mut FnBuilder<'_>| {
        wasm!(f;
            LocalGet(e), I32Const(ENTRY), I32Add, LocalSet(e),
            Br(0),
            End, End,
        );
    };
    // Append each included symbol key of the table `p` (`end` set) to out[j..];
    // a private name is never listed (§7.6).
    let symbol_pass = |f: &mut FnBuilder<'_>| {
        entry_loop_head(f);
        include(f);
        is_symbol(f);
        wasm!(f; LocalGet(k));
        emit_is_private_key(f);
        wasm!(f; I32Eqz, I32And, I32And, If(BlockType::Empty));
        emit_elem_addr(f, out, j);
        wasm!(f; LocalGet(k));
        emit_box_heap(f);
        wasm!(f;
            I64Store(m64(ELEMS_DATA_OFFSET)),
            LocalGet(j), I32Const(1), I32Add, LocalSet(j),
            End,
        );
        entry_loop_tail(f);
    };

    // A non-heap value or a BigInt (no `props` slot) has no own keys.
    emit_is_pointer(&mut f, obj);
    wasm!(f; I32Eqz);
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut f, obj);
        wasm!(f; I32Or);
    }
    wasm!(f;
        If(BlockType::Empty), I32Const(0), Call(new_array),
    );
    emit_box_heap(&mut f);
    wasm!(f;
        Return, End,
        LocalGet(obj), I32WrapI64, LocalTee(o), I32Load8U(m8(0)), LocalSet(t),
    );
    // A proxy lists its keys through its traps (§6.11).
    emit_if_proxy(&mut f, o, helpers, |f| {
        wasm!(f; LocalGet(o), LocalGet(mode), Call(helpers.proxy_own_keys()), Return);
    });
    wasm!(f;
        I32Const(0), LocalSet(j),
        // OWN_SYMBOLS: only a table with HAS_SYMBOL_KEYS has any.
        LocalGet(mode), I32Const(OWN_SYMBOLS), I32Eq,
        If(BlockType::Empty),
        LocalGet(t), I32Const(TYPE_STRING), I32Ne,
        If(BlockType::Result(ValType::I32)), LocalGet(o), I32Load(m32(OBJ_PROPS)), Else, I32Const(0), End,
        LocalTee(p),
        If(BlockType::Result(ValType::I32)),
    );
    has_symbols(&mut f);
    wasm!(f;
        Else, I32Const(0), End,
        I32Eqz,
        If(BlockType::Empty), I32Const(0), Call(new_array),
    );
    emit_box_heap(&mut f);
    wasm!(f;
        Return, End,
        LocalGet(p), I32Load(m32(P_LIVE)), Call(new_array), LocalSet(out),
        LocalGet(p), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(p), I32Add,
        I32Const(P_HEADER), I32Add, LocalSet(end),
    );
    symbol_pass(&mut f);
    wasm!(f;
        LocalGet(out), LocalGet(j), I32Store(m32(ARRAY_LEN_OFFSET)),
        LocalGet(out),
    );
    emit_box_heap(&mut f);
    wasm!(f;
        Return, End,
    );
    // The index keys `0..n` (as decimal strings) into `out[j..]`, skipping
    // holes when `skip_holes`.
    let index_keys = |f: &mut FnBuilder<'_>, skip_holes: bool| {
        wasm!(f;
            I32Const(0), LocalSet(i),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
        );
        if skip_holes {
            emit_elem_addr(f, o, i);
            wasm!(f; I64Load(m64(ELEMS_DATA_OFFSET)), I64Const(HOLE_BITS), I64Ne, If(BlockType::Empty));
        }
        emit_elem_addr(f, out, j);
        wasm!(f; LocalGet(i), Call(helpers.index_string));
        emit_box_heap(f);
        wasm!(f;
            I64Store(m64(ELEMS_DATA_OFFSET)),
            LocalGet(j), I32Const(1), I32Add, LocalSet(j),
        );
        if skip_holes {
            wasm!(f; End);
        }
        wasm!(f;
            LocalGet(i), I32Const(1), I32Add, LocalSet(i),
            Br(0),
            End, End,
        );
    };
    wasm!(f;
        LocalGet(t), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(STR_LEN_OFFSET)), LocalTee(n), Call(new_array), LocalSet(out),
    );
    index_keys(&mut f, false);
    wasm!(f;
        Else,
        LocalGet(o), I32Load(m32(OBJ_PROPS)), LocalSet(p),
        LocalGet(t), I32Const(TYPE_ARRAY), I32Eq,
        If(BlockType::Empty),
        // An array: room for every element plus every live table entry. A
        // SPARSE array's store part is `0..min(len, cap)` (its other elements
        // are table keys).
        LocalGet(o), I32Load(m32(ARRAY_LEN_OFFSET)), LocalSet(n),
    );
    emit_is_sparse(&mut f, o);
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(o), I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalTee(i),
        If(BlockType::Result(ValType::I32)), LocalGet(i), I32Load(m32(ELEMS_CAP_OFFSET)), Else, I32Const(0), End,
        LocalTee(i), LocalGet(n), LocalGet(i), LocalGet(n), I32LtU, Select, LocalSet(n),
        End,
        LocalGet(n),
        LocalGet(p), I32Load(m32(P_LIVE)), I32Const(0), LocalGet(p), Select, I32Add,
        Call(new_array), LocalSet(out),
    );
    index_keys(&mut f, true);
    wasm!(f;
        Else,
    );
    // A String wrapper lists its virtual indices `0..n` first, as does a
    // typed array (its current length, DESIGN.md §6.3).
    emit_is_string_wrapper(&mut f, o);
    wasm!(f;
        If(BlockType::Result(ValType::I32)),
        LocalGet(o), I64Load(m64(u64::from(abi::WRAPPER_VALUE_OFFSET))), I32WrapI64,
        I32Load(m32(STR_LEN_OFFSET)),
        Else,
    );
    if helpers.has_binary() {
        wasm!(f;
            LocalGet(t), I32Const(TYPE_TYPEDARRAY), I32Eq,
            If(BlockType::Result(ValType::I32)),
            LocalGet(o), Call(helpers.ta_length()),
            Else, I32Const(0), End,
        );
    } else {
        wasm!(f; I32Const(0));
    }
    wasm!(f;
        End,
        LocalTee(n), I32Eqz,
        LocalGet(p), I32Eqz, I32And,
        If(BlockType::Empty), I32Const(0), Call(new_array),
    );
    emit_box_heap(&mut f);
    wasm!(f;
        Return, End,
        LocalGet(n),
        LocalGet(p), I32Load(m32(P_LIVE)), I32Const(0), LocalGet(p), Select, I32Add,
        Call(new_array), LocalSet(out),
    );
    index_keys(&mut f, false);
    wasm!(f;
        End,
        LocalGet(p),
        If(BlockType::Empty),
        LocalGet(p), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(p), I32Add,
        I32Const(P_HEADER), I32Add, LocalSet(end),
        LocalGet(p), I32Load8U(m8(P_TFLAGS)), I32Const(HAS_INDEX_KEYS), I32And,
        I32Const(0), I32Ne, I32Const(STR_ARRAY_INDEX), I32Mul, LocalSet(x),
        LocalGet(x),
        If(BlockType::Empty),
    );
    // Pass 1: insertion-sort the included index keys by value into out[0..j].
    entry_loop_head(&mut f);
    include(&mut f);
    is_index(&mut f);
    wasm!(f;
        I32Const(0), I32Ne, I32And,
        If(BlockType::Empty),
        LocalGet(j), LocalSet(i),
        LocalGet(k), Call(helpers.index_value), LocalSet(n),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), I32Eqz, BrIf(1),
    );
    // if index_value(out[i - 1]) <= n: break; else out[i] = out[i - 1].
    wasm!(f; LocalGet(out), I32Load(m32(ARRAY_ELEMS_OFFSET)),
        LocalGet(i), I32Const(1), I32Sub, I32Const(3), I32Shl, I32Add,
        I64Load(m64(ELEMS_DATA_OFFSET)), LocalTee(kv), I32WrapI64, Call(helpers.index_value),
        LocalGet(n), I32LeU, BrIf(1),
    );
    emit_elem_addr(&mut f, out, i);
    wasm!(f;
        LocalGet(kv), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(i), I32Const(1), I32Sub, LocalSet(i),
        Br(0),
        End, End,
    );
    emit_elem_addr(&mut f, out, i);
    wasm!(f; LocalGet(k));
    emit_box_heap(&mut f);
    wasm!(f;
        I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(j), I32Const(1), I32Add, LocalSet(j),
        End,
    );
    entry_loop_tail(&mut f);
    wasm!(f; End);
    // Pass 2: the other included string keys in slot order.
    entry_loop_head(&mut f);
    include(&mut f);
    is_index(&mut f);
    wasm!(f; I32Eqz, I32And);
    is_symbol(&mut f);
    wasm!(f;
        I32Eqz, I32And,
        If(BlockType::Empty),
    );
    emit_elem_addr(&mut f, out, j);
    wasm!(f; LocalGet(k));
    emit_box_heap(&mut f);
    wasm!(f;
        I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(j), I32Const(1), I32Add, LocalSet(j),
        End,
    );
    entry_loop_tail(&mut f);
    // Pass 3 (OWN_ALL_KEYS): the symbol keys in slot order.
    wasm!(f; LocalGet(mode), I32Const(OWN_ALL_KEYS), I32Eq);
    has_symbols(&mut f);
    wasm!(f; I32Const(0), I32Ne, I32And, If(BlockType::Empty));
    symbol_pass(&mut f);
    wasm!(f;
        End,
        End,
        LocalGet(out), LocalGet(j), I32Store(m32(ARRAY_LEN_OFFSET)),
        End,
        // Values / entries: map each key in place, compacting out the keys
        // the visit-time re-check drops.
        LocalGet(mode), I32Const(OWN_VALUES), I32Eq,
        LocalGet(mode), I32Const(OWN_ENTRIES), I32Eq, I32Or,
        If(BlockType::Empty),
        // recheck = the own table (a string has none: p == 0) has a live
        // accessor entry.
        LocalGet(p),
        If(BlockType::Empty),
    );
    entry_loop_head(&mut f);
    wasm!(f;
        LocalGet(e), I32Load(m32(E_KEY)), I32Const(0), I32Ne,
        LocalGet(e), I32Load(m32(E_ATTRS)), I32Const(ATTR_ACCESSOR), I32And, I32Const(0), I32Ne,
        I32And,
        If(BlockType::Empty), I32Const(1), LocalSet(recheck), Br(2), End,
    );
    entry_loop_tail(&mut f);
    wasm!(f;
        End,
        I32Const(0), LocalSet(i),
        I32Const(0), LocalSet(w),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(j), I32GeU, BrIf(1),
    );
    emit_elem_addr(&mut f, out, i);
    wasm!(f;
        I64Load(m64(ELEMS_DATA_OFFSET)), LocalSet(kv),
        // Re-check: kv = the interned key; not own and enumerable now -> skip.
        LocalGet(recheck),
        If(BlockType::Empty),
        LocalGet(kv), I32Const(1), Call(helpers.to_key),
        I64ExtendI32U, I64Const(HEAP_BITS), I64Or, LocalSet(kv),
        LocalGet(obj), LocalGet(kv), I32WrapI64, Call(helpers.own_enum()),
        I32Eqz,
        If(BlockType::Empty),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(2),
        End,
        End,
        LocalGet(t), I32Const(TYPE_STRING), I32Eq,
        If(BlockType::Result(ValType::I64)),
        LocalGet(o), LocalGet(i), Call(helpers.str_index),
    );
    emit_box_heap(&mut f);
    // An array's element key (a fresh, uninterned index string) loads the
    // element; a table key (and, under the re-check, every key) goes through
    // `__get`.
    wasm!(f;
        Else,
        LocalGet(t), I32Const(TYPE_ARRAY), I32Eq,
    );
    if helpers.has_binary() {
        // A typed array's index key (a fresh string) reads its element.
        wasm!(f; LocalGet(t), I32Const(TYPE_TYPEDARRAY), I32Eq, I32Or);
    }
    wasm!(f;
        LocalGet(recheck), I32Eqz, I32And,
        If(BlockType::Result(ValType::I32)),
        LocalGet(kv), I32WrapI64, Call(helpers.index_value), LocalTee(n), I32Const(-1), I32Ne,
        Else, I32Const(0),
        End,
        If(BlockType::Result(ValType::I64)),
    );
    if helpers.has_binary() {
        wasm!(f;
            LocalGet(t), I32Const(TYPE_TYPEDARRAY), I32Eq,
            If(BlockType::Result(ValType::I64)),
            LocalGet(o), LocalGet(n), Call(helpers.ta_get()),
        );
        if helpers.bigints() {
            // A `BigInt` element read allocates; out of memory leaves the
            // `RangeError` pending: return the list as it stands (the
            // caller propagates) before the placeholder value is stored.
            wasm!(f; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), LocalGet(out));
            emit_box_heap(&mut f);
            wasm!(f; Return, End);
        }
        wasm!(f; Else);
        emit_elem_load(&mut f, o, n, helpers.sparse_get());
        wasm!(f; End);
    } else {
        emit_elem_load(&mut f, o, n, helpers.sparse_get());
    }
    wasm!(f;
        Else,
        LocalGet(obj), LocalGet(kv), I32WrapI64, Call(helpers.get),
        End,
        End,
        LocalSet(val),
        LocalGet(mode), I32Const(OWN_ENTRIES), I32Eq,
        If(BlockType::Empty),
        I32Const(2), Call(new_array), LocalTee(x),
        I32Load(m32(ARRAY_ELEMS_OFFSET)), LocalGet(kv), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(x), I32Load(m32(ARRAY_ELEMS_OFFSET)),
        LocalGet(val), I64Store(m64(ELEMS_DATA_OFFSET + 8)),
        LocalGet(x),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalSet(val), End);
    emit_elem_addr(&mut f, out, w);
    wasm!(f;
        LocalGet(val), I64Store(m64(ELEMS_DATA_OFFSET)),
        LocalGet(w), I32Const(1), I32Add, LocalSet(w),
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(out), LocalGet(w), I32Store(m32(ARRAY_LEN_OFFSET)),
        End,
        LocalGet(out),
    );
    emit_box_heap(&mut f);
    wasm!(f; End);
    finish_builder(f)
}

/// Push `1` when the i64 jsval in local `needle` is an element of the array
/// whose base is in i32 local `arr`, else `0` (`i`/`n` are i32 scratch).
pub(super) fn emit_array_contains(function: &mut impl Sink, arr: u32, needle: u32, i: u32, n: u32) {
    wasm!(function;
        LocalGet(arr), I32Load(m32(ARRAY_LEN_OFFSET)), LocalSet(n),
        I32Const(0), LocalSet(i),
        Block(BlockType::Result(ValType::I32)), Loop(BlockType::Empty),
        I32Const(0), LocalGet(i), LocalGet(n), I32GeU, BrIf(1), Drop,
    );
    emit_elem_addr(function, arr, i);
    wasm!(function;
        I64Load(m64(ELEMS_DATA_OFFSET)), LocalGet(needle), I64Eq,
        If(BlockType::Empty), I32Const(1), Br(2), End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End,
        Unreachable,
        End,
    );
}

/// The locals of `for_in_keys`: o, ks, n, i, j, m, out, seen, cur, k, cursor.
const FOR_IN_LOCALS: [LocalClass; 11] = [
    ROOT_BASE, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, RAW_I32, ROOT_JS, ROOT_JS, ROOT_JS, ROOT_JS,
    RAW_I32,
];

/// The prescan of `__for_in_keys`: `j` = whether some prototype of the
/// object `o` may contribute a key — a string/array (exotic keys), a proxy
/// (§6.11), or a table holding a live enumerable entry; a proxy `o` always
/// takes the walk. `cur`, `m`, `i`, `n`, `cursor` are scratch.
fn emit_for_in_prescan(
    f: &mut FnBuilder<'_>,
    [o, cur, j, m, i, n, cursor]: [u32; 7],
    helpers: Helpers<'_>,
) {
    wasm!(f;
        LocalGet(o), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(cur),
        // j = whether some prototype may contribute a key: a string/array
        // (exotic keys), a proxy (§6.11), or a table holding a live
        // enumerable entry. A proxy `obj` always takes the walk.
        I32Const(0), LocalSet(j),
    );
    emit_if_proxy(f, o, helpers, |f| wasm!(f; I32Const(1), LocalSet(j)));
    wasm!(f; Block(BlockType::Empty), Loop(BlockType::Empty));
    if helpers.proxies() {
        wasm!(f; LocalGet(j), BrIf(1));
    }
    emit_is_pointer(f, cur);
    wasm!(f;
        I32Eqz, BrIf(1),
        LocalGet(cur), I32WrapI64, LocalTee(m), I32Load8U(m8(0)), LocalSet(i),
    );
    if helpers.proxies() {
        wasm!(f;
            LocalGet(i), I32Const(TYPE_PROXY), I32Eq,
            If(BlockType::Empty), I32Const(1), LocalSet(j), Br(2), End,
        );
    }
    emit_is_string_or_array_kind(f, i);
    if helpers.has_binary() {
        // A typed array's indices are exotic keys too (DESIGN.md §6.3).
        wasm!(f; LocalGet(i), I32Const(TYPE_TYPEDARRAY), I32Eq, I32Or);
    }
    wasm!(f;
        If(BlockType::Empty), I32Const(1), LocalSet(j), Br(2), End,
        LocalGet(m), I32Load(m32(OBJ_PROPS)), LocalTee(n),
        If(BlockType::Empty),
        LocalGet(n), I32Load(m32(P_COUNT)), I32Const(4), I32Shl, LocalGet(n), I32Add,
        I32Const(P_HEADER), I32Add, LocalSet(i),
        LocalGet(n), I32Const(P_HEADER), I32Add, LocalSet(cursor),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(cursor), LocalGet(i), I32GeU, BrIf(1),
        LocalGet(cursor), I32Load(m32(E_KEY)), I32Const(0), I32Ne,
        LocalGet(cursor), I32Load(m32(E_ATTRS)), I32Const(ATTR_ENUMERABLE), I32And, I32Const(0), I32Ne,
        I32And,
        If(BlockType::Empty), I32Const(1), LocalSet(j), Br(5), End,
        LocalGet(cursor), I32Const(ENTRY), I32Add, LocalSet(cursor),
        Br(0),
        End, End,
        End,
        LocalGet(m), I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(cur),
        Br(0),
        End, End,
    );
}

/// `__for_in_keys(obj: i64) -> i64`: the `for-in` key snapshot — `obj`'s own
/// enumerable string keys, then each prototype's enumerable keys not already
/// seen (a key seen at a nearer level, enumerable or not, shadows it). An
/// object whose prototypes have no enumerable property (an ordinary object
/// over `%Object.prototype%`) is just its own keys. A proxy level lists its
/// keys through its `ownKeys` and `getOwnPropertyDescriptor` traps, and the
/// next level is its `getPrototypeOf` trap's result (DESIGN.md §6.11; a
/// throw leaves the exception pending).
pub(super) fn emit_for_in_keys(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS], &FOR_IN_LOCALS);
    let obj = 0;
    let (o, ks, n, i, j, m) = (1, 2, 3, 4, 5, 6);
    let (out, seen, cur, k) = (7, 8, 9, 10);
    let cursor = 11;
    let new_array = helpers.new_array();
    // A primitive (a symbol or BigInt included) has no enumerable keys of its own or on
    // its prototype chain.
    emit_is_pointer(&mut f, obj);
    wasm!(f;
        If(BlockType::Result(ValType::I32)),
        LocalGet(obj), I32WrapI64, LocalTee(o), I32Load8U(m8(0)), LocalTee(i),
        I32Const(TYPE_SYMBOL), I32Ne,
    );
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    if helpers.bigints() {
        wasm!(f; LocalGet(i), I32Const(TYPE_BIGINT), I32Ne, I32And);
    }
    wasm!(f;
        Else, I32Const(0), End,
        If(BlockType::Empty),
    );
    emit_is_string_or_array_kind(&mut f, i);
    wasm!(f;
        I32Eqz,
        If(BlockType::Empty),
    );
    emit_for_in_prescan(&mut f, [o, cur, j, m, i, n, cursor], helpers);
    wasm!(f;
        LocalGet(j),
        If(BlockType::Empty),
        I32Const(0), Call(new_array),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalSet(out), I32Const(0), Call(new_array));
    emit_box_heap(&mut f);
    wasm!(f;
        LocalSet(seen),
        LocalGet(obj), LocalSet(cur),
        Block(BlockType::Empty), Loop(BlockType::Empty),
    );
    emit_is_pointer(&mut f, cur);
    wasm!(f;
        I32Eqz, BrIf(1),
        LocalGet(cur), I32Const(OWN_ALL), Call(helpers.own_keys), I32WrapI64, LocalTee(ks),
    );
    if helpers.proxies() {
        // A trap may throw (§6.11).
        wasm!(f;
            GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        );
    }
    wasm!(f;
        I32Load(m32(ARRAY_LEN_OFFSET)), LocalSet(n),
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
    );
    emit_elem_addr(&mut f, ks, i);
    wasm!(f; I64Load(m64(ELEMS_DATA_OFFSET)), LocalSet(k), LocalGet(seen), I32WrapI64, LocalSet(o));
    emit_array_contains(&mut f, o, k, j, m);
    wasm!(f;
        I32Eqz,
        If(BlockType::Empty),
        LocalGet(o), LocalGet(k), Call(helpers.array_push), Drop,
        // An exotic index key (a fresh string) is interned for the check.
        LocalGet(cur), LocalGet(k), I32Const(1), Call(helpers.to_key), Call(helpers.own_enum()),
        If(BlockType::Empty),
        LocalGet(out), I32WrapI64, LocalGet(k), Call(helpers.array_push), Drop,
        End,
    );
    if helpers.proxies() {
        wasm!(f; GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End);
    }
    wasm!(f;
        End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
    );
    if helpers.proxies() {
        // The next level is `[[GetPrototypeOf]]` (a proxy's trap, §6.11).
        wasm!(f;
            LocalGet(cur), Call(helpers.get_proto()), LocalSet(cur),
            GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        );
    } else {
        wasm!(f; LocalGet(cur), I32WrapI64, I64Load(m64(OBJ_PROTO_OFFSET)), LocalSet(cur));
    }
    wasm!(f;
        Br(0),
        End, End,
        LocalGet(out), Return,
        End,
        End,
        End,
        LocalGet(obj), I32Const(OWN_KEYS), Call(helpers.own_keys),
        End,
    );
    finish_builder(f)
}

/// `__copy_data(dst: i64, src: i64, excl: i64) -> i64`: `CopyDataProperties`
/// (ECMA-262 7.3.25) — defines (`CreateDataProperty`) on the object `dst`
/// each own enumerable property of `src` (string keys in own-key order, then
/// symbol keys) whose key is not an element of the `excl` array of property
/// keys, reading each value through `[[Get]]` (a getter runs), and returns
/// `dst`. A primitive or nullish `src` has no own keys except a string's
/// indices. An object source re-checks each key as own and enumerable when
/// visited (a getter may delete or hide a later key); a string's indices are
/// always enumerable.
pub(super) fn emit_copy_data(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_JS, ROOT_JS],
        &[
            ROOT_BASE, ROOT_BASE, RAW_I32, RAW_I32, ROOT_BASE, RAW_I32, RAW_I32, RAW_I32, ROOT_JS,
        ],
    );
    let (out, src, excl) = (0, 1, 2);
    let (dst, ks, n, i, x, j, m, obj) = (3, 4, 5, 6, 7, 8, 9, 10);
    let k = 11;
    shake::note_listed_values(helpers);
    wasm!(f; LocalGet(out), I32WrapI64, LocalSet(dst));
    emit_is_object(&mut f, src);
    wasm!(f;
        LocalSet(obj),
        LocalGet(src), I32Const(OWN_ALL_KEYS), Call(helpers.own_keys), I32WrapI64, LocalTee(ks),
        I32Load(m32(ARRAY_LEN_OFFSET)), LocalSet(n),
        LocalGet(excl), I32WrapI64, LocalSet(x),
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
    );
    emit_elem_addr(&mut f, ks, i);
    wasm!(f;
        I64Load(m64(ELEMS_DATA_OFFSET)), I32Const(1), Call(helpers.to_key), LocalTee(j),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalSet(k));
    if helpers.proxies() {
        // A key not excluded that is (still) own and enumerable is copied;
        // the exclusion test comes first (a proxy source observes the
        // `[[GetOwnProperty]]`, §6.11).
        emit_array_contains(&mut f, x, k, j, m);
        wasm!(f;
            I32Eqz,
            If(BlockType::Empty),
            LocalGet(obj),
            If(BlockType::Result(ValType::I32)),
            LocalGet(src), LocalGet(k), I32WrapI64, Call(helpers.own_enum()),
            Else, I32Const(1), End,
            If(BlockType::Empty),
        );
    } else {
        // Push whether the key is (still) own and enumerable.
        wasm!(f;
            LocalGet(obj),
            If(BlockType::Result(ValType::I32)),
            LocalGet(src), LocalGet(j), Call(helpers.own_enum()),
            Else, I32Const(1), End,
        );
        emit_array_contains(&mut f, x, k, j, m);
        wasm!(f; I32Eqz, I32And, If(BlockType::Empty));
    }
    wasm!(f;
        LocalGet(dst), LocalGet(k), I32WrapI64,
        LocalGet(src), LocalGet(k), I32WrapI64, Call(helpers.get),
        I32Const(ATTRS_DEFAULT), Call(helpers.define),
        End,
    );
    if helpers.proxies() {
        // A trap may throw: stop at once (§6.11).
        wasm!(f;
            End,
            GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), LocalGet(out), Return, End,
        );
    }
    wasm!(f;
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(out),
        End,
    );
    finish_builder(f)
}

/// The header word mask and value of a private-name key block (DESIGN.md
/// §7.6): kind byte `TYPE_SYMBOL` with `SYMBOL_FLAG_PRIVATE` set.
const PRIVATE_KEY_MASK: i32 = 0xFF | (abi::SYMBOL_FLAG_PRIVATE as i32) << 16;
/// See [`PRIVATE_KEY_MASK`].
const PRIVATE_KEY_WORD: i32 = TYPE_SYMBOL | (abi::SYMBOL_FLAG_PRIVATE as i32) << 16;

/// Replace the i32 key block address on the stack with `1` when it is a
/// private name, else `0`.
pub(super) fn emit_is_private_key(function: &mut impl Sink) {
    wasm!(function;
        I32Load(m32(0)), I32Const(PRIVATE_KEY_MASK), I32And, I32Const(PRIVATE_KEY_WORD), I32Eq,
    );
}

/// Set i32 local `e` to the own entry of the jsval in i64 local `o` keyed by
/// the private name in i32 local `key`, or `0`: a primitive, or an object
/// without a table (a `LAZY` function holds no private entry, so it is not
/// materialized), has none.
fn emit_private_entry(function: &mut impl Sink, o: u32, key: u32, e: u32, helpers: Helpers<'_>) {
    wasm!(function; I32Const(0), LocalSet(e));
    emit_is_object(function, o);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(o), I32WrapI64, I32Load(m32(OBJ_PROPS)),
        If(BlockType::Empty),
        LocalGet(o), I32WrapI64, LocalGet(key), Call(helpers.prop_find), LocalSet(e),
        End,
        End,
    );
}

/// Raise the `__prop_throw` `TypeError` of `mode` naming the static `"#x"`
/// string in i32 local `name` (the receiver jsval in i64 local `o`).
fn emit_private_throw(
    function: &mut impl Sink,
    o: u32,
    name: u32,
    mode: i32,
    helpers: Helpers<'_>,
) {
    wasm!(function; LocalGet(o), LocalGet(name));
    emit_box_heap(function);
    wasm!(function; I32Const(mode), Call(helpers.prop_throw));
}

/// `__private_find(o: i64, key: i32) -> i32`: `1` iff `o` is an object whose
/// own table holds the private name `key` (no prototype walk).
pub(super) fn emit_private_find(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_BASE], &[RAW_I32]);
    let (o, key, e) = (0, 1, 2);
    emit_private_entry(&mut f, o, key, e, helpers);
    wasm!(f; LocalGet(e), I32Const(0), I32Ne, End);
    finish_builder(f)
}

/// `__private_add(o: i64, key: i32, v: i64, attrs: i32, name: i32)`:
/// `PrivateFieldAdd` of the private name `key` to the object `o` — a present
/// entry throws `Cannot initialize #x twice on the same object`, else
/// `__define` appends it (skipping its not-extensible check for a private
/// key).
pub(super) fn emit_private_add(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(
        leaves,
        &[ROOT_JS, ROOT_BASE, ROOT_JS, RAW_I32, RAW_I32],
        &[],
    );
    let (o, key, v, attrs, name) = (0, 1, 2, 3, 4);
    wasm!(f;
        LocalGet(o), LocalGet(key), Call(helpers.private_find()),
        If(BlockType::Empty),
    );
    emit_private_throw(&mut f, o, name, PROP_THROW_PRIVATE_INIT, helpers);
    wasm!(f;
        Return,
        End,
        LocalGet(o), I32WrapI64, LocalGet(key), LocalGet(v), LocalGet(attrs), Call(helpers.define),
        End,
    );
    finish_builder(f)
}

/// `__private_get(o: i64, key: i32, name: i32) -> i64`: the value of the
/// private field `key` of `o`; absent (a primitive included) throws `Cannot
/// read private member #x from an object whose class did not declare it`.
pub(super) fn emit_private_get(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_BASE, RAW_I32], &[RAW_I32]);
    let (o, key, name, e) = (0, 1, 2, 3);
    emit_private_entry(&mut f, o, key, e, helpers);
    wasm!(f; LocalGet(e), I32Eqz, If(BlockType::Empty));
    emit_private_throw(&mut f, o, name, PROP_THROW_PRIVATE_READ, helpers);
    wasm!(f;
        I64Const(UNDEFINED_BITS), Return,
        End,
        LocalGet(e), I64Load(m64(E_VALUE)),
        End,
    );
    finish_builder(f)
}

/// `__private_set(o: i64, key: i32, v: i64, name: i32) -> i64`: replace the
/// value of the private field `key` of `o` (its attrs ignored) and return
/// `v`; absent throws `Cannot write private member #x to an object whose
/// class did not declare it`.
pub(super) fn emit_private_set(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_BASE, ROOT_JS, RAW_I32], &[RAW_I32]);
    let (o, key, v, name, e) = (0, 1, 2, 3, 4);
    emit_private_entry(&mut f, o, key, e, helpers);
    wasm!(f; LocalGet(e), I32Eqz, If(BlockType::Empty));
    emit_private_throw(&mut f, o, name, PROP_THROW_PRIVATE_WRITE, helpers);
    wasm!(f;
        LocalGet(v), Return,
        End,
        LocalGet(e), LocalGet(v), I64Store(m64(E_VALUE)),
        LocalGet(v),
        End,
    );
    finish_builder(f)
}

/// Push `1` when the jsval in i64 local `o` holds the private brand in i64
/// local `brand` (DESIGN.md §7.6), else `0`: a private symbol (a field or the
/// instance brand) is an own entry of `o`; any other brand (a static member's
/// class, or `undefined` before the class value exists) must be `o` itself,
/// an object.
fn emit_private_has(function: &mut impl Sink, o: u32, brand: u32, helpers: Helpers<'_>) {
    emit_is_symbol(function, brand);
    wasm!(function;
        If(BlockType::Result(ValType::I32)),
        LocalGet(o), LocalGet(brand), I32WrapI64, Call(helpers.private_find()),
        Else,
    );
    emit_is_object(function, o);
    wasm!(function;
        LocalGet(o), LocalGet(brand), I64Eq, I32And,
        End,
    );
}

/// `__private_brand(o: i64, v: i64, brand: i64, name: i32, mode: i32) ->
/// i64`: the brand check of a private method or accessor access — `o` lacking
/// `brand` ([`emit_private_has`]) raises the `__prop_throw` `TypeError` of
/// `mode` (the read or write message) naming the static `"#x"` in `name`.
/// Returns `v`.
pub(super) fn emit_private_brand(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_JS, ROOT_JS, RAW_I32, RAW_I32], &[]);
    let (o, v, brand, name, mode) = (0, 1, 2, 3, 4);
    emit_private_has(&mut f, o, brand, helpers);
    wasm!(f; I32Eqz, If(BlockType::Empty), LocalGet(o), LocalGet(name));
    emit_box_heap(&mut f);
    wasm!(f;
        LocalGet(mode), Call(helpers.prop_throw),
        End,
        LocalGet(v),
        End,
    );
    finish_builder(f)
}

/// `__private_in(o: i64, brand: i64, name: i32) -> i64`: `#x in o` — a
/// non-object `o` throws `Cannot use 'in' operator to search for '#x' in
/// <String(o)>` (the `key` built as `"#x' in " + String(o)`); else whether `o`
/// holds `brand` ([`emit_private_has`]), as a boolean jsval.
pub(super) fn emit_private_in(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_JS, RAW_I32], &[]);
    let (o, brand, name) = (0, 1, 2);
    emit_is_object(&mut f, o);
    wasm!(f;
        I32Eqz,
        If(BlockType::Empty),
        LocalGet(o),
        LocalGet(name), I32Const(static_key(strings, PRIVATE_IN_MID)), Call(helpers.concat),
    );
    let mark = f.temp_mark();
    f.root_temp(TempClass::Base);
    wasm!(f;
        LocalGet(o), Call(helpers.msg_str()),
        Call(helpers.concat),
    );
    f.release_temps(mark);
    emit_box_heap(&mut f);
    wasm!(f;
        I32Const(PROP_THROW_PRIVATE_IN), Call(helpers.prop_throw),
        I64Const(FALSE_BITS), Return,
        End,
        I64Const(TRUE_BITS), I64Const(FALSE_BITS),
    );
    emit_private_has(&mut f, o, brand, helpers);
    wasm!(f; Select, End);
    finish_builder(f)
}
