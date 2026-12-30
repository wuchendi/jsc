//! Module namespace exotic objects (ECMA-262 §10.4.6, DESIGN.md §7.11).
//!
//! A namespace is a [`abi::TYPE_PROXY`] block of class
//! [`abi::PROXY_CLASS_NAMESPACE`], so every property helper already hands it
//! to a `__proxy_<m>` helper, whose first arm is one of this file's. Its
//! target slot holds the *table*, a sealed null-prototype object with one
//! property per export whose value is the binding's cell (a live binding),
//! plus the `@@toStringTag` string; its handler slot holds the array of its
//! keys in `[[OwnPropertyKeys]]` order.

#[allow(clippy::wildcard_imports)]
use super::*;

/// The table slot.
const TABLE: u64 = abi::PROXY_TARGET_OFFSET as u64;
/// The key array slot.
const KEYS: u64 = abi::PROXY_HANDLER_OFFSET as u64;

/// The texts of the `ReferenceError` of a binding read
/// in its TDZ, around its name.
const TDZ: [&str; 2] = ["Cannot access '", "' before initialization"];

/// The static strings of this file.
pub(in crate::emit) fn namespace_strings() -> impl Iterator<Item = &'static str> {
    TDZ.into_iter()
        .chain(["ReferenceError: ", "Module", render::OPEN_NAMESPACE])
        .chain([render::UNINITIALIZED])
}

/// `__ns_new(table: i64, keys: i64) -> i64`: the namespace object over the
/// fresh object `table` (export name → cell) and the array `keys` of its
/// names in code unit order. Seals `table`, gives it its `@@toStringTag` and
/// lists that symbol last in `keys`; `table` has no prototype from then on. `undefined` when out of memory.
pub(in crate::emit) fn emit_ns_new(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_JS], &[ROOT_BASE]);
    let (table, keys, b) = (0, 1, 2);
    let tag = realm::symbol_addr(realm::WellKnown::ToStringTag, helpers);
    let tag_bits = HEAP_BITS | i64::from(tag.cast_unsigned());
    let namespace = i32::from(abi::PROXY_CLASS_NAMESPACE) << 24;
    let store = |f: &mut FnBuilder<'_>, offset: u32, value: Instruction<'static>| {
        wasm!(f; LocalGet(b));
        f.instruction(&value);
        wasm!(f; I64Store(m64(u64::from(offset))));
    };
    wasm!(f;
        LocalGet(table), I32WrapI64, I64Const(NULL_BITS), I64Store(m64(u64::from(abi::OBJ_PROTO_OFFSET))),
        LocalGet(table), I32WrapI64, I32Const(tag),
        I64Const(HEAP_BITS | i64::from(static_key(strings, "Module"))),
        I32Const(0), Call(helpers.define),
        LocalGet(keys), I32WrapI64, I64Const(tag_bits), Call(helpers.array_push), Drop,
        LocalGet(table), I32Const(INTEGRITY_SEALED), Call(helpers.set_integrity()), Drop,
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
    );
    emit_alloc_const(&mut f, helpers, abi::PROXY_BLOCK_SIZE.cast_signed());
    wasm!(f;
        LocalTee(b), I32Const(proxy::TYPE_PROXY | namespace), I32Store(m32(0)),
    );
    store(
        &mut f,
        abi::OBJ_PROTO_OFFSET,
        Instruction::I64Const(NULL_BITS),
    );
    store(
        &mut f,
        abi::FUNC_ENV_OFFSET,
        Instruction::I64Const(UNDEFINED_BITS),
    );
    store(
        &mut f,
        abi::PROXY_TARGET_OFFSET,
        Instruction::LocalGet(table),
    );
    store(
        &mut f,
        abi::PROXY_HANDLER_OFFSET,
        Instruction::LocalGet(keys),
    );
    wasm!(f; LocalGet(b));
    emit_box_heap(&mut f);
    wasm!(f; End);
    finish_builder(f)
}

