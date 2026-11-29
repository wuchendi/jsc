//! `JSON.stringify(value, replacer, space)`, `JSON.parse(text, reviver)`,
//! `JSON.rawJSON(text)` and `JSON.isRawJSON(O)`.
//! Without a replacer function or property list the serialization is exactly
//! the inline `JSON.stringify(v)`; both run `__json_rep`, which calls a
//! `toJSON` method and the replacer (with the holder as `this`), keeps only
//! the listed keys, and rejects a cyclic structure. A non-empty gap re-indents the compact text
//! (`__json_indent`). A callable reviver walks the parsed value through
//! `__json_revive` (`InternalizeJSONProperty`). A raw JSON object (the
//! [`abi::OBJ_FLAG_RAW_JSON`] header flag) serializes as its `rawJSON` text.

// The hand-written bodies name their wasm locals tersely, like `props.rs`.
#![allow(clippy::many_single_char_names)]

use super::array::{CallArg, call_spilling};
#[allow(clippy::wildcard_imports)]
use super::*;

/// The `TypeError` of serializing a cyclic structure.
const CYCLE: CalleeErrorText<'static> = [
    "Converting circular structure to JSON",
    "TypeError: Converting circular structure to JSON",
];

/// The static strings of this family: the serializer's tokens, the empty
/// root key, `toJSON`, the cycle error, and the parse syntax error.
pub(super) fn strings() -> impl Iterator<Item = &'static str> {
    JSON_TOKEN_STRS
        .into_iter()
        .chain(["", "toJSON", RAW_JSON_KEY])
        .chain(CYCLE)
        .chain(JSON_PARSE_ERROR_STRS)
}

/// The IR fragments the bodies emit, for the static-string scan.
pub(super) fn fragments() -> Vec<IrNode> {
    vec![
        IrNode::JsonStringify {
            arg: Box::new(IrNode::Undefined),
        },
        IrNode::JsonParse {
            arg: Box::new(IrNode::Undefined),
        },
        root_holder(0),
    ]
}

/// `{ "": value }` over the i64 local `value`: the root holder of a replacer
/// or reviver walk.
fn root_holder(value: u32) -> IrNode {
    IrNode::Object {
        entries: vec![(PropKey::Static("".into()), IrNode::Local(value))],
        proto: None,
        class: abi::CLASS_ORDINARY,
        reserve: 0,
    }
}

/// The own property of a raw JSON object.
const RAW_JSON_KEY: &str = "rawJSON";

/// The header word mask and value of a raw JSON object: kind byte
/// `TYPE_OBJECT` with [`abi::OBJ_FLAG_RAW_JSON`] set.
const RAW_JSON_MASK: i32 = 0xFF | (abi::OBJ_FLAG_RAW_JSON as i32) << 16;
/// See [`RAW_JSON_MASK`].
const RAW_JSON_WORD: i32 = TYPE_OBJECT | (abi::OBJ_FLAG_RAW_JSON as i32) << 16;

/// Push `1` when the jsval in `local` is a raw JSON object (`[[IsRawJSON]]`),
/// else `0`.
fn is_raw_json(function: &mut FnBuilder<'_>, local: u32) {
    emit_is_pointer(function, local);
    wasm!(function;
        If(BlockType::Result(ValType::I32)),
        LocalGet(local), I32WrapI64, I32Load(MemArg { offset: 0, align: 2, memory_index: 0 }),
        I32Const(RAW_JSON_MASK), I32And, I32Const(RAW_JSON_WORD), I32Eq,
        Else, I32Const(0), End,
    );
}

/// The payload offset of a string block (past the header and the length).
const PAYLOAD: i32 = STR_DATA_OFFSET;

/// A string block's u32 code-unit length.
const STR_LEN: MemArg = MemArg {
    offset: STR_LEN_OFFSET,
    align: 2,
    memory_index: 0,
};

/// An array handle's u32 length.
const ARR_LEN: MemArg = MemArg {
    offset: ARRAY_LEN_OFFSET,
    align: 2,
    memory_index: 0,
};

/// Box the i32 heap base on the stack as a jsval.
fn box_heap(function: &mut FnBuilder<'_>) {
    wasm!(function; I64ExtendI32U, I64Const(HEAP_BITS), I64Or);
}

/// Push `1` when the jsval in `local` is a wrapper object (`TYPE_OBJECT`
/// class `BOOLEAN`, `NUMBER`, `STRING` or `BIGINT`).
fn is_any_wrapper(function: &mut FnBuilder<'_>, local: u32) {
    let class = MemArg {
        offset: u64::from(abi::HEADER_CLASS_OFFSET),
        align: 0,
        memory_index: 0,
    };
    emit_is_pointer(function, local);
    wasm!(function;
        If(BlockType::Result(ValType::I32)),
        LocalGet(local), I32WrapI64, I32Load8U(MemArg { offset: 0, align: 0, memory_index: 0 }),
        I32Const(TYPE_OBJECT), I32Eq,
        LocalGet(local), I32WrapI64, I32Load8U(class),
        I32Const(i32::from(abi::CLASS_BOOLEAN)), I32Sub, I32Const(3), I32LtU,
        LocalGet(local), I32WrapI64, I32Load8U(class),
        I32Const(i32::from(abi::CLASS_BIGINT)), I32Eq, I32Or,
        I32And,
        Else, I32Const(0), End,
    );
}