/// `__ns_value(v: i64, key: i32) -> i64`: the value the table entry `v` of
/// the interned `key` stands for: a cell's content (a `ReferenceError` while
/// it is in its TDZ), anything else (the `@@toStringTag` string,
/// `undefined`) itself.
pub(in crate::emit) fn emit_ns_value(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    let mut f = helper_builder(leaves, &[ROOT_JS, ROOT_BASE], &[]);
    let (v, key) = (0, 1);
    let scratch = 2;
    let msg = scratch + 24;
    declare_error_scratch(&mut f);
    emit_is_pointer(&mut f, v);
    wasm!(f; If(BlockType::Result(ValType::I32)));
    emit_load_type_byte(&mut f, v);
    wasm!(f;
        I32Const(TYPE_CELL), I32Eq, Else, I32Const(0), End,
        I32Eqz, If(BlockType::Empty), LocalGet(v), Return, End,
        LocalGet(v), I32WrapI64, I64Load(m64(HEADER_SIZE as u64)), LocalTee(v),
        I64Const(TDZ_HOLE_BITS), I64Ne, If(BlockType::Empty), LocalGet(v), Return, End,
        I32Const(static_key(strings, TDZ[0])), LocalGet(key), Call(helpers.concat),
        I32Const(static_key(strings, TDZ[1])), Call(helpers.concat),
    );
    emit_box_heap(&mut f);
    wasm!(f; LocalSet(msg));
    emit_raise_error(
        &mut f,
        ErrorKind::ReferenceError,
        msg,
        scratch,
        strings,
        helpers,
    );
    wasm!(f; I64Const(UNDEFINED_BITS), End);
    finish_builder(f)
}

/// Emit `if (the proxy block in i32 `p` is a namespace) { body; return }`
/// when the program can hold namespaces; `body` leaves the result.
pub(super) fn if_namespace(
    f: &mut FnBuilder<'_>,
    p: u32,
    helpers: Helpers<'_>,
    body: impl FnOnce(&mut FnBuilder<'_>),
) {
    if helpers.namespaces() {
        wasm!(f; LocalGet(p));
        emit_is_namespace(f);
        wasm!(f; If(BlockType::Empty));
        body(f);
        wasm!(f; Return, End);
    }
}

/// Replace the proxy block address on the stack by whether it is a namespace.
pub(in crate::emit) fn emit_is_namespace(f: &mut impl Sink) {
    wasm!(f;
        I32Load8U(m8(u64::from(abi::HEADER_CLASS_OFFSET))),
        I32Const(i32::from(abi::PROXY_CLASS_NAMESPACE)), I32Eq,
    );
}

/// Push the table of the namespace in i32 `p`.
fn table(f: &mut FnBuilder<'_>, p: u32) {
    wasm!(f; LocalGet(p), I64Load(m64(TABLE)));
}

/// `[[GetOwnProperty]]` of the namespace `p`: the table's record of `key`
/// appended to `out`, its cell replaced by the binding's value. `r` and `v`
/// are temps.
pub(super) fn own_prop(
    f: &mut FnBuilder<'_>,
    [p, key, out]: [u32; 3],
    r: u32,
    v: u32,
    helpers: Helpers<'_>,
) {
    table(f, p);
    wasm!(f;
        LocalGet(key), LocalGet(out), Call(helpers.own_prop()),
        I32Eqz, If(BlockType::Empty), I32Const(0), Return, End,
    );
    emit_last_record(f, out, r);
    wasm!(f;
        LocalGet(r), I64Load(m64(ELEMS_DATA_OFFSET + 8)), LocalGet(key), Call(helpers.ns_value()),
        LocalSet(v),
        GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), I32Const(0), Return, End,
        LocalGet(r), LocalGet(v), I64Store(m64(ELEMS_DATA_OFFSET + 8)),
        I32Const(1),
    );
}

/// `[[DefineOwnProperty]]` of the namespace `p` with the descriptor flags
/// `desc` and `value`: it changes nothing, so a `Desc` that agrees with the
/// property is accepted and anything else refused. `list` is an i32 temp
/// rooting its referent, `r` an i32 temp and `v` a jsval temp.
pub(super) fn define_own(
    f: &mut FnBuilder<'_>,
    [p, key, desc, value]: [u32; 4],
    [list, r, v]: [u32; 3],
    helpers: Helpers<'_>,
) {
    wasm!(f;
        I32Const(0), Call(helpers.new_array()), LocalSet(list),
        LocalGet(p), LocalGet(key), LocalGet(list), Call(helpers.proxy_own_prop()),
        I32Eqz, GlobalGet(EXC_PENDING_GLOBAL), I32Or,
        If(BlockType::Empty), I32Const(DEFINE_REJECT), Return, End,
    );
    emit_last_record(f, list, r);
    wasm!(f;
        // An accessor, or an attribute given with another value.
        LocalGet(desc), I32Const(DESC_HAS_GET | DESC_HAS_SET), I32And,
        LocalGet(r), I64Load(m64(ELEMS_DATA_OFFSET)), F64ReinterpretI64, I32TruncSatF64U,
        LocalGet(desc), I32Xor, LocalGet(desc), I32Const(DESC_HAS_SHIFT), I32ShrU, I32And,
        I32Const(ATTRS_DEFAULT), I32And, I32Or,
        If(BlockType::Empty), I32Const(DEFINE_REJECT), Return, End,
        LocalGet(desc), I32Const(DESC_HAS_VALUE), I32And, If(BlockType::Empty),
        LocalGet(r), I64Load(m64(ELEMS_DATA_OFFSET + 8)), LocalSet(v),
    );
    emit_same_value(f, value, v, helpers);
    wasm!(f;
        I32Eqz, If(BlockType::Empty), I32Const(DEFINE_REJECT), Return, End, End,
        I32Const(DEFINE_OK),
    );
}

/// `[[HasProperty]]` of the namespace `p`.
pub(super) fn has(f: &mut FnBuilder<'_>, [p, key]: [u32; 2], helpers: Helpers<'_>) {
    wasm!(f; LocalGet(key));
    table(f, p);
    wasm!(f; Call(helpers.has));
}

/// `[[Get]]` of the namespace `p`.
pub(super) fn get(f: &mut FnBuilder<'_>, [p, key]: [u32; 2], helpers: Helpers<'_>) {
    table(f, p);
    wasm!(f; LocalGet(key), Call(helpers.get), LocalGet(key), Call(helpers.ns_value()));
}

/// `[[Delete]]` of the namespace `p`: the sealed table refuses its keys.
pub(super) fn delete(f: &mut FnBuilder<'_>, [p, key]: [u32; 2], helpers: Helpers<'_>) {
    table(f, p);
    wasm!(f; LocalGet(key), I32Const(0), Call(helpers.delete));
}

/// `[[OwnPropertyKeys]]` of the namespace `p`: a fresh copy of its key array
/// into i32 `into`, with `i` the loop index.
pub(super) fn own_keys(f: &mut FnBuilder<'_>, p: u32, into: u32, i: u32, helpers: Helpers<'_>) {
    wasm!(f;
        I32Const(0), Call(helpers.new_array()), LocalSet(into),
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i),
        LocalGet(p), I64Load(m64(KEYS)), I32WrapI64, I32Load(m32(ARRAY_LEN_OFFSET)),
        I32GeU, BrIf(1),
        LocalGet(into),
        LocalGet(p), I64Load(m64(KEYS)), I32WrapI64, I32Load(m32(ARRAY_ELEMS_OFFSET)),
        LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(m64(ELEMS_DATA_OFFSET)),
        Call(helpers.array_push), Drop,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i), Br(0), End, End,
    );
}

impl Helpers<'_> {
    /// Whether the program creates a namespace object
    /// ([`IrNode::Namespace`]); [`Self::proxies`] is then open.
    pub(in crate::emit) fn namespaces(self) -> bool {
        self.proxy_gate == ProxyGate::Namespaces
    }

    /// `__ns_new(table, keys) -> i64` (see [`emit_ns_new`]).
    pub(in crate::emit) fn ns_new(self) -> u32 {
        self.extra(registry::Extra::NsNew)
    }

    /// `__ns_value(v, key) -> i64` (see [`emit_ns_value`]).
    fn ns_value(self) -> u32 {
        self.extra(registry::Extra::NsValue)
    }
}