/// Replace a wrapper object in i64 `local` by its primitive: a Number
/// wrapper by `ToNumber`, a String wrapper by `ToString` (either may run a
/// user `valueOf` / `toString` and return with a throw pending), a Boolean
/// or `BigInt` wrapper by its `[[PrimitiveValue]]`.
fn unwrap_primitive(function: &mut FnBuilder<'_>, local: u32, helpers: Helpers<'_>) {
    is_any_wrapper(function, local);
    wasm!(function; If(BlockType::Empty));
    emit_is_wrapper(function, local, abi::CLASS_NUMBER);
    wasm!(function; If(BlockType::Empty), LocalGet(local), Call(helpers.to_number), LocalSet(local));
    return_if_pending(function);
    wasm!(function; Else);
    emit_is_wrapper(function, local, abi::CLASS_STRING);
    wasm!(function; If(BlockType::Empty), LocalGet(local), Call(helpers.to_str()));
    box_heap(function);
    wasm!(function; LocalSet(local));
    return_if_pending(function);
    wasm!(function;
        Else,
        LocalGet(local), I32WrapI64,
        I64Load(MemArg { offset: u64::from(abi::WRAPPER_VALUE_OFFSET), align: 3, memory_index: 0 }),
        LocalSet(local),
        End,
        End,
        End,
    );
}

/// Push i32 `IsArray(v)` for the jsval in `v`: a proxy answers for its target
/// (when the program can hold proxies), returning when a revoked one throws.
fn is_array_value(function: &mut FnBuilder<'_>, v: u32, helpers: Helpers<'_>) {
    if helpers.proxies() {
        wasm!(function; LocalGet(v), Call(helpers.is_array()));
        return_if_pending(function);
    } else {
        emit_is_pointer(function, v);
        wasm!(function; If(BlockType::Result(ValType::I32)));
        emit_load_type_byte(function, v);
        wasm!(function; I32Const(TYPE_ARRAY), I32Eq, Else, I32Const(0), End);
    }
}

/// The length of the array (i32 base `arr`, jsval `v`) into i32 `n`: its
/// `length` field, or for a proxy (when the program can hold proxies)
/// `ToLength(Get(v, "length"))` through its traps, returning when that throws.
fn array_like_len(
    function: &mut FnBuilder<'_>,
    arr: u32,
    v: u32,
    n: u32,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    if helpers.proxies() {
        wasm!(function;
            LocalGet(arr), I32Load8U(MemArg { offset: 0, align: 0, memory_index: 0 }),
            I32Const(TYPE_PROXY), I32Eq,
            If(BlockType::Empty),
            LocalGet(v), I32Const(static_key(strings, INDEX_LENGTH_KEY)), Call(helpers.get),
        );
        return_if_pending(function);
        wasm!(function; Call(helpers.to_number));
        return_if_pending(function);
        wasm!(function;
            F64ReinterpretI64, I32TruncSatF64U, LocalSet(n),
            Else,
            LocalGet(arr), I32Load(ARR_LEN), LocalSet(n),
            End,
        );
    } else {
        wasm!(function; LocalGet(arr), I32Load(ARR_LEN), LocalSet(n));
    }
}

/// Push element `i` (i32) of the array (i32 base `arr`, jsval `v`) like
/// [`elem_or_undefined`], or for a proxy (when the program can hold proxies)
/// `Get(v, i)` through its traps, returning when that throws. `out` is a
/// jsval scratch.
fn array_like_elem(
    function: &mut FnBuilder<'_>,
    arr: u32,
    v: u32,
    i: u32,
    out: u32,
    helpers: Helpers<'_>,
) {
    if !helpers.proxies() {
        elem_or_undefined(function, arr, i, out, helpers);
        return;
    }
    wasm!(function;
        LocalGet(arr), I32Load8U(MemArg { offset: 0, align: 0, memory_index: 0 }),
        I32Const(TYPE_PROXY), I32Eq,
        If(BlockType::Result(ValType::I64)),
        LocalGet(v), LocalGet(i), F64ConvertI32U, I64ReinterpretF64, I32Const(1), Call(helpers.to_key),
        Call(helpers.get), LocalSet(out),
    );
    return_if_pending(function);
    wasm!(function; LocalGet(out), Else);
    elem_or_undefined(function, arr, i, out, helpers);
    wasm!(function; End);
}

/// Push array element `i` (i32 local) of the array handle in i32 local `arr`
/// as `Get` reads it: an element at or past the current length or a hole
/// reads through the prototype chain (`undefined` when absent; a throwing
/// getter returns).
fn elem_or_undefined(
    function: &mut FnBuilder<'_>,
    arr: u32,
    i: u32,
    out: u32,
    helpers: Helpers<'_>,
) {
    wasm!(function;
        LocalGet(i), LocalGet(arr), I32Load(ARR_LEN), I32LtU,
        If(BlockType::Result(ValType::I64)),
    );
    emit_elem_load(function, arr, i, helpers.sparse_get());
    wasm!(function;
        Else, I64Const(HOLE_BITS), End, LocalTee(out), I64Const(HOLE_BITS), I64Eq,
        If(BlockType::Empty),
        LocalGet(arr), LocalGet(i), Call(helpers.proto_elem()), LocalSet(out),
    );
    return_if_pending(function);
    wasm!(function; End);
    emit_elem_read(function, out);
}

/// Call the function in i64 local `target` with `this` = i64 local `this`
/// and the arguments `args` (i64 locals), leaving its result (or a pending
/// throw); past `K` they go in a spread argument array built in the rooted
/// i64 local `spread`.
fn call_with(
    function: &mut FnBuilder<'_>,
    target: u32,
    this: u32,
    args: &[u32],
    spread: u32,
    helpers: Helpers<'_>,
) {
    let args: Vec<CallArg> = args.iter().copied().map(CallArg::Val).collect();
    let k = helpers.max_args;
    call_spilling(function, k, spread, target, Some(this), &args, helpers);
}

/// `JSON.stringify(value, replacer, space)`.
pub(super) fn emit_stringify(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (value, rep, list, s) = (frame.i64(0), frame.i64(1), frame.i64(2), frame.i64(3));
    let (space, elem) = (frame.x64(0), frame.x64(1));
    let (arr, gap, stack) = (frame.base(0), frame.base(3), frame.base(10));
    let (n, i, j, m) = (frame.i32(1), frame.i32(2), frame.x32(0), frame.x32(1));
    for (slot, local) in (0..).zip([value, rep, space]) {
        frame.arg(function, slot);
        wasm!(function; LocalSet(local));
    }
    // A replacer function, or else the property list of a replacer array:
    // its strings, numbers and String/Number wrappers as keys, in order,
    // without duplicates.
    wasm!(function; I64Const(UNDEFINED_BITS), LocalSet(list));
    emit_is_function(function, rep, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    is_array_value(function, rep, helpers);
    wasm!(function;
        If(BlockType::Empty),
        I32Const(0), Call(helpers.new_array()),
    );
    box_heap(function);
    wasm!(function; LocalSet(list), LocalGet(rep), I32WrapI64, LocalSet(arr));
    array_like_len(function, arr, rep, n, strings, helpers);
    wasm!(function;
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
    );
    array_like_elem(function, arr, rep, i, elem, helpers);
    wasm!(function; LocalSet(elem));
    emit_is_string(function, elem);
    wasm!(function; I32Eqz, If(BlockType::Empty));
    emit_is_number(function, elem);
    for class in [abi::CLASS_NUMBER, abi::CLASS_STRING] {
        emit_is_wrapper(function, elem, class);
        wasm!(function; I32Or);
    }
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(elem), Call(helpers.to_str()),
    );
    box_heap(function);
    wasm!(function; LocalSet(elem));
    return_if_pending(function);
    wasm!(function;
        Else, I64Const(UNDEFINED_BITS), LocalSet(elem), End,
        End,
        LocalGet(elem), I64Const(UNDEFINED_BITS), I64Ne,
        If(BlockType::Empty),
        LocalGet(elem), I32Const(1), Call(helpers.to_key),
    );
    box_heap(function);
    wasm!(function; LocalSet(elem), LocalGet(list), I32WrapI64, LocalSet(arr));
    emit_array_contains(function, arr, elem, j, m);
    wasm!(function;
        I32Eqz,
        If(BlockType::Empty), LocalGet(arr), LocalGet(elem), Call(helpers.array_push), Drop, End,
        LocalGet(rep), I32WrapI64, LocalSet(arr),
        End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        End,
        I64Const(UNDEFINED_BITS), LocalSet(rep),
        End,
    );
    emit_gap(function, frame, space, gap, helpers);
    // Serialize: the inline serializer unless a replacer applies.
    wasm!(function;
        LocalGet(rep), I64Const(UNDEFINED_BITS), I64Eq,
        LocalGet(list), I64Const(UNDEFINED_BITS), I64Eq, I32And,
        If(BlockType::Empty),
    );
    let node = IrNode::JsonStringify {
        arg: Box::new(IrNode::Local(value)),
    };
    emit_node(&node, function, frame.scratch(), strings, helpers);
    wasm!(function;
        LocalSet(s), Else,
        // First: the operands pushed below are not read after this call.
        I32Const(0), Call(helpers.new_array()), LocalSet(stack),
    );
    emit_node(
        &root_holder(value),
        function,
        frame.scratch(),
        strings,
        helpers,
    );
    push_str(function, strings, "");
    wasm!(function;
        LocalGet(value), LocalGet(rep), LocalGet(list),
        LocalGet(stack), Call(helpers.json_rep()), LocalSet(s),
    );
    return_if_pending(function);
    wasm!(function;
        End,
        LocalGet(gap), I32Const(0), I32Ne, LocalGet(s), I64Const(UNDEFINED_BITS), I64Ne, I32And,
        If(BlockType::Empty),
        LocalGet(s), I32WrapI64, LocalGet(gap), Call(helpers.json_indent()),
    );
    box_heap(function);
    wasm!(function; LocalSet(s), End, LocalGet(s));
}

/// The gap of `space` (i64 local) into i32 local `gap` (`0` for none): a
/// Number / String wrapper is converted first; a number is that many spaces
/// (at most 10), a string its first 10 code units.
fn emit_gap(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    space: u32,
    gap: u32,
    helpers: Helpers<'_>,
) {
    let (len, i, count, w) = (frame.x32(0), frame.x32(1), frame.i32(0), frame.i32(1));
    let width = frame.f64(0);
    emit_is_wrapper(function, space, abi::CLASS_NUMBER);
    wasm!(function; If(BlockType::Empty), LocalGet(space), Call(helpers.to_number), LocalSet(space));
    return_if_pending(function);
    wasm!(function; End);
    emit_is_wrapper(function, space, abi::CLASS_STRING);
    wasm!(function; If(BlockType::Empty), LocalGet(space), Call(helpers.to_str()));
    box_heap(function);
    wasm!(function; LocalSet(space));
    return_if_pending(function);
    wasm!(function; End, I32Const(0), LocalSet(gap));
    emit_is_number(function, space);
    wasm!(function;
        If(BlockType::Empty),
        LocalGet(space), F64ReinterpretI64, F64Trunc, F64Const(Ieee64::from(10.0)), F64Min,
        LocalTee(width), F64Const(Ieee64::from(1.0)), F64Ge,
        If(BlockType::Empty),
        LocalGet(width), I32TruncF64U, LocalTee(count), I32Const(0), Call(helpers.new_string), LocalTee(gap),
        I32Const(PAYLOAD), I32Add, I32Const(i32::from(b' ')), LocalGet(count),
        MemoryFill(0),
        End,
        Else,
    );
    emit_is_string(function, space);
    wasm!(function;
        If(BlockType::Empty),
        // The first 10 code units: an empty string is no gap; a longer one is
        // cut to a fresh 10-unit string of its width, narrowed when its units
        // fit a byte.
        LocalGet(space), I32WrapI64, LocalTee(gap), I32Load(STR_LEN), LocalTee(len), I32Eqz,
        If(BlockType::Empty),
        I32Const(0), LocalSet(gap),
        Else,
        LocalGet(len), I32Const(10), I32GtU,
        If(BlockType::Empty),
        I32Const(10),
    );
    emit_str_two_byte(function, gap);
    wasm!(function; Call(helpers.new_string), LocalTee(i), I32Const(PAYLOAD), I32Add);
    wasm!(function; LocalGet(gap), I32Const(PAYLOAD), I32Add, I32Const(10));
    emit_str_two_byte(function, gap);
    wasm!(function; I32Shl, MemoryCopy { src_mem: 0, dst_mem: 0 });
    emit_str_two_byte(function, i);
    wasm!(function; LocalSet(w));
    emit_str_canonical(function, w, i, len, count);
    wasm!(function;
        LocalGet(i), LocalSet(gap),
        End,
        End,
        End,
        End,
    );
}

/// `JSON.parse(text, reviver)`.
pub(super) fn emit_parse(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let (text, reviver, value) = (frame.i64(0), frame.i64(1), frame.i64(2));
    // The reviver walk (`__json_revive`, called only from here) reads the
    // values under the own keys of whatever the reviver returns.
    shake::note_listed_values(helpers);
    frame.arg(function, 0);
    wasm!(function; LocalSet(text));
    frame.arg(function, 1);
    wasm!(function; LocalSet(reviver));
    let node = IrNode::JsonParse {
        arg: Box::new(IrNode::Local(text)),
    };
    emit_node(&node, function, frame.scratch(), strings, helpers);
    wasm!(function; LocalSet(value));
    return_if_pending(function);
    emit_is_function(function, reviver, helpers);
    wasm!(function; I32Eqz, If(BlockType::Empty), LocalGet(value), Return, End);
    emit_node(
        &root_holder(value),
        function,
        frame.scratch(),
        strings,
        helpers,
    );
    wasm!(function;
        I32Const(static_key(strings, "")), LocalGet(reviver), Call(helpers.json_revive()),
    );
}

/// `JSON.rawJSON(text)`: `ToString(text)`; an empty string, one whose first
/// or last code unit is JSON whitespace (tab, LF, CR, space), or one that
/// opens an object or array (`{` / `[`) is a `SyntaxError`, as is any other
/// text `JSON.parse` rejects. The result is a fresh `null`-prototype object
/// whose one own property `rawJSON` is the string, frozen (the property
/// non-writable, non-configurable; the object not extensible) and flagged
/// [`abi::OBJ_FLAG_RAW_JSON`] (`[[IsRawJSON]]`).
pub(super) fn emit_raw_json(
    function: &mut FnBuilder<'_>,
    frame: Frame,
    strings: &StrOffsets,
    helpers: Helpers<'_>,
) {
    let text = frame.i64(0);
    let (s, obj) = (frame.base(0), frame.base(1));
    let (len, w, i, c) = (frame.i32(0), frame.i32(1), frame.i32(2), frame.i32(3));
    frame.arg(function, 0);
    wasm!(function; Call(helpers.to_str()), LocalSet(s));
    return_if_pending(function);
    wasm!(function; LocalGet(s));
    box_heap(function);
    wasm!(function;
        LocalSet(text),
        LocalGet(s), I32Load(STR_LEN), LocalTee(len), I32Eqz,
        If(BlockType::Empty), Call(helpers.json_throw), Return, End,
    );
    emit_str_two_byte(function, s);
    wasm!(function; LocalSet(w), I32Const(0), LocalSet(i));
    // The first unit may be neither whitespace nor `{` / `[`; the last not
    // whitespace.
    for (index, opens) in [(None, true), (Some(len), false)] {
        if let Some(len) = index {
            wasm!(function; LocalGet(len), I32Const(1), I32Sub, LocalSet(i));
        }
        emit_str_unit(function, s, i, w);
        wasm!(function; LocalSet(c));
        let mut units = vec![b'\t', b'\n', b'\r', b' '];
        if opens {
            units.extend(*b"{[");
        }
        wasm!(function; I32Const(0));
        for unit in units {
            wasm!(function; LocalGet(c), I32Const(i32::from(unit)), I32Eq, I32Or);
        }
        wasm!(function; If(BlockType::Empty), Call(helpers.json_throw), Return, End);
    }
    let node = IrNode::JsonParse {
        arg: Box::new(IrNode::Local(text)),
    };
    emit_node(&node, function, frame.scratch(), strings, helpers);
    wasm!(function; Drop);
    return_if_pending(function);
    emit_alloc_const(function, helpers, abi::OBJ_PREFIX_SIZE.cast_signed());
    wasm!(function; LocalSet(obj));
    emit_object_prefix(function, obj, TYPE_OBJECT, NULL_BITS);
    wasm!(function;
        LocalGet(obj), I32Const(static_key(strings, RAW_JSON_KEY)), LocalGet(text),
        I32Const(abi::ATTR_ENUMERABLE.cast_signed()), Call(helpers.define),
        LocalGet(obj),
        I32Const(i32::from(abi::OBJ_FLAG_NOT_EXTENSIBLE | abi::OBJ_FLAG_RAW_JSON)),
        I32Store8(MemArg { offset: u64::from(abi::HEADER_FLAGS_OFFSET), align: 0, memory_index: 0 }),
        LocalGet(obj),
    );
    box_heap(function);
}

/// `JSON.isRawJSON(O)`: whether `O` is a raw JSON object.
pub(super) fn emit_is_raw_json(function: &mut FnBuilder<'_>, frame: Frame) {
    let value = frame.i64(0);
    frame.arg(function, 0);
    wasm!(function; LocalSet(value));
    is_raw_json(function, value);
    wasm!(function; I64ExtendI32U, I64Const(FALSE_BITS), I64Or);
}

/// `__json_rep(holder, key, value, replacer, list, stack) -> i64`:
/// `SerializeJSONProperty` — the JSON text of `value` (the property `key` of
/// `holder`) as a string jsval, or `undefined` when it is not serializable
/// (`undefined`, a function, a symbol).
/// An object's callable `toJSON` maps `value` first, called with `this =
/// value` and the key; then the replacer function (when not `undefined`),
/// called with `this = holder`. `key` is a string jsval, or an array index
/// as a number jsval (converted only when a callee receives it). A raw JSON
/// object (only under [`Helpers::raw_json`]) serializes as its `rawJSON`
/// text; a Number wrapper as `ToNumber`, a String wrapper as `ToString` (a
/// user `valueOf` / `toString` runs), a Boolean / `BigInt` wrapper as its
/// primitive; an object serializes the keys of the
/// property-list array `list` (when not `undefined`) or its own enumerable
/// keys. Primitives are `__json_str`. `stack` (an array handle) holds the
/// arrays and objects being serialized: meeting one again throws a
/// `TypeError`. A throw returns with it pending.
#[allow(clippy::too_many_lines)]
pub(in crate::emit) fn emit_json_rep(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    use LocalClass::{Base, Jsval, Raw};
    // The property list's keys are read off every serialized object.
    shake::note_runtime_key();
    let int = Raw(ValType::I32);
    let mut f = FnBuilder::new(leaves);
    let [holder, key, value, rep, list] = [(); 5].map(|()| f.param(Jsval));
    let stack = f.param(Base);
    let ptr = f.local(Base);
    let [n, i, first] = [(); 3].map(|()| f.local(int));
    let [acc, keys] = [(); 2].map(|()| f.local(Base));
    let [j, m] = [(); 2].map(|()| f.local(int));
    let [elem, s, k, to_json] = [(); 4].map(|()| f.local(Jsval));
    let scratch = 18;
    declare_error_scratch(&mut f);
    let spread = f.local(Jsval);
    helpers.unwind.borrow_mut().reset();
    let tok = |text: &str| static_key(strings, text);
    let concat = |f: &mut FnBuilder<'_>| wasm!(f; Call(helpers.concat), LocalSet(acc));
    // The recursive serialization of `elem` (property `k` of `value`) into
    // `s`, returning when it throws.
    let recurse = |f: &mut FnBuilder<'_>| {
        wasm!(f;
            LocalGet(value), LocalGet(k), LocalGet(elem), LocalGet(rep), LocalGet(list),
            LocalGet(stack), Call(helpers.json_rep()), LocalSet(s),
        );
        return_if_pending(f);
    };
    // An array index key becomes its string.
    let key_string = |f: &mut FnBuilder<'_>| {
        emit_is_number(f, key);
        wasm!(f;
            If(BlockType::Empty),
            LocalGet(key), F64ReinterpretI64, I32TruncF64U, Call(helpers.index_string),
        );
        box_heap(f);
        wasm!(f; LocalSet(key), End);
    };
    // `GetV(value, "toJSON")` of an object or a BigInt (through
    // `%BigInt.prototype%`).
    // Without the `bigints` gate no BigInt exists (DESIGN.md §6.10.9).
    emit_is_object(&mut f, value);
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut f, value);
        wasm!(f; I32Or);
    }
    wasm!(f;
        If(BlockType::Empty),
        LocalGet(value), I32Const(tok("toJSON")), Call(helpers.get), LocalSet(to_json),
    );
    return_if_pending(&mut f);
    emit_is_function(&mut f, to_json, helpers);
    wasm!(f; If(BlockType::Empty));
    key_string(&mut f);
    call_with(&mut f, to_json, value, &[key], spread, helpers);
    wasm!(f; LocalSet(value));
    return_if_pending(&mut f);
    wasm!(f; End, End);
    wasm!(f; LocalGet(rep), I64Const(UNDEFINED_BITS), I64Ne, If(BlockType::Empty));
    key_string(&mut f);
    call_with(&mut f, rep, holder, &[key, value], spread, helpers);
    wasm!(f; LocalSet(value));
    return_if_pending(&mut f);
    wasm!(f; End);
    if helpers.raw_json() {
        // A raw JSON object's text: the value of its table entry 0, `rawJSON`.
        is_raw_json(&mut f, value);
        wasm!(f;
            If(BlockType::Empty),
            LocalGet(value), I32WrapI64,
            I32Load(MemArg { offset: u64::from(abi::OBJ_PROPS_OFFSET), align: 2, memory_index: 0 }),
            I64Load(MemArg {
                offset: u64::from(abi::PROPS_HEADER_SIZE + abi::PROP_VALUE_OFFSET),
                align: 3,
                memory_index: 0,
            }),
            Return,
            End,
        );
    }
    unwrap_primitive(&mut f, value, helpers);
    // A BigInt left after `toJSON` and the replacer cannot be serialized.
    if helpers.bigints() {
        bigint::emit_is_bigint(&mut f, value);
        wasm!(f; If(BlockType::Empty));
        emit_throw_error(
            &callee_type_error(bigint::BIGINT_JSON),
            &mut f,
            scratch,
            strings,
            helpers,
        );
        wasm!(f; End);
    }
    wasm!(f; LocalGet(value), I64Const(UNDEFINED_BITS), I64Eq);
    emit_is_function(&mut f, value, helpers);
    wasm!(f; I32Or);
    emit_is_symbol(&mut f, value);
    wasm!(f; I32Or, If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End);
    emit_is_object(&mut f, value);
    wasm!(f;
        I32Eqz,
        If(BlockType::Empty), LocalGet(value), Call(helpers.json_str),
    );
    box_heap(&mut f);
    wasm!(f; Return, End);
    // A value already being serialized is a cycle; otherwise it joins the
    // stack until its members are serialized.
    emit_array_contains(&mut f, stack, value, j, m);
    wasm!(f; If(BlockType::Empty));
    emit_throw_error(&callee_type_error(CYCLE), &mut f, scratch, strings, helpers);
    wasm!(f;
        End,
        LocalGet(stack), LocalGet(value), Call(helpers.array_push), Drop,
        LocalGet(value), I32WrapI64, LocalTee(ptr),
    );
    if helpers.proxies() {
        // `IsArray(value)`: a proxy answers for its target.
        wasm!(f; Drop, LocalGet(value), Call(helpers.is_array()));
        return_if_pending(&mut f);
    } else {
        wasm!(f;
            I32Load8U(MemArg { offset: 0, align: 0, memory_index: 0 }), I32Const(TYPE_ARRAY), I32Eq,
        );
    }
    wasm!(f;
        If(BlockType::Empty),
        // "[" + each element (`null` when not serializable) joined by "," + "]".
        I32Const(tok("[")), LocalSet(acc),
    );
    array_like_len(&mut f, ptr, value, n, strings, helpers);
    wasm!(f;
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
        LocalGet(i), If(BlockType::Empty), LocalGet(acc), I32Const(tok(",")),
    );
    concat(&mut f);
    wasm!(f; End);
    array_like_elem(&mut f, ptr, value, i, elem, helpers);
    wasm!(f; LocalSet(elem), LocalGet(i), F64ConvertI32U, I64ReinterpretF64, LocalSet(k));
    recurse(&mut f);
    wasm!(f;
        LocalGet(acc),
        LocalGet(s), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Result(ValType::I32)), I32Const(tok("null")), Else, LocalGet(s), I32WrapI64, End,
    );
    concat(&mut f);
    wasm!(f;
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(acc), I32Const(tok("]")),
    );
    concat(&mut f);
    wasm!(f;
        Else,
        // "{" + each serializable `key:value` joined by "," + "}".
        LocalGet(list), I64Const(UNDEFINED_BITS), I64Ne,
        If(BlockType::Result(ValType::I32)),
        LocalGet(list), I32WrapI64,
        Else,
        LocalGet(value), I32Const(OWN_KEYS), Call(helpers.own_keys), I32WrapI64,
        End,
        LocalTee(keys),
    );
    if helpers.proxies() {
        // A proxy's traps may throw (DESIGN.md §6.11).
        wasm!(f;
            GlobalGet(EXC_PENDING_GLOBAL), If(BlockType::Empty), I64Const(UNDEFINED_BITS), Return, End,
        );
    }
    wasm!(f;
        I32Load(ARR_LEN), LocalSet(n),
        I32Const(tok("{")), LocalSet(acc),
        I32Const(1), LocalSet(first),
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
        LocalGet(keys), I32Load(MemArg { offset: ARRAY_ELEMS_OFFSET, align: 2, memory_index: 0 }),
        LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(elem_slot(0)), LocalSet(k),
        LocalGet(value), LocalGet(k), I32WrapI64, Call(helpers.get), LocalSet(elem),
    );
    return_if_pending(&mut f);
    recurse(&mut f);
    wasm!(f;
        LocalGet(s), I64Const(UNDEFINED_BITS), I64Ne,
        If(BlockType::Empty),
        LocalGet(first), I32Eqz, If(BlockType::Empty), LocalGet(acc), I32Const(tok(",")),
    );
    concat(&mut f);
    wasm!(f; End, I32Const(0), LocalSet(first), LocalGet(acc), LocalGet(k), I32WrapI64, Call(helpers.json_escape));
    concat(&mut f);
    wasm!(f; LocalGet(acc), I32Const(tok(":")));
    concat(&mut f);
    wasm!(f; LocalGet(acc), LocalGet(s), I32WrapI64);
    concat(&mut f);
    wasm!(f;
        End,
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        LocalGet(acc), I32Const(tok("}")),
    );
    concat(&mut f);
    // Pop `value` off the stack.
    wasm!(f;
        End,
        LocalGet(stack), LocalGet(stack), I32Load(ARR_LEN), I32Const(1), I32Sub, I32Store(ARR_LEN),
        LocalGet(acc),
    );
    box_heap(&mut f);
    wasm!(f; End);
    finish_builder(f)
}

/// The locals of `__json_indent`: `s` and `gap` rooted, `dst` (local 9) a
/// base, the rest integers.
fn indent_builder(leaves: &LeafSet) -> FnBuilder<'_> {
    use LocalClass::{Base, Raw};
    let mut f = FnBuilder::new(leaves);
    f.param(Base);
    f.param(Base);
    f.locals(7, Raw(ValType::I32));
    f.locals(1, Base);
    f.locals(5, Raw(ValType::I32));
    f
}

/// Read the lengths of `s` and `gap`, their widths, and whether either is
/// two-byte into the locals named by `[s, gap, len, glen, ws, wg, w]`.
fn indent_widths(f: &mut FnBuilder<'_>, [s, gap, len, glen, ws, wg, w]: [u32; 7]) {
    wasm!(f;
        LocalGet(s), I32Load(STR_LEN), LocalSet(len),
        LocalGet(gap), I32Load(STR_LEN), LocalSet(glen),
    );
    emit_str_two_byte(f, s);
    wasm!(f; LocalTee(ws));
    emit_str_two_byte(f, gap);
    wasm!(f; LocalTee(wg), I32Or, LocalSet(w));
}

/// `__json_indent(s: i32, gap: i32) -> i32`: the compact JSON text `s`
/// re-indented with the gap string `gap` (`JSON.stringify`'s `space`): a
/// newline plus one gap per nesting level after each `[`/`{` of a non-empty
/// container, each `,` and before each closing bracket, and `": "` for `":"`;
/// string contents are copied unchanged. Two passes: the length, then the
/// code units. Each input is read at its width; the result is two-byte when
/// either is, then narrowed when its units fit a byte.
pub(in crate::emit) fn emit_json_indent(helpers: Helpers<'_>, leaves: &LeafSet) -> Function {
    let mut f = indent_builder(leaves);
    let (s, gap) = (0, 1);
    let (len, glen, i, o, depth, b, quoted, dst, g) = (2, 3, 4, 5, 6, 7, 8, 9, 10);
    let (ws, wg, w, k) = (11, 12, 13, 14);
    indent_widths(&mut f, [s, gap, len, glen, ws, wg, w]);
    for write in [false, true] {
        let put = |f: &mut FnBuilder<'_>, unit: &dyn Fn(&mut FnBuilder<'_>)| {
            if write {
                emit_store_unit(f, dst, o, w, unit);
            }
            wasm!(f; LocalGet(o), I32Const(1), I32Add, LocalSet(o));
        };
        let put_const =
            |f: &mut FnBuilder<'_>, c: u8| put(f, &|f| wasm!(f; I32Const(i32::from(c))));
        let put_b = |f: &mut FnBuilder<'_>| put(f, &|f| wasm!(f; LocalGet(b)));
        // A newline, then `depth` gaps.
        let newline = |f: &mut FnBuilder<'_>| {
            put_const(f, b'\n');
            wasm!(f;
                LocalGet(depth), LocalSet(g),
                Block(BlockType::Empty), Loop(BlockType::Empty),
                LocalGet(g), I32Eqz, BrIf(1),
                I32Const(0), LocalSet(k),
                Block(BlockType::Empty), Loop(BlockType::Empty),
                LocalGet(k), LocalGet(glen), I32GeU, BrIf(1),
            );
            put(f, &|f| emit_str_unit(f, gap, k, wg));
            wasm!(f;
                LocalGet(k), I32Const(1), I32Add, LocalSet(k),
                Br(0),
                End, End,
                LocalGet(g), I32Const(1), I32Sub, LocalSet(g),
                Br(0),
                End, End,
            );
        };
        // b = s[i]; i += 1.
        let next = |f: &mut FnBuilder<'_>| {
            emit_str_unit(f, s, i, ws);
            wasm!(f; LocalSet(b), LocalGet(i), I32Const(1), I32Add, LocalSet(i));
        };
        let is =
            |f: &mut FnBuilder<'_>, c: u8| wasm!(f; LocalGet(b), I32Const(i32::from(c)), I32Eq);
        wasm!(f;
            I32Const(0), LocalSet(i), I32Const(0), LocalSet(o),
            I32Const(0), LocalSet(depth), I32Const(0), LocalSet(quoted),
            Block(BlockType::Empty), Loop(BlockType::Empty),
            LocalGet(i), LocalGet(len), I32GeU, BrIf(1),
        );
        next(&mut f);
        wasm!(f; LocalGet(quoted), If(BlockType::Empty));
        put_b(&mut f);
        is(&mut f, b'\\');
        wasm!(f; If(BlockType::Empty));
        next(&mut f);
        put_b(&mut f);
        wasm!(f; Else);
        is(&mut f, b'"');
        wasm!(f; If(BlockType::Empty), I32Const(0), LocalSet(quoted), End, End, Else);
        is(&mut f, b'}');
        is(&mut f, b']');
        wasm!(f; I32Or, If(BlockType::Empty), LocalGet(depth), I32Const(1), I32Sub, LocalSet(depth));
        newline(&mut f);
        put_b(&mut f);
        wasm!(f; Else);
        put_b(&mut f);
        is(&mut f, b'"');
        wasm!(f; If(BlockType::Empty), I32Const(1), LocalSet(quoted), End);
        is(&mut f, b'{');
        is(&mut f, b'[');
        wasm!(f; I32Or, If(BlockType::Empty));
        // An empty container stays `{}` / `[]`.
        emit_str_unit(&mut f, s, i, ws);
        wasm!(f;
            LocalTee(g),
            I32Const(i32::from(b'}')), I32Eq, LocalGet(g), I32Const(i32::from(b']')), I32Eq, I32Or,
            If(BlockType::Empty),
        );
        next(&mut f);
        put_b(&mut f);
        wasm!(f; Else, LocalGet(depth), I32Const(1), I32Add, LocalSet(depth));
        newline(&mut f);
        wasm!(f; End, End);
        is(&mut f, b',');
        wasm!(f; If(BlockType::Empty));
        newline(&mut f);
        wasm!(f; End);
        is(&mut f, b':');
        wasm!(f; If(BlockType::Empty));
        put_const(&mut f, b' ');
        wasm!(f; End, End, End, Br(0), End, End);
        if !write {
            wasm!(f; LocalGet(o), LocalGet(w), Call(helpers.new_string), LocalSet(dst));
            emit_oom_check(&mut f, dst, &OOM_RETURN_EMPTY_STR);
        }
    }
    emit_str_canonical(&mut f, w, dst, i, g);
    wasm!(f; LocalGet(dst), End);
    finish_builder(f)
}

/// `__json_revive(holder: i64, key: i32, reviver: i64) -> i64`:
/// `InternalizeJSONProperty` — the value of property `key` of `holder` with
/// each array element / own enumerable property first replaced by its own
/// revived value (`CreateDataProperty`, deleted when that is `undefined`; a
/// non-configurable property rejects both silently), then passed to the
/// reviver as `(key, value)` with `this = holder`. A throw returns with it
/// pending.
pub(in crate::emit) fn emit_json_revive(
    strings: &StrOffsets,
    helpers: Helpers<'_>,
    leaves: &LeafSet,
) -> Function {
    use LocalClass::{Base, Jsval, Raw};
    let int = Raw(ValType::I32);
    let mut f = FnBuilder::new(leaves);
    let holder = f.param(Jsval);
    let key = f.param(Base);
    let reviver = f.param(Jsval);
    let [val, result, name] = [(); 3].map(|()| f.local(Jsval));
    let ptr = f.local(Base);
    let [n, i] = [(); 2].map(|()| f.local(int));
    let k = f.local(Base);
    let array = f.local(int);
    let spread = f.local(Jsval);
    wasm!(f; LocalGet(holder), LocalGet(key), Call(helpers.get), LocalSet(val));
    return_if_pending(&mut f);
    emit_is_pointer(&mut f, val);
    wasm!(f; If(BlockType::Empty));
    if helpers.proxies() {
        // `IsArray(val)` (a proxy answers for its target, a revoked one
        // throws); a proxy is walked through its traps like an object.
        wasm!(f; LocalGet(val), Call(helpers.is_array()), LocalSet(array));
        return_if_pending(&mut f);
        emit_load_type_byte(&mut f, val);
        wasm!(f;
            LocalTee(n), I32Const(TYPE_OBJECT), I32Eq,
            LocalGet(n), I32Const(TYPE_PROXY), I32Eq, I32Or, LocalGet(array), I32Or,
            If(BlockType::Empty),
            LocalGet(array),
            If(BlockType::Empty),
            LocalGet(val), I32WrapI64, LocalSet(ptr),
        );
        array_like_len(&mut f, ptr, val, n, strings, helpers);
        wasm!(f;
            Else,
            LocalGet(val), I32Const(OWN_KEYS), Call(helpers.own_keys), I32WrapI64, LocalSet(ptr),
        );
        return_if_pending(&mut f);
        wasm!(f; LocalGet(ptr), I32Load(ARR_LEN), LocalSet(n), End);
    } else {
        emit_load_type_byte(&mut f, val);
        wasm!(f;
            LocalTee(n), I32Const(TYPE_ARRAY), I32Eq, LocalTee(array),
            LocalGet(n), I32Const(TYPE_OBJECT), I32Eq, I32Or,
            If(BlockType::Empty),
            // The keys: the indices below the length of an array, else the own
            // enumerable keys (`ptr` the key array).
            LocalGet(array),
            If(BlockType::Result(ValType::I32)),
            LocalGet(val), I32WrapI64, I32Load(ARR_LEN),
            Else,
            LocalGet(val), I32Const(OWN_KEYS), Call(helpers.own_keys), I32WrapI64, LocalTee(ptr),
            I32Load(ARR_LEN),
            End,
            LocalSet(n),
        );
    }
    wasm!(f;
        I32Const(0), LocalSet(i),
        Block(BlockType::Empty), Loop(BlockType::Empty),
        LocalGet(i), LocalGet(n), I32GeU, BrIf(1),
        LocalGet(array),
        If(BlockType::Result(ValType::I32)),
        LocalGet(i), F64ConvertI32U, I64ReinterpretF64, I32Const(1), Call(helpers.to_key),
        Else,
        LocalGet(ptr), I32Load(MemArg { offset: ARRAY_ELEMS_OFFSET, align: 2, memory_index: 0 }),
        LocalGet(i), I32Const(3), I32Shl, I32Add, I64Load(elem_slot(0)), I32WrapI64,
        End,
        LocalSet(k),
        LocalGet(val), LocalGet(k), LocalGet(reviver), Call(helpers.json_revive()), LocalSet(result),
    );
    return_if_pending(&mut f);
    wasm!(f;
        LocalGet(result), I64Const(UNDEFINED_BITS), I64Eq,
        If(BlockType::Empty),
        // `[[Delete]]`: a non-configurable property stays (no throw).
        LocalGet(val), LocalGet(k), I32Const(0), Call(helpers.delete), Drop,
        Else,
        // `CreateDataProperty` (an array index included): a rejection is
        // ignored.
        LocalGet(val), I32WrapI64, LocalGet(k), I32Const(DESC_DATA_DEFAULT), LocalGet(result),
        I64Const(UNDEFINED_BITS), I64Const(UNDEFINED_BITS), Call(helpers.define_own()), Drop,
        End,
    );
    return_if_pending(&mut f);
    wasm!(f;
        LocalGet(i), I32Const(1), I32Add, LocalSet(i),
        Br(0),
        End, End,
        End,
        End,
        LocalGet(key),
    );
    box_heap(&mut f);
    wasm!(f; LocalSet(name));
    call_with(&mut f, reviver, holder, &[name, val], spread, helpers);
    wasm!(f; End);
    finish_builder(f)
}
